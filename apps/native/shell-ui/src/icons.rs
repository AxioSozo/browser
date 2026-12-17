//! First-party strokes. GPUI Svg::paint requires a colour directly on the SVG, even inside a tinted button.
use gpui::{px, svg, prelude::*};

pub const TOOL: f32 = 19.;
pub const INLINE: f32 = 16.;
pub const SEARCH: f32 = 22.;
pub const TARGET: f32 = 32.;

#[derive(Clone, Copy)]
pub enum Icon {
    Back, Forward, Reload, Gear, General, Appearance, Info, Sidebar, Plus, Close, Search, Globe, WebKit, Chromium,
    ThemeSystem, ThemeLight, ThemeDark, Split, SplitStacked, Single, Swap, Equal, Copy, Link, SelectAll,
    DuckDuckGo, Google, Startpage,
    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, debug_assertions))))]
    Gecko,
}

impl Icon {
    pub fn engine(name: &str) -> Option<Self> {
        match name {
            "WebKit" | "engine:webkit" | "reopen:webkit" => Some(Self::WebKit),
            "Chromium" | "engine:chromium" | "reopen:chromium" => Some(Self::Chromium),
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, debug_assertions))))]
            "Gecko" | "engine:gecko" | "reopen:gecko" => Some(Self::Gecko),
            _ => None,
        }
    }

    /// The mark of a Settings choice: an engine, a search provider or a theme. The label
    /// stays next to it, so the mark is decoration for a screen reader.
    pub fn option(id: &str) -> Option<Self> {
        match id {
            "search:duckduckgo" => Some(Self::DuckDuckGo),
            "search:google" => Some(Self::Google),
            "search:startpage" => Some(Self::Startpage),
            "appearance:system" => Some(Self::ThemeSystem),
            "appearance:light" => Some(Self::ThemeLight),
            "appearance:dark" => Some(Self::ThemeDark),
            _ => Self::engine(id),
        }
    }

    pub fn at(self, size: f32, ink: gpui::Hsla) -> gpui::AnyElement {
        let data: &[u8] = match self {
            Self::Back => include_bytes!("../icons/back.svg"),
            Self::Forward => include_bytes!("../icons/forward.svg"),
            Self::Reload => include_bytes!("../icons/reload.svg"),
            Self::Gear => include_bytes!("../icons/gear.svg"),
            Self::General => include_bytes!("../icons/general.svg"),
            Self::Appearance => include_bytes!("../icons/appearance.svg"),
            Self::Info => include_bytes!("../icons/info.svg"),
            Self::Sidebar => include_bytes!("../icons/sidebar.svg"),
            Self::Plus => include_bytes!("../icons/plus.svg"),
            Self::Close => include_bytes!("../icons/close.svg"),
            Self::Search => include_bytes!("../icons/search.svg"),
            Self::Globe => include_bytes!("../icons/globe.svg"),
            Self::ThemeSystem => include_bytes!("../icons/theme-system.svg"),
            Self::ThemeLight => include_bytes!("../icons/theme-light.svg"),
            Self::ThemeDark => include_bytes!("../icons/theme-dark.svg"),
            Self::Split => include_bytes!("../icons/split.svg"),
            Self::SplitStacked => include_bytes!("../icons/split-stacked.svg"),
            Self::Single => include_bytes!("../icons/single.svg"),
            Self::Swap => include_bytes!("../icons/swap.svg"),
            Self::Equal => include_bytes!("../icons/equal.svg"),
            Self::Copy => include_bytes!("../icons/copy.svg"),
            Self::Link => include_bytes!("../icons/link.svg"),
            Self::SelectAll => include_bytes!("../icons/select-all.svg"),
            Self::DuckDuckGo => include_bytes!("../icons/duckduckgo.svg"),
            Self::Google => include_bytes!("../icons/google.svg"),
            Self::Startpage => include_bytes!("../icons/startpage.svg"),
            Self::WebKit => include_bytes!("../icons/webkit.svg"),
            Self::Chromium => include_bytes!("../icons/chromium.svg"),
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, debug_assertions))))]
            Self::Gecko => include_bytes!("../icons/gecko.svg"),
        };
        svg().data(data).text_color(ink).flex_none().size(px(size)).into_any_element()
    }
}
