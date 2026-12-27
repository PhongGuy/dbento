//! Snippet rows in the completion popup: where they are offered, how they rank, and that
//! accepting one expands it.
use crate::carriage_return::recoloured;
use crate::snippet_editor::{expand, place, press, selected, selection, stop, tab, text, typed};
use crate::snippet_store::write_snippet;
use crate::support::{Opened, click_id, opened, present};
use dbento_app::completion::{Candidate, CandidateKind, KEYWORDS, MAX_ITEMS, snippet_site};
use dbento_app::completion_popup::with_snippets;
use dbento_core::Engine;
use dbento_core::snippet::{SnippetSet, WorkspaceSnippets};
use gpui_kit::{AppContext as _, TestAppContext};

const SELW: &str = "SELECT *\nFROM table\nWHERE condition\nLIMIT 100";

fn menu(cx: &mut TestAppContext, o: &Opened) -> Vec<Candidate> {
    if !present(cx, o.win, "completion-popup") {
        return Vec::new();
    }
    let popup = tab(cx, o).read_with(cx, |t, _| t.completion().clone());
    popup.read_with(cx, |p, _| p.items().to_vec())
}
fn labels(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    menu(cx, o).into_iter().map(|c| c.label).collect()
}
/// `word` typed at the end of `before`.
fn after(cx: &mut TestAppContext, before: &str, word: &str) -> Opened {
    let o = opened(cx, "", "", 0);
    place(cx, &o, before, before.len());
    typed(cx, &o, word);
    o
}

#[test]
fn a_site_is_where_keywords_are_and_knows_a_statements_first_word() {
    for (engine, sql, want) in [
        (Engine::Sqlite, "selw", Some(true)),
        (Engine::Sqlite, "  /* c */ -- d\n selw", Some(true)),
        (Engine::Sqlite, "; selw", Some(true)),
        (Engine::Mssql, "SELECT 1; selw", Some(true)),
        (Engine::Mssql, "SELECT 1; -- c\nselw", Some(true)),
        (Engine::Mssql, "SELECT 1\nselw", Some(false)),
        (Engine::Sqlite, "SELECT selw", Some(false)),
        (Engine::Sqlite, "(selw", Some(false)),
        (Engine::Sqlite, "SELECT * FROM selw", None),
        (Engine::Sqlite, "INSERT INTO selw", None),
        (Engine::Sqlite, "SELECT t.selw", None),
        (Engine::Sqlite, "SELECT 'selw", None),
        (Engine::Sqlite, "SELECT \"selw", None),
        (Engine::Sqlite, "-- selw", None),
        (Engine::Sqlite, "/* selw", None),
        (Engine::Postgres, "SELECT $$selw", None),
        (Engine::Sqlite, "", None),
        (Engine::Sqlite, "SELECT ", None),
    ] {
        assert_eq!(
            snippet_site(engine, sql, sql.len()),
            want,
            "{engine:?} {sql:?}"
        );
    }
    assert_eq!(
        snippet_site(Engine::Sqlite, "selw", 9),
        None,
        "past the end"
    );
}

#[test]
fn no_built_in_trigger_starts_a_keyword() {
    for trigger in ["selw", "insv", "updw", "delw", "cte", "exa"] {
        let hit = KEYWORDS
            .iter()
            .find(|k| k.to_lowercase().starts_with(trigger));
        assert_eq!(hit, None, "{trigger}");
    }
}

#[test]
fn a_full_list_gives_up_ordinary_rows_not_snippets() {
    let row = |n: usize| Candidate {
        label: format!("c{n}"),
        insert: format!("c{n}"),
        kind: CandidateKind::Column,
        detail: String::new(),
    };
    let snippets = SnippetSet::built_in().offers(Engine::Sqlite, "selw", true);
    let all = with_snippets((0..MAX_ITEMS).map(row).collect(), &snippets);
    assert_eq!(all.len(), MAX_ITEMS);
    assert_eq!(all[MAX_ITEMS - 2].label, "c98");
    assert_eq!(all[MAX_ITEMS - 1].label, "selw");
    let few = with_snippets(vec![row(0)], &snippets);
    assert_eq!(few.len(), 2);
}

// As many files as a workspace may hold, all matching the one letter typed.
#[test]
fn a_full_workspace_keeps_the_first_row_and_the_built_in_above_its_own() {
    let ws = tempfile::tempdir().unwrap();
    for n in 0..48 {
        write_snippet(ws.path(), &format!("sa{n:02}.sql"), "SELECT 1");
    }
    let loaded = WorkspaceSnippets::load(ws.path());
    assert!(loaded.problems().is_empty(), "{:?}", loaded.problems());
    let snippets = loaded.set().offers(Engine::Sqlite, "s", true);
    let row = |n: usize| Candidate {
        label: format!("c{n}"),
        insert: format!("c{n}"),
        kind: CandidateKind::Column,
        detail: String::new(),
    };
    let all = with_snippets((0..MAX_ITEMS).map(row).collect(), &snippets);
    assert_eq!(all.len(), MAX_ITEMS);
    assert_eq!(all[0].label, "c0");
    let first = all.iter().position(|c| c.detail == "workspace snippet");
    let first = first.expect("a workspace row");
    assert_eq!(all[first - 1].label, "selw");
    assert_eq!(all[first - 1].kind, CandidateKind::Snippet);
    assert_eq!(all.len() - first, 48, "every file has its row");
}

#[gpui_kit::test]
fn a_keyword_still_wins_over_the_snippet_it_begins(cx: &mut TestAppContext) {
    let o = after(cx, "", "sel");
    assert_eq!(labels(cx, &o), ["select", "selw"]);
    press(cx, &o, "enter");
    assert_eq!(text(cx, &o), "select");
    assert_eq!(stop(cx, &o), None);
}

#[gpui_kit::test]
fn a_trigger_typed_in_full_stands_alone_and_is_labelled(cx: &mut TestAppContext) {
    let o = after(cx, "SELECT 1;\n", "selw");
    let rows = menu(cx, &o);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].label, "selw");
    assert_eq!(rows[0].kind, CandidateKind::Snippet);
    assert_eq!(rows[0].detail, "snippet");
}

// Postgres ends the comment at the lone carriage return, so the word starts a statement there;
// SQLite reads it as more comment.
#[gpui_kit::test]
fn a_word_behind_a_carriage_return_is_offered_where_the_engine_ends_the_comment(
    cx: &mut TestAppContext,
) {
    const BEFORE: &str = "SELECT 1; -- c\r";
    let o = opened(cx, "", "", 0);
    let t = tab(cx, &o);
    for (name, offered, code) in [
        ("nopg", &["selw"][..], &["selw"][..]),
        ("lite", &[][..], &[][..]),
    ] {
        cx.update_window(o.win, |_, w, cx| {
            o.shell
                .update(cx, |s, cx| s.switch_tab_connection(&t, name, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
        place(cx, &o, BEFORE, BEFORE.len());
        typed(cx, &o, "selw");
        assert_eq!(labels(cx, &o), offered, "{name}");
        assert_eq!(recoloured(cx, &o), code, "{name}");
        if offered.is_empty() {
            continue;
        }
        press(cx, &o, "enter");
        assert_eq!(text(cx, &o), format!("{BEFORE}{SELW}"));
        assert_eq!(selected(cx, &o), "*");
        assert_eq!(recoloured(cx, &o), ["SELECT *"], "the expansion too");
        press(cx, &o, "tab");
        assert_eq!(selected(cx, &o), "table");
    }
}

#[gpui_kit::test]
fn mid_statement_offers_no_built_in(cx: &mut TestAppContext) {
    let o = after(cx, "SELECT ", "selw");
    assert!(labels(cx, &o).is_empty());
}

#[gpui_kit::test]
fn enter_expands_the_row_and_one_undo_restores_the_trigger(cx: &mut TestAppContext) {
    let o = after(cx, "", "selw");
    press(cx, &o, "enter");
    assert_eq!((text(cx, &o), selected(cx, &o)), (SELW.into(), "*".into()));
    assert_eq!(stop(cx, &o), Some(7..8));
    assert!(labels(cx, &o).is_empty(), "expanding opens no popup");
    press(cx, &o, "ctrl-z");
    assert_eq!((text(cx, &o), selection(cx, &o)), ("selw".into(), 4..4));
}

#[gpui_kit::test]
fn tab_expands_the_row_then_walks_its_stops(cx: &mut TestAppContext) {
    let o = after(cx, "", "SELW");
    press(cx, &o, "tab");
    assert_eq!(text(cx, &o), SELW);
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "table");
}

#[gpui_kit::test]
fn tab_expands_a_row_inside_a_stop_instead_of_stepping_over_it(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    place(cx, &o, "", 0);
    expand(cx, &o, 0..0, "${1:x} ${2:y}");
    typed(cx, &o, "selw");
    assert_eq!(labels(cx, &o), ["selw"]);
    press(cx, &o, "tab");
    assert_eq!(text(cx, &o), format!("{SELW} y"));
    assert_eq!(stop(cx, &o), Some(7..8), "the new snippet's own session");
}

#[gpui_kit::test]
fn a_click_expands_the_row_and_keeps_the_editor_focused(cx: &mut TestAppContext) {
    let o = after(cx, "", "selw");
    assert_eq!(labels(cx, &o), ["selw"]);
    click_id(cx, o.win, ("completion-row", 0usize));
    assert_eq!(text(cx, &o), SELW);
    press(cx, &o, "tab");
    assert_eq!(selected(cx, &o), "table");
}

// The stop is what tells an expansion from the body inserted as plain text.
#[gpui_kit::test]
fn down_and_enter_expand_a_row_below_an_ordinary_one(cx: &mut TestAppContext) {
    let o = after(cx, "", "sel");
    assert_eq!(labels(cx, &o), ["select", "selw"]);
    press(cx, &o, "down");
    press(cx, &o, "enter");
    assert_eq!((text(cx, &o), stop(cx, &o)), (SELW.into(), Some(7..8)));
}

#[gpui_kit::test]
fn a_click_expands_a_row_below_an_ordinary_one(cx: &mut TestAppContext) {
    let o = after(cx, "", "sel");
    assert_eq!(labels(cx, &o), ["select", "selw"]);
    click_id(cx, o.win, ("completion-row", 1usize));
    assert_eq!((text(cx, &o), stop(cx, &o)), (SELW.into(), Some(7..8)));
}

#[gpui_kit::test]
fn a_closed_popup_leaves_the_trigger_and_tab_alone(cx: &mut TestAppContext) {
    let o = after(cx, "", "selw");
    press(cx, &o, "escape");
    press(cx, &o, "tab");
    assert_eq!(text(cx, &o).trim(), "selw", "Tab indents, it never expands");
}
