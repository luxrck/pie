//! Native desktop API and optional Python-backed agent tool.
#[cfg(feature = "native")]
mod native;
#[cfg(feature = "native")]
pub use native::*;

#[cfg(feature = "tool")]
pub mod tool;

#[cfg(any(feature = "native", feature = "tool"))]
#[cfg_attr(feature = "tool", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

#[cfg(any(feature = "native", feature = "tool"))]
#[cfg_attr(feature = "tool", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Cmd,
    Win,
}

// Both feature sets build independently. Keep the parser and the model's
// list of special keys in sync without pulling the native backend into Dive.
#[cfg(any(feature = "native", feature = "tool"))]
const NAMED_KEYS: &[&str] = &[
    "enter",
    "tab",
    "space",
    "escape",
    "backspace",
    "delete",
    "left",
    "right",
    "up",
    "down",
    "home",
    "end",
    "pageup",
    "pagedown",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
];
