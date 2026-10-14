//! What AT-SPI says about an element, turned into OCU's tree: the same role
//! and action names the other backends use, frames in window coordinates,
//! and anonymous containers folded away. Kept apart from the bus so it
//! builds and tests anywhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use ocu_core::{Rect, UiNode};

/// AT-SPI's state bits (`AtspiStateType`), the ones read here.
pub mod state {
    pub const ACTIVE: u32 = 1;
    pub const CHECKED: u32 = 4;
    pub const DEFUNCT: u32 = 6;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const FOCUSED: u32 = 12;
    pub const MULTI_LINE: u32 = 17;
    pub const SENSITIVE: u32 = 24;
    pub const VISIBLE: u32 = 30;
    pub const CHECKABLE: u32 = 41;
}

/// An element's states, as the two words `GetState` returns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct States(pub u64);

impl States {
    pub fn from_words(words: &[u32]) -> Self {
        let low = words.first().copied().unwrap_or(0) as u64;
        let high = words.get(1).copied().unwrap_or(0) as u64;
        Self(low | high << 32)
    }

    pub fn has(self, bit: u32) -> bool {
        self.0 & (1 << bit) != 0
    }

    /// Hidden or gone: not worth walking into. A toolkit that reports no
    /// states at all is given the benefit of the doubt.
    pub fn hidden(self) -> bool {
        self.has(state::DEFUNCT) || (self.0 != 0 && !self.has(state::VISIBLE))
    }

    pub fn enabled(self) -> bool {
        self.0 == 0 || self.has(state::ENABLED) || self.has(state::SENSITIVE)
    }
}

/// The interfaces an element offers, of the ones acted through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interfaces {
    pub action: bool,
    pub component: bool,
    pub text: bool,
    pub editable_text: bool,
    pub value: bool,
}

impl Interfaces {
    pub fn parse(names: &[String]) -> Self {
        let has = |n: &str| names.iter().any(|i| i == &format!("org.a11y.atspi.{n}"));
        Self {
            action: has("Action"),
            component: has("Component"),
            text: has("Text"),
            editable_text: has("EditableText"),
            value: has("Value"),
        }
    }
}

/// One element as read off the bus, before mapping.
#[derive(Clone, Debug, Default)]
pub struct Raw {
    /// AT-SPI's role name: "push button", "entry".
    pub role: String,
    pub name: String,
    pub description: String,
    pub states: States,
    pub interfaces: Interfaces,
    /// x, y, width, height, in the coordinates the walk asked for.
    pub extents: Option<(i32, i32, i32, i32)>,
    /// Action names, in the order `DoAction` numbers them.
    pub actions: Vec<String>,
    /// What a text field holds.
