//! A selection across the items of a lazy list in an [`Embedded`] interface outlives
//! scrolling: items scrolled out of view stay selected and copied, and keep their highlight
//! when they come back.

use std::cell::RefCell;
use std::rc::Rc;

use rustle::prelude::*;
use rustle::{
    Embedded, ItemAlign, LazyListState, SelectionPoint, SelectionState, lazy_list,
    remember_selection_state, selection_container_with,
};

/// What the interface hands back to the test: the selection and the list's state.
type Held = Rc<RefCell<Option<(SelectionState, LazyListState)>>>;

/// An interface 400 by 200 logical pixels of a selection container around a lazy list of
/// 200 texts, composed once, with what it holds kept in `held`.
fn interface(held: &Held) -> Embedded {
    let kept = Rc::clone(held);
    let mut embedded = Embedded::without_renderer(
        move || {
            let selection = remember_selection_state();
            let list = rustle::remember_lazy_list_state();
            *kept.borrow_mut() = Some((selection.clone(), list.clone()));
            selection_container_with(Modifier::new().fill_max_size(), &selection, move || {
                lazy_list(Modifier::new().fill_max_size(), &list, 200, |index| {
                    rustle::text(format!("line {index}"));
                });
            });
        },
        || {},
    );
    embedded.resize((400, 200), 1.0);
    embedded.update();
    embedded
}

/// Selecting the first lines, scrolling them out of view and back keeps them selected.
#[test]
fn a_selection_outlives_scrolling_its_items_away_and_back() {
    let held: Held = Rc::default();
    let mut ui = interface(&held);
    let (selection, list) = held.borrow().clone().expect("the container was composed");
    selection.select(
        SelectionPoint {
            block: 0,
            offset: 0,
        },
        SelectionPoint {
            block: 2,
            offset: 6,
        },
    );
    ui.update();
    let expected = Some("line 0\nline 1\nline 2".to_owned());
    assert_eq!(selection.selected_text(), expected);
    list.scroll_to_item(150, ItemAlign::Start);
    ui.update();
    ui.update();
    assert_eq!(selection.selected_text(), expected);
    list.scroll_to_item(0, ItemAlign::Start);
    ui.update();
    ui.update();
    let texts = selection.texts();
    assert_eq!(texts.iter().filter(|text| *text == "line 0").count(), 1);
    assert_eq!(selection.selected_text(), expected);
    assert_eq!(
        selection.selection(),
        Some((
            SelectionPoint {
                block: 0,
                offset: 0
            },
            SelectionPoint {
                block: 2,
                offset: 6
            }
        ))
    );
}
