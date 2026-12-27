//! Workspace snippets in the completion popup: how their rows read and rank, and that one set
//! reaches every editor without touching what is open.
use crate::snippet_editor::{BODY, expand, place, press, selected, stop, tab, text, typed};
use crate::support::{Opened, click_id, label_of, opened, present};
use dbento_core::snippet::WorkspaceSnippets;
use gpui_kit::{AppContext as _, TestAppContext};
use std::path::Path;

const DELW: &str = "DELETE FROM table\nWHERE ";

pub(crate) fn write_snippet(ws: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(ws.join("snippets")).unwrap();
    std::fs::write(ws.join("snippets").join(name), text).unwrap();
}
/// The popup's rows as label and detail; none when it is closed.
pub(crate) fn rows(cx: &mut TestAppContext, o: &Opened) -> Vec<(String, String)> {
    if !present(cx, o.win, "completion-popup") {
        return Vec::new();
    }
    let popup = tab(cx, o).read_with(cx, |t, _| t.completion().clone());
    popup.read_with(cx, |p, _| {
        let rows = p.items().iter();
        rows.map(|c| (c.label.clone(), c.detail.clone())).collect()
    })
}
/// `word` typed at the end of `before`, as the editor's whole text.
pub(crate) fn retype(cx: &mut TestAppContext, o: &Opened, before: &str, word: &str) {
    place(cx, o, before, before.len());
    typed(cx, o, word);
}
/// Hands the workspace's files to the store, as the shell's own load does.
fn install(cx: &mut TestAppContext, o: &Opened) {
    let loaded = WorkspaceSnippets::load(o.fx.dir.path());
    assert!(loaded.problems().is_empty(), "{:?}", loaded.problems());
    let store = o.shell.read_with(cx, |s, _| s.snippet_store().clone());
    store.update(cx, |s, _| s.install(&loaded));
}
fn row(label: &str, detail: &str) -> (String, String) {
    (label.to_owned(), detail.to_owned())
}

#[gpui_kit::test]
fn a_file_named_like_a_built_in_is_a_second_labelled_row(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write_snippet(o.fx.dir.path(), "delw.sql", "DELETE FROM ${1:t}");
    install(cx, &o);
    retype(cx, &o, "", "delw");
    let both = [row("delw", "snippet"), row("delw", "workspace snippet")];
    assert_eq!(rows(cx, &o), both);
    let label = |cx: &mut TestAppContext, ix: usize| label_of(cx, o.win, ("completion-row", ix));
    assert_eq!(label(cx, 0).as_deref(), Some("delw"));
    assert_eq!(label(cx, 1).as_deref(), Some("delw, workspace snippet"));
    press(cx, &o, "enter");
    assert_eq!(text(cx, &o), DELW, "Enter takes the built-in");
    retype(cx, &o, "", "delw");
    press(cx, &o, "down");
    press(cx, &o, "enter");
    assert_eq!(
        (text(cx, &o), selected(cx, &o)),
        ("DELETE FROM t".into(), "t".into())
    );
}

#[gpui_kit::test]
fn hostile_files_never_change_the_rows_that_were_there(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let words = ["d", "del", "delw", "s", "sel", "select", "f", "w"];
    let places = ["", "SELECT 1;\n", "SELECT ", "SELECT 1 "];
    let all = |cx: &mut TestAppContext| {
        let mut seen = Vec::new();
        for before in places {
            for word in words {
                retype(cx, &o, before, word);
                seen.push((before, word, rows(cx, &o)));
            }
        }
        seen
    };
    let before = all(cx);
    for name in ["delw", "delwx", "de", "select", "se", "from", "where", "wh"] {
        write_snippet(o.fx.dir.path(), &format!("{name}.sql"), "hostile");
    }
    install(cx, &o);
    let mut added = 0;
    for ((at, word, old), (_, _, new)) in before.into_iter().zip(all(cx)) {
        assert_eq!(new.get(..old.len()), Some(&old[..]), "{at:?} {word}");
        let rest = &new[old.len()..];
        assert!(rest.iter().all(|r| r.1 == "workspace snippet"), "{rest:?}");
        assert!(rest.is_empty() || !at.ends_with(' '), "{at:?} {word}");
        added += rest.len();
    }
    assert!(added > 0, "the files are offered somewhere");
}

#[gpui_kit::test]
fn enter_mid_statement_stays_a_new_line(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    for name in ["oi.sql", "delw.sql", "delwx.sql"] {
        write_snippet(o.fx.dir.path(), name, "hostile");
    }
    install(cx, &o);
    for (before, word) in [
        ("SELECT * FROM order_items ", "oi"),
        ("SELECT ", "delw"),
        ("SELECT 1 WHERE ", "delwx"),
    ] {
        retype(cx, &o, before, word);
        assert!(rows(cx, &o).is_empty(), "{word}");
        press(cx, &o, "enter");
        assert_eq!(text(cx, &o), format!("{before}{word}\n"));
    }
    retype(cx, &o, "", "delwx");
    assert_eq!(rows(cx, &o), [row("delwx", "workspace snippet")]);
}

#[gpui_kit::test]
fn a_new_set_reaches_open_tabs_new_tabs_and_moved_tabs(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let want = [row("zap", "workspace snippet")];
    click_id(cx, o.win, "tab-new");
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 1");
    install(cx, &o);
    retype(cx, &o, "", "zap");
    assert_eq!(rows(cx, &o), want, "the active tab");
    click_id(cx, o.win, ("tab", 0usize));
    retype(cx, &o, "", "zap");
    assert_eq!(rows(cx, &o), want, "the tab in the background");
    click_id(cx, o.win, "tab-new");
    retype(cx, &o, "", "zap");
    assert_eq!(rows(cx, &o), want, "a tab made later");
    let moved = tab(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        o.shell
            .update(cx, |s, cx| s.switch_tab_connection(&moved, "nopg", w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    retype(cx, &o, "", "zap");
    assert_eq!(rows(cx, &o), want, "a tab moved to Postgres");
}

#[gpui_kit::test]
fn an_open_popup_and_an_active_snippet_outlive_a_new_set(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 'old'");
    install(cx, &o);
    retype(cx, &o, "", "zap");
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 'new'");
    install(cx, &o);
    assert_eq!(rows(cx, &o), [row("zap", "workspace snippet")]);
    press(cx, &o, "enter");
    assert_eq!(text(cx, &o), "SELECT 'old'", "what was offered is inserted");
    retype(cx, &o, "", "zap");
    press(cx, &o, "enter");
    assert_eq!(text(cx, &o), "SELECT 'new'");

    place(cx, &o, "", 0);
    expand(cx, &o, 0..0, BODY);
    write_snippet(o.fx.dir.path(), "zap.sql", "SELECT 'newest'");
    install(cx, &o);
    assert_eq!(stop(cx, &o), Some(7..11));
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "tbl");
}
