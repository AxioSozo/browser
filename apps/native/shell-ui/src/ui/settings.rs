use super::*;

impl ShellView {
    /// Settings > Engine: the engines this copy runs, the one new tabs open in (saved), the
    /// tab on screen's engine and a way to reopen it in another. Unavailable engines say why
    /// and cannot be chosen; nothing pretends a switch.
    fn render_engine_settings(&mut self, t: Theme, narrow: bool, next: &mut dyn FnMut() -> isize, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let choices = self.engine.engine_choices();
        let mut buttons = Vec::new();
        for e in choices.iter().filter(|e| e.unavailable.is_none()) {
            buttons.push(self.option_button(e.option, e.label, e.default, next(), t, cx).into_any_element());
        }
        let mut notes: Vec<String> = Vec::new();
        if let Some(n) = self.engine.default_note() {
            notes.push(format!("{n}."));
        }
        for e in &choices {
            if let Some(why) = e.unavailable {
                notes.push(format!("{}: {why}.", e.label));
            }
            if e.unavailable.is_none()
                && let Some(f) = self.engine.failure(e.option.trim_start_matches("engine:"))
            {
                notes.push(format!("{} could not open a tab: {f}.", e.label));
            }
        }
        let mut rows = vec![Self::settings_row("Engine for new tabs", (!notes.is_empty()).then(|| notes.join(" ")), t, narrow, buttons)];
        if let Some(active) = self.opts.chromium_store {
            use crate::chromium_store::Store;
            let pending = self.next_store.unwrap_or(active);
            let controls = [("storage:original", Store::Original), ("storage:updated", Store::Updated)]
                .into_iter().map(|(id, mode)| {
                    self.option_button(id, mode.label(), mode == pending, next(), t, cx).into_any_element()
                }).collect();
            let note = format!("Using {} now. Restart to use {}. Updated uses separate site data and needs a new sign-in. Original 749 keeps your previous data.", active.label(), pending.label());
            rows.push(Self::settings_row("Chromium storage after restart", Some(note), t, narrow, controls));
        }
        let reopen: Vec<gpui::AnyElement> = choices
            .iter()
            .filter_map(|e| e.reopen.map(|id| (id, e.label)))
            .map(|(id, label)| {
                let text: &'static str = match label {
                    "WebKit" => "Reopen in WebKit",
                    "Chromium" => "Reopen in Chromium",
                    "Gecko" => "Reopen in Gecko",
                    _ => "Reopen in the other engine",
                };
                self.option_button(id, text, false, next(), t, cx).into_any_element()
            })
            .collect();
        if let Some(current) = self.engine.visible_engine() {
            let note = if reopen.is_empty() {
                format!("This tab uses {current}.")
            } else {
                format!("Using {current}. Reopening transfers only the address. Sign-ins stay separate.")
            };
            rows.push(Self::settings_row("This tab", Some(note), t, narrow, reopen));
        }
        rows
    }

}

/// What a choice does, for the ones whose short label leaves it open (theme, search provider).
fn option_hint(id: &str) -> Option<&'static str> {
    Some(match id {
        "appearance:system" => "Follow the system's light or dark setting",
        "appearance:light" => "Always use the light theme",
        "appearance:dark" => "Always use the dark theme",
        "search:duckduckgo" => "Search with DuckDuckGo",
        "search:google" => "Search with Google",
        "search:startpage" => "Search with Startpage",
        _ => return None,
    })
}

/// Navigation is local to the dialog. Only actual browser preferences are saved.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    General,
    Appearance,
    About,
}

impl Section {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::General => "section:general",
            Self::Appearance => "section:appearance",
            Self::About => "section:about",
        }
    }

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::About => "About",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::General => Icon::General,
            Self::Appearance => Icon::Appearance,
            Self::About => Icon::Info,
        }
    }
}

impl ShellView {
    // All clickable controls share focus handling, including the close button and switches.
    fn control(
        &mut self, id: &'static str, label: &'static str, index: isize, t: Theme, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let handle = self.option_handle(id, cx);
        div().id(id).key_context("SettingsOption").role(Role::Button).aria_label(label)
            .debug_selector(move || format!("option-{id}"))
            .track_focus(&handle.tab_index(index).tab_stop(true)).tab_index(index)
            .flex().items_center().flex_none().rounded(px(7.)).border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|s| s.border_color(c(t.focus)))
            .cursor_pointer()
            .on_action(cx.listener(Self::activate_option))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.option_handle(id, cx), cx);
                this.apply_option(id, window, cx);
            }))
    }

    fn option_button(
        &mut self, id: &'static str, label: &'static str, selected: bool,
        index: isize, t: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let action = id.starts_with("reopen:") || id == "history:clear";
        self.control(id, label, index, t, cx)
            .h(px(30.)).px(px(10.)).gap(px(5.)).text_size(px(12.5))
            .when(!action, |el| el.aria_selected(selected))
            .when(action, |el| el.bg(c(t.field)).border_color(c(t.card_border)))
            .when(selected, |el| el.bg(c(t.selected)).shadow_xs())
            .when(!selected, |el| el.hover(|s| s.bg(c(t.hover))))
            .text_color(c(if selected || action { t.text } else { t.dim }))
            .when_some(Icon::option(id), |el, icon| el.child(
                div().flex_none().rounded(px(4.)).overflow_hidden()
                    .child(icon.at(icons::INLINE, c(if selected { t.text } else { t.dim })))))
            .when_some(option_hint(id), |el, text| el.tooltip(hint(text, t)))
            .child(label)
    }

    fn switch(
        &mut self, id: &'static str, label: &'static str, on: bool, index: isize, t: Theme, cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.control(id, label, index, t, cx).role(Role::Switch)
            .aria_toggled(if on { gpui::Toggled::True } else { gpui::Toggled::False })
            .w(px(42.)).h(px(30.)).justify_center()
            .child(div().w(px(34.)).h(px(20.)).rounded(px(10.)).px(px(3.))
                .flex().items_center().when(on, |el| el.justify_end())
                .bg(rgb(if on { 0x3976ea } else if t.text == DARK.text { 0x44464a } else { 0xb9bec5 }))
                .child(div().size(px(14.)).rounded(px(7.)).bg(rgb(0xffffff)).shadow_xs()))
            .into_any_element()
    }

    fn settings_row(
        title: &'static str, note: Option<String>, t: Theme, narrow: bool, controls: Vec<gpui::AnyElement>,
    ) -> gpui::AnyElement {
        let segmented = controls.len() > 1;
        div().flex().flex_none().px(px(16.)).py(px(14.)).gap(px(12.))
            .when(narrow, |el| el.flex_col())
            .when(!narrow, |el| el.items_center())
            .child(div().flex().flex_col().gap(px(3.)).min_w_0()
                .when(!narrow, |el| el.flex_1())
                .child(div().text_size(px(14.)).font_weight(FontWeight::MEDIUM).child(title))
                .when_some(note, |el, text| el.child(
                    div().id(title).role(Role::Label).aria_label(SharedString::from(text.clone()))
                        .text_size(px(12.5)).line_height(px(17.)).text_color(c(t.dim))
                        .child(SharedString::from(text))
                )))
            .when(!controls.is_empty(), |el| el.child(
                div().flex().flex_none().items_center().flex_wrap().gap(px(2.))
                    .when(segmented, |el| el.bg(c(t.window)).rounded(px(9.)).p(px(2.)))
                    .children(controls)
            ))
            .into_any_element()
    }

    fn group(title: &'static str, t: Theme, rows: Vec<gpui::AnyElement>) -> gpui::AnyElement {
        let mut group = div().flex().flex_col().flex_none().rounded(px(12.))
            .border_1().border_color(c(t.card_border)).bg(c(t.page));
        for (index, row) in rows.into_iter().enumerate() {
            if index != 0 {
                group = group.child(div().h(px(1.)).bg(c(t.card_border)));
            }
            group = group.child(row);
        }
        div().flex().flex_col().flex_none().gap(px(10.))
            .child(div().pl(px(12.)).text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child(title))
            .child(group).into_any_element()
    }

    fn general(&mut self, t: Theme, narrow: bool, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let mut i = 310;
        let mut next = || { i += 1; i };
        let mut search = Vec::new();
        let fixture = self.engine.fixture_search();
        if !fixture {
            for (key, name, _) in SEARCHES {
                let id = match key {
                    "duckduckgo" => "search:duckduckgo",
                    "google" => "search:google",
                    _ => "search:startpage",
                };
                search.push(self.option_button(id, name, self.engine.search_name() == name, next(), t, cx).into_any_element());
            }
        }
        let note = if fixture { "This test uses a local search page." } else { "Used for searches from the address bar." };
        let mut browsing = vec![Self::settings_row("Search engine", Some(note.into()), t, narrow, search)];
        browsing.extend(self.render_engine_settings(t, narrow, &mut next, cx));
        let clear = self.option_button("history:clear", "Clear browsing history", false, next(), t, cx);
        vec![
            Self::group("Browsing", t, browsing),
            Self::group("Privacy", t, vec![Self::settings_row("History",
                Some("Clears address suggestions. Open tabs and site data stay.".into()),
                t, narrow, vec![clear.into_any_element()])]),
        ]
    }

    fn appearance(&mut self, t: Theme, narrow: bool, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let p = self.prefs.clone();
        let theme = [
            ("appearance:system", "System", Appearance::System),
            ("appearance:light", "Light", Appearance::Light),
            ("appearance:dark", "Dark", Appearance::Dark),
        ].into_iter().enumerate().map(|(i, (id, name, mode))| {
            self.option_button(id, name, p.appearance == mode, 311 + i as isize, t, cx).into_any_element()
        }).collect();
        let reduce = self.switch("toggle:motion", "Reduce motion", p.motion == Motion::Reduce, 314, t, cx);
        let motion_note = if system_reduce_motion() {
            "The system already limits animations."
        } else {
            "Skip the sidebar animation."
        };
        let sidebar = self.switch("toggle:sidebar", "Show sidebar", self.expanded, 315, t, cx);
        let close = self.switch("toggle:close", "Show close button over tab icon", p.leading_close, 316, t, cx);
        vec![
            Self::group("Window", t, vec![
                Self::settings_row("Theme", None, t, narrow, theme),
                Self::settings_row("Reduce motion", Some(motion_note.into()), t, false, vec![reduce]),
            ]),
            Self::group("Sidebar", t, vec![
                Self::settings_row("Show sidebar", Some(if MAC { "Press ⌘B to toggle it." } else { "Press Ctrl+B to toggle it." }.into()), t, false, vec![sidebar]),
                Self::settings_row("Close button over tab icon",
                    Some("On hover or keyboard focus, show Close instead of the engine.".into()), t, false, vec![close]),
            ]),
        ]
    }


    pub(super) fn render_settings(
        &mut self, mut t: Theme, vw: f32, vh: f32, cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let dark = t.window == DARK.window;
        if dark {
            t.popup = 0x0b0b0c;
            t.page = 0x121213;
            t.sidebar_panel = 0x161617;
            t.window = 0x202023;
            t.selected = 0x333337;
            t.card_border = 0x27272a;
            t.popup_border = 0x303033;
            t.focus = 0x6da2ff;
        }
        let width = (vw - 48.).clamp(1., 960.);
        let height = (vh - 64.).clamp(1., 544.);
        let compact = width < 670.;
        let narrow = width < 800.;
        let section = self.settings_section;
        let items = [Section::General, Section::Appearance, Section::About]
            .into_iter().enumerate().map(|(i, entry)| {
                let active = section == entry;
                let ink = if active { t.text } else { t.dim };
                self.control(entry.id(), entry.title(), 301 + i as isize, t, cx)
                    .aria_selected(active).h(px(34.)).px(px(10.)).gap(px(9.)).text_size(px(14.))
                    .text_color(c(ink))
                    .when(active, |el| el.bg(c(t.hover)))
                    .when(!active, |el| el.hover(|s| s.bg(c(t.hover)).text_color(c(t.text))))
                    .child(entry.icon().at(17., c(ink)))
                    .when(!compact, |el| el.child(entry.title()))
                    .when(compact, |el| el.justify_center().tooltip(hint(entry.title(), t)))
                    .into_any_element()
            }).collect::<Vec<_>>();
        let rows = match section {
            Section::General => self.general(t, narrow, cx),
            Section::Appearance => self.appearance(t, narrow, cx),
            Section::About => {
                let rows = self.opts.about.iter().map(|(key, value)| {
                    div().flex().flex_none().px(px(16.)).py(px(11.)).gap(px(8.))
                        .when(narrow, |el| el.flex_col())
                        .child(div().w(px(132.)).flex_none().text_size(px(13.)).text_color(c(t.dim))
                            .child(SharedString::from(key.clone())))
                        .child(div().min_w_0().text_size(px(13.)).when(!narrow, |el| el.flex_1())
                            .child(SharedString::from(value.clone())))
                        .into_any_element()
                }).collect();
                vec![Self::group("AxioSozo Native", t, rows)]
            }
        };
        let close = self.control("done", "Close settings", 400, t, cx)
            .size(px(30.)).justify_center().hover(|s| s.bg(c(t.hover)))
            .tooltip(hint("Close settings (Esc)", t)).child(Icon::Close.at(16., c(t.dim)));
        let header = div().flex().flex_none().h(px(52.)).items_center().gap(px(12.))
            .pl(px(21.)).pr(px(12.)).text_size(px(14.)).border_b_1().border_color(c(t.card_border))
            .when(width > 420., |el| el
                .child(div().text_color(c(t.dim)).child("Settings"))
                .child(div().text_color(c(t.dim)).child("/")))
            .child(div().flex_1().font_weight(FontWeight::MEDIUM).child(section.title()))
            .child(close);
        let body = div().id(section.id().trim_start_matches("section:")).flex_1().min_h_0().overflow_y_scroll()
            .child(div().max_w(px(710.)).mx_auto().flex().flex_col().gap(px(26.))
                .px(px(if narrow { 16. } else { 28. })).py(px(26.))
                .when_some(self.notice.clone(), |el, n| el.child(
                    div().id("settings-notice").role(Role::Status).aria_label(SharedString::from(n.clone()))
                        .px(px(12.)).py(px(8.)).rounded(px(8.)).bg(c(t.row_selected))
                        .text_size(px(12.5)).child(SharedString::from(n))))
                .children(rows));
        let dialog = div().id("settings").debug_selector(|| "settings".into())
            .key_context("Settings").role(Role::Dialog).aria_label("Settings")
            .track_focus(&self.settings_focus.clone().tab_index(300).tab_stop(true)).tab_index(300)
            .on_action(cx.listener(Self::close_settings))
            .on_action(cx.listener(Self::focus_next))
            .on_action(cx.listener(Self::focus_prev))
            .w(px(width)).h(px(height)).flex().overflow_hidden().occlude()
            .rounded(px(16.)).border_1().border_color(c(t.popup_border)).shadow_xl()
            .bg(c(t.popup)).text_color(c(t.text))
            .child(div().flex_none().w(px(if compact { 56. } else { 185. }))
                .h_full().flex().flex_col().gap(px(3.)).py(px(12.)).px(px(8.))
                .rounded_l(px(15.)).border_r_1().border_color(c(t.card_border)).bg(c(t.sidebar_panel))
                .children(items))
            .child(div().flex_1().min_w_0().h_full().flex().flex_col().child(header).child(body));
        div().absolute().inset_0().flex().items_center().justify_center()
            .child(div().id("settings-backdrop").debug_selector(|| "settings-backdrop".into())
                .absolute().inset_0().occlude().bg(rgba(if dark { 0x00000088 } else { 0x171b2455 }))
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .on_click(cx.listener(|this, _, window, cx| this.close_settings(&CloseSettings, window, cx))))
            .child(dialog)
            .into_any_element()
    }
}
