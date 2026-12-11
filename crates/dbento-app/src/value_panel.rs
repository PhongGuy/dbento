//! The value panel: a right-dock view of the grid cell under the cursor, read-only.

use std::ops::Range;
use std::sync::Arc;

use dbento_core::CellRef;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, ImageSource,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, Render, RenderImage, Role,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription, Task,
    TestSupportExt as _, Window, div, img, px, uniform_list,
};

use crate::query_tab::QueryTab;
use crate::results_pane::CursorCell;
use crate::shell::panel_box;
use crate::staged::{GridRow, cell_of};
use crate::tab_model::TabModel;
use crate::value_view::{
    Declared, IMAGE_LIMITS, Prepared, PreviewError, RgbaPreview, ValueKind, ValueTab, copy_cell,
    count_label, default_tab, hex_row, hex_row_count, image_caption, prepare, tabs_for,
};
use crate::{theme, ui};

/// What the value panel asks of the shell.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValuePanelEvent {
    /// The panel's X was pressed.
    Close,
}

/// The cell's shown value: its staged value on the browse result, else the loaded one; None for DEFAULT.
pub fn shown_cell<'a>(m: &'a TabModel, at: &CursorCell) -> Option<CellRef<'a>> {
    let store = &m.results().get(at.stmt)?.store;
    let browse = at.stmt == 0 && m.browse_result();
    let staged = match at.row {
        GridRow::Inserted(ix) => m.edits().new_cell(ix, at.col),
        GridRow::Loaded(r) => m.edits().cell(r, at.col),
    }
    .filter(|_| browse);
    match (staged, at.row) {
        (Some(value), _) => cell_of(value),
        (None, GridRow::Inserted(_)) => None,
        (None, GridRow::Loaded(r)) => store.cell(r, at.col),
    }
}

// A cell's identity, cheap to compare on every notify: the run, the position and the shown
// slice's address and length, so a re-staged or reloaded value reads as a new cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CellKey {
    run: u64,
    at: CursorCell,
    cell: (u8, usize, usize),
}

impl CellKey {
    fn new(run: u64, at: CursorCell, cell: Option<CellRef<'_>>) -> Self {
        let cell = match cell {
            None => (0, 0, 0),
            Some(CellRef::Null) => (1, 0, 0),
            Some(CellRef::Text(s)) => (2, s.as_ptr() as usize, s.len()),
            Some(CellRef::Bytes(b)) => (3, b.as_ptr() as usize, b.len()),
            Some(_) => (4, 0, 0),
        };
        Self { run, at, cell }
    }
}

// What the panel has for the cell under the cursor.
enum State {
    Empty,
    Default,
    Loading,
    Ready(Box<Prepared>),
}

/// The value panel's state; the shell decides whether it is in the dock.
pub struct ValuePanel {
    open: bool,
    tab: Option<Entity<QueryTab>>,
    key: Option<CellKey>,
    showing: Option<CursorCell>,
    state: State,
    view: Option<ValueTab>,
    generation: u64,
    copies: u64,
    // The Text or JSON view's editor, with the generation and tab it was built for.
    editor: Option<(u64, ValueTab, Entity<EditorState>)>,
    // The Image view's preview, held until the cell changes or the panel closes.
    image: Option<Arc<RenderImage>>,
    _prepare: Option<Task<()>>,
    _follows: Vec<Subscription>,
}

impl EventEmitter<ValuePanelEvent> for ValuePanel {}

impl ValuePanel {
    /// A closed panel with nothing selected.
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            open: false,
            tab: None,
            key: None,
            showing: None,
            state: State::Empty,
            view: None,
            generation: 0,
            copies: 0,
            editor: None,
            image: None,
            _prepare: None,
            _follows: Vec::new(),
        }
    }

    /// Records whether the panel is in the dock; a closed panel drops what it showed.
    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.open = open;
        if open {
            self.refresh(cx);
        } else {
            self.forget(cx);
        }
        cx.notify();
    }

    /// Whether the panel is in the dock.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Follows `tab`'s grid cursor, or shows nothing without a tab.
    pub fn follow(&mut self, tab: Option<Entity<QueryTab>>, cx: &mut Context<Self>) {
        if self.tab.as_ref().map(Entity::entity_id) == tab.as_ref().map(Entity::entity_id) {
            return;
        }
        // Replacing the list drops the old tab's subscriptions.
        self._follows = match &tab {
            Some(t) => {
                let (model, pane) = (
                    t.read(cx).model().clone(),
                    t.read(cx).results_pane().clone(),
                );
                let table = pane.read(cx).table().clone();
                vec![
                    cx.observe(&model, |this, _, cx| this.refresh(cx)),
                    cx.observe(&pane, |this, _, cx| this.refresh(cx)),
                    cx.observe(&table, |this, _, cx| this.refresh(cx)),
                ]
            }
            None => Vec::new(),
        };
        self.tab = tab;
        self.forget(cx);
        self.refresh(cx);
        cx.notify();
    }

    /// The cell the panel shows or is preparing.
    pub fn showing(&self) -> Option<CursorCell> {
        self.showing
    }

    /// Whether a preparation is running.
    pub fn loading(&self) -> bool {
        matches!(self.state, State::Loading)
    }

    /// Bumped once per new cell.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Cells copied out of the store so far.
    pub fn copies(&self) -> u64 {
        self.copies
    }

    /// The prepared views of the shown cell.
    pub fn prepared(&self) -> Option<&Prepared> {
        match &self.state {
            State::Ready(p) => Some(p),
            State::Empty | State::Default | State::Loading => None,
        }
    }

    /// The selected view.
    pub fn tab(&self) -> Option<ValueTab> {
        self.view
    }

    /// The Text or JSON view's editor, once rendered.
    pub fn editor(&self) -> Option<&Entity<EditorState>> {
        self.editor.as_ref().map(|(.., e)| e)
    }

    /// The shown preview, while the Image view has one.
    pub fn image(&self) -> Option<&Arc<RenderImage>> {
        self.image.as_ref()
    }

    /// Shows view `tab`; ignored unless the shown value offers it.
    pub fn set_tab(&mut self, tab: ValueTab, cx: &mut Context<Self>) {
        let offered = self
            .prepared()
            .is_some_and(|p| tabs_for(&p.kind).contains(&tab));
        if offered && self.view != Some(tab) {
            self.view = Some(tab);
            cx.notify();
        }
    }

    /// Installs a background preparation; ignored unless `generation` is the current one.
    pub fn install(&mut self, generation: u64, mut prepared: Prepared, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.view = default_tab(&prepared.kind);
        // The decoded pixels move into the render image; a preview that fails opens on Hex
        // with its error.
        if let Some(Ok(preview)) = &mut prepared.preview {
            match render_image(preview) {
                Ok(image) => self.image = Some(image),
                Err(e) => prepared.preview = Some(Err(e)),
            }
        }
        if matches!(prepared.preview, Some(Err(_))) {
            self.view = Some(ValueTab::Hex);
        }
        self.state = State::Ready(Box::new(prepared));
        self._prepare = None;
        cx.notify();
    }

    // Drops the shown value and its key, so the next refresh starts from nothing.
    fn forget(&mut self, cx: &mut Context<Self>) {
        self.key = None;
        self.showing = None;
        self.clear(cx);
    }

    // Drops the prepared value, any preparation still running, the editor and the preview.
    // The preview leaves every window's atlas in a deferred effect, once no window is
    // mid-update and all of them are reachable.
    fn clear(&mut self, cx: &mut Context<Self>) {
        self.state = State::Empty;
        self.view = None;
        self.editor = None;
        self._prepare = None;
        if let Some(image) = self.image.take() {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
    }

    // The key is computed from the cell's identity first, and the cell is copied only when
    // the key changed, so scrolling, fetching and every other notify cost one comparison.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        let at = self
            .tab
            .as_ref()
            .and_then(|t| t.read(cx).results_pane().read(cx).cursor_cell(cx));
        let key = at.and_then(|at| {
            let m = self.tab.as_ref()?.read(cx).model().read(cx);
            Some(CellKey::new(m.run_id(), at, shown_cell(m, &at)))
        });
        if key == self.key {
            return;
        }
        self.key = key;
        self.generation += 1;
        self.clear(cx);
        self.showing = at;
        let (Some(tab), Some(at)) = (self.tab.clone(), at) else {
            return cx.notify();
        };
        let m = tab.read(cx).model().read(cx);
        let Some(col) = m
            .results()
            .get(at.stmt)
            .and_then(|r| r.store.columns().get(at.col))
        else {
            return cx.notify();
        };
        let declared = Declared::of(col);
        let Some(copy) =
            shown_cell(m, &at).map(|c| copy_cell(c, &declared, IMAGE_LIMITS.max_encoded))
        else {
            self.state = State::Default;
            return cx.notify();
        };
        self.copies += 1;
        self.state = State::Loading;
        let generation = self.generation;
        // Detection, JSON parsing and image decoding run off the UI thread: a panic there
        // must not reach the main thread's panic hook.
        self._prepare = Some(cx.spawn(async move |this, cx| {
            let prepared = cx
                .background_spawn(async move { prepare(copy, &declared, IMAGE_LIMITS) })
                .await;
            this.update(cx, |this, cx| this.install(generation, prepared, cx))
                .ok();
        }));
        cx.notify();
    }

    // Builds the Text or JSON view's editor once per cell and view, never per frame, so a
    // large value reaches the editor once; it needs the window, so render calls it.
    fn sync_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (State::Ready(p), Some(view @ (ValueTab::Text | ValueTab::Json))) =
            (&self.state, self.view)
        else {
            self.editor = None;
            return;
        };
        if self
            .editor
            .as_ref()
            .is_some_and(|(g, v, _)| *g == self.generation && *v == view)
        {
            return;
        }
        let json = view == ValueTab::Json;
        let text = if json {
            p.pretty.clone().or_else(|| p.text.clone())
        } else {
            p.text.clone()
        }
        .unwrap_or_default();
        let editor = cx.new(|cx| {
            let state = EditorState::new(window, cx);
            let state = if json {
                state.language("json").folding(true).soft_wrap(false)
            } else {
                state.folding(false).soft_wrap(true)
            };
            let mut state = state.line_number(false).default_value(text);
            state.set_readonly(true, cx);
            state
        });
        self.editor = Some((self.generation, view, editor));
    }

    // The Hex view's rows `range`, each a mono line labelled with its text.
    fn hex_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (mono, mono_size) = (
            cx.theme().mono_font_family.clone(),
            cx.theme().mono_font_size,
        );
        let Some(bytes) = self.prepared().and_then(|p| p.bytes.as_deref()) else {
            return Vec::new();
        };
        range
            .filter_map(|i| {
                let line = hex_row(bytes, i)?;
                Some(
                    div()
                        .id(("value-panel-hex-row", i))
                        .aria_label(line.clone())
                        .test_support()
                        .px_2()
                        .h(px(20.))
                        .font_family(mono.clone())
                        .text_size(mono_size)
                        .whitespace_nowrap()
                        .child(line)
                        .into_any_element(),
                )
            })
            .collect()
    }

    // The view switcher over the tabs the shown kind offers; none for NULL and unsupported.
    fn tabs(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tabs = tabs_for(&self.prepared()?.kind);
        if tabs.is_empty() {
            return None;
        }
        let options: Vec<_> = tabs.iter().map(|t| (t.id(), t.label())).collect();
        let selected = self
            .view
            .and_then(|v| tabs.iter().position(|&t| t == v))
            .unwrap_or_default();
        let this = cx.entity().downgrade();
        let control = ui::segmented_ids(
            "value-panel-tabs",
            &options,
            selected,
            move |ix, _, cx| {
                if let Some(&tab) = tabs.get(*ix) {
                    this.update(cx, |p, cx| p.set_tab(tab, cx)).ok();
                }
            },
            window,
            cx,
        );
        Some(
            div()
                .flex_none()
                .px_3()
                .py_1()
                .child(control)
                .into_any_element(),
        )
    }

    // A one-line dim note in place of a view.
    fn note(id: &'static str, text: &'static str, cx: &Context<Self>) -> AnyElement {
        div()
            .id(id)
            .aria_label(text)
            .test_support()
            .px_3()
            .py_2()
            .text_color(theme::dim(cx))
            .child(text)
            .into_any_element()
    }

    // The preview scaled to fit, captioned with the format and the image's own size.
    fn image_view(&self, p: &Prepared, cx: &Context<Self>) -> AnyElement {
        let (ValueKind::Image(format), Some(Ok(preview)), Some(image)) =
            (&p.kind, &p.preview, &self.image)
        else {
            return div().flex_1().min_h_0().into_any_element();
        };
        let caption = image_caption(*format, preview.source_width, preview.source_height);
        div()
            .id("value-panel-image")
            .aria_label(caption.clone())
            .test_support()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div().flex_1().min_h_0().p_3().child(
                    img(ImageSource::Render(Arc::clone(image)))
                        .object_fit(ObjectFit::Contain)
                        .size_full(),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .px_3()
                    .py_1()
                    .text_color(theme::dim(cx))
                    .child(caption),
            )
            .into_any_element()
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = match &self.state {
            State::Empty => {
                return Self::note("value-panel-empty", "Select a cell to view its value", cx);
            }
            State::Default => return Self::note("value-panel-note", "DEFAULT", cx),
            State::Loading => return div().flex_1().into_any_element(),
            State::Ready(p) => p,
        };
        match p.kind {
            ValueKind::Null => return Self::note("value-panel-note", "NULL", cx),
            ValueKind::Unsupported => {
                return Self::note("value-panel-note", "(unsupported value)", cx);
            }
            ValueKind::Text | ValueKind::Json | ValueKind::Binary | ValueKind::Image(_) => {}
        }
        let view = match (self.view, &self.editor) {
            (Some(tab @ (ValueTab::Text | ValueTab::Json)), Some((.., editor))) => div()
                .id(if tab == ValueTab::Json {
                    "value-panel-json"
                } else {
                    "value-panel-text"
                })
                .role(Role::Group)
                .test_support()
                .flex_1()
                .min_h_0()
                .child(Editor::new(editor).readonly(true).bordered(false).h_full())
                .into_any_element(),
            (Some(ValueTab::Hex), _) => uniform_list(
                "value-panel-hex",
                hex_row_count(p.bytes.as_ref().map_or(0, Vec::len)),
                cx.processor(|this, range: Range<usize>, _, cx| this.hex_rows(range, cx)),
            )
            .test_support()
            .flex_1()
            .min_h_0()
            .into_any_element(),
            (Some(ValueTab::Image), _) => self.image_view(p, cx),
            (Some(ValueTab::Text | ValueTab::Json) | None, _) => {
                div().flex_1().min_h_0().into_any_element()
            }
        };
        let tabs = self.tabs(window, cx);
        let error = match &p.preview {
            Some(Err(e)) => {
                let message = e.message();
                Some(
                    div()
                        .id("value-panel-error")
                        .aria_label(message.clone())
                        .test_support()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .text_color(cx.theme().danger)
                        .child(message),
                )
            }
            Some(Ok(_)) | None => None,
        };
        let count = count_label(p).map(|label| {
            div()
                .id("value-panel-count")
                .aria_label(label.clone())
                .test_support()
                .flex_none()
                .px_3()
                .py_1()
                .text_color(theme::dim(cx))
                .child(label)
        });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(tabs)
            .children(error)
            .child(view)
            .children(count)
            .into_any_element()
    }
}

impl Render for ValuePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_editor(window, cx);
        let header = ui::panel_header("Value", cx).child(
            ui::panel_close("value-panel-close", cx)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ValuePanelEvent::Close))),
        );
        panel_box(cx)
            .id("value-panel")
            .test_support()
            .flex()
            .flex_col()
            .text_color(cx.theme().sidebar_foreground)
            .child(header)
            .child(self.body(window, cx))
    }
}

// Moves a decoded preview's BGRA pixels into a one-frame render image, leaving the preview's
// sizes behind for the caption.
fn render_image(preview: &mut RgbaPreview) -> Result<Arc<RenderImage>, PreviewError> {
    let bgra = std::mem::take(&mut preview.bgra);
    let buffer = image::RgbaImage::from_raw(preview.width, preview.height, bgra)
        .ok_or_else(|| PreviewError::Decode("bad buffer".to_owned()))?;
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}
