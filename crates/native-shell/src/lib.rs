//! The AxioSozo Native shell core (M1 items 1 and 7): tabs, the shell-owned navigation
//! record, covers and the restart plan, over the engine supervisor (`native-engine`); and
//! the browser model a UI toolkit drives: the tab strip with spaces, the address bar,
//! history (SQLite, per identity), settings and session restore. No UI toolkit and no
//! engine code: a front end drives [`Browser`] (or [`Shell`]) once per display refresh.
#![forbid(unsafe_code)]

pub mod browser;
pub mod commits;
pub mod core;
#[cfg(feature = "history")]
pub mod history;
#[cfg(not(feature = "history"))]
#[path = "history_off.rs"]
pub mod history;
mod history_types;
pub mod hook;
pub mod lifecycle;
pub mod nav;
pub mod omnibox;
pub mod origin;
pub mod settings;
pub mod strip;
pub mod tab;

pub use crate::browser::{Browser, BrowserError, BrowserEvent, Restored};
pub use crate::commits::{CommitIds, CommitQueue};
pub use crate::core::{
    Binding, DiscardRefusal, Layer, LayerSize, Shell, ShellConfig, ShellEvent, Tab, TabId, WindowRefusal,
};
pub use crate::hook::CompositorHook;
pub use crate::lifecycle::{Life, LifeRule, ShellHold};
pub use crate::nav::{Apply, NavCause, NavRecord};
pub use crate::omnibox::{AddressView, Interpretation, Omnibox, Security};
pub use crate::settings::{Settings, SettingsStore};
pub use crate::strip::{Space, SpaceId, Strip, StripEvent};
pub use crate::tab::{Cover, Panel};
