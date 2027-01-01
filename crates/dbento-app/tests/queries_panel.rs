//! The Saved queries panel on its own: what it lists, when it reads, what it asks for.
use crate::support::rail::press;
use crate::support::{self, click_id, hover, label_of, present};
use dbento_app::keymap;
use dbento_app::queries_panel::{Line, QueriesPanel, QueriesPanelEvent, lines};
use dbento_app::row_color::Tag;
use dbento_app::settings::{self, Density, Settings};
use dbento_core::{Color, Workspace};
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, Focusable as _, Role, TestAppContext, px, size,
};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const TOML: &str = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\ncolor = \"blue\"\n[connections.srv]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\ndatabases = [\"app\"]\n";
const FILES: [&str; 7] = [
    "queries/top.sql",
    "queries/lite/a.sql",
    "queries/lite/reports/Weekly.sql",
    "queries/old/gone.sql",
    "queries/srv/a.sql",
    "queries/srv/app/child.sql",
    "queries/srv/z.sql",
];

struct Panel {
    dir: tempfile::TempDir,
    win: AnyWindowHandle,
    view: Entity<QueriesPanel>,
    asked: Rc<RefCell<Vec<QueriesPanelEvent>>>,
}
fn write(dir: &Path, rel: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "SELECT 1").unwrap();
}
fn folder(files: &[&str]) -> (tempfile::TempDir, Arc<Workspace>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), TOML).unwrap();
    for rel in files {
        write(dir.path(), rel);
    }
    let ws = Arc::new(Workspace::open(dir.path()).unwrap());
    (dir, ws)
}
// The panel over a workspace holding `files`, hidden, in a window of its own.
fn hidden(cx: &mut TestAppContext, files: &[&str]) -> Panel {
    support::init(cx);
    let (dir, ws) = folder(files);
    let (win, view) = support::open_window(cx, Default::default(), |window, cx| {
        cx.new(|cx| QueriesPanel::new(Some(ws), window, cx))
    })
    .unwrap();
    cx.simulate_window_resize(win, size(px(320.), px(600.)));
    let asked = Rc::new(RefCell::new(Vec::new()));
    let heard = Rc::clone(&asked);
    cx.update(|cx| {
        cx.subscribe(&view, move |_, e: &QueriesPanelEvent, _| {
            heard.borrow_mut().push(e.clone())
        })
        .detach()
    });
    Panel {
        dir,
        win,
        view,
        asked,
    }
}
fn shown(cx: &mut TestAppContext, files: &[&str]) -> Panel {
    let p = hidden(cx, files);
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    cx.run_until_parked();
    p
}
impl Panel {
    // The drawn lines from the top: a group as "[name]", the highlighted row with a "> ".
    fn lines(&self, cx: &mut TestAppContext) -> Vec<String> {
        cx.run_until_parked();
        cx.update_window(self.win, |_, w, cx| {
            w.render_frame(cx);
            (0usize..)
                .map_while(|n| {
                    let text = |e: &gpui_kit::test::ElementSnapshot| e.label().unwrap().to_owned();
                    if let Some(group) = w.try_find(("queries-group", n)) {
                        return Some(format!("[{}]", text(&group)));
                    }
                    let row = w.try_find(("queries-row", n))?;
                    let mark = if row.selected() == Some(true) {
                        "> "
                    } else {
                        ""
                    };
                    Some(format!("{mark}{}", text(&row)))
                })
                .collect()
        })
        .unwrap()
    }
    fn refresh(&self, cx: &mut TestAppContext) {
        self.view.update(cx, |v, cx| v.refresh(cx));
    }
    fn reads(&self, cx: &mut TestAppContext) -> u64 {
        self.view.read_with(cx, |v, _| v.reads())
    }
    fn focus_filter(&self, cx: &mut TestAppContext) {
        let filter = self.view.read_with(cx, |v, _| v.filter_state().clone());
        cx.update_window(self.win, |_, w, cx| filter.focus_handle(cx).focus(w, cx))
            .unwrap();
        cx.run_until_parked();
    }
    fn type_in(&self, cx: &mut TestAppContext, text: &str) {
        self.focus_filter(cx);
        cx.simulate_input(self.win, text);
        cx.run_until_parked();
    }
    // The paths asked to open so far, "close" for the close request.
    fn asked(&self) -> Vec<String> {
        self.asked
            .borrow()
            .iter()
            .map(|e| match e {
                QueriesPanelEvent::Open(q) => q.path().display().to_string(),
                QueriesPanelEvent::Close => "close".to_owned(),
            })
            .collect()
    }
}

#[test]
fn queries_group_under_the_connection_their_folder_names() {
    let (_dir, ws) = folder(&FILES);
    let all = ws.saved_queries().unwrap().queries;
    let told = |filter: &str| -> Vec<String> {
        lines(&ws, &all, filter)
            .into_iter()
            .map(|line| match line {
                Line::Group { name, tag } => {
                    format!("[{} {tag:?}]", name.as_deref().unwrap_or("-"))
                }
                Line::Query { text, .. } => text,
            })
            .collect()
    };
    let nested = Path::new("reports")
        .join("Weekly.sql")
        .display()
        .to_string();
    let blue = format!("[lite {:?}]", Tag::Color(Color::Blue));
    assert_eq!(
        told(""),
        [
            "[- None]",
            "top.sql",
            &blue,
            "a.sql",
            &nested,
            "[old Unknown]",
            "gone.sql",
            "[srv None]",
            "a.sql",
            "z.sql",
            "[srv/app None]",
            "child.sql",
        ],
        "one group each, though srv/app sorts between two files of srv"
    );
    assert_eq!(told(" wEEKly "), [blue.as_str(), nested.as_str()]);
    assert_eq!(told("LITE").len(), 3, "a folder matches as well");
    assert!(told("nothing like it").is_empty());
    assert!(
        told("es").is_empty(),
        "the folder they all share is left out"
    );
}

#[gpui_kit::test]
fn the_panel_lists_marks_and_opens(cx: &mut TestAppContext) {
    let p = shown(cx, &FILES);
    let nested = Path::new("reports")
        .join("Weekly.sql")
        .display()
        .to_string();
    assert_eq!(
        p.lines(cx),
        [
            "[No connection]",
            "top.sql",
            "[lite]",
            "a.sql",
            &nested,
            "[old]",
            "gone.sql",
            "[srv]",
            "a.sql",
            "z.sql",
            "[srv/app]",
            "child.sql",
        ]
    );
    assert!(!present(cx, p.win, ("queries-dot", 0usize)));
    assert_eq!(
        label_of(cx, p.win, ("queries-dot", 2usize)).as_deref(),
        Some("blue")
    );
    assert_eq!(
        label_of(cx, p.win, ("queries-dot", 5usize)).as_deref(),
        Some("unknown")
    );
    hover(cx, p.win, ("queries-row", 4usize));
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    let full = Path::new(FILES[2]).display().to_string();
    assert_eq!(label_of(cx, p.win, "tooltip-text"), Some(full.clone()));
    click_id(cx, p.win, ("queries-row", 4usize));
    click_id(cx, p.win, "queries-close");
    assert_eq!(p.asked(), [full, "close".to_owned()]);
}

#[gpui_kit::test]
fn each_empty_state_says_what_to_do(cx: &mut TestAppContext) {
    let says = |cx: &mut TestAppContext, p: &Panel| label_of(cx, p.win, "queries-empty");
    let p = hidden(cx, &[]);
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    cx.update_window(p.win, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("queries-empty").is_none(), "nothing yet known");
    })
    .unwrap();
    assert_eq!(
        says(cx, &p).as_deref(),
        Some("No saved queries yet. Save a query with Ctrl+S and it shows here.")
    );
    let p = shown(cx, &FILES);
    p.type_in(cx, "zzz");
    assert_eq!(says(cx, &p).as_deref(), Some("No matching queries"));
    let (win, view) = support::open_window(cx, Default::default(), |window, cx| {
        cx.new(|cx| QueriesPanel::new(None, window, cx))
    })
    .unwrap();
    view.update(cx, |v, cx| v.set_visible(true, cx));
    assert_eq!(
        label_of(cx, win, "queries-empty").as_deref(),
        Some("Saved queries belong to a workspace. This file was opened on its own.")
    );
    assert_eq!(view.read_with(cx, |v, _| v.reads()), 0);
}

#[gpui_kit::test]
fn a_failed_read_says_why_and_retries(cx: &mut TestAppContext) {
    let p = hidden(cx, &[]);
    let queries = p.dir.path().join("queries");
    std::fs::write(&queries, "not a folder").unwrap();
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    let error = label_of(cx, p.win, "queries-error").unwrap();
    assert!(error.contains("queries"), "{error:?}");
    std::fs::remove_file(&queries).unwrap();
    write(p.dir.path(), "queries/lite/a.sql");
    click_id(cx, p.win, "queries-retry");
    assert_eq!(p.lines(cx), ["[lite]", "a.sql"]);
    assert!(!present(cx, p.win, "queries-error"));
}

#[gpui_kit::test]
fn it_reads_only_while_shown_and_one_read_at_a_time(cx: &mut TestAppContext) {
    let p = hidden(cx, &["queries/lite/a.sql"]);
    p.refresh(cx);
    cx.run_until_parked();
    assert_eq!(p.reads(cx), 0, "hidden, it reads nothing");
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    assert_eq!(p.reads(cx), 1);
    write(p.dir.path(), "queries/lite/b.sql");
    p.refresh(cx);
    p.refresh(cx);
    assert_eq!(p.reads(cx), 1, "the running read is alone");
    cx.run_until_parked();
    assert_eq!(p.reads(cx), 2, "both changes share one follow-up");
    assert_eq!(p.lines(cx), ["[lite]", "a.sql", "b.sql"]);
    p.view.update(cx, |v, cx| v.set_visible(false, cx));
    write(p.dir.path(), "queries/lite/c.sql");
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    assert_eq!(p.lines(cx), ["[lite]", "a.sql", "b.sql", "c.sql"]);
    assert_eq!(p.reads(cx), 3, "it reads again when shown");
}

#[gpui_kit::test]
fn a_finished_read_draws_itself(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql"]);
    // Only looks at what the window drew on its own: forcing a frame would hide a missing redraw.
    let drawn = |cx: &mut TestAppContext, n: usize| {
        cx.update_window(p.win, |_, w, _| w.try_find(("queries-row", n)).is_some())
            .unwrap()
    };
    assert!(drawn(cx, 1), "the first read");
    write(p.dir.path(), "queries/lite/b.sql");
    p.refresh(cx);
    cx.run_until_parked();
    assert!(drawn(cx, 2), "a later read");
}

#[gpui_kit::test]
fn the_empty_text_names_the_save_key_as_bound_now(cx: &mut TestAppContext) {
    let p = shown(cx, &[]);
    let file = p.dir.path().join("keymap.json");
    for (keys, says) in [
        (
            r#"["ctrl-alt-s"]"#,
            "No saved queries yet. Save a query with Ctrl+Alt+S and it shows here.",
        ),
        (
            "[]",
            "No saved queries yet. Save a query and it shows here.",
        ),
    ] {
        std::fs::write(&file, format!(r#"{{"query.save": {keys}}}"#)).unwrap();
        cx.update(|cx| keymap::install_user(Some(file.clone()), cx));
        assert_eq!(label_of(cx, p.win, "queries-empty").as_deref(), Some(says));
    }
}

#[gpui_kit::test]
fn a_screen_reader_finds_the_list_its_groups_and_files(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql"]);
    cx.update_window(p.win, |_, w, cx| {
        w.render_frame(cx);
        let list = w.find_all_by_role(Role::ListBox);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].label(), Some("Saved queries"));
        assert_eq!(w.find(("queries-group", 0usize)).role(), Some(Role::Group));
        assert_eq!(
            w.find(("queries-row", 1usize)).role(),
            Some(Role::ListBoxOption)
        );
    })
    .unwrap();
}

// Draws the panel at `density` and an interface font of `font` px, then looks at it.
fn at(
    cx: &mut TestAppContext,
    p: &Panel,
    density: Density,
    font: u8,
    look: impl FnOnce(&mut gpui_kit::Window),
) {
    let mut s = Settings::default();
    s.density = density;
    s.ui_font.size = font;
    cx.update(|cx| settings::apply(&s, cx));
    cx.run_until_parked();
    cx.update_window(p.win, |_, w, cx| {
        w.render_frame(cx);
        look(w)
    })
    .unwrap();
}

#[gpui_kit::test]
fn rows_are_as_high_as_the_explorers(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql"]);
    for (density, font, height) in [
        (Density::Default, 12, 26.),
        (Density::Compact, 12, 22.),
        (Density::Compact, 16, 24.),
    ] {
        at(cx, &p, density, font, |w| {
            for id in [("queries-group", 0usize), ("queries-row", 1usize)] {
                assert_eq!(w.find(id).bounds().size.height, px(height), "{id:?}");
            }
        });
    }
}

#[gpui_kit::test]
fn files_line_up_with_their_groups_name_at_every_font_size(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql"]);
    for font in [12, 16] {
        at(cx, &p, Density::Default, font, |w| {
            let left = |n: usize| w.find(("queries-text", n)).bounds().left();
            assert_eq!(left(1), left(0), "at {font} px");
        });
    }
}

impl Panel {
    fn filter(&self, cx: &mut TestAppContext) -> String {
        self.view
            .read_with(cx, |v, cx| v.filter_state().read(cx).value().to_string())
    }
}

#[gpui_kit::test]
fn the_arrows_move_a_highlight_and_enter_opens_it(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/top.sql", "queries/lite/a.sql"]);
    p.focus_filter(cx);
    press(cx, p.win, "enter");
    assert!(p.asked().is_empty(), "nothing highlighted, nothing opened");
    press(cx, p.win, "down");
    assert_eq!(
        p.lines(cx),
        ["[No connection]", "> top.sql", "[lite]", "a.sql"]
    );
    press(cx, p.win, "down");
    press(cx, p.win, "down");
    assert_eq!(
        p.lines(cx),
        ["[No connection]", "top.sql", "[lite]", "> a.sql"],
        "it steps over a group and stops at the end"
    );
    press(cx, p.win, "enter");
    let a = Path::new("queries/lite/a.sql").display().to_string();
    assert_eq!(p.asked(), [a]);
    press(cx, p.win, "up");
    press(cx, p.win, "up");
    assert_eq!(p.lines(cx)[1], "> top.sql");
}

#[gpui_kit::test]
fn typing_highlights_the_first_match_and_escape_clears_then_closes(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/top.sql", "queries/lite/a.sql"]);
    p.type_in(cx, "LITE");
    assert_eq!(p.lines(cx), ["[lite]", "> a.sql"]);
    press(cx, p.win, "escape");
    assert_eq!(p.filter(cx), "");
    assert_eq!(p.lines(cx).len(), 4);
    assert!(p.asked().is_empty());
    press(cx, p.win, "escape");
    assert_eq!(p.asked(), ["close"]);
}

#[gpui_kit::test]
fn the_filter_highlight_and_scroll_survive_a_read(cx: &mut TestAppContext) {
    let files = many();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let p = shown(cx, &files);
    p.type_in(cx, "q");
    for _ in 0..60 {
        press(cx, p.win, "down");
    }
    let at = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(p.win, |_, w, cx| {
            w.render_frame(cx);
            let row = w.find(("queries-row", 61usize));
            assert_eq!(row.selected(), Some(true));
            assert!(row.visible(), "scrolled into view");
            row.bounds().top()
        })
        .unwrap()
    };
    let before = at(cx);
    write(p.dir.path(), "queries/lite/q999.sql");
    p.refresh(cx);
    assert_eq!(at(cx), before);
    assert_eq!(p.filter(cx), "q");
    assert_eq!(p.reads(cx), 2);
}

#[gpui_kit::test]
fn a_highlighted_file_that_goes_takes_the_highlight_along(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql", "queries/lite/b.sql"]);
    p.focus_filter(cx);
    press(cx, p.win, "down");
    std::fs::remove_file(p.dir.path().join("queries/lite/a.sql")).unwrap();
    p.refresh(cx);
    assert_eq!(p.lines(cx), ["[lite]", "b.sql"]);
    press(cx, p.win, "enter");
    assert!(p.asked().is_empty());
}

#[gpui_kit::test]
fn a_moved_highlight_draws_itself(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql", "queries/lite/b.sql"]);
    p.focus_filter(cx);
    // Forces no frame, which would hide a missing redraw.
    let marked = |cx: &mut TestAppContext, key: &str, n: usize| {
        cx.simulate_keystrokes(p.win, key);
        cx.run_until_parked();
        cx.update_window(p.win, |_, w, _| w.find(("queries-row", n)).selected())
            .unwrap()
    };
    assert_eq!(marked(cx, "down", 1), Some(true));
    assert_eq!(marked(cx, "down", 2), Some(true));
    assert_eq!(marked(cx, "up", 2), Some(false));
}

#[gpui_kit::test]
fn a_list_hidden_by_an_error_opens_nothing(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql"]);
    p.focus_filter(cx);
    press(cx, p.win, "down");
    let (queries, aside) = (p.dir.path().join("queries"), p.dir.path().join("aside"));
    std::fs::rename(&queries, &aside).unwrap();
    std::fs::write(&queries, "not a folder").unwrap();
    p.refresh(cx);
    assert!(present(cx, p.win, "queries-error"));
    press(cx, p.win, "enter");
    assert!(p.asked().is_empty());
    std::fs::remove_file(&queries).unwrap();
    std::fs::rename(&aside, &queries).unwrap();
    p.refresh(cx);
    assert_eq!(p.lines(cx), ["[lite]", "> a.sql"]);
}

// 200 files under lite, named so that they sort by number.
fn many() -> Vec<String> {
    (0..200)
        .map(|n| format!("queries/lite/q{n:03}.sql"))
        .collect()
}

#[gpui_kit::test]
fn emptying_the_filter_clears_the_highlight(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/top.sql", "queries/lite/a.sql"]);
    for key in ["escape", "backspace"] {
        p.type_in(cx, "a");
        assert_eq!(p.lines(cx), ["[lite]", "> a.sql"]);
        press(cx, p.win, key);
        assert_eq!(p.filter(cx), "", "{key}");
        let all = ["[No connection]", "top.sql", "[lite]", "a.sql"];
        assert_eq!(p.lines(cx), all, "{key}");
        press(cx, p.win, "enter");
        assert!(
            p.asked().is_empty(),
            "{key}: nothing marked, nothing opened"
        );
    }
    press(cx, p.win, "down");
    assert_eq!(p.lines(cx)[1], "> top.sql", "the arrows start it again");
}

#[gpui_kit::test]
fn hiding_the_panel_clears_the_filter_and_the_highlight(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/top.sql", "queries/lite/a.sql"]);
    let reopen = |cx: &mut TestAppContext| {
        for visible in [false, true] {
            p.view.update(cx, |v, cx| v.set_visible(visible, cx));
            cx.run_until_parked();
        }
    };
    let all = ["[No connection]", "top.sql", "[lite]", "a.sql"];
    p.type_in(cx, "lite");
    // Showing it again while it shows, or a reload of the workspace, leaves both alone.
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    let again = Arc::new(Workspace::open(p.dir.path()).unwrap());
    p.view.update(cx, |v, cx| v.set_workspace(again, cx));
    assert_eq!(p.lines(cx), ["[lite]", "> a.sql"]);
    assert_eq!(p.filter(cx), "lite");
    reopen(cx);
    assert_eq!(p.filter(cx), "");
    assert_eq!(p.lines(cx), all);
    p.focus_filter(cx);
    press(cx, p.win, "down");
    assert_eq!(p.lines(cx)[1], "> top.sql");
    reopen(cx);
    assert_eq!(p.lines(cx), all, "a highlight without a filter goes too");
}

#[gpui_kit::test]
fn a_read_that_moves_the_highlighted_row_keeps_it_in_view(cx: &mut TestAppContext) {
    let files = many();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let p = shown(cx, &files);
    p.focus_filter(cx);
    // Down leaves the highlight on the lowest row in view.
    for _ in 0..60 {
        press(cx, p.win, "down");
    }
    for n in 0..3 {
        write(p.dir.path(), &format!("queries/lite/a{n}.sql"));
    }
    p.refresh(cx);
    cx.run_until_parked();
    cx.update_window(p.win, |_, w, cx| {
        w.render_frame(cx);
        let row = w.find(("queries-row", 63usize));
        assert_eq!(row.selected(), Some(true));
        assert!(row.visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_highlighted_match_that_goes_gives_the_highlight_to_the_first(cx: &mut TestAppContext) {
    let files = ["queries/lite/a.sql", "queries/lite/b.sql"];
    let p = shown(cx, &[files[0], files[1], "queries/top.sql"]);
    let path = |rel: &str| p.dir.path().join(rel);
    p.type_in(cx, "lite");
    press(cx, p.win, "down");
    assert_eq!(p.lines(cx), ["[lite]", "a.sql", "> b.sql"]);
    std::fs::rename(path(files[1]), path("queries/lite/c.sql")).unwrap();
    p.refresh(cx);
    assert_eq!(p.lines(cx), ["[lite]", "> a.sql", "c.sql"], "renamed");
    std::fs::remove_file(path(files[0])).unwrap();
    p.refresh(cx);
    assert_eq!(p.lines(cx), ["[lite]", "> c.sql"], "removed");
    press(cx, p.win, "enter");
    let c = Path::new("queries/lite/c.sql").display().to_string();
    assert_eq!(p.asked(), [c]);
}

#[gpui_kit::test]
fn the_pointer_leaves_the_highlight_as_it_is(cx: &mut TestAppContext) {
    let p = shown(cx, &["queries/lite/a.sql", "queries/lite/b.sql"]);
    p.focus_filter(cx);
    press(cx, p.win, "down");
    // The fills painted over the whole of row `n`.
    let fills = |cx: &mut TestAppContext, n: usize| {
        cx.run_until_parked();
        cx.update_window(p.win, |_, w, cx| {
            w.render_frame(cx);
            let row = w.find(("queries-row", n)).bounds().scale(w.scale_factor());
            let quads = w.painted_quads().into_iter();
            quads
                .filter(|q| q.bounds == row)
                .map(|q| q.background)
                .collect::<Vec<_>>()
        })
        .unwrap()
    };
    let (marked, plain) = (fills(cx, 1), fills(cx, 2));
    assert_eq!(marked.len(), 1);
    hover(cx, p.win, ("queries-row", 2usize));
    assert_ne!(fills(cx, 2), plain, "a plain row answers the pointer");
    hover(cx, p.win, ("queries-row", 1usize));
    assert_eq!(fills(cx, 1), marked);
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_folder_that_cannot_be_read_is_told_over_the_rest_until_a_retry_reads_it(
    cx: &mut TestAppContext,
) {
    let p = hidden(cx, &["queries/lite/a.sql", "queries/old/b.sql"]);
    let Some(old) = support::Shut::new(p.dir.path().join("queries/old")) else {
        return;
    };
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    assert_eq!(p.lines(cx), ["[lite]", "a.sql"]);
    let note = "Could not read queries/old: Permission denied. Its queries are not listed.";
    assert_eq!(label_of(cx, p.win, "queries-unread").as_deref(), Some(note));
    click_id(cx, p.win, "queries-retry");
    assert_eq!(p.reads(cx), 2);
    assert!(present(cx, p.win, "queries-unread"), "it still fails");
    p.type_in(cx, "zzz");
    assert!(
        present(cx, p.win, "queries-unread"),
        "a filter hides no gap"
    );
    drop(old);
    click_id(cx, p.win, "queries-retry");
    assert!(!present(cx, p.win, "queries-unread"));
    press(cx, p.win, "escape");
    assert_eq!(p.lines(cx), ["[lite]", "a.sql", "[old]", "b.sql"]);
}

#[cfg(unix)]
#[gpui_kit::test]
fn an_empty_list_with_unreadable_folders_does_not_claim_there_are_no_queries(
    cx: &mut TestAppContext,
) {
    let p = hidden(
        cx,
        &["queries/b/x.sql", "queries/a/x.sql", "queries/c/x.sql"],
    );
    let queries = p.dir.path().join("queries");
    let Some(a) = support::Shut::new(queries.join("a")) else {
        return;
    };
    let (b, c) = (
        support::Shut::new(queries.join("b")),
        support::Shut::new(queries.join("c")),
    );
    p.view.update(cx, |v, cx| v.set_visible(true, cx));
    let note = |cx: &mut TestAppContext| label_of(cx, p.win, "queries-unread").unwrap();
    assert_eq!(
        note(cx),
        "Could not read queries/a: Permission denied, and 2 more folders. \
         Their queries are not listed."
    );
    assert!(!present(cx, p.win, "queries-empty"));
    drop(c);
    click_id(cx, p.win, "queries-retry");
    assert_eq!(
        note(cx),
        "Could not read queries/a: Permission denied, and 1 more folder. \
         Their queries are not listed."
    );
    drop((a, b));
}
