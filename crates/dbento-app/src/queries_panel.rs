//! The Saved queries panel: the workspace's query files under the connection their folder
//! names, narrowed by a filter, each opened by a click and never run.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dbento_core::{SavedQuery, UnreadFolder, Workspace};
use gpui_kit::base::ObservedElement;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Escape, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Div, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement, Render, Role,
    ScrollStrategy, SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription, Task,
    TestSupportExt, UniformListScrollHandle, Window, div, uniform_list,
};

use crate::keymap::{SaveQuery, all_keys_for, plus_keys};
use crate::row_color::{Tag, tag_dot};
use crate::scroll::scroll_list;
use crate::settings::active_metrics;
use crate::{theme, ui};

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// The connection the files below it belong to.
    Group {
        /// The connection their folder names; None for files directly under `queries/`.
        name: Option<String>,
        /// The connection's colour tag.
        tag: Tag,
    },
    /// A saved query.
    Query {
        /// The file.
        query: SavedQuery,
        /// Its path below its group.
        text: String,
    },
}

/// `queries` whose path below `queries/` holds `filter` in any case, grouped, the nameless
/// group first.
pub fn lines(ws: &Workspace, queries: &[SavedQuery], filter: &str) -> Vec<Line> {
    let filter = filter.trim().to_lowercase();
    // A map, since in path order a child connection's folder can split its parent's files.
    let mut groups: BTreeMap<Option<String>, Vec<&SavedQuery>> = BTreeMap::new();
    for q in queries {
        let below = q.path().strip_prefix("queries").unwrap_or(q.path());
        if below.to_string_lossy().to_lowercase().contains(&filter) {
            let name = ws.folder_connection(q.path());
            groups.entry(name).or_default().push(q);
        }
    }
    let mut lines = Vec::new();
    for (name, files) in groups {
        let folder = Path::new("queries").join(name.as_deref().unwrap_or_default());
        let tag = name
            .as_deref()
            .map_or(Tag::None, |name| Tag::of(ws.connection(name).as_deref()));
        lines.push(Line::Group { name, tag });
        lines.extend(files.into_iter().map(|q| {
            let below = q.path().strip_prefix(&folder).unwrap_or(q.path());
            Line::Query {
                query: q.clone(),
                text: below.display().to_string(),
            }
        }));
    }
    lines
}

/// What to tell the user about the folders a list of saved queries leaves out: the first with
/// its reason, then how many more. None when every folder was read.
pub fn unread_note(unread: &[UnreadFolder]) -> Option<String> {
    let (first, more) = unread.split_first()?;
    let (more, whose) = match more.len() {
        0 => (String::new(), "Its"),
        1 => (", and 1 more folder".to_owned(), "Their"),
        n => (format!(", and {n} more folders"), "Their"),
    };
    let (folder, why) = (first.path.display(), &first.message);
    Some(format!(
        "Could not read {folder}: {why}{more}. {whose} queries are not listed."
    ))
}

/// What the panel asks its owner to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueriesPanelEvent {
    /// Open this saved query in a tab.
    Open(SavedQuery),
    /// Close the dock.
    Close,
}

/// The Saved queries dock over one workspace.
pub struct QueriesPanel {
    // On the root, so the shell can tell whether the focus is anywhere inside.
    focus: FocusHandle,
    window: AnyWindowHandle,
    workspace: Option<Arc<Workspace>>,
    filter: Entity<InputState>,
    // None until the first read ends, so the panel never claims there are no files too early.
    queries: Option<Vec<SavedQuery>>,
    // Which folders the last good read left out, told over the list.
    unread: Option<SharedString>,
    // Why the last read failed; it stands in place of the list until a read succeeds.
    error: Option<SharedString>,
    // What `queries` and the filter give, kept so a scroll does not group again.
    lines: Vec<Line>,
    // The file Enter opens: a path, so it stays on its file when the lines change.
    highlight: Option<PathBuf>,
    scroll: UniformListScrollHandle,
    reads: u64,
    // One read at a time: a change while one runs, or while hidden, only marks the list stale.
    visible: bool,
    loading: bool,
    stale: bool,
    _load: Task<()>,
    _filter_changes: Subscription,
}

impl EventEmitter<QueriesPanelEvent> for QueriesPanel {}

impl Focusable for QueriesPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl QueriesPanel {
    /// A hidden panel over `ws`'s saved queries; None for a database file opened on its own.
    pub fn new(ws: Option<Arc<Workspace>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter saved queries"));
        let changes = cx.subscribe(&filter, |this, _, e: &InputEvent, cx| match e {
            InputEvent::Change => this.filter_changed(cx),
            InputEvent::PressEnter {
                secondary: false, ..
            } => this.open_highlighted(cx),
            InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {}
        });
        QueriesPanel {
            focus: cx.focus_handle(),
            window: window.window_handle(),
            workspace: ws,
            filter,
            queries: None,
            unread: None,
            error: None,
            lines: Vec::new(),
            highlight: None,
            scroll: UniformListScrollHandle::new(),
            reads: 0,
            visible: false,
            loading: false,
            stale: false,
            _load: Task::ready(()),
            _filter_changes: changes,
        }
    }

    /// Shows or hides the panel; showing it reads the folder, hidden it reads nothing. Hiding
    /// clears the filter and the highlight, so an old filter never hides a file saved since.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        let hidden = self.visible && !visible;
        self.visible = visible;
        if visible {
            self.refresh(cx);
        }
        if hidden {
            // The box needs its window to change, which the caller may be holding right now.
            let (panel, window) = (cx.weak_entity(), self.window);
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| {
                    panel.update(cx, |panel, cx| panel.clear_filter(window, cx))
                });
            });
        }
    }

    /// Lists `ws`'s saved queries: the files known so far under its connections at once, then
    /// what a read finds.
    pub fn set_workspace(&mut self, ws: Arc<Workspace>, cx: &mut Context<Self>) {
        self.workspace = Some(ws);
        self.regroup(cx);
        self.refresh(cx);
    }

    /// Reads the folder again off the main thread, now or once the running read ends. A hidden
    /// panel waits until it is shown.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.stale = true;
        if !self.visible || self.loading {
            return;
        }
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        self.stale = false;
        self.loading = true;
        self.reads += 1;
        let read = cx.background_spawn(async move { ws.saved_queries() });
        self._load = cx.spawn(async move |this, cx| {
            let read = read.await;
            let _ = this.update(cx, |panel, cx| {
                panel.loading = false;
                // A list read before a change is already out of date, so it waits for the next.
                if panel.stale {
                    return panel.refresh(cx);
                }
                match read {
                    Ok(saved) => {
                        panel.unread = unread_note(&saved.unread).map(Into::into);
                        panel.queries = Some(saved.queries);
                        panel.error = None;
                    }
                    Err(e) => panel.error = Some(e.to_string().into()),
                }
                panel.regroup(cx);
            });
        });
    }

    /// The filter box's state.
    pub fn filter_state(&self) -> &Entity<InputState> {
        &self.filter
    }

    /// How many reads of the queries folder this panel has started.
    pub fn reads(&self) -> u64 {
        self.reads
    }

    fn regroup(&mut self, cx: &mut Context<Self>) {
        if let (Some(ws), Some(queries)) = (&self.workspace, &self.queries) {
            let filter = self.filter.read(cx).value();
            let marked = |this: &Self| this.highlighted().map(|(n, q)| (n, q.path().to_owned()));
            let before = marked(self);
            self.lines = lines(ws, queries, &filter);
            // A highlight whose file is gone moves to the first match, or goes without a filter.
            if self.highlighted().is_none() {
                let first = self.files().next().map(|(_, q)| q.path().to_owned());
                self.highlight = first.filter(|_| !filter.trim().is_empty());
            }
            // Files that come or go above it move the row, maybe out of view.
            if marked(self) != before {
                self.show_highlight();
            }
        }
        cx.notify();
    }

    fn filter_changed(&mut self, cx: &mut Context<Self>) {
        // The mark belongs to what was typed: without it, Enter would open a file nobody chose.
        if self.filter.read(cx).value().trim().is_empty() {
            self.highlight = None;
        }
        self.regroup(cx);
        self.show_highlight();
    }

    // The files listed, each with its line.
    fn files(&self) -> impl DoubleEndedIterator<Item = (usize, &SavedQuery)> {
        self.lines
            .iter()
            .enumerate()
            .filter_map(|(n, line)| match line {
                Line::Query { query, .. } => Some((n, query)),
                Line::Group { .. } => None,
            })
    }

    fn highlighted(&self) -> Option<(usize, &SavedQuery)> {
        let path = self.highlight.as_deref()?;
        self.files().find(|(_, q)| q.path() == path)
    }

    fn show_highlight(&self) {
        if let Some((n, _)) = self.highlighted() {
            self.scroll.scroll_to_item(n, ScrollStrategy::Nearest);
        }
    }

    // Moves the highlight one file down or up. Without one it starts at that end of the list.
    fn step(&mut self, down: bool, cx: &mut Context<Self>) {
        cx.stop_propagation();
        // An error stands in place of the list, so there is nothing to walk.
        if self.error.is_some() {
            return;
        }
        let from = self.highlighted().map(|(n, _)| n);
        let next = if down {
            self.files().find(|(n, _)| from.is_none_or(|at| *n > at))
        } else {
            self.files()
                .rev()
                .find(|(n, _)| from.is_none_or(|at| *n < at))
        };
        if let Some((_, q)) = next {
            self.highlight = Some(q.path().to_owned());
            self.show_highlight();
            cx.notify();
        }
    }

    fn open_highlighted(&self, cx: &mut Context<Self>) {
        if self.error.is_none()
            && let Some((_, q)) = self.highlighted()
        {
            cx.emit(QueriesPanelEvent::Open(q.clone()));
        }
    }

    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter.read(cx).value().is_empty() {
            return cx.emit(QueriesPanelEvent::Close);
        }
        self.clear_filter(window, cx);
    }

    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |f, cx| f.set_value("", window, cx));
        // `set_value` emits no change, so the list catches up here.
        self.filter_changed(cx);
    }

    fn render_lines(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (dim, hover, active) = (
            theme::dim(cx),
            cx.theme().list_hover,
            cx.theme().list_active,
        );
        // Groups and files share one height, the explorer's, which follows the density setting.
        let height = active_metrics(cx).tree_row;
        let end = range.end.min(self.lines.len());
        (range.start.min(end)..end)
            .map(|n| {
                let row = div()
                    .w_full()
                    .h(height)
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_sm();
                let cell = div()
                    .id(("queries-text", n))
                    .test_support()
                    .min_w_0()
                    .truncate();
                match &self.lines[n] {
                    Line::Group { name, tag } => {
                        let name = name.as_deref().unwrap_or("No connection");
                        let name = SharedString::from(name.to_owned());
                        row.id(("queries-group", n))
                            .role(Role::Group)
                            .aria_label(name.clone())
                            .test_support()
                            .text_color(dim)
                            .child(tag_dot("queries-dot", n, *tag))
                            .child(cell.child(name))
                            .into_any_element()
                    }
                    Line::Query { query, text } => {
                        let text = SharedString::from(text.clone());
                        let path = SharedString::from(query.path().display().to_string());
                        let open = QueriesPanelEvent::Open(query.clone());
                        let on = self.highlight.as_deref() == Some(query.path());
                        row.id(("queries-row", n))
                            .role(Role::ListBoxOption)
                            .aria_selected(on)
                            .aria_label(text.clone())
                            .test_support()
                            .cursor_pointer()
                            .when(on, |row| row.bg(active))
                            .when(!on, |row| row.hover(|s| s.bg(hover)))
                            .tooltip(move |window, cx| theme::tooltip(path.clone(), window, cx))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(open.clone())))
                            // The space of a group's mark, so files line up with its name.
                            .child(tag_dot("queries-dot", n, Tag::None))
                            // A long path loses its start, never the file's name.
                            .child(cell.text_ellipsis_start().child(text))
                            .into_any_element()
                    }
                }
            })
            .collect()
    }

    // What a read could not give, with Retry: all of it, in place of the list, or some folders,
    // over the list.
    fn problem(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let told = match (&self.error, &self.unread) {
            (Some(error), _) => message("queries-error", error.clone())
                .role(Role::Alert)
                .text_color(theme.danger),
            (None, Some(note)) => message("queries-unread", note.clone())
                .role(Role::Status)
                .text_color(theme.warning),
            (None, None) => return None,
        };
        let retry = ui::secondary(Button::new("queries-retry"))
            .accessibility_id("queries-retry")
            .xsmall()
            .label("Retry")
            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)));
        let retry = div().flex().px_3().pb_2().child(retry);
        Some(
            div()
                .flex_none()
                .child(told)
                .child(retry)
                .into_any_element(),
        )
    }

    // What stands under the filter: the list, or why it is empty.
    fn body(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.error.is_some() {
            return None;
        }
        let why: SharedString = match (&self.workspace, &self.queries) {
            (None, _) => {
                "Saved queries belong to a workspace. This file was opened on its own.".into()
            }
            (Some(_), None) => return None,
            // The note over the list already says why; there may well be queries.
            (Some(_), Some(queries)) if queries.is_empty() && self.unread.is_some() => return None,
            (Some(_), Some(queries)) if queries.is_empty() => {
                match all_keys_for(&SaveQuery, cx).first() {
                    Some(keys) => format!(
                        "No saved queries yet. Save a query with {} and it shows here.",
                        plus_keys(keys)
                    )
                    .into(),
                    None => "No saved queries yet. Save a query and it shows here.".into(),
                }
            }
            (Some(_), Some(_)) if self.lines.is_empty() => "No matching queries".into(),
            (Some(_), Some(_)) => {
                let list = uniform_list(
                    "queries-list",
                    self.lines.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| this.render_lines(range, cx)),
                )
                .flex_1()
                .min_h_0();
                let list = scroll_list(list, &self.scroll)
                    .role(Role::ListBox)
                    .aria_label("Saved queries")
                    .test_support();
                return Some(list.into_any_element());
            }
        };
        let empty = message("queries-empty", why)
            .role(Role::Status)
            .text_color(cx.theme().muted_foreground);
        Some(empty.into_any_element())
    }
}

fn message(id: &'static str, text: SharedString) -> ObservedElement<Stateful<Div>> {
    div()
        .id(id)
        .accessibility_id(id)
        .aria_label(text.clone())
        .test_support()
        .px_3()
        .py_2()
        .text_sm()
        .child(text)
}

impl Render for QueriesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = ui::panel_header("Saved queries", cx).child(
            ui::panel_close("queries-close", cx)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(QueriesPanelEvent::Close))),
        );
        // The input handles the arrows itself, so they are caught on the way down to it.
        let filter = ui::search_input("queries-filter", &self.filter, cx)
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.step(false, cx)))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.escape(window, cx)));
        let (problem, body) = (self.problem(cx), self.body(cx));
        let theme = cx.theme();
        div()
            .id("queries-panel")
            .test_support()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .child(header)
            .child(filter)
            .children(problem)
            .children(body)
    }
}
