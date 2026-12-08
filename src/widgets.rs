//! Thin wrappers over gpui-component controls with Raven's defaults.
//!
//! gpui-component follows the native-desktop convention of an arrow cursor
//! on buttons; Raven uses the hand cursor on everything clickable.

use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::switch::Switch;
use gpui_kit::{ElementId, Styled};

pub fn button(id: impl Into<ElementId>) -> Button {
    Button::new(id).cursor_pointer()
}

pub fn checkbox(id: impl Into<ElementId>) -> Checkbox {
    Checkbox::new(id).cursor_pointer()
}

pub fn switch(id: impl Into<ElementId>) -> Switch {
    Switch::new(id).cursor_pointer()
}
