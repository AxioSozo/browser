//! AxioSozo Native's browser window in GPUI (BRIEF D7): the first usability test of M2.
//!
//! - [`model`]: toolkit-free decisions (sidebar easing, menu cursor, focus return, frame
//!   statistics), unit-tested without GPUI.
//! - [`engine`]: native-shell's `Browser` over a real engine host, shown by
//!   native-compositor.
//! - [`content`]: the compositor backends that put the engine's pixels in the GPUI window.
//! - [`fixtures`]: local pages and a local search page (no live sites).
//! - `ui` (feature `gpui`): the window.

pub mod chromium_store;
pub mod content;
pub mod engine;
pub mod fixtures;
pub mod model;
pub mod prefs;
#[cfg(feature = "gpui")]
pub mod text_input;
#[cfg(feature = "gpui")]
mod icons;
#[cfg(feature = "gpui")]
pub mod ui;
