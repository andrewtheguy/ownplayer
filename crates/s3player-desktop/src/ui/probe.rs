//! Finding the window's controls by the `accessible-id` they carry in
//! `ui/*.slint`, and using them as a screen reader would: for the tests in
//! this crate and for the test driver (`crate::test_driver`).

use std::ops::ControlFlow;

use anyhow::bail;
use i_slint_backend_testing::{ElementHandle, ElementRoot};
use slint::ComponentHandle;
use slint::LogicalPosition;
use slint::platform::{Key, PointerEventButton, WindowEvent};

use super::AppWindow;

/// Every element on screen with this accessible id.
pub fn find_all(window: &AppWindow, id: &str) -> Vec<ElementHandle> {
    let mut found = Vec::new();
    window
        .root_element()
        .visit_descendants(|element| -> ControlFlow<()> {
            if element.accessible_id().is_some_and(|its| its == id) {
                found.push(element);
            }
            ControlFlow::Continue(())
        });
    found
}

/// The first element on screen with this accessible id.
pub fn find(window: &AppWindow, id: &str) -> Option<ElementHandle> {
    find_all(window, id).into_iter().next()
}

/// The accessible ids on screen, in the order of the element tree.
pub fn ids(window: &AppWindow) -> Vec<String> {
    let mut ids = Vec::new();
    window
        .root_element()
        .visit_descendants(|element| -> ControlFlow<()> {
            if let Some(id) = element.accessible_id().filter(|id| !id.is_empty()) {
                ids.push(id.to_string());
            }
            ControlFlow::Continue(())
        });
    ids
}

/// What a screen reader says for the element.
pub fn label(element: &ElementHandle) -> String {
    element.accessible_label().unwrap_or_default().to_string()
}

/// Whether the control can be used. One that does not say is enabled.
pub fn enabled(element: &ElementHandle) -> bool {
    element.accessible_enabled().unwrap_or(true)
}

/// Click the middle of the element with the pointer, as a mouse does: not
/// its accessibility action, which reaches it whatever lies over it.
pub fn click(window: &AppWindow, element: &ElementHandle) -> anyhow::Result<()> {
    let corner = element.absolute_position();
    let size = element.size();
    let position = LogicalPosition::new(corner.x + size.width / 2.0, corner.y + size.height / 2.0);
    let button = PointerEventButton::Left;
    let window = window.window();
    window.dispatch_event_with_result(WindowEvent::PointerMoved { position })?;
    window.dispatch_event_with_result(WindowEvent::PointerPressed { position, button })?;
    window.dispatch_event_with_result(WindowEvent::PointerReleased { position, button })?;
    Ok(())
}

/// Press and release a key in the window, with modifiers held. A key is the
/// one character it types, or a name: `return`, `escape`, `left`, …; a
/// modifier is `control` (what a `KeyBinding` calls Control: Command on a
/// Mac), `shift` or `alt`.
pub fn press_key(window: &AppWindow, key: &str, modifiers: &[&str]) -> anyhow::Result<()> {
    let key = key_text(key)?;
    let modifiers = modifiers
        .iter()
        .map(|name| key_text(name))
        .collect::<Result<Vec<_>, _>>()?;
    let window = window.window();
    for modifier in &modifiers {
        window.dispatch_event_with_result(WindowEvent::KeyPressed {
            text: modifier.clone(),
        })?;
    }
    window.dispatch_event_with_result(WindowEvent::KeyPressed { text: key.clone() })?;
    window.dispatch_event_with_result(WindowEvent::KeyReleased { text: key })?;
    for modifier in modifiers.into_iter().rev() {
        window.dispatch_event_with_result(WindowEvent::KeyReleased { text: modifier })?;
    }
    Ok(())
}

fn key_text(name: &str) -> anyhow::Result<slint::SharedString> {
    let key = match name {
        // Command on a Mac: the window's backend swaps the two there before a
        // key reaches Slint, so here `Control` is always what a `KeyBinding`
        // calls Control.
        "control" => Key::Control,
        "shift" => Key::Shift,
        "alt" => Key::Alt,
        "return" => Key::Return,
        "escape" => Key::Escape,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "f5" => Key::F5,
        text if text.chars().count() == 1 => return Ok(text.into()),
        other => bail!("unknown key {other}"),
    };
    Ok(key.into())
}
