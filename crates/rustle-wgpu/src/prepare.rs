//! Opening the GPU and loading the system's fonts on threads of their own while the window
//! opens, so that the first renderer finds both ready instead of making them in turn.

use std::sync::Mutex;
use std::thread::JoinHandle;

use cosmic_text::FontSystem;

/// A GPU opened ahead of the first window: the instance, the adapter and a device on it.
struct Gpu {
    /// The instance the adapter was found through.
    instance: wgpu::Instance,
    /// The adapter and the device with its queue, until the first renderer takes them.
    device: Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)>,
    /// Whether the instance was handed out, the only case in which the device may be used.
    instance_given: bool,
}

/// What preparing the GPU is: under way on its thread, or done, with nothing when there is
/// no adapter on the primary graphics interfaces.
enum Gpus {
    /// The thread opening it.
    Opening(JoinHandle<Option<Gpu>>),
    /// What it opened.
    Opened(Option<Gpu>),
}

/// The GPU being opened ahead of the first window, when [`prepare`] was called.
static GPU: Mutex<Option<Gpus>> = Mutex::new(None);

/// The system's fonts being loaded ahead of the first renderer, when [`prepare`] was called.
static FONTS: Mutex<Option<JoinHandle<FontSystem>>> = Mutex::new(None);

/// Starts opening the GPU and loading the system's fonts on threads of their own, for an
/// application about to open its first window. Only the primary graphics interfaces (Vulkan,
/// Metal, DirectX 12) are tried, so no OpenGL driver is loaded; when none of them has an
/// adapter, the first renderer opens the GPU itself as it would without this. Later calls do
/// nothing.
pub fn prepare() {
    let Ok(mut gpu) = GPU.lock() else {
        return;
    };
    if gpu.is_some() {
        return;
    }
    *gpu = std::thread::Builder::new()
        .name("rustle-gpu".to_owned())
        .spawn(open)
        .ok()
        .map(Gpus::Opening);
    if let Ok(mut fonts) = FONTS.lock() {
        *fonts = std::thread::Builder::new()
            .name("rustle-fonts".to_owned())
            .spawn(FontSystem::new)
            .ok();
    }
}

/// Opens an instance on the primary graphics interfaces, its default adapter and a device on
/// it; nothing when there is no such adapter.
fn open() -> Option<Gpu> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::PRIMARY;
    let instance = wgpu::Instance::new(descriptor);
    let adapter =
        crate::block::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .ok()?;
    let (device, queue) =
        crate::block::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    Some(Gpu {
        instance,
        device: Some((adapter, device, queue)),
        instance_given: false,
    })
}

/// Runs `act` on the GPU [`prepare`] opened, waiting for it to be opened; nothing when
/// `prepare` was not called or found no adapter.
fn with_gpu<T>(act: impl FnOnce(&mut Gpu) -> Option<T>) -> Option<T> {
    let mut gpu = GPU.lock().ok()?;
    if let Some(Gpus::Opening(_)) = &*gpu {
        let Some(Gpus::Opening(thread)) = gpu.take() else {
            return None;
        };
        *gpu = Some(Gpus::Opened(thread.join().ok().flatten()));
    }
    match &mut *gpu {
        Some(Gpus::Opened(Some(opened))) => act(opened),
        _ => None,
    }
}

/// The instance of the GPU [`prepare`] opened, waiting for it; nothing when `prepare` was not
/// called or found no adapter. A renderer made through it with
/// [`Renderer::with_transparency`](crate::Renderer::with_transparency) takes the device
/// opened ahead, the first time.
pub fn prepared_instance() -> Option<wgpu::Instance> {
    with_gpu(|gpu| {
        gpu.instance_given = true;
        Some(gpu.instance.clone())
    })
}

/// The adapter and device opened ahead on `instance`'s GPU, once, when they can draw into
/// `surface`; nothing otherwise, or when [`prepared_instance`] did not give out the instance.
pub(crate) fn take_device(
    surface: &wgpu::Surface<'_>,
) -> Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
    with_gpu(|gpu| {
        if !gpu.instance_given {
            return None;
        }
        let (adapter, ..) = gpu.device.as_ref()?;
        if !adapter.is_surface_supported(surface) {
            return None;
        }
        gpu.device.take()
    })
}

/// The system's fonts loaded ahead by [`prepare`], waiting for them; loaded here when
/// `prepare` was not called or the loading failed.
pub(crate) fn fonts() -> FontSystem {
    FONTS
        .lock()
        .ok()
        .and_then(|mut fonts| fonts.take())
        .and_then(|thread| thread.join().ok())
        .unwrap_or_else(FontSystem::new)
}
