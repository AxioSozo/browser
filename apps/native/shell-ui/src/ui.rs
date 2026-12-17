//! The window (GPUI), after Zen: a vertical tab sidebar that holds the address (a pill that
//! opens the floating address and search bar, native-shell's omnibox), Back, Forward and
//! Reload next to the traffic lights, the tabs, New tab, Settings and the sidebar button.
//! Cmd-B hides the sidebar: the page fills the window edge to edge, and the sidebar comes
//! back as an overlay from the left edge (pointer, F6, Tab) without resizing the page.
//! The page itself is the engine's layer as a `NativeView` on macOS, the compositor's image
//! elsewhere. Settings is a modal dialog (Cmd-,).
//!
//! Keyboard (see README for the table):
//! - Cmd/Ctrl-L opens the omnibox from anywhere, the page included (a reserved action: the
//!   page never sees it). Up/Down move through suggestions, Enter chooses, Escape closes.
//! - Escape gives focus back to whoever had it before (the page, a sidebar tab, the
//!   sidebar button); choosing navigates and focuses the page.
//! - Tab / Shift-Tab move through every tab, New tab, Settings, the sidebar button and the
//!   page; Up/Down move within the tab list; Enter/Space select the focused tab. In the
//!   floating bar Tab / Shift-Tab move through its suggestions.
//! - F6 / Shift-F6 cycle address bar, tab list and page, also out of the page.
//! - Cmd/Ctrl-T opens the floating bar for a new tab (the tab opens when something is chosen;
//!   Escape leaves no empty tab), Cmd/Ctrl-W closes the one on screen (the last one leaves a
//!   new, empty tab), Cmd/Ctrl-R and F5 reload, Ctrl-Shift-PageUp/PageDown move it, Cmd-B
//!   hides or shows the sidebar, Cmd-, opens Settings; reserved too. Delete/Backspace close
//!   a focused row. Escape in the sidebar overlay closes it; in Settings, closes Settings.
//! - Keys the page has focus for go to the page sink (the engine), never to UI bindings
//!   other than the reserved ones; UI keys never reach the page.

// `Content` has one variant (Image) off macOS, so its `if let`s are irrefutable there.
#![cfg_attr(not(target_os = "macos"), allow(irrefutable_let_patterns))]

mod settings;
use settings::Section;
use native_engine::supervisor::PageZoom;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AccessibleAction, App, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, ImageSource, KeyBinding,
    KeyDownEvent, MouseButton, Orientation, RenderImage, Role, SharedString, Window, WindowAppearance, actions,
    div, img, prelude::*, px, rgb, rgba,
};
use native_shell::TabId;
use native_shell::omnibox::{Interpretation, Security, Suggestion, SuggestionKind};

use crate::content::Content;
use crate::icons::{self, Icon};
use crate::engine::{Engine, NEW_TAB_URL, PageKey, TabRow, hid_from_name};
use crate::model::{self, Anim, Close, FrameLog, Menu, Owner, Region, layout, now_ns};
use crate::prefs::{Appearance, Motion, Prefs};
use crate::text_input::{InputChanged, TextInput};

actions!(
    shell,
    [
        FocusAddress,
        BrowserActions,
        TabActions,
        TabEngines,
        NextRegion,
        PrevRegion,
        ToggleSidebar,
        NextTab,
        PrevTab,
        MenuDown,
        MenuUp,
        MenuAccept,
        MenuDismiss,
        FocusNext,
        FocusPrev,
        TabDown,
        TabUp,
        ActivateTab,
        NewTab,
        CloseTab,
        ReloadPage,
        ZoomIn,
        ZoomOut,
        ActualSize,
        GoBack,
        GoForward,
        MoveTabUp,
        MoveTabDown,
        CloseFocusedTab,
        OpenSettings,
        CloseSettings,
        ActivateOption,
        DismissSidebar,
        Quit
    ]
);

const ENGINE_BOUNDARY: &str = "Only the address moves. Sign-ins and site data stay in separate profiles. Address bar history is shared.";
/// Refresh interval while something is in flight (a navigation, a cover, an animation).
const BUSY_REFRESH: Duration = Duration::from_millis(8);
/// The longest an idle window sleeps without news from a host: the supervisor's own
/// deadlines (a host that went quiet) need a refresh to be noticed.
pub const IDLE_FALLBACK: Duration = Duration::from_secs(1);

/// Bindings with the platform's command key (Cmd on macOS, Ctrl elsewhere).
const MAC: bool = cfg!(target_os = "macos");
const KEY_ADDRESS: &str = if MAC { "cmd-l" } else { "ctrl-l" };
const KEY_SIDEBAR: &str = if MAC { "cmd-b" } else { "ctrl-b" };
const KEY_SETTINGS: &str = if MAC { "cmd-," } else { "ctrl-," };
const KEY_QUIT: &str = if MAC { "cmd-q" } else { "ctrl-q" };
const KEY_NEW_TAB: &str = if MAC { "cmd-t" } else { "ctrl-t" };
const KEY_CLOSE_TAB: &str = if MAC { "cmd-w" } else { "ctrl-w" };
const KEY_RELOAD: &str = if MAC { "cmd-r" } else { "ctrl-r" };
const KEY_BACK: &str = if MAC { "cmd-[" } else { "alt-left" };
const KEY_FORWARD: &str = if MAC { "cmd-]" } else { "alt-right" };

pub fn bind_keys(cx: &mut App) {
    crate::text_input::bind_keys(cx);
    if MAC {
        cx.bind_keys([
            KeyBinding::new("cmd-=", ZoomIn, None),
            KeyBinding::new("cmd-+", ZoomIn, None),
            KeyBinding::new("cmd-shift-=", ZoomIn, None),
            KeyBinding::new("cmd-shift-+", ZoomIn, None),
            KeyBinding::new("cmd--", ZoomOut, None),
            KeyBinding::new("cmd-0", ActualSize, None),
            KeyBinding::new("cmd-left", GoBack, Some("HistoryKeys")),
            KeyBinding::new("cmd-right", GoForward, Some("HistoryKeys")),
        ]);
    }
    cx.bind_keys([
        KeyBinding::new(KEY_ADDRESS, FocusAddress, None),
        KeyBinding::new(if MAC { "cmd-k" } else { "ctrl-k" }, BrowserActions, None),
        KeyBinding::new("f6", NextRegion, None),
        KeyBinding::new("shift-f6", PrevRegion, None),
        KeyBinding::new(KEY_SIDEBAR, ToggleSidebar, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevTab, None),
        KeyBinding::new(KEY_QUIT, Quit, None),
        KeyBinding::new(KEY_NEW_TAB, NewTab, None),
        KeyBinding::new(KEY_CLOSE_TAB, CloseTab, None),
        KeyBinding::new(KEY_RELOAD, ReloadPage, None),
        KeyBinding::new("f5", ReloadPage, None),
        KeyBinding::new(KEY_BACK, GoBack, None),
        KeyBinding::new(KEY_FORWARD, GoForward, None),
        // Moving the selected tab, the keyboard's way to reorder (Firefox's and Chrome's keys).
        KeyBinding::new("ctrl-shift-pageup", MoveTabUp, None),
        KeyBinding::new("ctrl-shift-pagedown", MoveTabDown, None),
        KeyBinding::new("enter", NewTab, Some("NewTabButton")),
        KeyBinding::new("space", NewTab, Some("NewTabButton")),
        KeyBinding::new("down", MenuDown, Some("Address")),
        KeyBinding::new("up", MenuUp, Some("Address")),
        KeyBinding::new("enter", MenuAccept, Some("Address")),
        KeyBinding::new("escape", MenuDismiss, Some("Address")),
        // The floating bar is a small dialog over the window: Tab moves through its
        // suggestions (Firefox's and Zen's address bar do the same); Escape or F6 leave it.
        KeyBinding::new("tab", MenuDown, Some("Address")),
        KeyBinding::new("shift-tab", MenuUp, Some("Address")),
        KeyBinding::new("tab", FocusNext, Some("Chrome")),
        KeyBinding::new("shift-tab", FocusPrev, Some("Chrome")),
        KeyBinding::new("down", TabDown, Some("TabList")),
        KeyBinding::new("up", TabUp, Some("TabList")),
        KeyBinding::new("shift-f10", TabActions, Some("TabList")),
        KeyBinding::new("right", TabEngines, Some("TabList")),
        KeyBinding::new("enter", ActivateTab, Some("TabList")),
        KeyBinding::new("space", ActivateTab, Some("TabList")),
        // The focused row's close button, from the keyboard.
        KeyBinding::new("delete", CloseFocusedTab, Some("TabList")),
        KeyBinding::new("backspace", CloseFocusedTab, Some("TabList")),
        KeyBinding::new("enter", ToggleSidebar, Some("SidebarButton")),
        KeyBinding::new("space", ToggleSidebar, Some("SidebarButton")),
        KeyBinding::new(KEY_SETTINGS, OpenSettings, None),
        KeyBinding::new("enter", OpenSettings, Some("SettingsButton")),
        KeyBinding::new("space", OpenSettings, Some("SettingsButton")),
        KeyBinding::new("enter", ActivateOption, Some("SettingsOption")),
        KeyBinding::new("space", ActivateOption, Some("SettingsOption")),
        KeyBinding::new("escape", CloseSettings, Some("Settings")),
        KeyBinding::new("tab", FocusNext, Some("Settings")),
        KeyBinding::new("shift-tab", FocusPrev, Some("Settings")),
        KeyBinding::new("escape", DismissSidebar, Some("Sidebar")),
    ]);
}

#[derive(Clone, Copy)]
struct Theme {
    window: u32,
    sidebar_text: u32,
    text: u32,
    dim: u32,
    hover: u32,
    selected: u32,
    sidebar_panel: u32,
    icon_well: u32,
    tile_shadow: u32,
    tile_highlight: u32,
    field: u32,
    card_border: u32,
    popup: u32,
    popup_border: u32,
    row_selected: u32,
    accent: u32,
    focus: u32,
    /// A page still loading, and what shows where the page has not caught up with a resize.
    page: u32,
    /// The veil behind the floating bar (0xRRGGBBAA).
    scrim: u32,
}

/// The sidebar panel has a narrow outer gutter and a distinct selected tab.
const LIGHT: Theme = Theme {
    window: 0xeeeeeb,
    sidebar_text: 0x3a3d42,
    text: 0x24292f,
    dim: 0x5d6570,
    hover: 0xe2e2de,
    selected: 0xffffff,
    sidebar_panel: 0xf6f6f3,
    icon_well: 0xe6eaf0,
    tile_shadow: 0x18233835,
    tile_highlight: 0xffffff95,
    field: 0xf8f8f6,
    card_border: 0xdcdcd7,
    popup: 0xffffff,
    popup_border: 0xd8d8d3,
    row_selected: 0xe8eef7,
    accent: 0x4a73a8,
    focus: 0x4a73a8,
    page: 0xfbfbfa,
    scrim: 0x1d1f2414,
};

const DARK: Theme = Theme {
    window: 0x111215,
    sidebar_text: 0xc9ccd1,
    text: 0xe6e8eb,
    dim: 0xa2a9b4,
    hover: 0x202226,
    selected: 0x292b30,
    sidebar_panel: 0x111215,
    icon_well: 0x41464e,
    tile_shadow: 0x05070c88,
    tile_highlight: 0xffffff26,
    field: 0x1b1d21,
    card_border: 0x34363b,
    popup: 0x2a2c30,
    popup_border: 0x3a3d42,
    row_selected: 0x33405a,
    accent: 0x7ea2d6,
    focus: 0x7ea2d6,
    page: 0x26282c,
    scrim: 0x0000004d,
};

fn c(v: u32) -> Hsla {
    rgb(v).into()
}

/// Options for a window.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Tick the engine on timers (off in tests: they call [`ShellView::pump`]).
    pub auto_tick: bool,
    pub lab: bool,
    pub dark: Option<bool>,
    /// Where to write the state and metrics JSON (on-screen runs).
    pub metrics: Option<PathBuf>,
    /// Keystrokes to send through the window's own dispatch, each after a delay in ms
    /// (on-screen runs where nothing can type: a headless compositor). Same path as a key
    /// from the platform after it reached GPUI; the platform's own input is not exercised.
    pub drive: Vec<(u64, String)>,
    /// Start in the (empty) address field, its menu open: the installed app's first tab.
    pub start_in_address: bool,
    /// What Settings > About shows (name, value): version, build, commit, engine hosts.
    pub about: Vec<(String, String)>,
    pub chromium_store: Option<crate::chromium_store::Store>,
}

/// What the tests and the on-screen run read back.
#[derive(Clone, Debug, Default)]
pub struct Log {
    /// UI actions in order ("focus_address", "menu_down", "accept", ...).
    pub ui: Vec<String>,
    /// Keys that reached the page element (headless and Linux path).
    pub page_keys: Vec<String>,
    /// Focus returns checked when the menu closed: (case, expected, got).
    pub focus_returns: Vec<(String, String, String)>,
    pub frames: FrameLog,
    /// Renders of the view (an idle window should not render).
    pub renders: u64,
    /// Engine refreshes that changed something.
    pub changes: u64,
    /// Engine refreshes (each one a wake of the window, or an action that needed one).
    pub ticks: u64,
    /// Idle waits ended early: a host wrote (its control or surface channel rang) or a user
    /// action kicked the loop.
    pub wakes: u64,
    // Opt-in --metrics. Acceptance of a new-tab address through the first
    // uncovered, non-blank compositor scene belonging to that tab.
    pending_open: Option<(TabId, u64)>,
    open_ms: Vec<(u64, u64)>,
}

pub struct ShellView {
    engine: Engine,
    opts: Options,
    address: Entity<TextInput>,
    root_focus: FocusHandle,
    page_focus: FocusHandle,
    toggle_focus: FocusHandle,
    new_tab_focus: FocusHandle,
    tab_focus: HashMap<TabId, FocusHandle>,
    site_icons: HashMap<TabId, SiteMark>,
    #[cfg(target_os = "macos")]
    native: Option<gpui::NativeView>,
    menu: Menu,
    suggestions: Vec<Suggestion>,
    /// A refusal of the typed or chosen text, in words (shown and announced).
    refused: Option<String>,
    menu_owner: Owner,
    /// The tab the open menu belongs to: Enter acts on it only, and a switch away closes it.
    menu_tab: Option<TabId>,
    menu_pair: Option<[TabId; 2]>,
    /// The record's address when the menu opened (or last rebased on a commit in its tab).
    menu_base: String,
    /// The user changed the text since the menu opened (a commit then keeps their text).
    typed: bool,
    expanded: bool,
    sidebar: Anim,
    /// The hidden sidebar's overlay: 0 gone, 1 shown.
    peek: Anim,
    /// The pointer is over the overlay or the left edge.
    peek_hover: bool,
    /// Bumped by every show and hide request, so a late hide timer does nothing.
    peek_gen: u64,
    prefs: Prefs,
    settings_open: bool,
    settings_section: Section,
    settings_focus: FocusHandle,
    settings_button_focus: FocusHandle,
    option_focus: Vec<(&'static str, FocusHandle)>,
    /// What the last Settings action said (shown on the page).
    notice: Option<String>,
    next_store: Option<crate::chromium_store::Store>,
    /// Cmd-T: the bar opens a new tab when something is chosen; none exists before.
    new_tab_mode: bool,
    zoom_flash: Option<(TabId, u64, u16, u64)>,
    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
    reopen_flash: Option<(TabId, u64, String)>,
    commands: bool,
    tab_actions: bool,
    /// The tab menu shows only the engines this tab can be reopened in (the engine mark).
    engine_menu: bool,
    pane_menu: bool,
    /// The tab row being dragged, while GPUI has the drag.
    dragging_tab: Option<TabId>,
    /// Keep the preview bound to the same tabs even if a neighbour closes mid-drag.
    drag_pair: Option<[TabId; 2]>,
    /// The half of the page the dragged tab is over: 0 left, 1 right. None in the neutral
    /// band between them and anywhere else, where a release changes nothing.
    split_drop: Option<usize>,
    context_anchor: Option<(f32, f32)>,
    page_context: Option<crate::engine::PageMenu>,
    hovered_tab: Option<TabId>,
    /// The content view's style last applied: (window colour, exact radius bits, traffic
    /// lights hidden, native cover shown).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    applied: Option<(u32, u32, bool, bool)>,
    image: Option<(u64, Arc<RenderImage>)>,
    pub log: Log,
    fps: u32,
    /// Wakes the idle refresh loop at once (a user action that starts something).
    kick: Option<async_channel::Sender<()>>,
    _subs: Vec<gpui::Subscription>,
}

impl ShellView {
    pub fn new(engine: Engine, opts: Options, window: &mut Window, cx: &mut Context<Self>) -> ShellView {
        let address = cx.new(|cx| TextInput::new(cx, "Search or enter address", ""));
        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&address, window, |this: &mut ShellView, _, _: &InputChanged, _window, cx| {
            this.on_edit(cx);
        }));
        let address_focus = address.read(cx).focus_handle.clone();
        subs.push(cx.on_blur(&address_focus, window, |this: &mut ShellView, window, cx| {
            if this.menu.open {
                this.close_menu(Close::Blur, window, cx);
            }
        }));
        #[cfg(target_os = "macos")]
        let native = match engine.content() {
            Content::View(view) => {
                // SAFETY: a live NSView we created and retain (`MacViewHandle`), in no other
                // hierarchy; main thread.
                let nv = unsafe { gpui::NativeView::new(std::ptr::NonNull::new(view.ns_view()).unwrap(), window, cx) }
                    .ok();
                if let Some(nv) = &nv {
                    // These keys are the UI's even while the page has focus.
                    nv.reserve_action::<FocusAddress>();
                    nv.reserve_action::<BrowserActions>();
                    nv.reserve_action::<NextRegion>();
                    nv.reserve_action::<PrevRegion>();
                    nv.reserve_action::<ToggleSidebar>();
                    nv.reserve_action::<NextTab>();
                    nv.reserve_action::<PrevTab>();
                    nv.reserve_action::<Quit>();
                    nv.reserve_action::<NewTab>();
                    nv.reserve_action::<CloseTab>();
                    nv.reserve_action::<ReloadPage>();
                    nv.reserve_action::<GoBack>();
                    nv.reserve_action::<GoForward>();
                    nv.reserve_action::<MoveTabUp>();
                    nv.reserve_action::<MoveTabDown>();
                    nv.reserve_action::<OpenSettings>();
                }
                nv
            }
            Content::Image(_) => None,
        };
        #[cfg(target_os = "macos")]
        let fps = if native.is_some() { crate::content::max_fps() } else { 60 };
        #[cfg(not(target_os = "macos"))]
        let fps = 60;
        let prefs = Prefs::load(engine.work());
        let expanded = !prefs.sidebar_hidden;
        let mut view = ShellView {
            engine,
            opts,
            address,
            root_focus: cx.focus_handle(),
            page_focus: cx.focus_handle(),
            toggle_focus: cx.focus_handle(),
            new_tab_focus: cx.focus_handle(),
            tab_focus: HashMap::new(),
            site_icons: HashMap::new(),
            #[cfg(target_os = "macos")]
            native,
            menu: Menu::default(),
            suggestions: Vec::new(),
            refused: None,
            menu_owner: Owner::Nothing,
            menu_tab: None,
            menu_pair: None,
            menu_base: String::new(),
            typed: false,
            expanded,
            sidebar: Anim::still(if expanded { 1.0 } else { 0.0 }),
            peek: Anim::still(0.0),
            peek_hover: false,
            peek_gen: 0,
            prefs,
            settings_open: false,
            settings_section: Section::General,
            settings_focus: cx.focus_handle(),
            settings_button_focus: cx.focus_handle(),
            option_focus: Vec::new(),
            notice: None,
            next_store: None,
            new_tab_mode: false,
            zoom_flash: None,
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
            reopen_flash: None,
            commands: false,
            tab_actions: false,
            engine_menu: false,
            pane_menu: false,
            dragging_tab: None,
            drag_pair: None,
            split_drop: None,
            context_anchor: None,
            page_context: None,
            hovered_tab: None,
            applied: None,
            image: None,
            log: Log::default(),
            fps,
            kick: None,
            _subs: subs,
        };
        view.sync_address(cx);
        let page = view.page_handle(cx);
        window.focus(&page, cx);
        if view.opts.start_in_address {
            view.address_for_new_tab(window, cx);
        }
        if view.opts.auto_tick {
            view.start_ticking(window, cx);
        }
        if !view.opts.drive.is_empty() {
            view.start_driving(window, cx);
        }
        view
    }

    fn start_driving(&self, window: &mut Window, cx: &mut Context<Self>) {
        let steps = self.opts.drive.clone();
        cx.spawn_in(window, async move |this, cx| {
            for (delay, keys) in steps {
                cx.background_executor().timer(Duration::from_millis(delay)).await;
                // Log through the view, then dispatch with the view released (its own
                // listeners update it).
                if this.update(cx, |s, _| s.log.ui.push(format!("drive {keys}"))).is_err() {
                    break;
                }
                for k in keys.split_whitespace() {
                    // Steps that are not keys: `option:<id>` (a Settings choice, as a click),
                    // `type:<text>` (text into the focused address field, as typed),
                    // `fullscreen` (the window's own toggle, as the green button).
                    if let Some(id) = k.strip_prefix("option:") {
                        let id = id.to_owned();
                        let _ = this.update_in(cx, |s, window, cx| s.apply_option(&id, window, cx));
                        continue;
                    }
                    if let Some(text) = k.strip_prefix("type:") {
                        let text = text.to_owned();
                        let _ = this.update(cx, |s, cx| {
                            s.address.update(cx, |a, cx| a.set_text(&text, cx));
                            s.on_edit(cx);
                        });
                        continue;
                    }
                    if k == "narrow" || k == "restore-size" || k == "odd-size" {
                        let size = if k == "odd-size" { (1011., 711.) } else if k == "narrow" { (960., 640.) } else { (layout::WINDOW_W, layout::WINDOW_H) };
                        let _ = cx.update(|window, _| window.resize(gpui::size(px(size.0), px(size.1))));
                        continue;
                    }
                    if k == "sample" { continue; }
                    #[cfg(target_os = "macos")]
                    if let Some(action) = k.strip_prefix("pair:") {
                        let _ = this.update(cx, |s, cx| {
                            if !s.opts.lab || s.settings_open || s.menu.open { return; }
                            if let Some((tabs, _)) = s.engine.compositor().split() {
                                match action {
                                    "left" => return s.select_tab(tabs[0], cx),
                                    "right" => return s.select_tab(tabs[1], cx),
                                    _ => {}
                                }
                            }
                            if let Ok(pct) = action.parse::<u32>() {
                                if s.engine.compositor().split().is_some() {
                                    s.engine.resize_pair(pct);
                                } else if let Some(pair) = s.engine.split_candidate(None)
                                    && let Err(e) = s.engine.split_pages(pair, pct) {
                                    s.log.ui.push(format!("split refused {e}"));
                                }
                                s.refresh_now(cx);
                            }
                        });
                        continue;
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(name) = k.strip_prefix("shot:") {
                        let _ = this.update(cx, |s, _| {
                            if s.opts.lab && !name.is_empty() && name.len() <= 80
                                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                                && let Some(file) = &s.opts.metrics
                                && let Content::View(view) = s.engine.content() {
                                view.lab_shot(&file.with_file_name(format!("{name}.png")));
                            }
                        });
                        continue;
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(step) = k.strip_prefix("pad:").and_then(|n| n.parse::<i32>().ok()) {
                        let dispatch = this.update(cx, |s, _| {
                            let fixture = s.engine.compositor().last_report().is_some_and(|r| {
                                !r.covered && r.address == "http://whoami.localhost:18080/pointer"
                            });
                            let toolbar = s.opts.lab && (9..=12).contains(&step) && s.expanded && !s.menu.open && !s.settings_open;
                            let tab_lab = s.opts.lab && (13..=20).contains(&step)
                                && s.engine.compositor().last_report().is_some_and(|r| !r.covered &&
                                    matches!(r.address.as_str(), "http://whoami.localhost:18080/tide" |
                                        "http://whoami.localhost:18080/multiple" | "http://whoami.localhost:18080/edit"))
                                && (step <= 14 || (s.expanded && !s.menu.open && !s.settings_open));
                            let zoom_lab = s.opts.lab && matches!(step, 7 | 24..=26) && !s.menu.open && !s.settings_open
                                && s.engine.compositor().last_report().is_some_and(|r| !r.covered &&
                                    matches!(r.address.as_str(), "http://whoami.localhost:18080/zoom" | "http://whoami.localhost:18080/pointer"));
                            let context_lab = s.opts.lab && (21..=23).contains(&step) && !s.menu.open && !s.settings_open
                                && s.engine.compositor().last_report().is_some_and(|r| !r.covered &&
                                    r.address == "http://whoami.localhost:18080/context");
                            if tab_lab && matches!(step, 15 | 17 | 18) { return true; }
                            let split_lab = s.opts.lab && (27..=36).contains(&step) && !s.menu.open && !s.settings_open
                                && s.engine.compositor().split().is_some() && s.engine.tabs().iter().all(|row|
                                    s.engine.browser().tab(row.id).is_some_and(|t| t.nav.url()=="http://whoami.localhost:18080/split"));
                            if s.opts.metrics.is_some() && (step == 0 || split_lab || toolbar || tab_lab || zoom_lab || context_lab || (fixture && (1..=8).contains(&step) && !s.menu.open && !s.settings_open))
                                && let Content::View(view) = s.engine.content() {
                                view.drive(step);
                            }
                            false
                        });
                        // Drive GPUI hit testing with the view released. AppKit's synthetic
                        // mouse-move can be coalesced with the VM's actual cursor position.
                        if matches!(dispatch, Ok(true)) {
                            let _ = cx.update(|window, cx| {
                                use gpui::{MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput};
                                let position = gpui::point(px(if step == 18 { 360. } else { 100. }), px(104.));
                                let modifiers = gpui::Modifiers::none();
                                if step == 17 {
                                    let button = MouseButton::Right;
                                    window.dispatch_event(PlatformInput::MouseDown(MouseDownEvent {
                                        button, position, modifiers, click_count: 1, first_mouse: false,
                                    }), cx);
                                    window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent {
                                        button, position, modifiers, click_count: 1,
                                    }), cx);
                                } else {
                                    window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent {
                                        position, pressed_button: None, modifiers,
                                    }), cx);
                                }
                            });
                        }
                        continue;
                    }
                    if k == "fullscreen" {
                        let _ = cx.update(|window, _| window.toggle_fullscreen());
                        continue;
                    }
                    // `click:<x>:<y>` (lab runs): a primary click at that window point, through
                    // GPUI's hit testing (the sidebar's own controls; a page gets nothing from it).
                    if let Some(spec) = k.strip_prefix("click:") {
                        let point = spec.split_once(':').and_then(|(x, y)| Some((x.parse::<f32>().ok()?, y.parse::<f32>().ok()?)));
                        let allowed = this.update(cx, |s, _| s.opts.lab && s.expanded && !s.settings_open).unwrap_or(false);
                        if let (Some((x, y)), true) = (point.filter(|(x, _)| (0.0..layout::SIDEBAR_EXPANDED).contains(x)), allowed) {
                            use gpui::{MouseDownEvent, MouseUpEvent, PlatformInput};
                            let (position, modifiers, button) = (gpui::point(px(x), px(y)), gpui::Modifiers::none(), MouseButton::Left);
                            let _ = cx.update(|window, cx| {
                                window.dispatch_event(PlatformInput::MouseDown(MouseDownEvent {
                                    button, position, modifiers, click_count: 1, first_mouse: false,
                                }), cx);
                                window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent { button, position, modifiers, click_count: 1 }), cx);
                            });
                        } else {
                            let _ = this.update(cx, |s, _| s.log.ui.push("drive_click_refused".into()));
                        }
                        continue;
                    }
                    // `dragtab:<row>:<left|right|middle|escape>` (lab runs): a pointer drag of
                    // tab row <row> (from 1) to that part of the page, through GPUI's own hit
                    // testing, so the drop zones and the release are the ones a hand gets.
                    if let Some(spec) = k.strip_prefix("dragtab:") {
                        let (row, to) = spec.split_once(':').unwrap_or((spec, ""));
                        let (row, to) = (row.parse::<usize>().unwrap_or(0), to.to_owned());
                        let plan = this.update_in(cx, |s, window, _| {
                            if !s.opts.lab || !s.expanded || s.menu.open || s.settings_open || row == 0 || row > s.engine.tabs().len() {
                                return None;
                            }
                            let fraction = match to.as_str() {
                                "left" => 0.2,
                                "right" => 0.8,
                                "middle" | "escape" => 0.5,
                                _ => return None,
                            };
                            let v = window.viewport_size();
                            let left = layout::SIDEBAR_EXPANDED;
                            let x = left + fraction * (f32::from(v.width) - layout::GUTTER - left);
                            Some(((100., 104. + 38. * (row - 1) as f32), (x, f32::from(v.height) / 2.)))
                        }).ok().flatten();
                        let Some((from, target)) = plan else {
                            let _ = this.update(cx, |s, _| s.log.ui.push("drive_drag_refused".into()));
                            continue;
                        };
                        use gpui::{MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput};
                        let modifiers = gpui::Modifiers::none();
                        let button = MouseButton::Left;
                        let at = |(x, y): (f32, f32)| gpui::point(px(x), px(y));
                        let _ = cx.update(|window, cx| {
                            window.dispatch_event(PlatformInput::MouseDown(MouseDownEvent {
                                button, position: at(from), modifiers, click_count: 1, first_mouse: false,
                            }), cx);
                        });
                        for i in 1..=8 {
                            cx.background_executor().timer(Duration::from_millis(60)).await;
                            let p = (from.0 + (target.0 - from.0) * i as f32 / 8., from.1 + (target.1 - from.1) * i as f32 / 8.);
                            let _ = cx.update(|window, cx| {
                                window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent {
                                    position: at(p), pressed_button: Some(button), modifiers,
                                }), cx);
                            });
                        }
                        cx.background_executor().timer(Duration::from_millis(400)).await;
                        // What the pointer showed before the release, for the run's record.
                        let _ = this.update_in(cx, |s, window, cx| {
                            s.log.ui.push(format!("drag_preview tab={:?} side={:?}", s.dragging_tab.map(|t| t.0), s.split_drop));
                            #[cfg(target_os = "macos")]
                            if let (Some(file), Content::View(view)) = (&s.opts.metrics, s.engine.content()) {
                                view.lab_shot(&file.with_file_name(format!("dragpreview-{to}.png")));
                            }
                            s.write_state(window, cx);
                        });
                        // The capture is taken on a later frame: hold the pointer until it has been.
                        cx.background_executor().timer(Duration::from_millis(450)).await;
                        if to == "escape" {
                            let _ = cx.update(|window, cx| {
                                window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx);
                            });
                            cx.background_executor().timer(Duration::from_millis(120)).await;
                        }
                        let _ = cx.update(|window, cx| {
                            window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent {
                                button, position: at(target), modifiers, click_count: 1,
                            }), cx);
                        });
                        continue;
                    }
                    let k: &'static str = Box::leak(k.to_owned().into_boxed_str());
                    let Ok(ks) = gpui::Keystroke::parse(k) else {
                        let _ = this.update(cx, |s, _| s.log.ui.push(format!("drive_bad_key {k}")));
                        continue;
                    };
                    let _ = cx.update(|window, cx| {
                        window.dispatch_keystroke(ks, cx);
                    });
                }
                let done = this.update_in(cx, |s, window, cx| s.write_state(window, cx));
                if done.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// The page area shows the visible tab's own scene (its confirmed pixels or the
    /// compositor's cover). The compositor's scene is rebuilt in the same refresh as a tab
    /// switch, so this holds except between a switch the engine refused and the next
    /// refresh; while it does not, the window covers the page area itself (I3).
    pub fn page_confirmed(&self) -> bool {
        let visible = self.engine.browser().visible();
        self.engine.compositor().last_report().is_some_and(|r| r.selected == visible)
    }

    /// The transaction of the software image last handed to GPUI (tests and tools).
    pub fn drawn_txn(&self) -> Option<u64> {
        self.image.as_ref().map(|(t, _)| *t)
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }
    pub fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }
    pub fn menu(&self) -> &Menu {
        &self.menu
    }
    pub fn suggestions(&self) -> &[Suggestion] {
        &self.suggestions
    }
    pub fn address_text(&self, cx: &App) -> String {
        self.address.read(cx).content.to_string()
    }
    pub fn expanded(&self) -> bool {
        self.expanded
    }

    // ---- focus ----

    /// The page is the content view (macOS): its own focus state is the page's.
    fn native_page(&self) -> bool {
        #[cfg(target_os = "macos")]
        return self.native.is_some();
        #[cfg(not(target_os = "macos"))]
        false
    }

    /// The page's focus handle: the native view's on macOS (so AppKit makes it first
    /// responder), the page element's otherwise.
    pub fn page_handle(&self, _cx: &App) -> FocusHandle {
        #[cfg(target_os = "macos")]
        if let Some(nv) = &self.native {
            return nv.focus_handle(_cx);
        }
        self.page_focus.clone()
    }

    fn address_focus(&self, cx: &App) -> FocusHandle {
        self.address.read(cx).focus_handle.clone()
    }

    fn tab_handle(&mut self, tab: TabId, cx: &mut App) -> FocusHandle {
        self.tab_focus.entry(tab).or_insert_with(|| cx.focus_handle()).clone()
    }

    /// Who has focus now, as a model record.
    pub fn owner(&self, window: &Window, cx: &App) -> Owner {
        if self.page_handle(cx).contains_focused(window, cx) || self.page_focus.contains_focused(window, cx) {
            return Owner::Page;
        }
        if self.toggle_focus.is_focused(window) {
            return Owner::SidebarToggle;
        }
        if self.new_tab_focus.is_focused(window) {
            return Owner::NewTabButton;
        }
        if self.settings_button_focus.is_focused(window) {
            return Owner::SettingsButton;
        }
        if self.settings_open && self.settings_focus.contains_focused(window, cx) {
            return Owner::Settings;
        }
        for (tab, h) in &self.tab_focus {
            if h.is_focused(window) {
                return Owner::SidebarTab(tab.0);
            }
        }
        Owner::Nothing
    }

    /// Where focus is, for logs: "page", "address", "tab:3", "sidebar-button", "none".
    pub fn focus_name(&self, window: &Window, cx: &App) -> String {
        if self.address_focus(cx).is_focused(window) {
            return "address".into();
        }
        if let Some((k, _)) = self.option_focus.iter().find(|(_, h)| h.is_focused(window)) {
            return format!("option:{k}");
        }
        owner_name(self.owner(window, cx))
    }

    fn focus_owner(&mut self, owner: Owner, window: &mut Window, cx: &mut Context<Self>) {
        let handle = match owner {
            Owner::Page | Owner::Nothing => self.page_handle(cx),
            Owner::SidebarToggle => self.toggle_focus.clone(),
            Owner::NewTabButton => self.new_tab_focus.clone(),
            Owner::SettingsButton => self.settings_button_focus.clone(),
            Owner::Settings if self.settings_open => self.settings_focus.clone(),
            Owner::Settings => self.page_handle(cx),
            Owner::SidebarTab(id) => self.tab_handle(TabId(id), cx),
        };
        window.focus(&handle, cx);
    }

    // ---- omnibox ----

    fn sync_address(&mut self, cx: &mut Context<Self>) {
        if self.menu.open {
            return;
        }
        let text = self.engine.address().map(|v| shown(v.text)).unwrap_or_default();
        self.address.update(cx, |a, cx| {
            if a.content.as_ref() != text {
                a.set_text(&text, cx);
            }
            a.expanded = false;
        });
    }

    fn focus_address(&mut self, _: &FocusAddress, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { self.close_settings(&CloseSettings, window, cx); }
        if self.commands {
            self.close_menu(Close::Dismiss, window, cx);
        }
        self.log.ui.push("focus_address".into());
        let address = self.address_focus(cx);
        if !address.is_focused(window) {
            self.menu_owner = self.owner(window, cx);
        }
        window.focus(&address, cx);
        self.bind_menu();
        let text = self.address_text(cx);
        self.suggestions = self.engine.suggestions(&text);
        self.refused = None;
        self.menu.show(self.suggestions.len());
        self.address.update(cx, |a, cx| {
            a.expanded = true;
            a.select_all_text(cx);
        });
        cx.notify();
    }

    /// Binds a menu about to open to the tab on screen (every way of opening it: Cmd/Ctrl-L,
    /// Down, typing). An open menu keeps its binding.
    fn bind_menu(&mut self) {
        if self.new_tab_mode || (self.menu.open && self.menu_tab.is_some()) {
            return;
        }
        self.menu_tab = self.engine.browser().visible();
        self.menu_base = self.engine.address().map(|v| shown(v.text)).unwrap_or_default();
        self.typed = false;
    }

    /// Moving the highlight after a refusal: the refusal was read; the highlighted row is
    /// the screen reader's focus from now on (the alert gives it up).
    fn leave_refusal(&mut self) {
        if self.refused.take().is_some() {
            self.log.ui.push("refusal_left".into());
        }
    }

    fn on_edit(&mut self, cx: &mut Context<Self>) {
        self.kick();
        self.bind_menu();
        self.typed = true;
        let text = self.address_text(cx);
        if self.commands {
            self.filter_actions(cx);
            return;
        }
        // A new tab's text belongs to no tab yet: the tab on screen keeps its record.
        if !self.new_tab_mode {
            self.engine.edit_address(&text);
        }
        self.suggestions = self.engine.suggestions(&text);
        self.refused = None;
        self.menu.cursor = None;
        self.menu.show(self.suggestions.len());
        self.address.update(cx, |a, _| a.expanded = true);
        cx.notify();
    }

    /// Local browser actions never pass typed filter text to the URL/search route.
    fn browser_actions(&mut self, _: &BrowserActions, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { self.close_settings(&CloseSettings, window, cx); }
        if self.menu.open { self.close_menu(Close::Dismiss, window, cx); }
        self.menu_owner = self.owner(window, cx);
        self.menu_tab = self.engine.browser().visible();
        self.menu_pair = self.engine.split_candidate(None);
        self.commands = true;
        self.refused = None;
        self.suggestions.clear();
        self.address.update(cx, |a, cx| { a.set_text("", cx); a.expanded = true; });
        self.filter_actions(cx);
        window.focus(&self.address_focus(cx), cx);
    }

    fn tab_menu(&mut self, tab: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if self.engine.browser().tab(tab).is_none() { return; }
        let previous = self.engine.browser().visible();
        if self.settings_open || previous != Some(tab) { self.select_tab(tab, cx); }
        if self.engine.browser().visible() != Some(tab) { return; }
        self.browser_actions(&BrowserActions, window, cx);
        self.tab_actions = true;
        self.menu_pair = self.engine.split_candidate(previous);
        self.filter_actions(cx);
    }

    /// The tab menu at the pointer (a click on the row's icon, as a secondary click does).
    fn tab_menu_at(&mut self, tab: TabId, at: Option<(f32, f32)>, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_menu(tab, window, cx);
        if self.tab_actions { self.context_anchor = at; }
    }

    /// The engines this tab can be reopened in, at the engine mark that was pressed. The same
    /// actions as in the tab menu and Settings: only the address moves to the other engine.
    fn engine_switcher(&mut self, tab: TabId, at: Option<(f32, f32)>, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_menu(tab, window, cx);
        if !self.tab_actions { return; }
        self.log.ui.push("engine_switcher".into());
        self.engine_menu = true;
        // Keyboard and AXPress have no pointer. Show the same list and profile notice
        // beside the sidebar instead of opening the general command palette.
        self.context_anchor = Some(at.unwrap_or((layout::SIDEBAR_EXPANDED, layout::GUTTER)));
        self.menu_owner = Owner::SidebarTab(tab.0);
        self.filter_actions(cx);
    }

    /// Esc while a tab row is dragged: the drag ends where it started and nothing moves.
    /// False when no row is being dragged.
    fn cancel_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.dragging_tab.is_none() || !cx.has_active_drag() { return false; }
        cx.stop_active_drag(window);
        self.dragging_tab = None;
        self.drag_pair = None;
        self.split_drop = None;
        self.log.ui.push("drag_cancelled".into());
        cx.notify();
        true
    }

    /// The pair a dragged tab would make with the page on screen, when it can: one page on
    /// screen (never a third pane), no dialog or menu open, both tabs with a loaded page.
    fn split_drop_pair(&self, dragged: TabId) -> Option<[TabId; 2]> {
        if self.settings_open || self.menu.open { return None; }
        let visible = self.engine.browser().visible()?;
        self.engine.split_candidate((dragged != visible).then_some(dragged)).filter(|pair| pair.contains(&dragged))
    }

    /// A tab row released on the left or right half of the page: split view with that tab on
    /// that side. The page that was on screen keeps the focus.
    fn drop_split(&mut self, dragged: TabId, side: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pair) = self.drag_pair.take().filter(|pair| self.split_drop_pair(dragged) == Some(*pair)) else {
            self.log.ui.push("split_drop refused".into());
            return;
        };
        let other = if pair[0] == dragged { pair[1] } else { pair[0] };
        let left = if side == 0 { dragged } else { other };
        match self.engine.split_pages_with_left(pair, left, 50) {
            Ok(()) => self.log.ui.push(format!("split_drop {} {}", dragged.0, ["left", "right"][side.min(1)])),
            Err(e) => self.log.ui.push(format!("split refused {e}")),
        }
        self.refresh_now(cx);
        self.focus_owner(Owner::Page, window, cx);
    }

    /// The drop zones over the page while a tab row is dragged: the left and right 40 % with
    /// a neutral band between them. The zone under the pointer shows the half the tab would
    /// take. Drawn by the window over the page; the page gets no input from the drag.
    fn render_split_drop(&mut self, tab: TabId, pair: [TabId; 2], gutter: f32, t: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let hot = self.split_drop;
        let rows = self.engine.tabs();
        let name = rows.iter().find(|r| r.id == tab).map_or("", |r| r.name.as_str());
        let partner = rows.iter().enumerate().find(|(_, r)| r.id != tab && pair.contains(&r.id))
            .map(|(i, r)| SharedString::from(format!("With tab {} · {}", i + 1, r.name)));
        let zone = |side: usize| {
            let on = hot == Some(side);
            let text: SharedString = if on {
                format!("Release to show “{name}” on the {}", ["left", "right"][side]).into()
            } else { ["Split left", "Split right"][side].into() };
            div().debug_selector(move || format!("split-zone-{}", ["left", "right"][side]))
                .absolute().top(px(8.)).bottom(px(8.))
                .when(side == 0, |d| d.left(px(8.))).when(side == 1, |d| d.right(px(8.)))
                .w(gpui::relative(if on { 0.5 } else { 0.4 })).max_w(gpui::relative(if on { 0.5 } else { 0.4 }))
                .rounded(px(10.)).border_2().flex().items_center().justify_center().p(px(12.))
                .when(on, |d| d.border_color(c(t.focus)).bg(rgba((t.focus << 8) | 0x33)))
                .when(!on, |d| d.border_dashed().border_color(rgba((t.focus << 8) | 0x99)).bg(rgba((t.focus << 8) | 0x12)))
                .child(div().flex().items_center().gap(px(8.)).max_w_full().rounded(px(9.)).px(px(12.)).py(px(7.))
                    .bg(c(t.popup)).border_1().border_color(c(t.popup_border)).shadow_md()
                    .text_size(px(13.)).text_color(c(t.text))
                    .child(Icon::Split.at(icons::INLINE, c(t.text)))
                    .child(div().flex().flex_col().min_w_0()
                        .child(div().truncate().child(text))
                        .when_some(partner.clone().filter(|_| on), |el, label| el.child(
                            div().id("split-partner").role(Role::Label).aria_label(label.clone())
                                .truncate().text_size(px(12.)).text_color(c(t.dim)).child(label)))))
        };
        div().id("split-drop").debug_selector(|| "split-drop".into())
            .absolute().left_0().right(px(gutter)).top(px(gutter)).bottom(px(gutter))
            .on_drag_move::<DraggedTab>(cx.listener(|this, e: &gpui::DragMoveEvent<DraggedTab>, _, cx| {
                let (b, p) = (e.bounds, e.event.position);
                let side = if b.contains(&p) { model::drop_side((p.x - b.origin.x) / b.size.width) } else { None };
                if this.split_drop != side {
                    this.split_drop = side;
                    cx.notify();
                }
            }))
            .on_drop(cx.listener(|this, d: &DraggedTab, window, cx| {
                this.dragging_tab = None;
                match this.split_drop.take() {
                    Some(side) => this.drop_split(d.id, side, window, cx),
                    None => this.log.ui.push("split_drop cancelled".into()),
                }
                cx.notify();
            }))
            .child(zone(0)).child(zone(1))
            .when(hot.is_none(), |el| el.child(div().absolute().inset_0().flex().items_end().justify_center().pb(px(18.))
                .child(div().rounded(px(8.)).px(px(10.)).py(px(5.)).bg(c(t.popup)).border_1().border_color(c(t.popup_border))
                    .text_size(px(12.)).text_color(c(t.dim)).child("Release in the middle, or press Esc, to cancel"))))
            .into_any_element()
    }

    fn filter_actions(&mut self, cx: &mut Context<Self>) {
        let n = self.action_rows(cx).len();
        self.menu.show(n);
        self.menu.cursor = (n > 0).then_some(0);
        cx.notify();
    }

    fn action_rows(&self, cx: &App) -> Vec<(&'static str, &'static str, Icon)> {
        if let Some(menu) = &self.page_context {
            let mut rows = Vec::new();
            if menu.link.is_some() { rows.push(("link", "Copy link address", Icon::Link)); }
            if menu.selection { rows.push(("copy", "Copy", Icon::Copy)); }
            if menu.editable { rows.push(("select", "Select all", Icon::SelectAll)); }
            rows.push(("reload", "Reload", Icon::Reload));
            return rows;
        }
        let mut rows = vec![
            ("new", "New tab", Icon::Plus),
            ("address", "Go to address", Icon::Search),
            ("sidebar", if self.expanded { "Hide sidebar" } else { "Show sidebar" }, Icon::Sidebar),
            ("settings", "Settings", Icon::Gear),
        ];
        for choice in self.engine.engine_choices() {
            if let Some(id) = choice.reopen {
                match id {
                    "reopen:webkit" => rows.push((id, "Reopen this tab in WebKit", Icon::WebKit)),
                    "reopen:chromium" => rows.push((id, "Reopen this tab in Chromium", Icon::Chromium)),
                    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, debug_assertions))))]
                    "reopen:gecko" => rows.push((id, "Reopen this tab in Gecko", Icon::Gecko)),
                    _ => {}
                }
            }
        }
        if self.tab_actions {
            rows.retain(|(id, _, _)| id.starts_with("reopen:"));
            if self.engine_menu { return rows; }
            if self.navigation_available() { rows.push(("reload", "Reload tab", Icon::Reload)); }
            rows.push(("close", "Close tab", Icon::Close));
        }
        if self.engine.compositor().split().is_some() {
            if self.pane_menu { rows.clear(); }
            rows.push(("join", "End split view", Icon::Single));
            rows.push(("orient", if self.engine.stacked { "Side by side" } else { "Stack vertically" },
                if self.engine.stacked { Icon::Split } else { Icon::SplitStacked }));
            rows.push(("swap", "Swap panes", Icon::Swap));
            rows.push(("equal", "Equal sizes", Icon::Equal));
            rows.push(("other-pane", "Focus other pane", Icon::Forward));
        } else if self.menu_pair.is_some() {
            rows.push(("split", "Split view", Icon::Split));
        }
        let query = self.address_text(cx).trim().to_lowercase();
        rows.retain(|(id, name, _)| name.to_lowercase().contains(&query) || (id.starts_with("reopen:") && "engine".contains(&query)));
        rows
    }

    fn action_label(&self, id: &str, name: &'static str) -> SharedString {
        if id == "split" && let Some(tabs) = self.menu_pair {
            let space = self.engine.browser().strip().active_space();
            if let Some(i) = space.tabs.iter().position(|t| tabs.contains(t) && Some(*t) != space.selected) {
                return format!("Split view with tab {}", i + 1).into();
            }
        }
        name.into()
    }

    /// Both menus expose the same actions directly, without relying on a simulated
    /// mouse click at the centre of an accessibility node.
    fn action_option(
        key: &'static str, id: &'static str, name: SharedString, selected: bool,
        index: usize, count: usize, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let weak = cx.entity().downgrade();
        div().id((key, index)).debug_selector(move || format!("command-{id}"))
            .role(Role::ListBoxOption).aria_label(name).aria_selected(selected)
            .aria_position_in_set(index + 1).aria_size_of_set(count)
            .on_click(cx.listener(move |this, _, window, cx| this.run_action(id, window, cx)))
            .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                let _ = weak.update(cx, |this, cx| this.run_action(id, window, cx));
            })
    }

    fn run_action(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.commands || self.menu_tab != self.engine.browser().visible() { return; }
        let pair = self.menu_pair;
        let context = self.page_context.take();
        self.close_menu(Close::Dismiss, window, cx);
        if let Some(menu) = context {
            let r = menu.route;
            if self.engine.compositor().route(self.engine.browser().shell()) != Some(r) { return; }
            match id {
                "link" => if let Some(url) = menu.link { cx.write_to_clipboard(gpui::ClipboardItem::new_string(url)); },
                "select" if menu.editable => self.engine.browser_mut().shell_mut().page_edit(r.tab, r.target, r.generation, true),
                "copy" if menu.selection => self.engine.browser_mut().shell_mut().page_edit(r.tab, r.target, r.generation, false),
                "reload" => self.reload(cx),
                _ => return,
            }
            self.log.ui.push(format!("page_action {id}"));
            self.kick();
            return;
        }
        match id {
            "reload" => self.reload(cx),
            "close" => if let Some(tab) = self.engine.browser().visible() { self.close_tab(tab, window, cx); },
            "split" | "join" | "other-pane" | "swap" | "orient" | "equal" => {
                let result = match id {
                    "join" => self.engine.join_pages(),
                    "equal" => { self.engine.resize_pair(50); Ok(()) }
                    "swap" | "orient" => {
                        if let Some((tabs, _)) = self.engine.compositor().split() {
                            let second = self.engine.browser().visible() == Some(tabs[1]);
                            self.engine.arrange_pair(self.engine.stacked ^ (id == "orient"), usize::from(second ^ (id == "swap")))
                        } else { Err("No visible pair".into()) }
                    }
                    "other-pane" => {
                        let space = self.engine.browser().strip().active_space();
                        if let Some(other) = space.selected.and_then(|id| space.partner(id)) {
                            self.select_tab(other, cx);
                        }
                        Ok(())
                    }
                    _ => pair.ok_or_else(|| "No second page".to_string())
                        .and_then(|tabs| self.engine.split_pages(tabs, 50)),
                };
                if let Err(e) = result { self.log.ui.push(format!("split refused {e}")); }
                self.refresh_now(cx);
                self.focus_owner(Owner::Page, window, cx);
            }
            "new" => self.new_tab(&NewTab, window, cx),
            "address" => self.focus_address(&FocusAddress, window, cx),
            "sidebar" => self.toggle_sidebar(&ToggleSidebar, window, cx),
            "settings" => self.open_settings(&OpenSettings, window, cx),
            id if matches!(id, "reopen:webkit" | "reopen:chromium")
                || (cfg!(all(target_os = "macos", any(feature = "preview-gecko", all(test, debug_assertions)))) && id == "reopen:gecko") => {
                self.close_settings_quietly();
                self.apply_option(id, window, cx);
                #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
                if self.engine.reopen_pending() {
                    self.focus_owner(Owner::Page, window, cx);
                    return;
                }
                if self.engine.visible_engine() != Some(crate::engine::engine_label(&id[7..])) {
                    let failure = self.notice.take();
                    self.open_settings(&OpenSettings, window, cx);
                    self.notice = failure;
                } else {
                    self.focus_owner(Owner::Page, window, cx);
                }
            }
            _ => {}
        }
    }

    fn menu_down(&mut self, _: &MenuDown, _: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("menu_down".into());
        self.leave_refusal();
        if !self.menu.open {
            self.bind_menu();
            let text = self.address_text(cx);
            self.suggestions = self.engine.suggestions(&text);
            self.menu.show(self.suggestions.len());
        }
        self.menu.down();
        cx.notify();
    }

    fn menu_up(&mut self, _: &MenuUp, _: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("menu_up".into());
        self.leave_refusal();
        self.menu.up();
        cx.notify();
    }

    fn menu_accept(&mut self, _: &MenuAccept, window: &mut Window, cx: &mut Context<Self>) {
        if self.commands {
            if let Some(row) = self.action_rows(cx).get(self.menu.cursor.unwrap_or(0)) {
                self.run_action(row.0, window, cx);
            }
            return;
        }
        self.log.ui.push("menu_accept".into());
        let chosen = self.menu.cursor.and_then(|i| self.suggestions.get(i).cloned());
        self.accept(chosen, window, cx);
    }

    /// Chooses a suggestion, or the typed text (`None`).
    pub fn accept(&mut self, chosen: Option<Suggestion>, window: &mut Window, cx: &mut Context<Self>) {
        if self.new_tab_mode {
            // Cmd-T: a refused text opens nothing; a switch to an open tab opens nothing; any
            // other choice opens the new tab now and loads there.
            let switch = matches!(chosen.as_ref().map(|s| &s.kind), Some(SuggestionKind::OpenTab(_)));
            if chosen.is_none() {
                let text = self.address_text(cx);
                let what = native_shell::omnibox::interpret(&text, &self.engine.browser().settings().search);
                if what.is_none() {
                    // Nothing typed: nothing to open.
                    return;
                }
                if let Some(Interpretation::Refused(why)) = what {
                    self.refused = Some(refusal_words(&why).to_owned());
                    self.menu.open = true;
                    self.menu.cursor = None;
                    self.log.ui.push(format!("refused {why:?}"));
                    cx.notify();
                    return;
                }
            }
            if !switch {
                let start = now_ns();
                let text = self.address_text(cx);
                match self.engine.open_from_bar(&text, chosen.as_ref()) {
                    Ok((tab, what)) => {
                        self.log.ui.push(format!("opened {}", tab.0));
                        if self.opts.metrics.is_some() {
                            self.log.pending_open = Some((tab, start));
                        }
                        self.log.ui.push(format!("navigate {what:?}"));
                        self.new_tab_mode = false;
                        self.menu_tab = Some(tab);
                        self.close_settings_quietly();
                        self.close_menu(Close::Accept, window, cx);
                        self.refresh_now(cx);
                        return;
                    }
                    Err(e) => {
                        let e = format!("{e:?}");
                        self.log.ui.push(format!("new_tab_failed {e}"));
                        self.refused = Some(format!("The tab could not open: {e}"));
                        cx.notify();
                        return;
                    }
                }
            }
            self.new_tab_mode = false;
            self.menu_tab = self.engine.browser().visible();
            self.close_settings_quietly();
        }
        // The text belongs to the tab the menu was opened for; it never loads in another.
        let visible = self.engine.browser().visible();
        if self.menu_tab.is_some_and(|t| Some(t) != visible) {
            self.log.ui.push("accept_refused_other_tab".into());
            self.close_menu_in_place(cx);
            return;
        }
        let result = match &chosen {
            Some(s) => self.engine.accept_suggestion(s),
            None => {
                let text = self.address_text(cx);
                self.engine.edit_address(&text);
                self.engine.submit_address()
            }
        };
        match result {
            Ok(Interpretation::Refused(why)) => {
                // Nothing loads; the text stays for the user to change (native-shell's rule).
                self.refused = Some(refusal_words(&why).to_owned());
                self.menu.open = true;
                self.menu.cursor = None;
                self.log.ui.push(format!("refused {why:?}"));
                cx.notify();
            }
            Ok(what) => {
                self.log.ui.push(format!("navigate {what:?}"));
                self.close_settings_quietly();
                self.close_menu(Close::Accept, window, cx);
                // A switch to an open tab: its pixels and its address in the same frame.
                self.refresh_now(cx);
            }
            Err(e) => {
                self.refused = Some(format!("{e:?}"));
                self.log.ui.push(format!("error {e:?}"));
                cx.notify();
            }
        }
    }

    fn menu_dismiss(&mut self, _: &MenuDismiss, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("menu_dismiss".into());
        self.close_menu(Close::Dismiss, window, cx);
    }

    /// Closes the menu where focus is (a tab switch or a commit took its tab away): the edit
    /// reverts, the field shows the record of the tab on screen, focus does not move.
    fn close_menu_in_place(&mut self, cx: &mut Context<Self>) {
        self.commands = false;
        self.tab_actions = false;
        self.engine_menu = false;
        self.pane_menu = false;
        self.context_anchor = None;
        self.page_context = None;
        self.menu.close();
        self.suggestions.clear();
        self.refused = None;
        self.menu_pair = None;
        self.menu_tab = None;
        self.typed = false;
        self.engine.revert_address();
        self.sync_address(cx);
        cx.notify();
    }

    /// Keeps the open menu bound to its tab and the field bound to the record: a switch
    /// to another tab closes the menu; a commit in its tab while nothing was typed puts the
    /// new address in the field (I3: the bar never shows an address that is not the page's).
    fn follow_record(&mut self, cx: &mut Context<Self>) {
        if !self.menu.open || self.new_tab_mode {
            return;
        }
        let visible = self.engine.browser().visible();
        if self.menu_tab.is_none() {
            // Every way of opening the menu binds it; should one not, it belongs to the tab
            // it is open on now (never closed as a "switch" it was not part of).
            self.menu_tab = visible;
        }
        if self.menu_tab != visible {
            self.log.ui.push("menu_closed_tab_switch".into());
            self.close_menu_in_place(cx);
            return;
        }
        let record = self.engine.address().filter(|v| !v.editing).map(|v| shown(v.text));
        if !self.commands && let Some(record) = record
            && record != self.menu_base
            && !self.typed
        {
            self.log.ui.push("menu_rebased".into());
            self.menu_base = record.clone();
            self.address.update(cx, |a, cx| {
                a.set_text(&record, cx);
                a.select_all_text(cx);
            });
            self.suggestions = self.engine.suggestions(&record);
            self.menu.cursor = None;
            self.menu.set_len(self.suggestions.len());
            cx.notify();
        }
    }

    /// Ends an idle wait of the refresh loop now (counted with the host wakes).
    fn kick(&self) {
        if let Some(k) = &self.kick {
            let _ = k.try_send(());
        }
    }

    fn tick_engine(&mut self) -> bool {
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        let switching = self.engine.reopen_destination();
        let changed = self.engine.tick();
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        if let Some((destination, new)) = switching && !self.engine.reopen_pending() {
            let label = crate::engine::engine_label(destination);
            self.notice = if let Some(why) = self.engine.failure(destination) {
                let message = format!("Could not switch to {label}. {why}.");
                self.reopen_flash = self.engine.browser().visible()
                    .map(|id| (id, now_ns() + 4_000_000_000, message.clone()));
                Some(message)
            } else if self.engine.browser().visible() == Some(new) {
                Some(format!("The tab now runs in {label}, with {label}'s own profile."))
            } else {
                None
            };
        }
        changed
    }

    /// One engine refresh now (an action changed what must be on screen: a tab switch).
    fn refresh_now(&mut self, cx: &mut Context<Self>) {
        self.kick();
        self.log.ticks += 1;
        if self.tick_engine() {
            self.log.changes += 1;
        }
        self.follow_record(cx);
        self.sync_address(cx);
        cx.notify();
    }

    fn close_menu(&mut self, how: Close, window: &mut Window, cx: &mut Context<Self>) {
        let was_open = self.menu.open;
        self.menu_pair = None;
        self.menu_tab = None;
        self.typed = false;
        self.new_tab_mode = false;
        self.commands = false;
        self.tab_actions = false;
        self.engine_menu = false;
        self.pane_menu = false;
        self.context_anchor = None;
        self.page_context = None;
        self.menu.close();
        self.suggestions.clear();
        self.refused = None;
        if how != Close::Accept {
            self.engine.revert_address();
        }
        let before = self.menu_owner;
        self.menu_owner = Owner::Nothing;
        self.sync_address(cx);
        let alive = match before {
            Owner::SidebarTab(id) => self.engine.tabs().iter().any(|t| t.id.0 == id),
            _ => true,
        };
        if let Some(target) = model::focus_after(how, before, alive) {
            // The address field may outlive its opener (Cmd-B while editing).
            // A detached focus handle cannot receive the next shortcut.
            let target = if !self.expanded && self.peek.to == 0. && Self::sidebar_control(target) {
                self.content_owner()
            } else {
                target
            };
            self.focus_owner(target, window, cx);
            if was_open || how == Close::Accept {
                let got = self.owner(window, cx);
                self.log.focus_returns.push((format!("{how:?} from {}", owner_name(before)), owner_name(target), owner_name(got)));
            }
        }
        self.write_state(window, cx);
        cx.notify();
    }

    // ---- sidebar and tabs ----

    /// Cmd-B, the sidebar button, Settings: hides or shows the sidebar (kept in the prefs).
    /// Hidden, the page fills the window; focus that was in the sidebar goes to the page.
    fn toggle_sidebar(&mut self, _: &ToggleSidebar, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("toggle_sidebar".into());
        let now = now_ns();
        let in_sidebar = self.sidebar_has_focus(window, cx);
        self.expanded = !self.expanded;
        let ms = self.motion_ms(layout::SIDEBAR_MS);
        self.sidebar.retarget(if self.expanded { 1.0 } else { 0.0 }, now, ms);
        self.peek = Anim::still(0.0);
        self.peek_hover = false;
        self.log.frames.windows.push((now, now + ms * 1_000_000));
        self.prefs.sidebar_hidden = !self.expanded;
        self.save_prefs();
        if !self.expanded && in_sidebar {
            self.focus_owner(self.content_owner(), window, cx);
        }
        cx.notify();
    }

    /// The animation length, or none with Reduce motion (the system's or the app's).
    fn motion_ms(&self, ms: u64) -> u64 {
        if self.reduce_motion() { 1 } else { ms }
    }

    pub fn reduce_motion(&self) -> bool {
        self.prefs.motion == Motion::Reduce || system_reduce_motion()
    }

    fn save_prefs(&mut self) {
        if let Err(e) = self.prefs.save(self.engine.work()) {
            self.log.ui.push(format!("prefs_not_saved {e}"));
        }
    }

    /// Focus is on a control of the sidebar (a tab row, New tab, Settings, the sidebar button).
    fn sidebar_has_focus(&self, window: &Window, cx: &App) -> bool {
        Self::sidebar_control(self.owner(window, cx))
    }

    fn sidebar_control(owner: Owner) -> bool {
        matches!(owner, Owner::SidebarTab(_) | Owner::SidebarToggle | Owner::NewTabButton | Owner::SettingsButton)
    }

    fn content_owner(&self) -> Owner {
        if self.settings_open { Owner::Settings } else { Owner::Page }
    }

    /// The hidden sidebar comes in over the page (the left edge, F6, Tab, a focused row).
    fn show_peek(&mut self, cx: &mut Context<Self>) {
        if self.expanded {
            return;
        }
        self.peek_gen += 1;
        if self.peek.to < 1.0 {
            let now = now_ns();
            let ms = self.motion_ms(layout::PEEK_MS);
            self.peek.retarget(1.0, now, ms);
            self.log.frames.windows.push((now, now + ms * 1_000_000));
            self.log.ui.push("peek_show".into());
        }
        cx.notify();
    }

    fn hide_peek(&mut self, cx: &mut Context<Self>) {
        self.peek_gen += 1;
        if self.peek.to > 0.0 {
            let now = now_ns();
            let ms = self.motion_ms(layout::PEEK_MS);
            self.peek.retarget(0.0, now, ms);
            self.log.frames.windows.push((now, now + ms * 1_000_000));
            self.log.ui.push("peek_hide".into());
        }
        cx.notify();
    }

    /// The pointer left the overlay: it goes after a moment, unless the pointer came back,
    /// the keyboard is in it, or the address bar is open.
    fn hide_peek_soon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.peek_gen += 1;
        let generation = self.peek_gen;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(350)).await;
            let _ = this.update_in(cx, |s, window, cx| {
                if s.peek_gen == generation && !s.peek_hover && !s.sidebar_has_focus(window, cx) && !s.menu.open {
                    s.hide_peek(cx);
                }
            });
        })
        .detach();
    }

    /// Escape in the sidebar: the overlay goes (if it is one) and the page takes focus.
    fn dismiss_sidebar(&mut self, _: &DismissSidebar, window: &mut Window, cx: &mut Context<Self>) {
        // A press on a row puts focus there, so Esc during a drag arrives here first.
        if self.cancel_drag(window, cx) { return; }
        self.log.ui.push("dismiss_sidebar".into());
        if !self.expanded {
            self.peek_hover = false;
            self.hide_peek(cx);
        }
        let page = self.page_handle(cx);
        window.focus(&page, cx);
        cx.notify();
    }

    // ---- settings ----

    fn open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("open_settings".into());
        if self.menu.open {
            self.close_menu(Close::Blur, window, cx);
        }
        self.settings_open = true;
        self.settings_section = Section::General;
        self.notice = None;
        if !self.expanded {
            self.peek_hover = false;
            self.hide_peek(cx);
        }
        window.focus(&self.settings_focus.clone(), cx);
        cx.notify();
    }

    fn close_settings(&mut self, _: &CloseSettings, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        self.log.ui.push("close_settings".into());
        self.settings_open = false;
        let page = self.page_handle(cx);
        window.focus(&page, cx);
        cx.notify();
    }

    /// Something else takes the place of Settings (a tab, an address): no focus change.
    fn close_settings_quietly(&mut self) {
        if self.settings_open {
            self.settings_open = false;
            self.log.ui.push("close_settings".into());
        }
    }

    fn option_handle(&mut self, id: &'static str, cx: &mut App) -> FocusHandle {
        if let Some((_, h)) = self.option_focus.iter().find(|(k, _)| *k == id) {
            return h.clone();
        }
        let h = cx.focus_handle();
        self.option_focus.push((id, h.clone()));
        h
    }

    fn activate_option(&mut self, _: &ActivateOption, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.option_focus.iter().find(|(_, h)| h.is_focused(window)).map(|(k, _)| *k);
        if let Some(id) = focused {
            self.apply_option(id, window, cx);
        }
    }

    /// One Settings choice, by id (`group:value`). Each one does what it says at once and is
    /// saved; a refusal says why.
    pub fn apply_option(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push(format!("option {id}"));
        let (group, value) = id.split_once(':').unwrap_or((id, ""));
        match group {
            "section" => {
                self.settings_section = match value {
                    "appearance" => Section::Appearance,
                    "about" => Section::About,
                    _ => Section::General,
                };
                self.notice = None;
                window.focus(&self.option_handle(self.settings_section.id(), cx), cx);
            }
            "toggle" => {
                let choice = match value {
                    "sidebar" if self.expanded => "sidebar:hidden",
                    "sidebar" => "sidebar:shown",
                    "motion" if self.prefs.motion == Motion::Reduce => "motion:system",
                    "motion" => "motion:reduce",
                    "close" if self.prefs.leading_close => "tabstyle:engine",
                    "close" => "tabstyle:close",
                    _ => return,
                };
                self.apply_option(choice, window, cx);
                return;
            }
            "appearance" => {
                self.prefs.appearance = match value {
                    "light" => Appearance::Light,
                    "dark" => Appearance::Dark,
                    _ => Appearance::System,
                };
                self.save_prefs();
                self.notice = None;
            }
            "sidebar" => {
                if (value == "hidden") == self.expanded {
                    self.toggle_sidebar(&ToggleSidebar, window, cx);
                }
                self.notice = None;
            }
            "storage" if self.opts.chromium_store.is_some() && self.settings_open => {
                use crate::chromium_store::Store;
                let store = match value {
                    "updated" => Store::Updated,
                    "original" => Store::Original,
                    _ => return,
                };
                self.notice = Some(match store.save(self.engine.work()) {
                    Ok(()) => {
                        self.next_store = Some(store);
                        format!("Chromium will use {} after you quit and reopen Preview.", store.label())
                    }
                    Err(_) => "Could not save your storage choice. Nothing changed.".into(),
                });
            }
            "tabstyle" => {
                self.prefs.leading_close = value == "close";
                self.save_prefs();
                self.notice = None;
            }
            "motion" => {
                self.prefs.motion = if value == "reduce" { Motion::Reduce } else { Motion::System };
                self.save_prefs();
                self.notice = None;
            }
            "search" => {
                if let Some((_, name, template)) = SEARCHES.iter().find(|(k, _, _)| *k == value) {
                    self.notice = Some(match self.engine.set_search(name, template) {
                        Ok(()) => format!("The address bar now searches with {name}."),
                        Err(e) => format!("Search not changed: {e}."),
                    });
                }
            }
            "engine" => {
                let label = crate::engine::engine_label(value);
                self.notice = Some(match self.engine.set_default_engine(value) {
                    Ok(()) => format!("New tabs now open in {label}. Tabs already open keep their engine."),
                    Err(e) => format!("Engine not changed: {e}."),
                });
            }
            "reopen" => {
                let label = crate::engine::engine_label(value);
                #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
                { self.reopen_flash = None; }
                self.notice = Some(match self.engine.reopen_in(value) {
                    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
                    Ok(_) if self.engine.reopen_pending() => format!("Opening in {label}…"),
                    Ok(_) => format!("The tab now runs in {label}, with {label}'s own profile."),
                    Err(e) => format!("The tab was not reopened: {e}."),
                });
                window.focus(&self.settings_focus, cx);
                self.refresh_now(cx);
            }
            "history" => {
                self.notice = Some(match self.engine.clear_history() {
                    Ok(()) => "Browsing history cleared.".into(),
                    Err(e) => format!("History not cleared: {e}."),
                });
            }
            "done" => self.close_settings(&CloseSettings, window, cx),
            _ => {}
        }
        cx.notify();
    }

    pub fn select_tab(&mut self, tab: TabId, cx: &mut Context<Self>) {
        self.log.ui.push(format!("select_tab {}", tab.0));
        self.close_settings_quietly();
        if let Err(e) = self.engine.select(tab) {
            self.log.ui.push(format!("select_failed {e}"));
        }
        // The compositor builds the new tab's scene now (its pixels, or its cover), so the
        // address and the page change in the same frame (I3; never the new address over the
        // previous tab's pixels until the next refresh).
        self.refresh_now(cx);
    }

    fn step_tab(&mut self, delta: isize, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { return; }
        let tabs = self.engine.tabs();
        if tabs.is_empty() {
            return;
        }
        let from = match self.owner(window, cx) {
            Owner::SidebarTab(id) if focus => tabs.iter().position(|t| t.id.0 == id),
            _ => tabs.iter().position(|t| t.selected),
        }
        .unwrap_or(0);
        let to = (from as isize + delta).rem_euclid(tabs.len() as isize) as usize;
        let id = tabs[to].id;
        if focus {
            let h = self.tab_handle(id, cx);
            window.focus(&h, cx);
        } else {
            self.select_tab(id, cx);
        }
        cx.notify();
    }

    fn activate_focused_tab(&mut self, _: &ActivateTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Owner::SidebarTab(id) = self.owner(window, cx) {
            self.select_tab(TabId(id), cx);
        }
    }

    /// Cmd/Ctrl-T or the New tab button: a new, empty tab on screen, the address field
    /// focused and empty (Escape gives focus to its page).
    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { self.close_settings(&CloseSettings, window, cx); }
        self.log.ui.push("new_tab".into());
        if self.menu.open {
            self.close_menu(Close::Dismiss, window, cx);
        }
        let owner = self.owner(window, cx);
        let address = self.address_focus(cx);
        window.focus(&address, cx);
        self.menu_owner = owner;
        self.new_tab_mode = true;
        self.menu_pair = None;
        self.menu_tab = None;
        self.menu_base = String::new();
        self.typed = false;
        self.refused = None;
        self.address.update(cx, |a, cx| {
            a.set_text("", cx);
            a.expanded = true;
        });
        self.suggestions = self.engine.suggestions("");
        self.menu.cursor = None;
        self.menu.show(self.suggestions.len());
        cx.notify();
    }

    /// Focus in the (empty) address field of the tab just opened, its menu open.
    fn address_for_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.page_handle(cx);
        window.focus(&page, cx);
        self.focus_address(&FocusAddress, window, cx);
        if self.engine.address().is_none_or(|v| shown(v.text).is_empty()) {
            self.address.update(cx, |a, cx| a.set_text("", cx));
            self.menu_base = String::new();
            self.suggestions = self.engine.suggestions("");
            self.menu.show(self.suggestions.len());
        }
    }

    /// Closes `tab` (Cmd/Ctrl-W closes the one on screen; a row's close button or a middle
    /// click closes that row's). Focus: a closed row's focus goes to the row of the tab now on
    /// screen; the page and the address field keep it, now for that tab; closing the last tab
    /// leaves a new, empty one with its address field focused. An open menu of the closed tab
    /// closes.
    pub fn close_tab(&mut self, tab: TabId, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push(format!("close_tab {}", tab.0));
        let owner = self.owner(window, cx);
        if self.menu.open && self.menu_tab == Some(tab) {
            self.close_menu(Close::Blur, window, cx);
        }
        let closed = match self.engine.close(tab) {
            Ok(closed) => closed,
            Err(e) => {
                self.log.ui.push(format!("close_failed {e}"));
                return;
            }
        };
        if let Some(e) = &closed.failed {
            self.log.ui.push(format!("close_successor_failed {e}"));
        }
        self.tab_focus.remove(&tab);
        self.refresh_now(cx);
        if closed.opened.is_some() {
            self.address_for_new_tab(window, cx);
        } else if owner == Owner::SidebarTab(tab.0) {
            if let Some(now) = closed.selected {
                let h = self.tab_handle(now, cx);
                window.focus(&h, cx);
            }
        } else if owner == Owner::Nothing && !self.address_focus(cx).is_focused(window) {
            let page = self.page_handle(cx);
            window.focus(&page, cx);
        }
        self.write_state(window, cx);
        cx.notify();
    }

    /// Cmd/Ctrl-R, F5: the tab on screen loads its address again.
    fn reload_page(&mut self, _: &ReloadPage, _: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { return; }
        self.reload(cx);
    }

    fn displayed_zoom(&self) -> Option<(TabId, u64, u16)> {
        let id = self.engine.browser().visible()?;
        let tab = self.engine.browser().tab(id)?;
        Some((id, tab.nav.generation(), self.engine.zoom_percent()?))
    }

    fn zoom_page(&mut self, op: PageZoom) {
        if self.menu.open || self.surface() != "page" { return; }
        self.log.ui.push(format!("zoom {op:?}"));
        self.engine.zoom(op);
        self.kick();
    }

    fn navigation_available(&self) -> bool {
        let browser = self.engine.browser();
        browser.visible().and_then(|id| browser.tab(id)).is_some_and(|t|
            t.panel.is_some() || t.nav.first_page_retry().is_some() || t.nav.generation() > 1
                || (!t.nav.url().is_empty() && t.nav.url() != NEW_TAB_URL))
    }

    fn history_enabled(&self, back: bool) -> bool {
        if !self.navigation_available() { return false; }
        let browser = self.engine.browser();
        browser.visible().and_then(|id| browser.tab(id)).is_some_and(|tab| {
            tab.binding.is_some() && tab.panel.is_none() && tab.nav.first_page_retry().is_none()
                && tab.history_bounds.is_none_or(|(b, f)| if back { b } else { f })
        })
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if !self.navigation_available() { return; }
        self.log.ui.push("reload".into());
        self.close_settings_quietly();
        if let Err(e) = self.engine.reload() {
            self.log.ui.push(format!("reload_failed {e}"));
        }
        self.refresh_now(cx);
    }

    /// Cmd-[ / Cmd-] (Alt-Left / Alt-Right elsewhere), the toolbar's arrows: one step back or
    /// forward in the tab's own history.
    fn go_back(&mut self, _: &GoBack, _: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { return; }
        self.history(true, cx);
    }

    fn go_forward(&mut self, _: &GoForward, _: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { return; }
        self.history(false, cx);
    }

    fn history(&mut self, back: bool, cx: &mut Context<Self>) {
        if !self.history_enabled(back) { return; }
        self.log.ui.push(if back { "back" } else { "forward" }.into());
        self.close_settings_quietly();
        if let Err(e) = self.engine.history(back) {
            self.log.ui.push(format!("history_failed {e}"));
        }
        self.refresh_now(cx);
    }

    /// Ctrl-Shift-PageUp/PageDown: the tab on screen moves one place up or down (focus stays).
    fn move_selected(&mut self, delta: isize, _: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { return; }
        let tabs = self.engine.tabs();
        let Some(at) = tabs.iter().position(|t| t.selected) else { return };
        let to = at as isize + delta;
        if to < 0 || to >= tabs.len() as isize {
            return;
        }
        self.move_tab(tabs[at].id, to as usize, cx);
    }

    /// Puts `tab` at `index` of the list (a drop on a row, or the keyboard).
    fn move_tab(&mut self, tab: TabId, index: usize, cx: &mut Context<Self>) {
        match self.engine.move_tab(tab, index) {
            Ok(at) => self.log.ui.push(format!("move_tab {} {at}", tab.0)),
            Err(e) => self.log.ui.push(format!("move_failed {e}")),
        }
        cx.notify();
    }

    fn region(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open { return; }
        let here = if self.address_focus(cx).is_focused(window) {
            Region::Address
        } else {
            match self.owner(window, cx) {
                Owner::Page | Owner::Nothing => Region::Page,
                _ => Region::Sidebar,
            }
        };
        let to = here.next(back);
        self.log.ui.push(format!("region {to:?}"));
        // Leaving the floating bar closes it (its blur would too, a frame later; the bar
        // must not stay over the sidebar it hands focus to).
        if here == Region::Address && self.menu.open {
            self.close_menu(Close::Blur, window, cx);
        }
        match to {
            Region::Address => self.focus_address(&FocusAddress, window, cx),
            Region::Sidebar => {
                self.show_peek(cx);
                let selected = self.engine.tabs().into_iter().find(|t| t.selected).map(|t| t.id);
                if let Some(id) = selected {
                    let h = self.tab_handle(id, cx);
                    window.focus(&h, cx);
                }
            }
            Region::Page => {
                let h = self.page_handle(cx);
                window.focus(&h, cx);
            }
        }
        cx.notify();
    }

    // ---- page ----

    fn page_key_down(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // Only keys no UI binding took arrive here (GPUI dispatches bindings first).
        let k = &e.keystroke;
        let mut modifiers = 0;
        if k.modifiers.shift {
            modifiers |= native_compositor::input::MOD_SHIFT;
        }
        if k.modifiers.control {
            modifiers |= native_compositor::input::MOD_CONTROL;
        }
        if k.modifiers.alt {
            modifiers |= native_compositor::input::MOD_ALT;
        }
        if k.modifiers.platform {
            modifiers |= native_compositor::input::MOD_META;
        }
        let text = k.key_char.clone().unwrap_or_default();
        self.log.page_keys.push(k.key.clone());
        // Only the focused page element gets this (GPUI dispatch).
        if !self.native_page() {
            self.engine.set_page_focus(true);
        }
        let routed = self.engine.page_key(PageKey { code: hid_from_name(&k.key), modifiers, text, repeat: e.is_held, up: false });
        self.kick();
        let _ = routed;
        cx.stop_propagation();
    }

    /// A release on the page element: to the page, where the compositor drops it unless its
    /// press reached that page (`unmatched_release`, e.g. the W of Cmd-W, whose press the UI
    /// took). Not in `page_keys` (that log counts presses).
    fn page_key_up(&mut self, e: &gpui::KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.native_page() {
            return;
        }
        let k = &e.keystroke;
        let mut modifiers = 0;
        if k.modifiers.shift {
            modifiers |= native_compositor::input::MOD_SHIFT;
        }
        if k.modifiers.control {
            modifiers |= native_compositor::input::MOD_CONTROL;
        }
        if k.modifiers.alt {
            modifiers |= native_compositor::input::MOD_ALT;
        }
        if k.modifiers.platform {
            modifiers |= native_compositor::input::MOD_META;
        }
        let _ = self.engine.page_key(PageKey { code: hid_from_name(&k.key), modifiers, text: String::new(), repeat: false, up: true });
        self.kick();
        cx.stop_propagation();
    }

    // ---- refresh ----

    /// One refresh of the engine; returns how long until the next one.
    pub fn pump(&mut self, cx: &mut Context<Self>) -> Duration {
        self.log.ticks += 1;
        let before = self.displayed_zoom();
        let changed = self.tick_engine();
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        if self.reopen_flash.as_ref().is_some_and(|(id, until, _)|
            self.engine.browser().visible() != Some(*id) || now_ns() >= *until) {
            self.reopen_flash = None;
            cx.notify();
        }
        let current = self.displayed_zoom();
        if let (Some((a, g, old)), Some((b, h, percent))) = (before, current)
            && (a, g) == (b, h) && old != percent {
            self.zoom_flash = Some((b, h, percent, now_ns() + 1_500_000_000));
        }
        if self.zoom_flash.is_some_and(|(id, gen_id, value, until)|
            current != Some((id, gen_id, value)) || now_ns() >= until) {
            self.zoom_flash = None;
            cx.notify();
        }
        if let Some((tab, start)) = self.log.pending_open {
            if self.engine.browser().visible() != Some(tab) {
                self.log.pending_open = None;
            } else if self.engine.compositor().last_report().is_some_and(|r| {
                r.selected == Some(tab) && !r.covered && !r.address.is_empty() && r.address != NEW_TAB_URL
            }) {
                self.log.open_ms.push((tab.0, (now_ns() - start) / 1_000_000));
                self.log.pending_open = None;
            }
        }
        if changed {
            self.log.changes += 1;
            self.follow_record(cx);
            self.sync_address(cx);
            cx.notify();
        }
        if let Content::Image(shared) = self.engine.content() {
            let newest = shared.latest.lock().unwrap().as_ref().map(|(t, _)| *t);
            if newest.is_some() && newest != self.image.as_ref().map(|(t, _)| *t) {
                cx.notify();
            }
        }
        // After a change, one more refresh at the display rate before sleeping: the shell
        // settles some transitions over two refreshes (a host's exit: its channel closes,
        // then the supervisor reaps it), and the second must not wait for the fallback.
        if changed || self.engine.busy() {
            return BUSY_REFRESH;
        }
        // A deadline sooner than the fallback (a size answer due): sleep until then, still
        // woken by the hosts and the view.
        let due = self.engine.deadline().map(|d| d.saturating_duration_since(std::time::Instant::now()));
        let due = due.into_iter().chain(self.zoom_flash.map(|(_, _, _, until)| Duration::from_nanos(until.saturating_sub(now_ns())))).min();
        due.map_or(IDLE_FALLBACK, |d| d.clamp(BUSY_REFRESH, IDLE_FALLBACK))
    }

    /// The refresh loop. While something is in flight it refreshes at the display rate;
    /// otherwise it sleeps until a host sends something (its control or surface channel
    /// rings a `Wake`; on macOS the content view rings one for input; one small thread
    /// watches each) or, as a backstop for the supervisor's
    /// deadlines, [`IDLE_FALLBACK`]. An idle window does not poll (T5).
    fn start_ticking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::bounded::<()>(1);
        self.kick = Some(tx.clone());
        for waker in self.engine.wakers() {
            let tx = tx.clone();
            let _ = std::thread::Builder::new().name("axio-ui-wake".into()).spawn(move || {
                let mut seen = waker.count();
                while !tx.is_closed() {
                    let now = waker.wait(seen, Duration::from_secs(30));
                    if now != seen {
                        seen = now;
                        let _ = tx.try_send(());
                    }
                }
            });
        }
        drop(tx);
        cx.spawn_in(window, async move |this, cx| {
            let mut last_write = std::time::Instant::now();
            loop {
                let Ok(delay) = this.update_in(cx, |s, window, cx| {
                    let delay = s.pump(cx);
                    let route = s.engine.compositor().route(s.engine.browser().shell());
                    if s.page_context.as_ref().is_some_and(|m| Some(m.route) != route) {
                        s.close_menu(Close::Dismiss, window, cx);
                    }
                    if let Some((x, y)) = s.engine.divider_menu.take()
                        && s.engine.compositor().split().is_some() && !s.menu.open && !s.settings_open && window.is_window_active()
                    {
                        let f = s.sidebar.value(now_ns());
                        s.browser_actions(&BrowserActions, window, cx);
                        s.pane_menu = true;
                        s.menu_owner = Owner::Page;
                        s.context_anchor = Some((x + f * layout::SIDEBAR_EXPANDED, y + f * layout::GUTTER));
                        s.filter_actions(cx);
                    }
                    if let Some(menu) = s.engine.page_menu.take()
                        && Some(menu.route) == route && !s.menu.open && !s.settings_open && window.is_window_active()
                    {
                        let f = s.sidebar.value(now_ns());
                        s.context_anchor = Some((menu.point.0 + f * layout::SIDEBAR_EXPANDED, menu.point.1 + f * layout::GUTTER));
                        s.page_context = Some(menu);
                        s.browser_actions(&BrowserActions, window, cx);
                        s.menu_owner = Owner::Page;
                    }
                    // The on-screen scripts read the state between their steps: written at
                    // most every 250 ms while busy, and on every idle refresh (rare).
                    if s.opts.metrics.is_some()
                        && (delay >= IDLE_FALLBACK || last_write.elapsed() >= Duration::from_millis(250))
                    {
                        s.write_state(window, cx);
                        last_write = std::time::Instant::now();
                    }
                    delay
                }) else {
                    break;
                };
                let timer = cx.background_executor().timer(delay);
                if delay > BUSY_REFRESH {
                    let woke = futures_lite::future::or(
                        async {
                            let _ = rx.recv().await;
                            true
                        },
                        async {
                            timer.await;
                            false
                        },
                    )
                    .await;
                    if woke && this.update(cx, |s, _| s.log.wakes += 1).is_err() {
                        break;
                    }
                } else {
                    timer.await;
                }
                while rx.try_recv().is_ok() {}
            }
        })
        .detach();
    }

    /// The UI's state as JSON (tests, the on-screen script). Written to `--metrics` on every
    /// menu close and at quit.
    pub fn state(&self, window: &Window, cx: &App) -> serde_json::Value {
        let tabs: Vec<serde_json::Value> = self
            .engine
            .tabs()
            .iter()
            .map(|t| serde_json::json!({"id": t.id.0, "title": t.title, "favicon": t.has_icon,
                "lifecycle": self.engine.browser().tab(t.id).map(|tab| serde_json::json!({
                    "generation": tab.nav.generation(), "visible": tab.visible, "bound": tab.binding.is_some(),
                    "state": tab.life.state.map(|state| format!("{state:?}")),
                    "hung": tab.hung, "quiet": tab.quiet, "panel": tab.panel.as_ref().map(|panel| format!("{panel:?}"))
                })),
                "history_bounds": t.history_bounds, "icon_revision": t.favicon_revision,
                "icon_px": self.engine.browser().tab(t.id).and_then(|tab| tab.favicon.as_ref()).map(|pixels| (pixels.len() / 4).isqrt()),
                "name": t.name, "selected": t.selected, "covered": t.covered, "engine": t.engine}))
            .collect();
        let frames = self.log.frames.report(self.fps);
        let report = self.engine.compositor().last_report().cloned().unwrap_or_default();
        let viewport = window.viewport_size();
        let window_state = serde_json::json!({
            "fullscreen": window.is_fullscreen(),
            "viewport": [f32::from(viewport.width), f32::from(viewport.height)],
            "scale": window.scale_factor(),
            "reduce_motion": self.reduce_motion(),
            "appearance": format!("{:?}", self.prefs.appearance),
        });
        let mut state = serde_json::json!({
            "focus": self.focus_name(window, cx),
            "navigation": self.engine.browser().visible().and_then(|id| self.engine.browser().tab(id)).map(|t|
                serde_json::json!({"generation": t.nav.generation(), "bound": t.binding.is_some(),
                    "error": t.nav.error(), "failure": t.nav.failure().map(|f| format!("{:?}", f.kind))})),
            "menu_open": self.menu.open,
            "menu_cursor": self.menu.cursor,
            "suggestions": self.suggestions.iter().map(|s| s.url.clone()).collect::<Vec<_>>(),
            "address": self.address_text(cx),
            "address_view": self.engine.address().map(|v| serde_json::json!({
                "text": v.text, "pending": v.pending, "covered": v.covered, "editing": v.editing,
                "security": format!("{:?}", v.security),
            })),
            "compositor": {"backend": self.engine.compositor().backend_name(), "covered": report.covered,
                           "address": report.address, "remote": report.remote,
                           "remote_size": report.remote_size, "page_focused": self.engine.compositor().page_focused(),
                           "errors": self.engine.errors()},
            "content_size": self.engine.content_size(),
            "secure_entry": self.engine.secure_entry(),
            "text_input": self.engine.compositor().text_input_shown().map(|(mode, caret, composing)|
                serde_json::json!({"mode": format!("{mode:?}"), "caret": [caret.x, caret.y, caret.width, caret.height], "composing": composing})),
            "expanded": self.expanded,
            "tabs": tabs,
            "ui": self.log.ui,
            "page_keys": self.log.page_keys,
            "page_inputs": self.engine.page_inputs.iter().map(|p| format!("{} -> {}", p.what, p.routed)).collect::<Vec<_>>(),
            "focus_returns": self.log.focus_returns,
            "renders": self.log.renders,
            "changes": self.log.changes,
            "busy": self.engine.busy(),
            "ticks": self.log.ticks,
            "wakes": self.log.wakes,
            "page_cover": !self.page_confirmed(),
            "menu_tab": self.menu_tab.map(|t| t.0),
            "refused": self.refused,
            "image_txn": self.drawn_txn(),
            "events": self.engine.events.iter().rev().take(12).cloned().collect::<Vec<_>>(),
            "frames": {"fps": self.fps, "animations": frames.animations, "expected": frames.expected,
                       "rendered": frames.rendered, "dropped": frames.dropped, "worst_gap_ms": frames.worst_gap_ms},
        });
        let more = [
            ("window", window_state),
            ("new_tab_ms", serde_json::json!(self.log.open_ms)),
            ("peek", serde_json::json!(self.peek.to)),
            ("sidebar_now", serde_json::json!(self.sidebar.value(now_ns()))),
            ("peek_now", serde_json::json!(self.peek.value(now_ns()))),
            ("new_tab_mode", serde_json::json!(self.new_tab_mode)),
            ("hovered_tab", serde_json::json!(self.hovered_tab.map(|id| id.0))),
            ("tab_actions", serde_json::json!(self.tab_actions)),
            ("engine_menu", serde_json::json!(self.engine_menu)),
            ("dragging_tab", serde_json::json!(self.dragging_tab.map(|id| id.0))),
            ("split_drop", serde_json::json!(self.split_drop)),
            ("context_anchor", serde_json::json!(self.context_anchor)),
            ("context_rows", serde_json::json!(self.context_anchor.map(|_| self.action_rows(cx).into_iter().map(|r| r.0).collect::<Vec<_>>()))),
            ("leading_close", serde_json::json!(self.prefs.leading_close)),
            ("settings_open", serde_json::json!(self.settings_open)),
            ("settings_section", serde_json::json!(self.settings_section.title())),
            ("notice", serde_json::json!(self.notice)),
            ("engines", serde_json::json!(self.engine.engines())),
            ("default_engine", serde_json::json!(self.engine.engine_name())),
            ("active_engine", serde_json::json!(self.engine.visible_engine())),
            ("split", serde_json::json!(self.engine.compositor().other_report().map(|r| {
                serde_json::json!({"other":r.selected.map(|t|t.0), "covered":r.covered,
                    "frame": r.content.map(|f| f.1), "remote":r.remote.is_some(),
                    "stacked": self.engine.stacked,
                    "panes": self.engine.compositor().split().map(|(tabs,_)|tabs.map(|t|t.0)),
                    "heights":([0,1].map(|i|self.engine.compositor().pane_geometry(i).content().height)),
                    "widths":([0,1].map(|i|self.engine.compositor().pane_geometry(i).width))})
            }))),
            ("chromium_storage", serde_json::json!(self.opts.chromium_store.map(|s| s.label()))),
            ("next_storage", serde_json::json!(self.next_store.map(|s| s.label()))),
            ("surface", serde_json::json!(self.surface())),
            ("commands", serde_json::json!(self.commands)),
            ("back_enabled", serde_json::json!(self.history_enabled(true))),
            ("forward_enabled", serde_json::json!(self.history_enabled(false))),
            ("zoom_percent", serde_json::json!(self.engine.zoom_percent())),
            ("zoom_flash", serde_json::json!(self.zoom_flash.map(|(_, _, p, _)| p))),
            ("navigation_available", serde_json::json!(self.navigation_available())),
            ("native_cover", serde_json::json!(self.applied.map(|(_, _, _, cover)| cover))),
        ];
        #[cfg(target_os = "macos")]
        if let Content::View(view) = self.engine.content() {
            state["clip_radius"] = serde_json::json!(view.clip_radius());
        }
        for (k, v) in more {
            state[k] = v;
        }
        state
    }

    fn write_state(&self, window: &Window, cx: &App) {
        if let Some(path) = &self.opts.metrics {
            let state = self.state(window, cx);
            let _ = std::fs::write(path, serde_json::to_vec_pretty(&state).unwrap_or_default());
            // Every state written, one line each (`<metrics>.steps.jsonl`), for a run's record.
            let mut steps = path.clone().into_os_string();
            steps.push(".steps.jsonl");
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(steps) {
                use std::io::Write;
                let _ = writeln!(f, "{}", serde_json::to_string(&state).unwrap_or_default());
            }
        }
    }

    fn quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("quit".into());
        self.write_state(window, cx);
        cx.quit();
    }

    // ---- drawing ----

    fn theme(&self, window: &Window) -> Theme {
        let system = matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
        let dark = self.opts.dark.unwrap_or(match self.prefs.appearance {
            Appearance::System => system,
            Appearance::Light => false,
            Appearance::Dark => true,
        });
        if dark { DARK } else { LIGHT }
    }

    fn render_tab(&mut self, row: &TabRow, index: usize, count: usize, focused: bool, t: Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = row.id;
        let focus = self.tab_handle(id, cx);
        let badge = self.site_icons.get(&id).map(|mark| {
            let radius = artwork_radius(mark.points);
            img(ImageSource::Render(mark.image.clone())).size(px(mark.points)).flex_none()
                .when(radius > 0., |image| image.rounded(px(radius)))
        });
        let title: SharedString = row.name.clone().into();
        let engine = crate::engine::engine_label(&row.engine);
        let mark = Icon::engine(engine);
        let pane = self.engine.browser().strip().active_space().split
            .and_then(|pair| pair.tabs().iter().position(|t| *t == id));
        let spoken: SharedString = match pane {
            Some(side) => format!("{} · {engine} · {} pane", row.name, if self.engine.stacked { ["Top", "Bottom"][side] } else { ["Left", "Right"][side] }).into(),
            None if mark.is_some() => format!("{} · {engine}", row.name).into(),
            _ => title.clone(),
        };
        let weak = cx.entity().downgrade();
        let weak_close = weak.clone();
        let weak_engine = weak.clone();
        let weak_switch = weak.clone();
        let weak_drag = weak.clone();
        let weak_focus = focus.clone();
        let dragged = DraggedTab { id, name: title.clone(), theme: t };
        let active = focused || self.hovered_tab == Some(id);
        let leading_close = self.prefs.leading_close;
        let site = div().size(px(layout::TAB_TILE)).flex_none().flex().items_center().justify_center()
            .when(badge.is_none(), |el| el.child(Icon::Globe.at(21., c(t.sidebar_text))))
            .children(badge);
        let engine_button = div().id(("tab-engine", id.0)).role(Role::Button)
            .debug_selector(move || format!("tab-engine-{}", id.0))
            .aria_label(SharedString::from(format!("This tab uses {engine}. Tab actions")))
            .tooltip(hint(match engine {
                "WebKit" => "WebKit · Tab actions",
                "Chromium" => "Chromium · Tab actions",
                "Gecko" => "Gecko · Tab actions",
                _ => "Tab actions",
            }, t))
            .size(px(if leading_close { 28. } else { layout::TAB_TILE })).flex_none().relative().flex().items_center().justify_center().rounded(px(6.)).cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(move |this, e: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                // A menu at the pointer, as a secondary click on the row gives.
                let at = e.mouse_position().map(|p| (p.x.into(), p.y.into()));
                this.tab_menu_at(id, at, window, cx);
            }))
            .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                let _ = weak_engine.update(cx, |this, cx| this.tab_menu(id, window, cx));
            });
        // The engine mark of the row: one press lists the engines this tab can move to.
        let switch = mark.map(|icon| div().id(("tab-engine-switch", id.0)).role(Role::Button)
            .debug_selector(move || format!("tab-engine-switch-{}", id.0))
            .aria_label(SharedString::from(format!("This tab uses {engine}. Switch engine")))
            .aria_expanded(self.engine_menu && self.menu_tab == Some(id))
            .tooltip(hint(match engine {
                "WebKit" => "WebKit · Switch engine",
                "Chromium" => "Chromium · Switch engine",
                "Gecko" => "Gecko · Switch engine",
                _ => "Switch engine",
            }, t))
            .size(px(24.)).flex_none().flex().items_center().justify_center().rounded(px(6.)).cursor_pointer()
            .hover(|s| s.bg(c(t.hover)))
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(move |this, e: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                let at = e.mouse_position().map(|p| (p.x.into(), p.y.into()));
                this.engine_switcher(id, at, window, cx);
            }))
            .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                let _ = weak_switch.update(cx, |this, cx| this.engine_switcher(id, None, window, cx));
            })
            .child(icon.at(16., c(t.sidebar_text))));
        let close = div().id(("tab-close", id.0)).role(Role::Button)
            .aria_label(SharedString::from(format!("Close {title}")))
            .debug_selector(move || format!("tab-close-{}", id.0))
            .size(px(28.)).flex_none().rounded(px(6.)).flex().items_center().justify_center()
            .hover(|s| s.bg(c(t.hover))).tooltip(hint("Close tab", t))
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.close_tab(id, window, cx);
            }))
            .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                let _ = weak_close.update(cx, |this, cx| this.close_tab(id, window, cx));
            })
            .child(Icon::Close.at(icons::INLINE, c(t.sidebar_text)));
        let (left, right) = if leading_close {
            // Inactive favicon has no destructive handler. A tap just selects the row.
            let left = if active { close.into_any_element() } else { site.into_any_element() };
            (left, engine_button.child(mark.unwrap_or(Icon::Globe).at(21., c(t.sidebar_text))).into_any_element())
        } else {
            // The leading square always shows the site: its press opens the tab's menu. The
            // engine has its own mark after the title, which switches engine.
            (engine_button.child(site).into_any_element(), close.into_any_element())
        };
        div()
            .id(("tab", id.0))
            .relative()
            .on_hover(cx.listener(move |this, hover: &bool, _, cx| {
                if *hover { this.hovered_tab = Some(id); }
                else if this.hovered_tab == Some(id) { this.hovered_tab = None; }
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, e: &gpui::MouseDownEvent, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
                this.log.ui.push("tab_context".into());
                this.tab_menu(id, window, cx);
                if this.tab_actions { this.context_anchor = Some((e.position.x.into(), e.position.y.into())); }
            }))
            .role(Role::Tab)
            .aria_label(spoken)
            .aria_selected(row.selected)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(count)
            .track_focus(&focus.clone().tab_index(2 + index as isize).tab_stop(true))
            .tab_index(2 + index as isize)
            .debug_selector(move || format!("tab-{}", id.0))
            // The ring is part of the row, including at the scroll viewport edges.
            .h(px(layout::TAB_ROW_H)).flex_none()
            .border_1().border_color(gpui::transparent_black())
            .pl(px(layout::TAB_INSET - 1.)).pr(px(3.))
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(7.))
            .rounded(px(layout::TAB_RADIUS + layout::TAB_INSET))
            .text_color(c(t.sidebar_text))
            .when(row.selected, |el| el.bg(c(t.selected)).border_color(c(t.popup_border)))
            .when(!row.selected, |el| el.hover(|s| s.bg(c(t.hover))))
            .focus_visible(|s| s.border_color(c(t.focus)))
            .on_click(cx.listener(move |this, _, _, cx| this.select_tab(id, cx)))
            // A middle click closes the row's tab and leaves focus where it was.
            .on_mouse_down(MouseButton::Middle, |_, window, _| window.prevent_default())
            .on_aux_click(cx.listener(move |this, e: &gpui::ClickEvent, window, cx| {
                if e.is_middle_click() {
                    this.close_tab(id, window, cx);
                }
            }))
            // Dragging a row onto another puts it at that row's place.
            .on_drag(dragged, move |d: &DraggedTab, _, _, cx| {
                let tab = d.id;
                let _ = weak_drag.update(cx, |this, cx| {
                    this.dragging_tab = Some(tab);
                    this.drag_pair = this.split_drop_pair(tab);
                    this.split_drop = None;
                    cx.notify();
                });
                cx.new(|_| d.clone())
            })
            .drag_over::<DraggedTab>(move |s, d, _, _| if d.id == id { s } else { s.shadow(vec![gpui::BoxShadow::new(px(0.), px(0.), c(t.focus)).spread_radius(px(1.))]) })
            .on_drop(cx.listener(move |this, d: &DraggedTab, _, cx| {
                if d.id != id {
                    this.move_tab(d.id, index, cx);
                }
            }))
            // AXPress / AT-SPI "click": selects the tab directly (no synthetic mouse).
            .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                let _ = weak.update(cx, |this, cx| this.select_tab(id, cx));
                window.focus(&weak_focus, cx);
            })
            .child(div().debug_selector(move || format!("tab-well-{}", id.0))
                .size(px(layout::TAB_TILE)).flex_none()
                // The tile and image have one radius. Put the light and shadow
                // behind the tile so they never tint the artwork or move on focus.
                .rounded(px(layout::TAB_RADIUS))
                .shadow(vec![
                    gpui::BoxShadow::new(px(0.), px(-0.45), rgba(t.tile_highlight).into()),
                    gpui::BoxShadow::new(px(0.45), px(0.65), rgba(t.tile_shadow).into()).blur_radius(px(1.35)),
                ])
                .bg(c(if active && leading_close { t.icon_well } else { self.site_icons.get(&id).and_then(|m| m.backing).unwrap_or(t.icon_well) }))
                .flex().items_center().justify_center().child(left))
            .child(div().flex_1().min_w_0().truncate().text_size(px(13.))
                .when(row.selected, |el| el.font_weight(FontWeight::MEDIUM))
                .child(title))
            .when_some(pane, |row, side| row.child(
                div().flex_none().flex().gap(px(1.)).items_center()
                    .when(self.engine.stacked, |d| d.flex_col())
                    .children([0, 1].map(|i| div().rounded(px(1.))
                        .when(self.engine.stacked, |d| d.w(px(9.)).h(px(3.)))
                        .when(!self.engine.stacked, |d| d.w(px(3.)).h(px(9.)))
                        .bg(c(if side == i { t.accent } else { t.popup_border }))))))
            .when(!leading_close, |row| row.children(switch))
            .child(right)
    }

    /// The sidebar, 248 px wide: in the window's flow (shown), or as the overlay over the page
    /// (hidden, revealed from the left edge). Top to bottom: the traffic lights' room with
    /// the sidebar toggle, Back, Forward and Reload, then address, tabs, New tab and Settings.
    fn render_sidebar(&mut self, overlay: bool, t: Theme, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let rows = self.engine.tabs();
        let count = rows.len();
        let mut tabs = Vec::with_capacity(count);
        for (i, row) in rows.iter().enumerate() {
            let focused = window.last_input_was_keyboard() && self.tab_handle(row.id, cx).is_focused(window);
            tabs.push(self.render_tab(row, i, count, focused, t, cx));
        }
        let label: SharedString = if self.expanded { "Hide sidebar" } else { "Keep sidebar shown" }.into();
        let weak = cx.entity().downgrade();
        let lights = if cfg!(target_os = "macos") && !window.is_fullscreen() { layout::TRAFFIC_LIGHTS_W } else { 6.0 };
        let pill = self.render_pill(t, cx);
        let nav = self.navigation_available();
        let settings_label: SharedString = if self.settings_open { "Settings (open)" } else { "Settings" }.into();
        div()
            .id(if overlay { "sidebar-overlay" } else { "sidebar" })
            .key_context("Sidebar")
            .on_action(cx.listener(Self::dismiss_sidebar))
            .w(px(layout::SIDEBAR_EXPANDED))
            .flex_none()
            .h_full().relative()
            .when(!overlay, |el| el.child(div().absolute().left(px(4.)).right(px(4.)).top(px(4.)).bottom(px(4.))
                .rounded(px(13.)).bg(c(t.sidebar_panel))))
            .child(
                div()
                    .key_context("Chrome")
                    .on_action(cx.listener(Self::focus_next))
                    .on_action(cx.listener(Self::focus_prev))
                    .size_full()
                    .px(px(8.))
                    .pb(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        // The title bar's job: drag the window, double-click to zoom.
                        div()
                            .id("sidebar-top")
                            .h(px(layout::TOP_ROW_H))
                            .flex_none()
                            .pl(px(lights))
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .on_mouse_down(MouseButton::Left, |e, window, _| {
                                if e.click_count >= 2 {
                                    window.titlebar_double_click();
                                } else {
                                    window.start_window_move();
                                }
                            })
                            .child(
                                div()
                                    .id("sidebar-toggle")
                                    .key_context("SidebarButton")
                                    .role(Role::Button)
                                    .aria_label(label)
                                    .aria_expanded(self.expanded)
                                    .debug_selector(|| "sidebar-toggle".into())
                                    .track_focus(&self.toggle_focus.clone().tab_index(4 + count as isize).tab_stop(true))
                                    .tab_index(4 + count as isize)
                                    .h(px(30.))
                                    .w(px(32.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(gpui::transparent_black())
                                    .focus_visible(|s| s.border_color(c(t.focus)))
                                    .hover(|s| s.bg(c(t.hover)).text_color(c(t.text)))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(c(t.dim))
                                    .text_size(px(14.))
                                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                    })
                                    .on_action(cx.listener(Self::toggle_sidebar))
                                    .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(&ToggleSidebar, window, cx)))
                                    .tooltip(hint(if self.expanded { "Hide sidebar" } else { "Keep sidebar shown" }, t))
                                    .child(Icon::Sidebar.at(icons::TOOL, c(t.sidebar_text))),
                            )
                            .child(div().flex_1())
                            .child(nav_button("back", "Back", Icon::Back, t, weak.clone(), self.history_enabled(true).then_some(|this, cx| this.history(true, cx)), cx))
                            .child(nav_button("forward", "Forward", Icon::Forward, t, weak.clone(), self.history_enabled(false).then_some(|this, cx| this.history(false, cx)), cx))
                            .child(nav_button("reload", "Reload", Icon::Reload, t, weak, nav.then_some(|this, cx| this.reload(cx)), cx)),
                    )
                    .child(pill)
                    .child(
                        div()
                            .id("tablist")
                            .key_context("TabList")
                            .role(Role::TabList)
                            .aria_label("Tabs")
                            .aria_orientation(Orientation::Vertical)
                            .on_action(cx.listener(|this, _: &TabDown, window, cx| this.step_tab(1, true, window, cx)))
                            .on_action(cx.listener(|this, _: &TabUp, window, cx| this.step_tab(-1, true, window, cx)))
                            .on_action(cx.listener(Self::activate_focused_tab))
                            .on_action(cx.listener(|this, _: &TabEngines, window, cx| {
                                if let Owner::SidebarTab(id) = this.owner(window, cx)
                                    && let Some(engine) = this.engine.tab_engine(TabId(id))
                                    && Icon::engine(crate::engine::engine_label(engine)).is_some()
                                {
                                    this.engine_switcher(TabId(id), None, window, cx);
                                }
                            }))
                            .on_action(cx.listener(|this, _: &TabActions, window, cx| {
                                if let Owner::SidebarTab(id) = this.owner(window, cx) {
                                    this.tab_menu(TabId(id), window, cx);
                                }
                            }))
                            .on_action(cx.listener(|this, _: &CloseFocusedTab, window, cx| {
                                if let Owner::SidebarTab(id) = this.owner(window, cx) {
                                    this.close_tab(TabId(id), window, cx);
                                }
                            }))
                            .mt(px(1.))
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(tabs)
                            .child(
                                div().flex().flex_none().items_center().gap(px(4.))
                                    .child(
                                        div()
                                            .id("new-tab")
                                            .key_context("NewTabButton")
                                            .role(Role::Button)
                                            .aria_label("New tab")
                                            .debug_selector(|| "new-tab".into())
                                            .track_focus(&self.new_tab_focus.clone().tab_index(2 + count as isize).tab_stop(true))
                                            .tab_index(2 + count as isize)
                                            .h(px(layout::TAB_TILE))
                                            .flex_1()
                                            .px(px(10.))
                                            .flex()
                                            .items_center()
                                            .gap(px(10.))
                                            .rounded(px(8.))
                                            .border_1()
                                            .border_color(gpui::transparent_black())
                                            .focus_visible(|s| s.border_color(c(t.focus)))
                                            .hover(|s| s.bg(c(t.hover)))
                                            .text_color(c(t.dim))
                                            .on_action(cx.listener(Self::new_tab))
                                            .on_click(cx.listener(|this, _, window, cx| this.new_tab(&NewTab, window, cx)))
                                            .child(Icon::Plus.at(18., c(t.sidebar_text)))
                                            .child(div().text_size(px(13.)).child("New tab")),
                                    )
                                    .child(
                                        div()
                                            .id("settings-button")
                                            .key_context("SettingsButton")
                                            .role(Role::Button)
                                            .aria_label(settings_label)
                                            .debug_selector(|| "settings-button".into())
                                            .track_focus(&self.settings_button_focus.clone().tab_index(3 + count as isize).tab_stop(true))
                                            .tab_index(3 + count as isize)
                                            .size(px(icons::TARGET)).flex_none()
                                            .justify_center()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .rounded(px(7.))
                                            .border_1()
                                            .border_color(gpui::transparent_black())
                                            .focus_visible(|s| s.border_color(c(t.focus)))
                                            .hover(|s| s.bg(c(t.hover)).text_color(c(t.text)))
                                            .when(self.settings_open, |el| el.bg(c(t.selected)))
                                            .text_color(c(t.dim))
                                            .text_size(px(12.5))
                                            .on_action(cx.listener(Self::open_settings))
                                            .on_click(cx.listener(|this, _, window, cx| this.open_settings(&OpenSettings, window, cx)))
                                            .cursor_pointer()
                                            .tooltip(hint(if MAC { "Settings  ⌘," } else { "Settings  Ctrl+," }, t))
                                            .child(Icon::Gear.at(18., c(t.dim))),
                                    )
                            ),
                    ),
            )
            .into_any_element()
    }

    fn focus_next(&mut self, _: &FocusNext, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("focus_next".into());
        if self.settings_open && self.option_handle("done", cx).is_focused(window) {
            window.focus(&self.option_handle(Section::General.id(), cx), cx);
        } else {
            window.focus_next(cx);
        }
    }

    fn focus_prev(&mut self, _: &FocusPrev, window: &mut Window, cx: &mut Context<Self>) {
        self.log.ui.push("focus_prev".into());
        if self.settings_open && (self.settings_focus.is_focused(window)
            || self.option_handle(Section::General.id(), cx).is_focused(window)) {
            window.focus(&self.option_handle("done", cx), cx);
        } else {
            window.focus_prev(cx);
        }
    }

    /// The committed origin stays put while the floating editor contains a draft.
    fn render_pill(&mut self, t: Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let browser = self.engine.browser();
        let view = browser.visible().and_then(|id| browser.tab(id)).map(native_shell::omnibox::AddressView::of);
        let text = if self.settings_open { "Settings".to_owned() } else {
            view.as_ref().map(|v| pill_text(&v.text, v.security)).unwrap_or_default()
        };
        let empty = text.is_empty();
        let label = SharedString::from(if empty { "Address and search".to_owned() } else { format!("Address and search: {text}") });
        div()
            .id("address-pill")
            .role(Role::Button)
            .aria_label(label)
            .debug_selector(|| "address-pill".into())
            .mt(px(-4.)).h(px(28.))
            .flex_none()
            .px(px(10.))
            .flex()
            .items_center()
            .gap_0()
            .rounded(px(9.))
            .bg(c(t.field))
            .border_1()
            .border_color(c(t.card_border))
            .hover(|s| s.border_color(c(t.dim)))
            .text_color(c(if empty { t.dim } else { t.text }))
            .text_size(px(13.))
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(|this, _, window, cx| this.focus_address(&FocusAddress, window, cx)))
            .when(!empty && text.starts_with("http://"), |el| el.child(div().flex_none().child("http://")))
            .when(!empty && text.starts_with("Not secure · "), |el| el.child(div().flex_none().child("Not secure · ")))
            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis_start()
                .child(SharedString::from(if empty { "Search or enter address".to_owned() }
                    else { text.trim_start_matches("http://").trim_start_matches("Not secure · ").to_owned() })))
            .when_some(self.engine.zoom_percent().filter(|v| *v != 100 && self.surface() == "page"), |el, percent| {
                el.child(div().id("zoom-percent").flex_none().ml(px(7.)).text_size(px(12.)).text_color(c(t.text))
                    .role(Role::Status).aria_label(SharedString::from(format!("Page zoom {percent}%")))
                    .child(SharedString::from(format!("{percent}%"))))
            })
    }

    /// The floating address and search bar (Cmd-L, Cmd-T, the pill): over the window, centred
    /// near the top, with its suggestions under it; a veil behind it closes it on a click.
    /// A secondary click opens at the actual press, in window points. GPUI
    /// already applies the display scale. Neither host can choose the anchor.
    fn render_context(&self, (x, y): (f32, f32), t: Theme, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let size = window.viewport_size();
        let rows = self.action_rows(cx);
        let engine_menu = self.engine_menu;
        let width = if engine_menu { 292. } else if self.tab_actions { 264. } else { 212. };
        let height = 12. + rows.len() as f32 * 32. + if engine_menu { 112. } else { 0. };
        let current = self.engine.visible_engine().unwrap_or("no engine");
        let site = self.engine.browser().visible().and_then(|id| self.engine.browser().tab(id))
            .and_then(|tab| url::Url::parse(tab.nav.url()).ok())
            .and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
        let count = rows.len();
        let left = x.min(f32::from(size.width) - width - 6.).max(6.);
        let top = y.min(f32::from(size.height) - height - 6.).max(6.);
        let label = if engine_menu { "Switch engine for this tab" } else if self.pane_menu { "Split view" } else if self.tab_actions { "Tab actions" } else { "Page actions" };
        div().id("context-shield").absolute().inset_0().occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.close_menu(Close::Dismiss, window, cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(|this, _, window, cx| this.close_menu(Close::Dismiss, window, cx)))
            .child(div().id("context-menu").role(Role::ListBox).aria_label(label)
                .when(engine_menu, |el| el.aria_description(SharedString::from(
                    format!("This tab uses {current}. {site} {ENGINE_BOUNDARY}"))))
                .track_focus(&self.address_focus(cx)).key_context("Address")
                .on_action(cx.listener(Self::menu_down)).on_action(cx.listener(Self::menu_up))
                .on_action(cx.listener(Self::menu_accept)).on_action(cx.listener(Self::menu_dismiss))
                .absolute().left(px(left)).top(px(top)).w(px(width)).p(px(5.))
                .flex().flex_col().rounded(px(10.)).bg(c(t.popup)).border_1().border_color(c(t.popup_border))
                .shadow_lg().text_color(c(t.text)).text_size(px(13.)).occlude()
                .on_mouse_down(MouseButton::Left, |_, window, cx| { window.prevent_default(); cx.stop_propagation(); })
                .when(engine_menu, |el| el.child(
                    div().id("engine-current").role(Role::Label)
                        .aria_label(SharedString::from(format!("This tab uses {current}. {site}")))
                        .flex().items_center().gap(px(8.)).h(px(40.)).px(px(10.))
                        .when_some(Icon::engine(current), |el, icon| el.child(icon.at(18., c(t.sidebar_text))))
                        .child(div().flex().flex_col().min_w_0()
                            .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(format!("This tab uses {current}")))))
                        .when(!site.is_empty(), |el| el.child(div().flex_1().min_w_0().truncate().text_size(px(12.)).text_color(c(t.dim))
                            .child(SharedString::from(site.clone()))))))
                .when(engine_menu && count == 0, |el| el.child(div().id("engine-empty").role(Role::Label)
                    .aria_label("No other engine can open this tab now.").px(px(10.)).py(px(6.)).text_color(c(t.dim))
                    .child("No other engine can open this tab now.")))
                .children(rows.into_iter().enumerate().map(|(i, (id, name, icon))| {
                    let name = self.action_label(id, name);
                    let selected = self.menu.cursor == Some(i) && window.last_input_was_keyboard();
                    Self::action_option("context-action", id, name.clone(), selected, i, count, cx)
                        .when(selected, |el| el.bg(c(t.row_selected)).aria_active_descendant())
                        .hover(|s| s.bg(c(t.hover))).flex().items_center().h(px(32.)).rounded(px(6.)).px(px(10.)).gap(px(8.))
                        .child(icon.at(icons::INLINE, c(t.sidebar_text)))
                        .child(name)
                }))
                .when(engine_menu, |el| el.child(
                    div().id("engine-boundary").role(Role::Label)
                        .aria_label(ENGINE_BOUNDARY)
                        .mt(px(4.)).pt(px(8.)).pb(px(4.)).px(px(10.)).border_t_1().border_color(c(t.card_border))
                        .text_size(px(12.)).line_height(px(16.)).text_color(c(t.dim))
                        .child(ENGINE_BOUNDARY)))
                ).into_any_element()
    }

    fn render_bar(&mut self, t: Theme, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let w = (vw - 48.0).clamp(280.0, layout::BAR_W);
        let start = self.surface() == "start" && !self.commands && !self.new_tab_mode;
        let inset = if start && self.expanded { layout::SIDEBAR_EXPANDED } else { 0. };
        let w = w.min((vw - inset - 48.).max(200.));
        let top = if start {
            let rows = self.suggestions.len().min(layout::MAX_SUGGESTIONS) + usize::from(self.refused.is_some());
            (vh / 2. + 24.).min((vh - 92. - layout::SUGGESTION_ROW_H * rows as f32).max(48.))
        } else { (vh * 0.16).clamp(48.0, 160.0) };
        let view = self.engine.address();
        let security = if self.new_tab_mode || self.commands || self.surface() == "start" { None } else { view.as_ref().map(|v| v.security) };
        let (badge, badge_label) = security_badge(security, false);

        div()
            .id("bar-veil")
            .absolute()
            .inset_0()
            .when(start, |el| el.left(px(inset)))
            .when(!start, |el| el.bg(rgba(t.scrim)))
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| {
                this.log.ui.push("bar_veil_click".into());
                this.close_menu(Close::Dismiss, window, cx);
            }))
            .child(
                div()
                    .id("command-bar")
                    .key_context("Address")
                    .on_action(cx.listener(Self::menu_down))
                    .on_action(cx.listener(Self::menu_up))
                    .on_action(cx.listener(Self::menu_accept))
                    .on_action(cx.listener(Self::menu_dismiss))
                    .absolute()
                    .top(px(top))
                    .left(px((vw - inset - w) / 2.0))
                    .w(px(w))
                    .p(px(6.))
                    .rounded(px(14.))
                    .bg(c(t.popup))
                    .border_1()
                    .border_color(c(t.popup_border))
                    .shadow_lg()
                    .text_color(c(t.text))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .h(px(44.))
                            .px(px(12.))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .id("security")
                                    .role(Role::Image)
                                    .aria_label(if badge_label.is_empty() { "Search" } else { badge_label })
                                    .size(px(icons::SEARCH)).flex().items_center().justify_center()
                                    .flex_none()
                                    .text_color(c(t.dim))
                                    .text_size(px(if badge.is_empty() { 15. } else { 10. }))
                                    .when(badge.is_empty(), |el| el.child(Icon::Search.at(icons::SEARCH, c(t.sidebar_text))))
                                    .when(!badge.is_empty(), |el| el.child(badge)),
                            )
                            .child(div().flex_1().min_w_0().text_size(px(15.)).child(self.address.clone()))
                            .when(self.new_tab_mode, |el| {
                                let target = crate::engine::engine_label(self.engine.engine_name());
                                el.when_some(Icon::engine(target), |el, icon| el.child(
                                    div().id("new-tab-engine").flex_none().size(px(22.)).flex().items_center().justify_center()
                                        .role(Role::Image).aria_label(SharedString::from(format!("New tab uses {target}")))
                                        .tooltip(hint(target, t)).child(icon.at(18., c(t.sidebar_text)))
                                ))
                            }),
                    ),
            )
    }

    /// The suggestion list, positioned relative to the address field it hangs from (its
    /// child, for the active descendant); `left` reaches back over the security badge.
    fn render_menu(&mut self, left: f32, t: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.commands {
            let rows = self.action_rows(cx);
            let count = rows.len();
            let cursor = self.menu.cursor;
            let heading = if self.tab_actions {
                SharedString::from(format!("This tab · {}", self.engine.visible_engine().unwrap_or("New tab")))
            } else { "Browser actions".into() };
            return div().id("actions").role(Role::ListBox).aria_label(heading.clone())
                .absolute().left(px(left)).right(px(-19.)).top(px(45.)).p(px(6.))
                .flex().flex_col().rounded(px(12.)).bg(c(t.popup)).border_1().border_color(c(t.popup_border))
                .shadow_lg().text_color(c(t.text)).occlude()
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .when(self.tab_actions, |el| el.child(div().px(px(12.)).py(px(8.)).text_size(px(13.)).child(heading)))
                .when(count == 0, |el| el.child(div().p(px(12.)).text_color(c(t.dim)).child("No matching action")))
                .children(rows.into_iter().enumerate().map(|(i, (id, name, icon))| {
                    let name = self.action_label(id, name);
                    let selected = cursor == Some(i);
                    Self::action_option("action", id, name.clone(), selected, i, count, cx)
                        .when(id.starts_with("reopen:"), |el| el.aria_description(ENGINE_BOUNDARY))
                        .when(selected, |el| el.bg(c(t.row_selected)).aria_active_descendant())
                        .when(!selected, |el| el.hover(|s| s.bg(c(t.hover))))
                        .flex().items_center().h(px(38.)).rounded(px(7.)).px(px(12.)).gap(px(12.))
                        .child(icon.at(icons::INLINE, c(t.sidebar_text))).child(name)
                        .when(id.starts_with("reopen:"), |el| el.child(div().text_size(px(12.)).text_color(c(t.dim)).child("Address only · separate profile")))
                })).into_any_element();
        }
        let rows: Vec<_> = self.suggestions.iter().take(layout::MAX_SUGGESTIONS).cloned().enumerate().collect();
        let count = rows.len();
        let cursor = self.menu.cursor;
        let refused = self.refused.clone();
        let claim_rows = refused.is_none();
        let search_name = self.engine.search_name();
        div()
                .id("suggestions")
                .role(Role::ListBox)
                .aria_label("Suggestions")
                .absolute()
                .left(px(left))
                .right(px(-19.))
                .top(px(45.))
                .p(px(6.))
                .flex()
                .flex_col()
                .rounded(px(12.))
                .bg(c(t.popup))
                .border_1()
                .border_color(c(t.popup_border))
                .shadow_lg()
                .text_color(c(t.text))
                .occlude()
                // A click in the menu keeps focus in the address field.
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .when_some(refused, |el, why| {
                    el.child(
                        // An alert, and the screen reader's focus while shown: the refusal
                        // is read out the moment Enter is refused.
                        div()
                            .id("refused")
                            .role(Role::Alert)
                            .aria_label(SharedString::from(why.clone()))
                            .aria_active_descendant()
                            .px(px(12.))
                            .h(px(layout::SUGGESTION_ROW_H))
                            .flex()
                            .items_center()
                            .text_size(px(13.))
                            .text_color(c(t.dim))
                            .child(SharedString::from(why)),
                    )
                })
                .children(rows.into_iter().map(|(i, s)| {
                    let selected = cursor == Some(i);
                    let (primary, secondary) = describe(&s, &search_name);
                    let glyph = kind_glyph(&s);
                    let label = SharedString::from(format!("{primary}, {secondary}"));
                    div()
                        .id(("suggestion", i))
                        .role(Role::ListBoxOption)
                        .aria_label(label)
                        .aria_selected(selected)
                        .aria_position_in_set(i + 1)
                        .aria_size_of_set(count)
                        .when(selected && claim_rows, |el| el.aria_active_descendant())
                        .debug_selector(move || format!("suggestion-{i}"))
                        .h(px(layout::SUGGESTION_ROW_H))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .rounded(px(8.))
                        .when(selected, |el| el.bg(c(t.row_selected)))
                        .when(!selected, |el| el.hover(|st| st.bg(c(t.hover))))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.log.ui.push(format!("click_suggestion {i}"));
                            this.accept(Some(s.clone()), window, cx)
                        }))
                        .child(div().flex_none().w(px(16.)).text_color(c(t.dim)).child(glyph.at(icons::INLINE, c(t.sidebar_text))))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(13.5)).child(SharedString::from(primary)))
                        .child(div().flex_none().max_w(px(280.)).truncate().text_size(px(12.)).text_color(c(t.dim)).child(SharedString::from(secondary)))
                }))
                .into_any_element()
    }

    /// Cover the engine's initial empty document from the very first shell frame.
    /// Use the committed record, never the editable address or a page-controlled title.
    fn surface(&self) -> &'static str {
        if self.settings_open { return "settings"; }
        let browser = self.engine.browser();
        let Some(tab) = browser.visible().and_then(|id| browser.tab(id)) else { return "loading" };
        let empty = tab.nav.url().is_empty() || tab.nav.url() == NEW_TAB_URL;
        if browser.shell().waiting_for_host(tab.id).is_some() {
            return "loading";
        }
        let loading = tab.nav.pending().map(|p| p.url.as_str());
        if empty && loading.is_some_and(|url| url != NEW_TAB_URL && !url.is_empty()) {
            return "loading";
        }
        if empty && tab.binding.is_some() && tab.panel.is_none() && tab.nav.first_page_retry().is_some() {
            return "retry";
        }
        if tab.panel.is_some() || tab.nav.error().is_some() || (empty && tab.nav.failure().is_some() && tab.nav.pending().is_none()) {
            return "error";
        }
        if empty {
            return "start";
        }
        if !self.page_confirmed() || tab.cover.covered() { return "loading"; }
        "page"
    }

    fn render_start(&self, surface: &'static str, editing: bool, t: Theme, radius: f32, cx: &mut Context<Self>) -> gpui::AnyElement {
        let engine = self.engine.visible_engine().unwrap_or("Browser");
        let (heading, label) = match surface {
            "loading" => ("Loading…", "Open another address"),
            "error" => ("Page unavailable", "Try another address"),
            "retry" => ("Gecko couldn’t open this page", "Try again"),
            _ => ("New tab", "Search or enter address"),
        };
        div().id("start").absolute().inset_0().rounded(px(radius)).bg(c(t.page)).occlude()
            .when(radius > 0., |el| el.border_1().border_color(c(t.popup_border)))
            .flex().flex_col().items_center().justify_center().gap(px(18.)).pb(px(54.))
            .when(surface != "start", |el| el.child(div().flex().items_center().gap(px(7.)).text_size(px(13.)).text_color(c(t.dim))
                .when_some(Icon::engine(engine), |el, icon| el.child(icon.at(18., c(t.accent))))
                .child(engine)))
            .child(div().id("start-title").role(Role::Status).aria_label(heading)
                .text_size(px(if surface == "start" { 20. } else { 26. }))
                .font_weight(FontWeight::MEDIUM)
                .child(if surface == "start" { "AxioSozo" } else { heading }))
            .when(surface == "retry" && !editing, |el| el
                .child(div().text_size(px(14.)).text_color(c(t.dim))
                    .child("If several tabs are open, closing one may help."))
                .child(div().id("retry-page").role(Role::Button).aria_label(label)
                    .h(px(36.)).px(px(15.)).rounded(px(9.)).bg(c(t.popup)).border_1().border_color(c(t.popup_border))
                    .flex().items_center().gap(px(14.)).text_size(px(14.)).cursor_pointer()
                    .hover(|s| s.border_color(c(t.focus)))
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                    .child(label)
                    .child(div().text_size(px(12.)).text_color(c(t.dim)).child(if MAC { "⌘R" } else { "Ctrl R" }))
                ))
            .when(!editing && surface != "retry", |el| el.child(
                div().id("start-search").debug_selector(|| "start-search".into())
                    .role(Role::Button).aria_label(label).w_full().max_w(px(448.)).h(px(50.)).px(px(16.))
                    .rounded(px(13.)).bg(c(t.popup)).border_1().border_color(c(t.popup_border)).shadow_xs()
                    .flex().items_center().gap(px(12.)).text_color(c(t.dim)).text_size(px(15.))
                    .hover(|s| s.border_color(c(t.focus))).cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| this.focus_address(&FocusAddress, window, cx)))
                    .child(Icon::Search.at(21., c(t.dim))).child(div().flex_1().child(label))
                    .child(div().text_size(px(12.)).child(if MAC { "⌘L" } else { "Ctrl L" }))
            )).into_any_element()
    }

    fn render_page(&mut self, t: Theme, radius: f32, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let page_title = self.engine.tabs().into_iter().find(|r| r.selected).map(|r| r.name).unwrap_or_default();
        let mut el = div()
            .id("page")
            .debug_selector(|| "page".into())
            .key_context("Page")
            .role(Role::Document)
            .aria_label(SharedString::from(format!("Page: {page_title}")))
            .track_focus(&self.page_focus.clone().tab_index(100).tab_stop(true))
            .tab_index(100)
            .on_key_down(cx.listener(Self::page_key_down))
            .on_key_up(cx.listener(Self::page_key_up))
            .flex_1()
            .min_h_0()
            .rounded(px(radius))
            .overflow_hidden()
            .bg(c(t.page));
        #[cfg(target_os = "macos")]
        if let (Some(nv), Content::View(view)) = (&self.native, self.engine.content()) {
            view.set_label(&format!("Page: {page_title}"));
            return el.child(nv.clone());
        }
        if let Content::Image(shared) = self.engine.content() {
            let latest = shared.latest.lock().unwrap().clone();
            if let Some((txn, image)) = latest {
                if self.image.as_ref().map(|(t, _)| *t) != Some(txn) {
                    let bytes: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
                    if let Some(buffer) = image::RgbaImage::from_raw(image.width, image.height, bytes) {
                        let render = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(buffer)]));
                        if let Some((_, old)) = self.image.replace((txn, render)) {
                            cx.drop_image(old, Some(window));
                        }
                    }
                }
                let painted = shared.clone();
                window.on_next_frame(move |_, _| {
                    painted.painted.fetch_max(txn, std::sync::atomic::Ordering::AcqRel);
                });
            }
            if let Some((_, render)) = &self.image {
                let scale = window.scale_factor().max(1.0);
                let (w, h) = (image_w(render) as f32 / scale, image_h(render) as f32 / scale);
                el = el.child(img(ImageSource::Render(render.clone())).w(px(w)).h(px(h)));
            }
        }
        el
    }
}

/// A tab row being dragged: what the pointer carries, and what the drop needs.
#[derive(Clone)]
struct DraggedTab {
    id: TabId,
    name: SharedString,
    theme: Theme,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        div()
            .px(px(10.))
            .py(px(5.))
            .rounded(px(8.))
            .bg(c(t.selected))
            .border_1()
            .border_color(c(t.card_border))
            .shadow_md()
            .text_size(px(13.))
            .text_color(c(t.sidebar_text))
            .child(self.name.clone())
    }
}

fn image_w(r: &RenderImage) -> u32 {
    r.size(0).width.0 as u32
}
fn image_h(r: &RenderImage) -> u32 {
    r.size(0).height.0 as u32
}

/// The record's address as the field shows it: a new tab's empty document is no address.
fn shown(text: String) -> String {
    if text == NEW_TAB_URL { String::new() } else { text }
}

fn owner_name(o: Owner) -> String {
    match o {
        Owner::Page => "page".into(),
        Owner::SidebarTab(id) => format!("tab:{id}"),
        Owner::SidebarToggle => "sidebar-button".into(),
        Owner::NewTabButton => "new-tab-button".into(),
        Owner::SettingsButton => "settings-button".into(),
        Owner::Settings => "settings".into(),
        Owner::Nothing => "none".into(),
    }
}

fn kind_glyph(s: &Suggestion) -> Icon {
    match s.kind {
        SuggestionKind::OpenTab(_) => Icon::Sidebar,
        SuggestionKind::History => Icon::Reload,
        SuggestionKind::Search => Icon::Search,
        SuggestionKind::Address => Icon::Forward,
    }
}

/// (primary, secondary) text of a suggestion row.
fn describe(s: &Suggestion, search: &str) -> (String, String) {
    match s.kind {
        // The address (from the record) is the row's identity; the page's own title, which
        // the page chose, is only the secondary text (cleaned by the engine).
        SuggestionKind::OpenTab(_) => (
            s.url.clone(),
            if s.title.is_empty() { "Switch to tab".into() } else { format!("Switch to tab · {}", s.title) },
        ),
        SuggestionKind::History => (s.url.clone(), s.title.clone()),
        SuggestionKind::Search => (s.title.clone(), format!("Search with {search}")),
        SuggestionKind::Address => (s.url.clone(), "Go to address".into()),
    }
}

/// A refusal in words for the user and the screen reader.
fn refusal_words(why: &native_shell::omnibox::Refused) -> &'static str {
    use native_shell::omnibox::Refused;
    match why {
        Refused::Credentials => "Not loaded: this address contains a user name and password. Nothing was loaded or searched.",
        Refused::LocalFile => "Not loaded: local files are not opened from the address bar. Nothing was searched.",
        Refused::Protocol => "Not loaded: the browser does not open this kind of address. Nothing was searched.",
    }
}

struct SiteMark {
    generation: u64,
    image: Arc<RenderImage>,
    scale: f32,
    points: f32,
    backing: Option<u32>,
    // A later bitmap may replace the first without a document change.
    revision: u64,
}

// Only clip artwork whose corners could escape the tile. The inner
// curve shares the tile's corner centre, including intermediate bitmap sizes.
fn artwork_radius(points: f32) -> f32 {
    let radius = layout::TAB_RADIUS - (layout::TAB_TILE - points) * 0.5;
    if radius * std::f32::consts::SQRT_2 > layout::TAB_RADIUS { radius } else { 0. }
}

#[test]
fn artwork_stays_inside_the_tile_without_rounding_small_symbols() {
    for (points, expected) in [(16., 0.), (24., 0.), (26., 0.), (28., 7.), (30., 8.), (31., 8.5), (32., 9.)] {
        assert_eq!(artwork_radius(points), expected);
    }
}

// A few translucent pixels in a square (often just its antialiased
// corners) must not demote an otherwise full-size icon to a small glyph.
// Keep transparent symbols and non-square artwork centred on their tile.
fn icon_points(bgra: &[u8], scale: f32) -> f32 {
    let count = bgra.len() / 4;
    let natural = count.isqrt() as f32 / scale.max(1.);
    let opaque = bgra.chunks_exact(4).filter(|p| p[3] >= 250).count();
    natural.min(if opaque * 10 >= count * 9 { layout::TAB_TILE } else { 24. })
}

// A small opaque icon with a uniform background can share that background
// with its tile. Never stretch the artwork, invent missing pixels or sample
// colours from another page, profile or engine.
fn icon_backing(bgra: &[u8]) -> Option<u32> {
    let side = (bgra.len() / 4).isqrt();
    if side < 3 || side * side * 4 != bgra.len() { return None; }
    let first = &bgra[..4];
    for (i, p) in bgra.chunks_exact(4).enumerate() {
        let (x, y) = (i % side, i / side);
        if x != 0 && y != 0 && x + 1 != side && y + 1 != side { continue; }
        if p[3] != 255 || (0..3).any(|c| p[c].abs_diff(first[c]) > 3) { return None; }
    }
    Some(u32::from_be_bytes([0, first[2], first[1], first[0]]))
}

#[test]
fn icon_size_never_enlarges_source_pixels() {
    for (side, scale, points) in [(16, 1., 16.), (32, 1., 32.), (32, 2., 16.), (48, 1., 32.), (48, 2., 24.), (68, 2., 32.)] {
        let mut pixels = vec![255; side * side * 4];
        assert_eq!(icon_points(&pixels, scale), points);
        pixels[3] = 0;
        assert_eq!(icon_points(&pixels, scale), points);
        pixels[..side * side].fill(0);
        assert_eq!(icon_points(&pixels, scale), points.min(24.));
    }
}

#[test]
fn matching_backing_is_only_for_flat_opaque_edges() {
    let mut pixels = [0x12, 0x45, 0x78, 255].repeat(16 * 16);
    pixels[4 * 17] = 0;
    assert_eq!(icon_backing(&pixels), Some(0x784512));
    pixels[4 * 15] = 0;
    assert_eq!(icon_backing(&pixels), None);
    pixels[4 * 15] = 0x12;
    pixels[3] = 0;
    assert_eq!(icon_backing(&pixels), None);
}

impl Render for ShellView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.log.renders += 1;
        let t = self.theme(window);
        let browser = self.engine.browser();
        let scale = window.scale_factor();
        self.site_icons.retain(|id, mark| {
            let keep = mark.scale == scale && browser.tab(*id).is_some_and(|tab| {
                tab.nav.generation() == mark.generation && tab.favicon_revision == mark.revision && tab.favicon.is_some()
            });
            if !keep { cx.drop_image(mark.image.clone(), Some(window)); }
            keep
        });
        for id in &browser.strip().active_space().tabs {
            if let Some(tab) = browser.tab(*id)
                && let Some(data) = &tab.favicon
                && !self.site_icons.contains_key(id)
                && let side = (data.len() / 4).isqrt() as u32
                && (1..=68).contains(&side) && data.len() == (side * side * 4) as usize
                && let Some(pixels) = image::RgbaImage::from_raw(side, side, data.clone())
            {
                let icon = RenderImage::new(smallvec::smallvec![image::Frame::new(pixels)]);
                self.site_icons.insert(*id, SiteMark {
                    generation: tab.nav.generation(), image: Arc::new(icon), scale, points: icon_points(data, scale),
                    revision: tab.favicon_revision, backing: icon_backing(data),
                });
            }
        }
        let now = now_ns();
        let animating = self.sidebar.active(now) || self.peek.active(now);
        if animating {
            self.log.frames.frames.push(now);
            window.request_animation_frame();
        }
        let f = self.sidebar.value(now);
        let peek = self.peek.value(now);
        let sidebar_w = layout::SIDEBAR_EXPANDED * f;
        let gutter = layout::GUTTER * f;
        let radius = layout::CARD_RADIUS * f;
        // The page's size: the content area once the sidebar has settled (one size change per
        // gesture). While it moves, the larger of the two sizes, so the page is only ever
        // clipped, never short of its card (no background showing at its edges).
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let target = layout::content_for(vw, vh, self.expanded);
        let (w, h) = if self.sidebar.active(now) {
            let full = layout::content_for(vw, vh, false);
            (target.0.max(full.0), target.1.max(full.1))
        } else {
            target
        };
        if self.engine.resize_for_display(w, h, (scale * 120.0).round() as u32) {
            // resize() stages geometry. A sleeping pump only sends it on its next
            // compositor frame, which can otherwise be a full second later.
            self.kick();
        }
        let surface = self.surface();
        let start = matches!(surface, "start" | "loading" | "error" | "retry");
        let split = self.engine.compositor().split().is_some();
        let mask_all = start && !split;
        if !cx.has_active_drag() {
            self.dragging_tab = None;
        }
        let preview = self.dragging_tab.zip(self.drag_pair)
            .filter(|(id, pair)| self.split_drop_pair(*id) == Some(*pair));
        if preview.is_none() {
            self.drag_pair = None;
            self.split_drop = None;
        }
        let split_drop = preview.map(|(id, pair)| self.render_split_drop(id, pair, gutter, t, cx));
        // The page element's focus is the page's keyboard focus. On macOS with the native
        // view, the view's own first-responder state in the key window is (the engine reads
        // it every refresh); one writer only.
        if !self.native_page() {
            let page_focused = self.owner(window, cx) == Owner::Page;
            self.engine.set_page_focus(page_focused);
        }
        #[cfg(target_os = "macos")]
        if let (Some(nv), Content::View(view)) = (&self.native, self.engine.content()) {
            let hidden = f < 0.5 && peek < 0.01 && !self.settings_open;
            let key = (t.window, radius.to_bits(), hidden, mask_all);
            if self.applied != Some(key) {
                view.set_style(t.window, t.popup_border, radius as f64, mask_all);
                view.set_window_buttons_hidden(hidden);
                nv.set_background(c(t.window), cx);
                self.applied = Some(key);
            }
        }
        let bar_open = self.menu.open || self.address_focus(cx).is_focused(window);
        let menu_open = self.menu.open && (self.commands || !self.suggestions.is_empty() || self.refused.is_some());
        let menu = (menu_open && self.context_anchor.is_none()).then(|| self.render_menu(-45., t, cx));
        let description = self.refused.clone().map(SharedString::from);
        self.address.update(cx, |a, _| {
            a.commands = self.commands;
            a.below = menu;
            a.description = description;
        });
        let sidebar = (sidebar_w > 0.5).then(|| self.render_sidebar(false, t, window, cx));
        let overlay = (!self.expanded && (peek > 0.001 || self.peek.to > 0.0)).then(|| self.render_sidebar(true, t, window, cx));
        // A native engine view is a sibling of the GPUI surface. Detach it while
        // modal so it can neither paint above the dialog nor receive page input.
        let settings = self.settings_open.then(|| self.render_settings(t, vw, vh, cx));
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        let settings = settings.or_else(|| {
            let (id, until, message) = self.reopen_flash.as_ref()?;
            if self.engine.browser().visible() != Some(*id) || now_ns() >= *until { return None; }
            Some(div().id("reopen-status").absolute().top(px(20.)).right(px(24.)).rounded(px(9.)).bg(c(t.popup))
                .border_1().border_color(c(t.popup_border)).shadow_sm().px(px(12.)).py(px(6.))
                .role(Role::Status).text_color(c(t.text)).text_size(px(14.))
                .aria_label(SharedString::from(message.clone()))
                .child(SharedString::from(message.clone())).into_any_element())
        });
        let content = if self.settings_open {
            div().flex_1().rounded(px(radius)).bg(c(t.page)).into_any_element()
        } else {
            self.render_page(t, radius, window, cx).into_any_element()
        };
        // Keep the native view attached for focus and frame acknowledgements. The opaque
        // start/loading surface covers it until a scene for the selected page is confirmed.
        let edge = (!self.settings_open && !self.expanded && !self.sidebar.active(now) && !bar_open).then(|| {
            div()
                .id("sidebar-edge")
                .debug_selector(|| "sidebar-edge".into())
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(layout::EDGE_W))
                .occlude()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    if *hovered {
                        this.peek_hover = true;
                        this.show_peek(cx);
                    }
                }))
        });
        let overlay = overlay.map(|sidebar| {
            // The four-point visual gutter is part of the hover target. Moving the
            // hitbox off the edge would repeatedly dismiss and reopen at x=2.
            let inset = 4.;
            let width = layout::SIDEBAR_EXPANDED + inset;
            let x = -width * (1.0 - peek);
            div()
                .id("sidebar-overlay-frame")
                .absolute()
                .top(px(6.))
                .bottom(px(6.))
                .left(px(x))
                .w(px(width))
                .pl(px(inset))
                .occlude()
                .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.peek_hover = *hovered;
                    if *hovered {
                        this.show_peek(cx);
                    } else {
                        this.hide_peek_soon(window, cx);
                    }
                }))
                .child(div().size_full().rounded(px(12.)).bg(c(t.window))
                    .border_1().border_color(c(t.card_border)).shadow_xl().overflow_hidden().child(sidebar))
        });
        let bar = bar_open.then(|| match self.context_anchor {
            Some(anchor) => self.render_context(anchor, t, window, cx),
            None => self.render_bar(t, window, cx).into_any_element(),
        });
        let welcome = start.then(|| self.render_start(surface, bar_open, t, radius, cx));
        let ((pane_x, pane_y), pane) = self.engine.compositor().focused_pane();
        let reveal = (start && !self.expanded && peek < 0.01).then(|| {
            div().id("show-sidebar").debug_selector(|| "show-sidebar".into())
                .absolute().top(px(18.)).left(px(18.)).role(Role::Button).aria_label("Show sidebar")
                .rounded(px(8.)).h(px(34.)).px(px(10.)).bg(c(t.field)).border_1().border_color(c(t.card_border))
                .hover(|s| s.bg(c(t.hover))).flex().items_center().gap(px(7.)).cursor_pointer()
                .text_color(c(t.sidebar_text)).text_size(px(13.))
                .child(Icon::Sidebar.at(18., c(t.sidebar_text))).child("Show sidebar")
                .child(div().text_color(c(t.dim)).child(if MAC { "⌘B" } else { "Ctrl B" }))
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(&ToggleSidebar, window, cx)))
        });
        div()
            .id("window")
            .role(Role::Application)
            .aria_label("AxioSozo")
            .key_context(if !bar_open && !self.settings_open && self.engine.compositor().text_input_shown()
                .is_none_or(|(mode, _, composing)| mode == native_surface::wire::TextMode::None && !composing)
                { "Shell HistoryKeys" } else { "Shell" })
            .track_focus(&self.root_focus)
            .on_action(cx.listener(Self::focus_address))
            .on_action(cx.listener(Self::browser_actions))
            .on_action(cx.listener(|this, _: &NextRegion, window, cx| this.region(false, window, cx)))
            .on_action(cx.listener(|this, _: &PrevRegion, window, cx| this.region(true, window, cx)))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.step_tab(1, false, window, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| this.step_tab(-1, false, window, cx)))
            .on_action(cx.listener(Self::quit))
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::open_settings))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                // Settings is closed like a tab; then Cmd-W closes tabs again.
                if this.settings_open {
                    this.close_settings(&CloseSettings, window, cx);
                } else if let Some(tab) = this.engine.browser().visible() {
                    this.close_tab(tab, window, cx);
                }
            }))
            .on_action(cx.listener(Self::reload_page))
            .on_action(cx.listener(|this, _: &ZoomIn, _, _| this.zoom_page(PageZoom::In)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, _| this.zoom_page(PageZoom::Out)))
            .on_action(cx.listener(|this, _: &ActualSize, _, _| this.zoom_page(PageZoom::Reset)))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(|this, _: &MoveTabUp, window, cx| this.move_selected(-1, window, cx)))
            .on_action(cx.listener(|this, _: &MoveTabDown, window, cx| this.move_selected(1, window, cx)))
            // Esc while a tab row is dragged, with focus where Esc has no action of its own.
            .capture_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, window, cx| {
                if e.keystroke.key == "escape" && this.cancel_drag(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .relative()
            .flex()
            .bg(c(t.window))
            .text_color(c(t.text))
            .font_family(if cfg!(target_os = "macos") { ".SystemUIFont" } else { "sans-serif" })
            .children(sidebar.map(|s| div().w(px(sidebar_w)).flex_none().h_full().overflow_hidden().child(s)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .relative()
                    .pt(px(gutter))
                    .pr(px(gutter))
                    .pb(px(gutter))
                    .flex()
                    .flex_col()
                    .child(content)
                    .children(welcome.map(|el| div().absolute()
                        .when(!split, |d| d.left_0().right(px(gutter)).top(px(gutter)).bottom(px(gutter)))
                        .when(split, |d| d.left(px(pane_x as f32)).top(px(gutter + pane_y as f32))
                            .w(px(pane.width as f32)).h(px(pane.content().height as f32)).overflow_hidden())
                        .child(el)))
                    .children(split_drop),
            )
            .children(edge)
            .children(overlay)
            .children(bar)
            .children(reveal)
            .when_some(self.zoom_flash.filter(|(id, g, p, until)| now_ns() < *until
                && (!self.expanded || *p == 100) && self.surface() == "page" && !bar_open
                && self.displayed_zoom() == Some((*id, *g, *p))), |el, (_, _, percent, _)| {
                el.child(div().id("zoom-flash").absolute().top(px(20.)).right(px(24.)).rounded(px(9.)).bg(c(t.popup))
                    .border_1().border_color(c(t.popup_border)).shadow_sm().px(px(12.)).py(px(6.))
                    .role(Role::Status).text_color(c(t.text)).text_size(px(14.))
                    .aria_label(SharedString::from(format!("Page zoom {percent}%")))
                    .child(SharedString::from(format!("{percent}%"))))
            })
            .children(settings)
    }
}

impl Focusable for ShellView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

/// The address bar's search choices (Settings > Search): (key, name, template).
const SEARCHES: [(&str, &str, &str); 3] = [
    ("duckduckgo", "DuckDuckGo", "https://duckduckgo.com/?q={query}"),
    ("google", "Google", "https://www.google.com/search?q={query}"),
    ("startpage", "Startpage", "https://www.startpage.com/do/search?q={query}"),
];

/// The system's Reduce motion (macOS; elsewhere off).
fn system_reduce_motion() -> bool {
    #[cfg(target_os = "macos")]
    return crate::content::reduce_motion();
    #[cfg(not(target_os = "macos"))]
    false
}

/// Keep the right end of long ASCII hosts and any non-default port. Never show
/// userinfo or a site-supplied path as the origin. Cmd-L exposes the full URL.
fn pill_text(url: &str, security: Security) -> String {
    if url.is_empty() || url == NEW_TAB_URL { return String::new(); }
    let Ok(u) = url::Url::parse(url) else { return "Unknown origin".into(); };
    if security == Security::Opaque || !matches!(u.scheme(), "http" | "https") { return "Opaque origin".into(); }
    let host = &u[url::Position::BeforeHost..url::Position::AfterPort];
    let prefix = match (u.scheme(), security) {
        ("http", _) => "http://",
        ("https", Security::NotSecure) => "Not secure · ",
        _ => "",
    };
    format!("{prefix}{host}")
}

/// The badge glyph and its spoken name.
fn security_badge(security: Option<Security>, settings: bool) -> (&'static str, &'static str) {
    if settings {
        return ("⚙", "Settings");
    }
    match security {
        Some(Security::Secure) => ("●", "Secure connection"),
        Some(Security::NotSecure) => ("○", "Not secure"),
        Some(Security::Opaque) => ("◌", "Opaque document"),
        _ => ("", ""),
    }
}

type NavAction = fn(&mut ShellView, &mut Context<ShellView>);

/// Back, Forward, Reload: a mouse target and a screen reader's button, not a Tab stop (its
/// keys are the shortcuts), and pressing it moves no focus.
fn nav_button(
    id: &'static str,
    label: &'static str,
    glyph: Icon,
    t: Theme,
    weak: gpui::WeakEntity<ShellView>,
    action: Option<NavAction>,
    cx: &mut Context<ShellView>,
) -> impl IntoElement + use<> {
    // The host owns history bounds. Never reconstruct them from visited URLs.
    let enabled = action.is_some();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(SharedString::from(if enabled { label.to_owned() } else { format!("{label}, unavailable") }))
        .debug_selector(move || format!("nav-{id}"))
        .size(px(icons::TARGET))
        .flex_none()
        .rounded(px(7.))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(16.))
        .text_color(c(t.dim))
        .when(enabled, |el| el.hover(|s| s.bg(c(t.hover)).text_color(c(t.text))))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            // Not a window drag (the row around it is one), and no focus change.
            window.prevent_default();
            cx.stop_propagation();
        })
        .when_some(action, |el, act| el
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                act(this, cx);
            }))
            .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                let _ = weak.update(cx, act);
            }))
        .tooltip(hint(label, t))
        .child(glyph.at(icons::TOOL, c(if enabled { t.sidebar_text } else { t.dim })))
}

struct Hint(&'static str, Theme);
impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().rounded(px(6.)).bg(c(self.1.popup)).text_color(c(self.1.text))
            .border_1().border_color(c(self.1.popup_border)).shadow_sm()
            .px(px(9.)).py(px(5.)).text_size(px(12.)).child(self.0)
    }
}
fn hint(text: &'static str, theme: Theme) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView {
    move |_, cx| cx.new(|_| Hint(text, theme)).into()
}

#[test]
fn compact_origin_never_shows_userinfo_or_path() {
    assert_eq!(pill_text("https://www.example.org:8888/a?q=1", Security::Secure), "www.example.org:8888");
    assert_eq!(pill_text("http://x.test@real.test/path", Security::NotSecure), "http://real.test");
    assert!(pill_text("https://example.test.deceptively-long.site.test/", Security::Secure).ends_with(".site.test"));
    assert_eq!(pill_text("data:text/html,test", Security::Opaque), "Opaque origin");
    assert_eq!(pill_text(NEW_TAB_URL, Security::None), "");
}
