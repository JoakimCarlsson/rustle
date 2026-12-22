//! Pictures drawn as instanced quads by the image shader in `rustle-shaders`.

use crate::instances::InstanceBuffer;
use crate::quad::Viewport;
use crate::srgb_to_linear;
use std::collections::HashMap;

use rustle_geometry::Rect;
use rustle_graphics::{Color, DrawCommand, ImageData, ImageKey, PixelFormat, PixelRect};

/// One picture as the shader reads it, in physical pixels.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Instance {
    origin: [f32; 2],
    size: [f32; 2],
    /// Left, top, right and bottom in texture coordinates.
    uv: [f32; 4],
    /// The corner radius in physical pixels, the opacity, then 1 for a coverage mask and 0
    /// for a picture, then an unused channel.
    color: [f32; 4],
    /// The color a coverage mask is filled with, as the target takes it, straight alpha.
    tint: [f32; 4],
}

impl Instance {
    const ATTRIBUTES: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
        0 => Float32x2,
        1 => Float32x2,
        2 => Float32x4,
        3 => Float32x4,
        4 => Float32x4,
    ];
}

/// Where `image` stretched over `rect` lands, in physical pixels at `scale`: its origin and
/// size. When `rect` is the image's own pixel size at `scale` (within half a pixel), it is
/// placed from the nearest whole physical pixel at exactly that size, so each texel covers one
/// pixel and nothing is blurred by sampling between them.
fn placement(rect: Rect, image: &ImageData, scale: f32) -> ([f32; 2], [f32; 2]) {
    let origin = [rect.origin.x * scale, rect.origin.y * scale];
    let size = [rect.size.width * scale, rect.size.height * scale];
    let pixels = [image.width() as f32, image.height() as f32];
    let matches = (size[0] - pixels[0]).abs() <= 0.5 && (size[1] - pixels[1]).abs() <= 0.5;
    if matches {
        ([origin[0].round(), origin[1].round()], pixels)
    } else {
        (origin, size)
    }
}

/// The pictures of one layer: their instances and which texture each uses.
pub(crate) struct Batch {
    /// Where the instances lie in the frame's instance buffer, in bytes.
    bytes: std::ops::Range<u64>,
    ids: Vec<u64>,
}

/// A picture's texture, kept between frames.
struct Cached {
    texture: wgpu::Texture,
    group: wgpu::BindGroup,
    /// The generation of the picture the texture holds.
    generation: u64,
    last_used: u64,
}

/// Where `image`'s texture is cached: under its key for a live picture, so every generation
/// shares one texture, else under its id. Keys and ids are never the same number.
fn slot(image: &ImageData) -> u64 {
    image.key().map_or(image.id(), ImageKey::get)
}

pub(crate) struct Images {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    textures: HashMap<u64, Cached>,
    srgb_target: bool,
    frame: u64,
    /// The pictures of the frame, every layer's in one buffer.
    instances: InstanceBuffer,
    /// Where instances are gathered before they are staged, kept to reuse its memory.
    raw: Vec<Instance>,
}

impl Images {
    pub(crate) fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        viewport_layout: &wgpu::BindGroupLayout,
    ) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("picture"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("picture"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("image"),
            source: wgpu::ShaderSource::Wgsl(rustle_shaders::IMAGE.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("image"),
            bind_group_layouts: &[Some(viewport_layout), Some(&layout)],
            immediate_size: 0,
        });
        // The shader outputs premultiplied alpha.
        let premultiplied = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("image"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<Instance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &Instance::ATTRIBUTES,
                })],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState {
                        color: premultiplied,
                        alpha: premultiplied,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        Self {
            pipeline,
            layout,
            sampler,
            textures: HashMap::new(),
            srgb_target: format.has_srgb_suffix(),
            frame: 0,
            instances: InstanceBuffer::new("pictures"),
            raw: Vec::new(),
        }
    }

    /// Writes the instances staged this frame to the GPU; called before anything is drawn.
    pub(crate) fn flush(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.instances.flush(device, queue);
    }

    /// Starts a frame; pictures not drawn for a while are forgotten.
    pub(crate) fn begin_frame(&mut self) {
        self.instances.begin_frame();
        self.frame += 1;
        let frame = self.frame;
        self.textures
            .retain(|_, cached| frame - cached.last_used < 120);
    }

    /// The instance that draws `command` if it is a picture, a coverage mask or an SVG document
    /// (drawn at its area's size in physical pixels), uploading the texture if new.
    pub(crate) fn instance(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        command: &DrawCommand,
        scale: f32,
    ) -> Option<(u64, Instance)> {
        let (rect, image, color, tint) = match command {
            DrawCommand::Image {
                rect,
                image,
                corner_radius,
                opacity,
            } => (
                *rect,
                image.clone(),
                [corner_radius * scale, *opacity, 0.0, 0.0],
                [0.0; 4],
            ),
            DrawCommand::Mask { rect, mask, color } => (
                *rect,
                mask.clone(),
                [0.0, 1.0, 1.0, 0.0],
                self.channels(*color),
            ),
            DrawCommand::Svg {
                rect,
                painter,
                tint,
                opacity,
            } => {
                let picture = painter.rasterize(
                    (rect.size.width * scale).round() as u32,
                    (rect.size.height * scale).round() as u32,
                )?;
                match tint {
                    Some(tint) => {
                        let mut tint = *tint;
                        tint.a = (f32::from(tint.a) * opacity.clamp(0.0, 1.0)).round() as u8;
                        (*rect, picture, [0.0, 1.0, 1.0, 0.0], self.channels(tint))
                    }
                    None => (*rect, picture, [0.0, *opacity, 0.0, 0.0], [0.0; 4]),
                }
            }
            _ => return None,
        };
        self.ensure(device, queue, &image);
        let (origin, size) = placement(rect, &image, scale);
        Some((
            slot(&image),
            Instance {
                origin,
                size,
                uv: [0.0, 0.0, 1.0, 1.0],
                color,
                tint,
            },
        ))
    }

    /// `color` as the shader takes it: decoded to linear for an sRGB target, which encodes
    /// what the shader writes.
    fn channels(&self, color: Color) -> [f32; 4] {
        let channel = |value: u8| {
            let value = f32::from(value) / 255.0;
            if self.srgb_target {
                srgb_to_linear(value)
            } else {
                value
            }
        };
        [
            channel(color.r),
            channel(color.g),
            channel(color.b),
            f32::from(color.a) / 255.0,
        ]
    }

    /// Makes sure the texture cached for `image` holds it: uploads a new picture, writes a new
    /// generation of a live picture into its texture when the size and pixel format are
    /// unchanged (only the rectangle it says changed when the texture holds the generation it
    /// changed from), and makes the texture again when they are not.
    fn ensure(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, image: &ImageData) {
        let slot = slot(image);
        let format = self.texture_format(image.format());
        if let Some(cached) = self.textures.get_mut(&slot) {
            cached.last_used = self.frame;
            if cached.generation == image.generation() {
                return;
            }
            let size = cached.texture.size();
            if (size.width, size.height) == (image.width(), image.height())
                && cached.texture.format() == format
            {
                let rect = image
                    .change()
                    .filter(|(previous, _)| image.key().is_some() && *previous == cached.generation)
                    .map_or_else(
                        || PixelRect::new(0, 0, image.width(), image.height()),
                        |(_, rect)| rect,
                    );
                write_pixels(queue, &cached.texture, image, rect);
                cached.generation = image.generation();
                return;
            }
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("picture"),
            size: wgpu::Extent3d {
                width: image.width(),
                height: image.height(),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        write_pixels(
            queue,
            &texture,
            image,
            PixelRect::new(0, 0, image.width(), image.height()),
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("picture"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        self.textures.insert(
            slot,
            Cached {
                texture,
                group,
                generation: image.generation(),
                last_used: self.frame,
            },
        );
    }

    /// The texture format a picture whose bytes are in the order `format` is kept in: sRGB
    /// encoded when the target is, so sampling decodes it as the target encodes it again.
    fn texture_format(&self, format: PixelFormat) -> wgpu::TextureFormat {
        match (format, self.srgb_target) {
            (PixelFormat::Rgba8, true) => wgpu::TextureFormat::Rgba8UnormSrgb,
            (PixelFormat::Rgba8, false) => wgpu::TextureFormat::Rgba8Unorm,
            (PixelFormat::Bgra8, true) => wgpu::TextureFormat::Bgra8UnormSrgb,
            (PixelFormat::Bgra8, false) => wgpu::TextureFormat::Bgra8Unorm,
        }
    }

    /// Makes sure the texture for `image` holds it, as drawing it would, without drawing.
    #[cfg(test)]
    pub(crate) fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        image: &ImageData,
    ) {
        self.ensure(device, queue, image);
    }

    /// How many picture textures are kept.
    #[cfg(test)]
    pub(crate) fn texture_count(&self) -> usize {
        self.textures.len()
    }

    /// Stages `instances` in the frame's instance buffer, or returns `None` if there are none.
    pub(crate) fn upload(&mut self, instances: &[(u64, Instance)]) -> Option<Batch> {
        if instances.is_empty() {
            return None;
        }
        self.raw.clear();
        self.raw
            .extend(instances.iter().map(|(_, instance)| *instance));
        Some(Batch {
            bytes: self.instances.push(bytemuck::cast_slice(&self.raw)),
            ids: instances.iter().map(|(id, _)| *id).collect(),
        })
    }

    /// Draws the pictures of `batch` numbered `range`, each with its own texture.
    pub(crate) fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        viewport: &Viewport,
        batch: &Batch,
        range: std::ops::Range<u32>,
    ) {
        let Some(slice) = self.instances.slice(batch.bytes.clone()) else {
            return;
        };
        pass.set_pipeline(&self.pipeline);
        viewport.set(pass);
        pass.set_vertex_buffer(0, slice);
        let (start, end) = (range.start as usize, range.end as usize);
        for (index, id) in batch.ids.iter().enumerate().take(end).skip(start) {
            if let Some(cached) = self.textures.get(id) {
                pass.set_bind_group(1, &cached.group, &[]);
                pass.draw(0..6, index as u32..index as u32 + 1);
            }
        }
    }
}

/// Writes the pixels of `image` inside `rect` into the same rectangle of `texture`, which is
/// the image's size and pixel format; wgpu copies only the rows of the rectangle, and of each
/// only its width. Nothing is written for an empty rectangle.
fn write_pixels(queue: &wgpu::Queue, texture: &wgpu::Texture, image: &ImageData, rect: PixelRect) {
    if rect.is_empty() {
        return;
    }
    let row = image.width() as usize * 4;
    let start = rect.y as usize * row + rect.x as usize * 4;
    let end = (rect.y + rect.height - 1) as usize * row + (rect.x + rect.width) as usize * 4;
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: rect.x,
                y: rect.y,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        &image.pixels()[start..end],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(image.width() * 4),
            rows_per_image: Some(rect.height),
        },
        wgpu::Extent3d {
            width: rect.width,
            height: rect.height,
            depth_or_array_layers: 1,
        },
    );
}
