//! The Settings dialog's view: a search field and a sidebar of pages beside the selected page.
//! The pages hold the theme and density segments, a family picker and size field for each of
//! the UI, editor and grid fonts, the keymap file with its problems and commands, and the
//! update check. A query replaces the page with every matching setting and command, grouped
//! by page and live. Every settings change goes straight to the settings store.

use std::ops::RangeInclusive;

use dbento_core::Limit;
use gpui_kit::base::actions::{Cancel, Confirm};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState, NumberInput};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Render, Role, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, TestSupportExt as _, Window, div, px, relative,
};

use crate::ai_settings::AiPageContext;
use crate::confirm;
use crate::crash;
use crate::keymap;
use crate::scroll::ScrollArea as _;
use crate::settings::{
    Density, EDITOR_SIZES, FontChoice, GRID_SIZES, Settings, UI_SIZES, results_memory_choices,
    results_memory_label, stream_lifetime_choices, stream_lifetime_label,
};
use crate::settings_index::{
    self, CommandInfo, ENTRIES, Hit, PageHits, SettingEntry, SettingsPage,
};
use crate::settings_store::{self, SettingsStore};
use crate::theme::{self, Appearance};
use crate::ui::{self, Icons, Notice, NoticeKind};
use crate::updates;

mod ai_page;
mod recorder;
use ai_page::AiPage;
use recorder::RowFacts;
pub use recorder::{RecordSlot, Recording};

/// Which of the three fonts a control edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontTarget {
    /// The app's chrome.
    Ui,
    /// The SQL editor.
    Editor,
    /// The result grid.
    Grid,
}

impl FontTarget {
    /// Every target, in the order the dialog lists them.
    pub const ALL: [FontTarget; 3] = [FontTarget::Ui, FontTarget::Editor, FontTarget::Grid];

    /// The id part: "ui", "editor" or "grid".
    pub fn slug(self) -> &'static str {
        match self {
            FontTarget::Ui => "ui",
            FontTarget::Editor => "editor",
            FontTarget::Grid => "grid",
        }
    }

    fn label(self) -> &'static str {
        match self {
            FontTarget::Ui => "UI",
            FontTarget::Editor => "Editor",
            FontTarget::Grid => "Grid",
        }
    }

    fn sizes(self) -> RangeInclusive<u8> {
        match self {
            FontTarget::Ui => UI_SIZES,
            FontTarget::Editor => EDITOR_SIZES,
            FontTarget::Grid => GRID_SIZES,
        }
    }

    fn choice(self, s: &Settings) -> &FontChoice {
        match self {
            FontTarget::Ui => &s.ui_font,
            FontTarget::Editor => &s.editor_font,
            FontTarget::Grid => &s.grid_font,
        }
    }

    fn choice_mut(self, s: &mut Settings) -> &mut FontChoice {
        match self {
            FontTarget::Ui => &mut s.ui_font,
            FontTarget::Editor => &mut s.editor_font,
            FontTarget::Grid => &mut s.grid_font,
        }
    }

    // The key of this font's row in the settings table.
    fn entry_key(self) -> &'static str {
        match self {
            FontTarget::Ui => "ui-font",
            FontTarget::Editor => "editor-font",
            FontTarget::Grid => "grid-font",
        }
    }

    fn id(self, part: &str) -> SharedString {
        format!("settings-{}-{part}", self.slug()).into()
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// The families the app ships, always offered first.
pub const BUNDLED: [&str; 2] = ["Inter", "JetBrains Mono"];

/// BUNDLED first, then `installed` sorted and deduplicated without the bundled names.
pub fn family_list(installed: &[String]) -> Vec<String> {
    let mut rest: Vec<String> = installed
        .iter()
        .filter(|f| !BUNDLED.contains(&f.as_str()))
        .cloned()
        .collect();
    rest.sort();
    rest.dedup();
    BUNDLED
        .iter()
        .map(|f| (*f).to_owned())
        .chain(rest)
        .collect()
}

/// The families containing `query`, ignoring case, in list order; all of them for "".
pub fn filter_families(list: &[String], query: &str) -> Vec<String> {
    let query = query.to_lowercase();
    list.iter()
        .filter(|f| f.to_lowercase().contains(&query))
        .cloned()
        .collect()
}

/// Bundled, or among `installed`.
pub fn is_installed(family: &str, installed: &[String]) -> bool {
    BUNDLED.contains(&family) || installed.iter().any(|f| f == family)
}

/// What the view asks of its host.
#[derive(Debug, Clone)]
pub enum SettingsViewEvent {
    /// The Close button was pressed.
    Close,
}

// The open list shows at most this many matches, so a large font catalogue stays cheap.
const MAX_OPTIONS: usize = 50;
const COMMAND_ID_WIDTH: f32 = 220.;
// Below this window width the sidebar narrows and each row stacks its control under its label.
const NARROW_BELOW: f32 = 720.;
const CONTROL_MAX: f32 = 300.;
// One row of `keymap::commands`: its id, its name and its effective keys.
type Command = (&'static str, &'static str, Vec<SharedString>);

// A whole-number setting offered as a segmented choice: its ids are `settings-<slug>-<n>`,
// with `zero` naming the 0 choice, and `read` and `write` reach the one field it sets.
struct NumberChoice {
    slug: &'static str,
    zero: &'static str,
    read: fn(&Settings) -> u32,
    write: fn(&mut Settings, u32),
    choices: fn(u32) -> Vec<u32>,
    label: fn(u32) -> String,
}

// How long a paused result stays open.
const STREAM_LIFETIME: NumberChoice = NumberChoice {
    slug: "stream-lifetime",
    zero: "never",
    read: |s| s.stream_lifetime_minutes,
    write: |s, n| s.stream_lifetime_minutes = n,
    choices: stream_lifetime_choices,
    label: stream_lifetime_label,
};

// The memory all open results may hold together.
const RESULTS_MEMORY: NumberChoice = NumberChoice {
    slug: "results-memory",
    zero: "off",
    read: |s| s.results_memory_gib,
    write: |s, n| s.results_memory_gib = n,
    choices: results_memory_choices,
    label: results_memory_label,
};

/// The Settings dialog's content, over the installed settings store.
pub struct SettingsView {
    store: Entity<SettingsStore>,
    focus: FocusHandle,
    installed: Vec<String>,
    families: Vec<String>,
    sizes: [Entity<InputState>; 3],
    // The sizes in force at the last echo: a field in use that shows another is being typed in.
    echoed: [u8; 3],
    // What a half-typed text stood for when another window's change left it alone.
    kept: [Option<u8>; 3],
    search: Entity<InputState>,
    query: Entity<InputState>,
    picker: Option<FontTarget>,
    page: SettingsPage,
    nav_focus: FocusHandle,
    nav_scroll: ScrollHandle,
    recording: Option<Recording>,
    recorder_focus: FocusHandle,
    saved: Option<&'static str>,
    ai: AiPage,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsViewEvent> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SettingsView {
    /// Over `settings_store::ensure(Appearance::System, cx)`; lists
    /// `cx.text_system().all_font_names()`.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_ai(None, window, cx)
    }

    /// As [`SettingsView::new`], with the AI page working on `ai`'s workspace when one is open.
    pub fn with_ai(ai: Option<AiPageContext>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = settings_store::ensure(Appearance::System, cx);
        let installed = cx.text_system().all_font_names();
        let current = store.read(cx).get().clone();
        let sizes = FontTarget::ALL.map(|t| {
            // The kit's number field steps by 1 and stops at the target's ends on its own.
            let (size, range) = (t.choice(&current).size, t.sizes());
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(size.to_string())
                    .min(f64::from(*range.start()))
                    .max(f64::from(*range.end()))
            })
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
        let mut subscriptions: Vec<Subscription> = FontTarget::ALL
            .iter()
            .map(|&t| {
                cx.subscribe_in(&sizes[t.index()], window, move |this, _, e, window, cx| {
                    this.size_event(t, e, window, cx)
                })
            })
            .collect();
        subscriptions.push(cx.subscribe(&search, |_, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&query, |this, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.query_changed(cx);
            }
        }));
        subscriptions.push(cx.observe_in(&store, window, |this, _, window, cx| {
            this.echo(window, cx);
            cx.notify();
        }));
        // A manual check's report shows under Check now, so the view follows the updater.
        if let Some(updates) = updates::global(cx) {
            subscriptions.push(cx.observe(&updates, |_, _, cx| cx.notify()));
        }
        let ai = AiPage::new(ai, window, cx);
        subscriptions.extend(ai.subscribe(window, cx));
        let mut view = SettingsView {
            store,
            focus: cx.focus_handle(),
            families: family_list(&installed),
            installed,
            sizes,
            echoed: FontTarget::ALL.map(|t| t.choice(&current).size),
            kept: [None; 3],
            search,
            query,
            picker: None,
            page: SettingsPage::Appearance,
            nav_focus: cx.focus_handle().tab_stop(true),
            nav_scroll: ScrollHandle::new(),
            recording: None,
            recorder_focus: cx.focus_handle(),
            saved: None,
            ai,
            _subscriptions: subscriptions,
        };
        view.ai_load(window, cx);
        view.ai_load_log(cx);
        view
    }

    /// The size field of `target`.
    pub fn size_input(&self, target: FontTarget) -> &Entity<InputState> {
        &self.sizes[target.index()]
    }

    /// The AI page's ceiling field for `limit`; `None` for the timeout, which has no ceiling,
    /// and when no workspace is open.
    pub fn ai_ceiling_input(&self, limit: Limit) -> Option<Entity<InputState>> {
        self.ai.ceiling_input(limit)
    }

    /// The target whose family list is open, if any.
    pub fn open_picker(&self) -> Option<FontTarget> {
        self.picker
    }

    /// The page the sidebar has selected.
    pub fn page(&self) -> SettingsPage {
        self.page
    }

    /// Shows `page` and scrolls its sidebar item into view; an open family list closes with
    /// the page it was on.
    pub fn set_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        self.cancel_recording(cx);
        // The items are the list's direct children in `ALL` order, so the index is the child.
        if let Some(ix) = SettingsPage::ALL.iter().position(|&p| p == page) {
            self.nav_scroll.scroll_to_item(ix);
        }
        if self.page != page {
            self.ai_commit_typed_soon(cx);
            self.page = page;
            self.picker = None;
            cx.notify();
        }
        // The log has no watcher, so choosing the AI page reads it afresh.
        if page == SettingsPage::Ai {
            self.ai_load_log(cx);
        }
    }

    /// The settings search text.
    pub fn query(&self, cx: &App) -> String {
        self.query.read(cx).value().to_string()
    }

    /// Replaces the settings search text; a blank query shows the selected page again.
    pub fn set_query(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.query
            .update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
        // `set_value` emits no change, so the view catches up here.
        self.query_changed(cx);
    }

    /// Moves focus to the settings search field.
    pub fn focus_search(&self, window: &mut Window, cx: &mut App) {
        self.query.update(cx, |s, cx| s.focus(window, cx));
    }

    fn clear_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.query.read(cx).value().is_empty() {
            self.set_query("", window, cx);
        }
    }

    // An open family list stays only while its row is still on screen.
    fn query_changed(&mut self, cx: &mut Context<Self>) {
        self.cancel_recording(cx);
        self.ai_commit_typed_soon(cx);
        if let Some(t) = self.picker {
            let shown = match self.results(&keymap::commands(cx), cx) {
                None => self.page == SettingsPage::Fonts,
                Some(pages) => pages
                    .iter()
                    .flat_map(|p| &p.hits)
                    .any(|h| matches!(h, Hit::Setting(e) if e.key == t.entry_key())),
            };
            if !shown {
                self.picker = None;
            }
        }
        cx.notify();
    }

    // The search over every setting and `commands`, or None while the query is blank.
    fn results(&self, commands: &[Command], cx: &App) -> Option<Vec<PageHits>> {
        let infos: Vec<CommandInfo<'_>> = commands
            .iter()
            .map(|(id, label, keys)| CommandInfo { id, label, keys })
            .collect();
        settings_index::search(&self.query.read(cx).value(), &infos)
    }

    /// Moves focus to the page list, where Up, Down, Home and End switch pages.
    pub fn focus_nav(&self, window: &mut Window, cx: &mut App) {
        self.nav_focus.focus(window, cx);
    }

    // A typed or stepped value applies at once, clamped; Enter and blur then show the
    // clamped value, so a half-typed "1" on the way to "15" is never rewritten.
    fn size_event(
        &mut self,
        t: FontTarget,
        e: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match e {
            InputEvent::Change => {
                let typed = self.typed_size(t, cx);
                let input = self.sizes[t.index()].read(cx).focus_handle(cx);
                let in_use = input.is_focused(window) && window.is_window_active();
                // Leaving a field clamps its text, which is no new choice over another window's.
                if self.kept[t.index()]
                    .take()
                    .is_some_and(|k| typed == Some(k) && !in_use)
                {
                    return;
                }
                let Some(size) = typed else {
                    return;
                };
                if size != t.choice(self.store.read(cx).get()).size {
                    self.store
                        .update(cx, |s, cx| s.change(cx, |v| t.choice_mut(v).size = size));
                }
            }
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                self.kept[t.index()] = None;
                self.show_stored(t, window, cx);
            }
            _ => {}
        }
    }

    fn typed_size(&self, t: FontTarget, cx: &App) -> Option<u8> {
        let range = t.sizes();
        let typed = self.sizes[t.index()]
            .read(cx)
            .value()
            .trim()
            .parse::<u8>()
            .ok()?;
        Some(typed.clamp(*range.start(), *range.end()))
    }

    fn show_stored(&self, t: FontTarget, window: &mut Window, cx: &mut App) {
        let stored = t.choice(self.store.read(cx).get()).size.to_string();
        if *self.sizes[t.index()].read(cx).value() != *stored {
            self.sizes[t.index()].update(cx, |s, cx| s.set_value(stored, window, cx));
        }
    }

    // A change from elsewhere (reset, another window) reaches a field only where the typed
    // value would not already clamp to it; `set_value` emits no change, so this cannot loop.
    // Another window's change leaves alone what is being typed.
    fn echo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let elsewhere = self.store.read(cx).changed_elsewhere();
        for t in FontTarget::ALL {
            let stored = t.choice(self.store.read(cx).get()).size;
            let shown = std::mem::replace(&mut self.echoed[t.index()], stored);
            let input = self.sizes[t.index()].read(cx);
            let typing =
                input.focus_handle(cx).is_focused(window) && *input.value() != *shown.to_string();
            let typed = self.typed_size(t, cx);
            if typed == Some(stored) {
                continue;
            }
            if elsewhere && typing {
                self.kept[t.index()] = typed;
            } else {
                self.show_stored(t, window, cx);
            }
        }
    }

    fn toggle_picker(&mut self, t: FontTarget, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker == Some(t) {
            self.close_picker(window, cx);
        } else {
            self.picker = Some(t);
            self.search.update(cx, |s, cx| {
                s.set_value("", window, cx);
                s.focus(window, cx);
            });
        }
        cx.notify();
    }

    // The search box leaves the tree with the list, so focus comes back to the view and
    // Escape still reaches the dialog.
    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn pick(&mut self, t: FontTarget, family: String, window: &mut Window, cx: &mut Context<Self>) {
        self.close_picker(window, cx);
        self.store.update(cx, |s, cx| {
            s.change(cx, |v| t.choice_mut(v).family = family)
        });
        cx.notify();
    }

    // Every setting is drawn by this one builder: its name and description on the left, the
    // control right-aligned in at most CONTROL_MAX; a narrow window stacks the two.
    fn row(entry: &SettingEntry, control: impl IntoElement, narrow: bool, cx: &App) -> AnyElement {
        Self::row_with(entry, control, None, narrow, cx)
    }

    // As `row`, with `below` drawn full width under the label and control, inside the row's
    // group and above its border, so sub-lines belong to their setting.
    fn row_with(
        entry: &SettingEntry,
        control: impl IntoElement,
        below: Option<AnyElement>,
        narrow: bool,
        cx: &App,
    ) -> AnyElement {
        let text = v_flex()
            .gap_0p5()
            .min_w_0()
            .child(div().text_size(px(13.)).child(entry.label))
            .child(
                div()
                    .text_xs()
                    .text_color(theme::dim(cx))
                    .child(entry.description),
            );
        let line = if narrow {
            v_flex()
                .gap_2()
                .child(text)
                .child(h_flex().w_full().min_w_0().child(control))
        } else {
            h_flex().gap_4().child(text.flex_1()).child(
                // Half the row at most, so a narrow dialog still leaves the label room.
                h_flex()
                    .flex_none()
                    .min_w_0()
                    .w(relative(0.5))
                    .max_w(px(CONTROL_MAX))
                    .justify_end()
                    .child(control),
            )
        };
        div()
            .id(SharedString::from(format!("settings-row-{}", entry.key)))
            .role(Role::Group)
            .aria_label(entry.label)
            .test_support()
            .flex()
            .flex_col()
            .justify_center()
            .min_h(px(48.))
            .py(px(10.))
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.6))
            .child(line)
            .children(below)
            .into_any_element()
    }

    // The row for `entry` with its control; a font row's open family list sits under it.
    fn setting_row(
        &self,
        entry: &SettingEntry,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(t) = FontTarget::ALL
            .into_iter()
            .find(|t| t.entry_key() == entry.key)
        {
            let row = Self::row(entry, self.font_line(t, cx), narrow, cx);
            if self.picker != Some(t) {
                return row;
            }
            return v_flex()
                .child(row)
                .child(self.picker_list(t, cx))
                .into_any_element();
        }
        let control = match entry.key {
            "theme" => self.theme_control(window, cx).into_any_element(),
            "density" => self.density_control(window, cx).into_any_element(),
            "color-backgrounds" => self.color_backgrounds_control(cx),
            "keymap-file" => self.keymap_file_control(cx),
            "keymap-problems" => Self::keymap_problems_control(cx),
            "load-on-scroll" => self.load_on_scroll_control(cx),
            "column-filters" => self.column_filters_control(cx),
            "stream-lifetime" => self.number_choice_control(&STREAM_LIFETIME, window, cx),
            "results-memory" => self.number_choice_control(&RESULTS_MEMORY, window, cx),
            "check-updates" => self.check_updates_control(cx),
            "check-now" => Self::check_now_control(cx),
            "crash-reports" => self.crash_reports_control(cx),
            key if key.starts_with("ai-") => return self.ai_row(entry, narrow, cx),
            _ => div().into_any_element(),
        };
        Self::row(entry, control, narrow, cx)
    }

    fn theme_control(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.clone();
        let current = self.store.read(cx).get().appearance;
        ui::segmented_ids(
            "settings-theme",
            &[
                ("settings-theme-system", "System"),
                ("settings-theme-dark", "Dark"),
                ("settings-theme-light", "Light"),
            ],
            current as usize,
            move |ix, _, cx| {
                let to = [Appearance::System, Appearance::Dark, Appearance::Light][*ix];
                store.update(cx, |s, cx| s.change(cx, |v| v.appearance = to));
            },
            window,
            cx,
        )
    }

    fn density_control(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.clone();
        let current = self.store.read(cx).get().density;
        ui::segmented_ids(
            "settings-density",
            &[
                ("settings-density-default", "Default"),
                ("settings-density-compact", "Compact"),
            ],
            usize::from(current == Density::Compact),
            move |ix, _, cx| {
                let to = [Density::Default, Density::Compact][*ix];
                store.update(cx, |s, cx| s.change(cx, |v| v.density = to));
            },
            window,
            cx,
        )
    }

    // The switch for the tint behind coloured folders' and connections' rows.
    fn color_backgrounds_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.clone();
        Checkbox::new("settings-color-backgrounds")
            .accessibility_label("Folder and connection backgrounds")
            .checked(self.store.read(cx).get().color_backgrounds)
            .on_click(move |checked: &bool, _, cx| {
                let on = *checked;
                store.update(cx, |s, cx| s.change(cx, |v| v.color_backgrounds = on));
            })
            .into_any_element()
    }

    fn font_line(&self, t: FontTarget, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (border, radius, fill) = (theme.border, theme.radius, theme::editor_fill(cx));
        let family = t.choice(self.store.read(cx).get()).family.clone();
        let open = self.picker == Some(t);
        let trigger = h_flex()
            .id(t.id("font-family"))
            .role(Role::ComboBox)
            .aria_label(SharedString::from(format!(
                "{} font family: {family}",
                t.label()
            )))
            .aria_expanded(open)
            .test_support()
            .flex_1()
            .min_w_0()
            .h(px(32.))
            .px_2()
            .gap_2()
            .border_1()
            .border_color(border)
            .rounded(radius)
            .bg(fill)
            .cursor_pointer()
            .child(div().flex_1().min_w_0().truncate().child(family.clone()))
            .child(ui::icon(Icons::ChevronDown, px(12.), theme::dim(cx)))
            .on_click(cx.listener(move |this, _, window, cx| this.toggle_picker(t, window, cx)));
        let size = h_flex()
            .id(t.id("font-size"))
            .role(Role::Group)
            .aria_label(SharedString::from(format!("{} font size", t.label())))
            .test_support()
            // A single-line field passes Enter on as the dialog's Confirm; the size field
            // keeps it, so Enter commits the clamped value and the dialog stays open.
            .on_action(
                cx.listener(move |this, _: &Confirm, window, cx| this.show_stored(t, window, cx)),
            )
            .flex_none()
            .w(px(112.))
            .child(
                NumberInput::new(&self.sizes[t.index()])
                    .accessibility_label(format!("{} font size", t.label()))
                    .small()
                    .h(px(32.))
                    .border_color(border)
                    .rounded(radius)
                    .bg(fill),
            );
        let missing = (!is_installed(&family, &self.installed)).then(|| {
            div()
                .id(SharedString::from(format!(
                    "settings-font-not-installed-{}",
                    t.slug()
                )))
                .role(Role::Label)
                .aria_label("not installed")
                .test_support()
                .flex_none()
                .text_xs()
                .text_color(cx.theme().warning)
                .child("not installed")
        });
        h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(trigger)
            .children(missing)
            .child(size)
            .into_any_element()
    }

    // The open list sits under its trigger: a search field, then the matching families.
    // Escape there closes only the list; the dialog's own Cancel never sees it.
    fn picker_list(&self, t: FontTarget, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (border, bg, hover, radius) =
            (theme.border, theme.popover, theme.list_hover, theme.radius);
        let query = self.search.read(cx).value();
        let rows = filter_families(&self.families, &query)
            .into_iter()
            .take(MAX_OPTIONS)
            .enumerate()
            .map(|(n, family)| {
                div()
                    .id(t.id(&format!("font-option-{n}")))
                    .role(Role::ListBoxOption)
                    .aria_label(SharedString::from(family.clone()))
                    .test_support()
                    // Truncation clips the row, which drops its content floor; without this
                    // the capped list squeezes every row to fit instead of scrolling.
                    .flex_shrink_0()
                    .h(px(22.))
                    .px_2()
                    .flex()
                    .items_center()
                    .truncate()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(family.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick(t, family.clone(), window, cx)
                    }))
            });
        let search = div()
            .id(t.id("font-search"))
            .role(Role::SearchInput)
            .aria_label(SharedString::from(format!(
                "Search {} font families",
                t.label()
            )))
            .test_support()
            .child(
                Input::new(&self.search)
                    .small()
                    .min_h(px(28.))
                    .bg(theme::editor_fill(cx)),
            );
        div()
            .pb_2()
            .key_context("SettingsFontPicker")
            // The field's own Escape closes the list too, so it works outside a dialog as well.
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.close_picker(window, cx)))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| this.close_picker(window, cx)))
            .child(
                v_flex()
                    .p_1()
                    .gap_1()
                    .border_1()
                    .border_color(border)
                    .rounded(radius)
                    .bg(bg)
                    .child(search)
                    .child(
                        v_flex()
                            .id(t.id("font-list"))
                            .role(Role::ListBox)
                            .aria_label(SharedString::from(format!("{} font families", t.label())))
                            .test_support()
                            .max_h(px(220.))
                            .children(rows)
                            .scrolls(ScrollbarAxis::Vertical),
                    ),
            )
            .into_any_element()
    }

    // The keymap file is edited outside the app: its path with a copy button, then the buttons
    // that open and reload it.
    fn keymap_file_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let path = keymap::keymap_path(cx);
        let mono = cx.theme().mono_font_family.clone();
        let shown: SharedString = match &path {
            Some(p) => p.to_string_lossy().into_owned().into(),
            None => "not saved: no config folder".into(),
        };
        // A long path drops its head so the file name stays in view; the tooltip and the
        // copy button give the whole path.
        let tip = shown.clone();
        let file = div()
            .id("settings-keymap-path")
            .role(Role::Label)
            .aria_label(shown.clone())
            .test_support()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis_start()
            .when(path.is_some(), |d| {
                // The app's own tooltips hide under a dialog, so this one is the kit's.
                d.font_family(mono.clone()).tooltip(move |window, cx| {
                    let tip = tip.clone();
                    Tooltip::element(move |_, _| {
                        div()
                            .id("settings-keymap-path-tip")
                            .test_support()
                            .max_w(px(344.))
                            .child(tip.clone())
                    })
                    .max_w(px(360.))
                    .build(window, cx)
                })
            })
            .when(path.is_none(), |d| d.text_color(theme::dim(cx)))
            .child(shown.clone());
        let copy = path.is_some().then(|| {
            ui::accessibility_id(Button::new("settings-keymap-copy"), "settings-keymap-copy")
                .ghost()
                .xsmall()
                .icon(Icons::Copy)
                .tooltip("Copy path")
                .accessibility_label("Copy path")
                .tab_stop(false)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(shown.to_string()))
                })
        });
        let file = h_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .justify_end()
            .child(file)
            .children(copy);
        let buttons = h_flex()
            .gap_2()
            .justify_end()
            .child(
                ui::secondary(Button::new("settings-keymap-open"))
                    .h(px(32.))
                    .label("Open keymap file")
                    .disabled(path.is_none())
                    .on_click(cx.listener(|_, _, window, cx| Self::open_keymap(window, cx))),
            )
            .child(
                ui::secondary(Button::new("settings-keymap-reload"))
                    .h(px(32.))
                    .label("Reload keymap")
                    .disabled(path.is_none())
                    .on_click(cx.listener(|_, _, window, cx| {
                        let notice = keymap::reload(cx).notice();
                        ui::notice(window, cx, notice);
                        cx.notify();
                    })),
            );
        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_end()
            .child(file)
            .child(buttons)
            .into_any_element()
    }

    // What was wrong with the keymap file when it was last read, or that nothing was.
    fn keymap_problems_control(cx: &App) -> AnyElement {
        let warning = cx.theme().warning;
        let problems = keymap::problems(cx);
        let status = if problems.is_empty() {
            vec![
                div()
                    .id("settings-keymap-ok")
                    .role(Role::Label)
                    .aria_label("No problems")
                    .test_support()
                    .text_color(theme::dim(cx))
                    .child("No problems")
                    .into_any_element(),
            ]
        } else {
            problems
                .iter()
                .enumerate()
                .map(|(n, p)| {
                    let text = SharedString::from(p.message());
                    div()
                        .id(SharedString::from(format!("settings-keymap-problem-{n}")))
                        .role(Role::Label)
                        .aria_label(text.clone())
                        .test_support()
                        .text_color(warning)
                        .child(text)
                        .into_any_element()
                })
                .collect()
        };
        v_flex()
            .gap_1()
            .items_end()
            .children(status)
            .into_any_element()
    }

    // Every command id with its keys and their recorder, under a subheading and a note that
    // the OS may take a key before the app ever sees it.
    fn command_rows(&self, narrow: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let os_hint =
            "Some keys are taken by the system or window manager before Dbento sees them.";
        let mut rows = vec![
            ui::section_label("Commands", cx)
                .pt_4()
                .pb_1()
                .into_any_element(),
            div()
                .id("settings-keymap-os-hint")
                .role(Role::Label)
                .aria_label(os_hint)
                .test_support()
                .pb_1()
                .text_xs()
                .text_color(theme::dim(cx))
                .child(os_hint)
                .into_any_element(),
        ];
        let facts = RowFacts::gather(cx);
        for (n, (id, label, keys)) in keymap::commands(cx).iter().enumerate() {
            rows.push(self.command_row(n, id, label, keys, &facts, narrow, cx));
        }
        rows
    }

    // Command `n` of `keymap::commands`: its id, its name and its keys, with any recorder hint
    // on a full-width line underneath. A narrow window puts the keys under the name.
    #[allow(clippy::too_many_arguments)]
    fn command_row(
        &self,
        n: usize,
        id: &'static str,
        label: &str,
        keys: &[SharedString],
        facts: &RowFacts,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let said = if keys.is_empty() {
            format!("{id}: unbound")
        } else {
            format!("{id}: {}", keys.join(", "))
        };
        let name = div()
            .w(px(COMMAND_ID_WIDTH))
            .flex_none()
            .truncate()
            .font_family(mono)
            .child(id.to_owned());
        let label = div()
            .id(SharedString::from(format!(
                "settings-keymap-command-{n}-label"
            )))
            .test_support()
            .flex_grow(1.)
            .flex_shrink_0()
            .whitespace_nowrap()
            .text_color(theme::dim(cx))
            .child(label.to_owned());
        let area = self.keys_area(
            id,
            keys,
            format!("settings-keymap-command-{n}-unbound").into(),
            facts,
            cx,
        );
        // The label never shrinks; an id with several chords wraps them onto further lines
        // instead of squeezing the label.
        let head = if narrow {
            v_flex()
                .gap_1()
                .child(h_flex().gap_3().child(name).child(label))
                .child(h_flex().w_full().justify_end().child(area.keys))
        } else {
            h_flex()
                .min_h(px(24.))
                .gap_3()
                .child(name)
                .child(label)
                .child(area.keys)
        };
        v_flex()
            .id(SharedString::from(format!("settings-keymap-command-{n}")))
            .role(Role::Label)
            .aria_label(SharedString::from(said))
            .test_support()
            .w_full()
            .min_h(px(24.))
            .gap_1()
            .when(narrow, |d| d.py_1())
            .child(head)
            .children(area.note)
            .into_any_element()
    }

    // The switch for loading more rows when a grid is scrolled to its end.
    fn load_on_scroll_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.clone();
        Checkbox::new("settings-load-on-scroll")
            .accessibility_label("Load rows on scroll")
            .checked(self.store.read(cx).get().load_on_scroll)
            .on_click(move |checked: &bool, _, cx| {
                let on = *checked;
                store.update(cx, |s, cx| s.change(cx, |v| v.load_on_scroll = on));
            })
            .into_any_element()
    }

    // The switch for the filter row under a table's column names.
    fn column_filters_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.clone();
        Checkbox::new("settings-column-filters")
            .accessibility_label("Filter row")
            .checked(self.store.read(cx).get().column_filters)
            .on_click(move |checked: &bool, _, cx| {
                let on = *checked;
                store.update(cx, |s, cx| s.change(cx, |v| v.column_filters = on));
            })
            .into_any_element()
    }

    // One whole-number setting as a segmented choice; a hand-edited value shows as its own
    // choice until another is picked.
    fn number_choice_control(
        &self,
        spec: &NumberChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = self.store.clone();
        let current = (spec.read)(self.store.read(cx).get());
        let choices = (spec.choices)(current);
        let (slug, zero, label) = (spec.slug, spec.zero, spec.label);
        let options = choices
            .iter()
            .map(|&n| {
                let id = match n {
                    0 => SharedString::from(format!("settings-{slug}-{zero}")),
                    n => SharedString::from(format!("settings-{slug}-{n}")),
                };
                (ElementId::from(id), SharedString::from(label(n)))
            })
            .collect();
        let selected = choices.iter().position(|&n| n == current).unwrap_or(0);
        let write = spec.write;
        ui::segmented_owned(
            SharedString::from(format!("settings-{slug}")),
            options,
            selected,
            move |ix, _, cx| {
                let to = choices[*ix];
                store.update(cx, |s, cx| s.change(cx, |v| write(v, to)));
            },
            window,
            cx,
        )
        .into_any_element()
    }

    // The automatic check's switch; the row beside it names what it does.
    fn check_updates_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.clone();
        Checkbox::new("settings-check-updates")
            .accessibility_label("Check for updates")
            .checked(self.store.read(cx).get().check_for_updates)
            .on_click(move |checked: &bool, _, cx| {
                let on = *checked;
                store.update(cx, |s, cx| s.change(cx, |v| v.check_for_updates = on));
            })
            .into_any_element()
    }

    // The hook is told first, before any of the save. That starts at once, in the background, since
    // a crash inside the save delay would lose the choice.
    fn crash_reports_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.clone();
        Checkbox::new("settings-crash-reports")
            .accessibility_label("Crash reports")
            .checked(self.store.read(cx).get().crash_reports)
            .on_click(move |checked: &bool, _, cx| {
                let on = *checked;
                crash::set_enabled(on);
                store.update(cx, |s, cx| {
                    s.change(cx, |v| v.crash_reports = on);
                    s.flush(cx);
                });
            })
            .into_any_element()
    }

    // A manual check and the last manual check's report.
    fn check_now_control(cx: &App) -> AnyElement {
        let check_now = ui::secondary(Button::new("settings-check-now"))
            .h(px(32.))
            .flex_none()
            .label("Check now")
            .on_click(|_, _, cx| updates::check_now(cx));
        let report = updates::global(cx)
            .and_then(|u| u.read(cx).last_report().map(updates::report_text))
            .map(|says| {
                div()
                    .id("settings-update-status")
                    .flex_1()
                    .min_w_0()
                    .role(Role::Label)
                    .aria_label(says.clone())
                    .test_support()
                    .text_sm()
                    .text_color(theme::dim(cx))
                    .child(says)
            });
        // A long failure wraps beside the button instead of running past the dialog.
        h_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(check_now)
            .children(report)
            .into_any_element()
    }

    // Opening never blocks the dialog: a failure (no folder, a write error) is a toast naming
    // the file.
    fn open_keymap(window: &mut Window, cx: &mut App) {
        if let Err(e) = keymap::open_keymap_file(cx) {
            let name = keymap::keymap_path(cx)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "keymap.json".into());
            ui::notice(
                window,
                cx,
                Notice {
                    text: format!("{name} could not be opened: {e}"),
                    kind: NoticeKind::Warning,
                },
            );
        }
    }
}

impl SettingsView {
    // The search field over the page list. The list is one tab stop: Up, Down, Home and End
    // move the selection without wrapping, a click selects and focuses it, and either ends a
    // search. While searching, each page shows its match count or dims when it has none.
    fn sidebar(
        &self,
        narrow: bool,
        results: Option<&[PageHits]>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (active, accent, hover, radius) = (
            theme.list_active,
            theme.primary,
            theme.list_hover,
            theme.radius,
        );
        let selected = SettingsPage::ALL
            .iter()
            .position(|&p| p == self.page)
            .unwrap_or(0);
        let searching = results.is_some();
        // Like a segmented control, the list's ring is the selected page's 1 px edge, shown
        // only after keyboard use; every item carries a clear edge so nothing shifts.
        let ring = ui::shows_focus_ring(
            self.nav_focus.is_focused(window),
            window.last_input_was_keyboard(),
        )
        .then_some(cx.theme().ring);
        let items = SettingsPage::ALL.into_iter().map(|page| {
            let on = page == self.page;
            let hits = results
                .and_then(|r| r.iter().find(|p| p.page == page))
                .map_or(0, |p| p.hits.len());
            let count = (hits > 0).then(|| {
                let n = SharedString::from(hits.to_string());
                div()
                    .id(SharedString::from(format!(
                        "settings-nav-{}-count",
                        page.slug()
                    )))
                    .role(Role::Label)
                    .aria_label(n.clone())
                    .test_support()
                    .flex_none()
                    .text_xs()
                    .text_color(theme::dim(cx))
                    .child(n)
            });
            let highlighted = on && !searching;
            h_flex()
                .id(SharedString::from(format!("settings-nav-{}", page.slug())))
                .role(Role::Tab)
                .aria_label(page.title())
                .aria_selected(on)
                .test_support()
                .relative()
                .flex_none()
                .h(px(28.))
                .px_2()
                .gap_2()
                .rounded(radius)
                .border_1()
                .border_color(
                    ring.filter(|_| on)
                        .unwrap_or_else(gpui_kit::transparent_black),
                )
                .cursor_pointer()
                .text_color(if highlighted {
                    cx.theme().foreground
                } else {
                    cx.theme().muted_foreground
                })
                .when(searching && hits == 0, |item| item.opacity(0.45))
                .when(highlighted, |item| {
                    item.bg(active).child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(6.))
                            .bottom(px(6.))
                            .w(px(2.))
                            .rounded(px(1.))
                            .bg(accent),
                    )
                })
                .when(!highlighted, |item| item.hover(move |s| s.bg(hover)))
                .child(ui::icon(page.icon(), px(14.), theme::dim(cx)).flex_none())
                .child(div().flex_1().min_w_0().truncate().child(page.title()))
                .children(count)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.nav_focus.focus(window, cx);
                    this.clear_query(window, cx);
                    this.set_page(page, cx);
                }))
        });
        let len = SettingsPage::ALL.len();
        let nav = v_flex()
            .id("settings-nav")
            .role(Role::TabList)
            .aria_label("Settings pages")
            .test_support()
            .track_focus(&self.nav_focus)
            .flex_1()
            .min_h_0()
            .gap_0p5()
            .rounded(radius)
            .on_key_down(cx.listener(move |this, e: &KeyDownEvent, window, cx| {
                let Some(to) = ui::grid_step(e.keystroke.key.as_str(), selected, len, 1) else {
                    return;
                };
                cx.stop_propagation();
                this.clear_query(window, cx);
                if let Some(&page) = SettingsPage::ALL.get(to) {
                    this.set_page(page, cx);
                }
            }))
            .children(items)
            .scrolls_with(ScrollbarAxis::Vertical, &self.nav_scroll);
        v_flex()
            .id("settings-sidebar")
            .test_support()
            .flex_none()
            .w(px(if narrow { 148. } else { 184. }))
            .min_h_0()
            .p(px(8.))
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(self.search_field(cx))
            .child(nav)
            .into_any_element()
    }

    // A 28 px field with a magnifier, and a clear button once it holds text. Escape clears
    // a query and goes no further; with nothing to clear it reaches the dialog. Enter does
    // nothing here, so it never confirms the dialog.
    fn search_field(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let clear = (!self.query.read(cx).value().is_empty()).then(|| {
            ui::accessibility_id(
                Button::new("settings-search-clear"),
                "settings-search-clear",
            )
            .ghost()
            .xsmall()
            .child(ui::icon(Icons::X, px(12.), muted))
            .tooltip("Clear search")
            .accessibility_label("Clear search")
            .tab_stop(false)
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_query(window, cx);
                this.focus_search(window, cx);
            }))
        });
        div()
            .id("settings-search")
            .role(Role::SearchInput)
            .aria_label("Search settings")
            .test_support()
            .flex_none()
            .pb_2()
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                if this.query.read(cx).value().is_empty() {
                    cx.propagate();
                    return;
                }
                this.clear_query(window, cx);
            }))
            .on_action(cx.listener(|_, _: &Confirm, _, _| {}))
            .child(
                Input::new(&self.query)
                    .xsmall()
                    .min_h(px(28.))
                    .px_2()
                    .bg(theme::editor_fill(cx))
                    .prefix(ui::icon(Icons::Search, px(14.), muted))
                    .when_some(clear, |input, clear| input.suffix(clear)),
            )
            .into_any_element()
    }

    // Search results in place of the page: one group per page with matches, each row drawn
    // by the page's own builders, or a note that nothing matched.
    fn results_view(
        &self,
        results: &[PageHits],
        commands: &[Command],
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let groups: Vec<&PageHits> = results.iter().filter(|p| !p.hits.is_empty()).collect();
        if groups.is_empty() {
            let says = SharedString::from(format!(
                "No settings match '{}'",
                self.query.read(cx).value().trim()
            ));
            return v_flex()
                .id("settings-search-empty")
                .role(Role::Label)
                .aria_label(says.clone())
                .test_support()
                .items_center()
                .gap_3()
                .pt(px(48.))
                .child(div().text_color(theme::dim(cx)).child(says))
                .child(
                    ui::secondary(Button::new("settings-search-empty-clear"))
                        .h(px(32.))
                        .label("Clear search")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_query(window, cx);
                        })),
                )
                .into_any_element();
        }
        let facts = RowFacts::gather(cx);
        let sections: Vec<AnyElement> = groups
            .into_iter()
            .map(|group| {
                let rows: Vec<AnyElement> = group
                    .hits
                    .iter()
                    .filter_map(|hit| match *hit {
                        Hit::Setting(e) => Some(self.setting_row(e, narrow, window, cx)),
                        Hit::Command(n) => commands.get(n).map(|(id, label, keys)| {
                            self.command_row(n, id, label, keys, &facts, narrow, cx)
                        }),
                    })
                    .collect();
                v_flex()
                    .id(SharedString::from(format!(
                        "settings-page-{}",
                        group.page.slug()
                    )))
                    .role(Role::Group)
                    .aria_label(group.page.title())
                    .test_support()
                    .child(ui::section_label(group.page.title(), cx).pb_1())
                    .children(rows)
                    .into_any_element()
            })
            .collect();
        v_flex().gap(px(20.)).children(sections).into_any_element()
    }

    // The selected page: its title and description, then its rows in table order.
    fn page_view(&self, narrow: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let page = self.page;
        let header = v_flex()
            .gap_1()
            .pb_2()
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(page.title()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme::dim(cx))
                    .child(page.description()),
            );
        let mut rows: Vec<AnyElement> = ENTRIES
            .iter()
            .filter(|e| e.page == page)
            .map(|e| self.setting_row(e, narrow, window, cx))
            .collect();
        if page == SettingsPage::Keyboard {
            rows.extend(self.command_rows(narrow, cx));
        }
        if page == SettingsPage::Ai {
            rows.splice(0..0, self.ai_page_note(cx));
        }
        v_flex()
            .id(SharedString::from(format!("settings-page-{}", page.slug())))
            .role(Role::TabPanel)
            .aria_label(page.title())
            .test_support()
            .gap(px(16.))
            .child(header)
            .child(v_flex().children(rows))
            .into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let narrow = f32::from(window.viewport_size().width) < NARROW_BELOW;
        let not_saved = self.store.read(cx).not_saved().map(|says| {
            div()
                .id("settings-not-saved")
                .role(Role::Label)
                .aria_label(says)
                .test_support()
                .pt_3()
                .text_sm()
                .text_color(theme::dim(cx))
                .child(says)
        });
        let commands = keymap::commands(cx);
        let results = self.results(&commands, cx);
        let sidebar = self.sidebar(narrow, results.as_deref(), window, cx);
        let page = match &results {
            Some(r) => self.results_view(r, &commands, narrow, window, cx),
            None => self.page_view(narrow, window, cx),
        };
        let footer = confirm::footer(cx)
            .child(
                ui::secondary(Button::new("settings-reset"))
                    .h(px(32.))
                    .label("Reset to defaults")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| s.reset(cx));
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("settings-close")
                    .h(px(32.))
                    .primary()
                    .label("Close")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.cancel_recording(cx);
                        this.ai_commit_typed(window, cx);
                        cx.emit(SettingsViewEvent::Close);
                    })),
            );
        v_flex()
            .id("settings-dialog")
            .role(Role::Dialog)
            .aria_label("Settings")
            .test_support()
            .key_context("SettingsView")
            // Escape takes a typed limit back before the dialog closes on it; every other way out
            // saves it.
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                this.ai_take_back(window, cx);
                cx.propagate();
            }))
            .track_focus(&self.focus)
            .size_full()
            .flex_1()
            .min_h_0()
            .text_sm()
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(sidebar)
                    .child(
                        v_flex()
                            .id("settings-body")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .px(px(24.))
                            .pt_4()
                            .pb_4()
                            .child(page)
                            .children(not_saved)
                            .scrolls(ScrollbarAxis::Vertical),
                    ),
            )
            .child(footer)
    }
}
