//! A lone carriage return ends a comment where the engine says so: the verb a result names,
//! completion, the WHERE bar and the editor's colours follow it, and the editor labels it.
use crate::support::{Opened, open_saved, opened, tab_sql};
use dbento_app::browse::and_filter;
use dbento_app::carriage_return::{code_ranges, labels, shown_ranges, styled};
use dbento_app::confirm::code_preview;
use dbento_app::result_body::dml_text;
use dbento_core::Engine::{
    self, Duckdb, Dynamodb, Libsql, Mssql, Mysql, Postgres, Sqlite, Surrealdb,
};
use dbento_core::display_sql;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::highlighter::SyntaxHighlighter;
use gpui_kit::component::input::Rope;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, FontStyle, FontWeight, TestAppContext};
use std::ops::Range;

const AT_CR: [Engine; 4] = [Postgres, Duckdb, Mssql, Surrealdb];
const AT_LF_ONLY: [Engine; 5] = [Mysql, Sqlite, Libsql, Dynamodb, Engine::Mongodb];
const SQL: &str = "SELECT 1; -- c\rDELETE FROM a WHERE id <= 2";

fn slices<'a>(sql: &'a str, ranges: &[Range<usize>]) -> Vec<&'a str> {
    ranges.iter().map(|r| &sql[r.clone()]).collect()
}

#[test]
fn the_verb_is_read_past_a_comment_the_engine_ends_at_a_carriage_return() {
    let sql = "-- c\rDELETE FROM a";
    for engine in AT_CR {
        assert_eq!(dml_text(Some(engine), sql, Some(2)), "2 rows deleted");
        let marked = format!("\u{feff}{sql}");
        assert_eq!(dml_text(Some(engine), &marked, Some(2)), "2 rows deleted");
    }
    for engine in AT_LF_ONLY.map(Some).into_iter().chain([None]) {
        assert_eq!(dml_text(engine, sql, Some(2)), "2 rows affected");
        let next = "-- c\rx\nDELETE FROM a";
        assert_eq!(dml_text(engine, next, Some(2)), "2 rows deleted");
    }
}

#[test]
fn the_verb_is_read_past_every_comment_the_engine_has() {
    for (engine, sql) in [
        (Mysql, "# c\nDELETE FROM a"),
        (Surrealdb, "# c\nDELETE a"),
        (Surrealdb, "// c\nDELETE a"),
    ] {
        assert_eq!(dml_text(Some(engine), sql, Some(2)), "2 rows deleted");
        assert_eq!(dml_text(Some(Sqlite), sql, Some(2)), "2 rows affected");
    }
}

#[test]
fn the_where_bar_reads_code_behind_a_carriage_return() {
    let filter = "-- c\rid = 1 or id = 2";
    for engine in AT_CR {
        assert_eq!(
            and_filter(engine, Some(filter), "a = 1").as_deref(),
            Some("(-- c\rid = 1 or id = 2) AND a = 1"),
            "{engine:?}"
        );
    }
    for engine in AT_LF_ONLY {
        assert_eq!(
            and_filter(engine, Some(filter), "a = 1").as_deref(),
            Some("a = 1 -- c\rid = 1 or id = 2"),
            "{engine:?}"
        );
    }
}

#[test]
fn code_behind_a_carriage_return_is_found_where_the_sql_grammar_misses_it() {
    for engine in [Postgres, Duckdb, Mssql] {
        let got = code_ranges(Some(engine), SQL);
        assert_eq!(
            slices(SQL, &got),
            ["DELETE FROM a WHERE id <= 2"],
            "{engine:?}"
        );
        let two = "-- a\rSELECT 1 -- b\rDELETE FROM t\r\nSELECT 2 -- c\n-- d\r";
        let got = code_ranges(Some(engine), two);
        assert_eq!(slices(two, &got), ["SELECT 1 -- b", "DELETE FROM t"]);
        for none in [
            "-- c\r\nDELETE FROM a",
            "SELECT 1\rFROM a",
            "SELECT '-- c\rx'",
            "/* -- c\r */ SELECT 1",
        ] {
            let got = code_ranges(Some(engine), none);
            assert!(got.is_empty(), "{engine:?} {none:?}: {got:?}");
        }
    }
    for engine in AT_LF_ONLY
        .map(Some)
        .into_iter()
        .chain([Some(Surrealdb), None])
    {
        assert!(code_ranges(engine, SQL).is_empty(), "{engine:?}");
    }
}

#[test]
fn every_lone_carriage_return_is_labelled_and_a_line_break_is_not() {
    let at = |text: &str| -> Vec<(u32, u32)> {
        labels(text)
            .iter()
            .map(|h| (h.position.line, h.position.character))
            .collect()
    };
    assert!(at("SELECT 1;\r\nSELECT 2;\r\n").is_empty());
    // Columns count characters, so an accent and an emoji are one each.
    assert_eq!(
        at("a\r\n\u{e9}\u{1f600}\rb\r\r\n'\r'"),
        [(1, 2), (1, 4), (2, 1)]
    );
}

#[gpui_kit::test]
fn recoloured_code_wears_the_colours_it_would_wear_on_a_line_of_its_own(cx: &mut TestAppContext) {
    crate::support::init(cx);
    cx.update(|cx| {
        let text = Rope::from(SQL);
        let ranges = code_ranges(Some(Duckdb), SQL);
        let got = styled(&text, &ranges, cx);
        // Whole and in order, each piece undoing the comment's own weight and slant.
        assert_eq!(got.first().unwrap().range.start, ranges[0].start);
        assert_eq!(got.last().unwrap().range.end, ranges[0].end);
        assert!(got.windows(2).all(|w| w[0].range.end == w[1].range.start));
        for d in &got {
            assert!(d.style.color.is_some() && d.style.font_weight.is_some());
            assert_eq!(d.style.font_style, Some(FontStyle::Normal));
        }
        let mut own = SyntaxHighlighter::new("sql");
        own.update(None, &Rope::from("DELETE FROM a WHERE id <= 2"), None);
        let keyword = own.styles(&(0..6), &*cx.theme().highlight_theme)[0].1.color;
        assert!(keyword.is_some() && keyword != Some(cx.theme().foreground));
        assert_eq!(got[0].style.color, keyword);
    });
}

#[gpui_kit::test]
fn very_long_code_is_recoloured_plainly(cx: &mut TestAppContext) {
    crate::support::init(cx);
    cx.update(|cx| {
        let sql = format!("-- c\r{}", "SELECT 1; ".repeat(30_000));
        let ranges = code_ranges(Some(Postgres), &sql);
        let got = styled(&Rope::from(sql.as_str()), &ranges, cx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].range, 5..sql.len());
        assert_eq!(got[0].style.color, Some(cx.theme().foreground));
        assert_eq!(got[0].style.font_weight, Some(FontWeight::NORMAL));
        assert_eq!(got[0].style.font_style, Some(FontStyle::Normal));
    });
}

#[gpui_kit::test]
fn code_behind_very_many_comments_is_never_left_as_comment(cx: &mut TestAppContext) {
    crate::support::init(cx);
    cx.update(|cx| {
        let sql = "-- c\rSELECT 1;\r".repeat(5_000);
        let ranges = code_ranges(Some(Postgres), &sql);
        assert_eq!(ranges.len(), 5_000);
        let got = styled(&Rope::from(sql.as_str()), &ranges, cx);
        // The first ones exactly, then one style over the rest, comments included.
        assert_eq!(got.len(), 501);
        assert!(
            got.iter()
                .zip(&ranges)
                .take(500)
                .all(|(d, r)| d.range == *r)
        );
        assert_eq!(got[500].range, ranges[500].start..ranges[4_999].end);
        for d in &got {
            assert_eq!(d.style.color, Some(cx.theme().foreground));
            assert_eq!(d.style.font_style, Some(FontStyle::Normal));
        }
        assert_eq!(labels(&sql).len(), 10_000);
        let few = "-- c\rSELECT 1;\r".repeat(500);
        let ranges = code_ranges(Some(Postgres), &few);
        let got = styled(&Rope::from(few.as_str()), &ranges, cx);
        assert!(got.len() > 500, "500 ranges are still parsed");
    });
}

#[test]
fn the_code_found_is_what_a_plain_search_finds() {
    // Each range runs from behind its return to the nearest of the next line feed and the next
    // comment's end; every piece here is one of those shapes.
    let pieces = ["-- a\r", "SELECT 1", "\n", "-- b\r\n", "\r", "-- c\n", " "];
    let mut seed = 7_usize;
    for _ in 0..500 {
        let mut sql = String::new();
        for _ in 0..12 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            sql.push_str(pieces[(seed >> 33) % pieces.len()]);
        }
        let mut want = Vec::new();
        for (at, _) in sql.match_indices('\r') {
            let line = sql[..at].rfind(['\n', '\r']).map_or(0, |n| n + 1);
            if !sql[line..at].contains("--") || sql[at + 1..].starts_with('\n') {
                continue;
            }
            let mut end = at + 1;
            while let Some(c) = sql[end..].chars().next().filter(|&c| c != '\n') {
                let line = sql[..end].rfind('\r').map_or(0, |n| n + 1);
                if c == '\r' && sql[line..end].contains("--") && !sql[end + 1..].starts_with('\n') {
                    break;
                }
                end += 1;
            }
            let code = sql[at + 1..end].trim_end_matches('\r');
            if !code.is_empty() {
                want.push(at + 1..at + 1 + code.len());
            }
        }
        assert_eq!(code_ranges(Some(Duckdb), &sql), want, "{sql:?}");
    }
}

#[gpui_kit::test]
fn the_run_question_recolours_code_as_the_tabs_engine_reads_it(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let sql = "-- c\rDELETE FROM a";
    let shown = display_sql(sql);
    let code = shown.find("DELETE").unwrap()..shown.len();
    for (run, name, want) in [(1, "nopg", vec![code]), (2, "lite", vec![])] {
        cx.update_window(o.win, |_, w, cx| {
            o.shell
                .update(cx, |s, cx| s.switch_tab_connection(&tab, name, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
        let model = tab.read_with(cx, |t, _| t.model().clone());
        model.update(cx, |m, cx| {
            m.apply(dbento_app::runner::Event::NeedsConfirm {
                run_id: m.run_id(),
                stmt: run,
                sql: sql.into(),
                kinds: Vec::new(),
                analyze: false,
                write: None,
                commits_open: Some(1),
            });
            cx.notify();
        });
        crate::support::wait_real(cx, "the dialog", |cx| {
            crate::support::present(cx, o.win, "confirm-dialog")
        });
        assert_eq!(
            crate::support::label_of(cx, o.win, "confirm-sql").as_deref(),
            Some(shown.as_str())
        );
        assert_eq!(
            tab.read_with(cx, |t, _| t.question_code().to_vec()),
            want,
            "{name}"
        );
        crate::support::click_id(cx, o.win, "confirm-skip");
        cx.run_until_parked();
    }
}

/// The recoloured code of the open tab, pieces that touch joined.
pub(crate) fn recoloured(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    o.shell.read_with(cx, |s, cx| {
        let t = s.tab().unwrap().read(cx);
        let sql = t.sql(cx);
        let mut out: Vec<Range<usize>> = Vec::new();
        for r in t.recoloured(cx) {
            match out.last_mut() {
                Some(last) if last.end == r.start => last.end = r.end,
                _ => out.push(r),
            }
        }
        out.into_iter().map(|r| sql[r].to_owned()).collect()
    })
}

#[gpui_kit::test]
fn the_editor_recolours_on_an_edit_and_a_connection_switch(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let switch = |cx: &mut TestAppContext, name: &str| {
        cx.update_window(o.win, |_, w, cx| {
            o.shell
                .update(cx, |s, cx| s.switch_tab_connection(&tab, name, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    switch(cx, "lite");
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(SQL, w, cx))
    })
    .unwrap();
    assert_eq!(recoloured(cx, &o), [""; 0], "SQLite ends it at a newline");
    switch(cx, "nopg");
    assert_eq!(recoloured(cx, &o), ["DELETE FROM a WHERE id <= 2"]);

    // Typing at either end grows the colours, which a tracked range alone would not.
    let editor = tab.read_with(cx, |t, _| t.editor().clone());
    let insert = |cx: &mut TestAppContext, at: usize, text: &str| {
        cx.update_window(o.win, |_, w, cx| {
            editor.update(cx, |e, cx| {
                e.focus(w, cx);
                e.set_selected_range(at..at, cx);
            });
            w.input(text, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    insert(cx, SQL.len(), "0");
    insert(cx, 0, "x");
    assert_eq!(recoloured(cx, &o), ["DELETE FROM a WHERE id <= 20"]);
    // A dash away from the comment, the text behind it is code to the grammar as well.
    insert(cx, "xSELECT 1; -".len(), " ");
    assert_eq!(recoloured(cx, &o), [""; 0]);
    switch(cx, "lite");
    assert_eq!(recoloured(cx, &o), [""; 0]);
}

#[gpui_kit::test]
fn the_labels_never_reach_a_saved_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let file = open_saved(cx, &o, "nopg", SQL);
    let editor = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| {
            e.focus(w, cx);
            e.set_selected_range(0..0, cx);
            assert!(e.lsp_mut().inlay_hint_provider.is_some());
        });
        w.input(" ", cx);
    })
    .unwrap();
    // Past the kit's debounce, so the labels are drawn when the file is written.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-s", cx))
        .unwrap();
    cx.run_until_parked();
    let want = format!(" {SQL}");
    assert_eq!(tab_sql(cx, &o), want);
    crate::support::wait_real(cx, "the save", |_| {
        std::fs::read_to_string(&file).unwrap() == want
    });
}

#[gpui_kit::test]
fn a_preview_keeps_its_recoloured_code_and_offers_labels(cx: &mut TestAppContext) {
    crate::support::init(cx);
    // The confirm box writes the return as an escape, so its code starts further along; the
    // backslash run and the CRLF check that the ranges move with the text.
    let sql = "-- \\\u{7}\rDELETE FROM a\r\n-- d\rSELECT '\\\u{7}' -- e\\\rSELECT 1";
    let code = code_ranges(Some(Duckdb), sql);
    let shown = display_sql(sql);
    let ranges = shown_ranges(sql, &code);
    assert_eq!(
        slices(&shown, &ranges),
        ["DELETE FROM a", "SELECT '\\\\\\u{7}' -- e\\\\", "SELECT 1"]
    );
    let win = cx.add_window(|_, _| gpui_kit::Empty);
    let editor: Entity<_> = win
        .update(cx, |_, w, cx| {
            code_preview(&shown, "sql", ranges.clone(), w, cx)
        })
        .unwrap();
    cx.run_until_parked();
    editor.update(cx, |e, _| {
        assert_eq!(e.value().as_ref(), shown);
        assert!(e.lsp_mut().inlay_hint_provider.is_some());
    });
}
