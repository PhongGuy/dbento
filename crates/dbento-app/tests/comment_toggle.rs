use crate::support::{open_connection_row, opened, started};
use dbento_app::comment::toggle_line_comments;
use dbento_app::shell::Shell;
use dbento_core::Engine::{self, *};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use std::ops::Range;

/// [`toggled_on`] an engine that has this `marker` and ends comments at a line feed only.
fn toggled(text: &str, sel: Range<usize>, marker: &str) -> (String, Range<usize>) {
    let engine = match marker {
        "--" => Sqlite,
        "//" => Mongodb,
        "#" => Redis,
        _ => panic!("no engine comments with {marker}"),
    };
    toggled_on(engine, text, sel)
}

/// The text and selection after a toggle over `sel` in `text`; unchanged when the toggle makes
/// no edit.
fn toggled_on(engine: Engine, text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    match toggle_line_comments(text, sel.clone(), engine) {
        Some(edit) => {
            let mut out = text.to_owned();
            out.replace_range(edit.range, &edit.text);
            (out, edit.selection)
        }
        None => (text.to_owned(), sel),
    }
}

#[test]
fn the_caret_line_gets_the_marker_and_the_caret_moves_with_its_text() {
    assert_eq!(
        toggled("select 1;\nselect 2;", 12..12, "--"),
        ("select 1;\n-- select 2;".to_owned(), 15..15)
    );
}

#[test]
fn a_commented_caret_line_loses_the_marker_and_one_space() {
    assert_eq!(
        toggled("select 1;\n-- select 2;", 15..15, "--"),
        ("select 1;\nselect 2;".to_owned(), 12..12)
    );
}

#[test]
fn a_marker_without_a_space_is_removed_alone() {
    assert_eq!(
        toggled("--select 1;", 0..0, "--").0,
        "select 1;",
        "no space follows, so only the marker goes"
    );
    assert_eq!(toggled("--  select 1;", 0..0, "--").0, " select 1;");
}

#[test]
fn a_mix_of_commented_and_plain_lines_comments_them_all() {
    let text = "-- a\nb\n-- c";
    assert_eq!(
        toggled(text, 0..text.len(), "--").0,
        "-- -- a\n-- b\n-- -- c"
    );
}

#[test]
fn all_commented_lines_are_uncommented() {
    let text = "-- a\n--b\n  -- c";
    assert_eq!(toggled(text, 0..text.len(), "--").0, "a\nb\n  c");
}

#[test]
fn the_marker_goes_at_the_least_indented_column_and_keeps_indentation() {
    let text = "    a\n  b\n      c";
    assert_eq!(
        toggled(text, 0..text.len(), "//").0,
        "  //   a\n  // b\n  //     c"
    );
    assert_eq!(
        toggled("  //   a\n  // b\n  //     c", 0..26, "//").0,
        text,
        "toggling back restores the text"
    );
}

#[test]
fn blank_lines_are_left_alone_and_do_not_lower_the_column() {
    let text = "  a\n\n \n  b";
    let (out, _) = toggled(text, 0..text.len(), "#");
    assert_eq!(out, "  # a\n\n \n  # b");
    assert_eq!(toggled(&out, 0..out.len(), "#").0, text);
}

#[test]
fn only_blank_lines_make_no_edit() {
    assert_eq!(toggle_line_comments("\n  \n", 0..4, Sqlite), None);
    assert_eq!(toggle_line_comments("", 0..0, Sqlite), None);
    assert_eq!(toggle_line_comments(" \r\r\n", 0..4, Postgres), None);
}

#[test]
fn a_selection_ending_at_column_zero_leaves_that_line_out() {
    let text = "a\nb\nc";
    let (out, sel) = toggled(text, 0..4, "--");
    assert_eq!(out, "-- a\n-- b\nc");
    assert_eq!(sel, 0..10, "the selection still ends at the start of `c`");
}

#[test]
fn the_selection_keeps_covering_the_same_lines() {
    let text = "select 1;\nselect 2;\nselect 3;";
    // From inside the first line to inside the second.
    let (out, sel) = toggled(text, 3..14, "--");
    assert_eq!(out, "-- select 1;\n-- select 2;\nselect 3;");
    assert_eq!(&out[sel.clone()], "ect 1;\n-- sele");
    let (back, sel) = toggled(&out, sel, "--");
    assert_eq!(back, text);
    assert_eq!(sel, 3..14);
}

#[test]
fn a_selection_from_a_line_start_includes_the_new_marker() {
    let (out, sel) = toggled("a\nb", 0..3, "--");
    assert_eq!(out, "-- a\n-- b");
    assert_eq!(sel, 0..9);
}

#[test]
fn crlf_lines_keep_their_endings() {
    let text = "a\r\nb\r\n";
    assert_eq!(toggled(text, 0..4, "--").0, "-- a\r\n-- b\r\n");
    assert_eq!(toggled("-- a\r\n-- b\r\n", 0..10, "--").0, text);
}

#[test]
fn non_ascii_text_is_cut_on_line_boundaries_only() {
    let text = "æø\n  å";
    let (out, _) = toggled(text, 0..text.len(), "--");
    assert_eq!(out, "-- æø\n--   å");
    assert_eq!(toggled(&out, 0..out.len(), "--").0, text);
}

#[test]
fn code_behind_a_carriage_return_is_commented_where_the_engine_runs_it() {
    for engine in [Postgres, Duckdb, Mssql] {
        let (out, sel) = toggled_on(engine, "a\rb", 0..0);
        assert_eq!(out, "-- a\r-- b", "{engine:?}");
        assert_eq!(toggled_on(engine, &out, sel).0, "a\rb", "{engine:?}");
    }
    for engine in [Sqlite, Libsql, Mysql, Dynamodb] {
        assert_eq!(toggled_on(engine, "a\rb", 0..0).0, "-- a\rb", "{engine:?}");
    }
    for end in ['\r', '\u{85}', '\u{2028}', '\u{2029}'] {
        let text = format!("a{end}  b");
        let commented = format!("// a{end}//   b");
        assert_eq!(toggled_on(Surrealdb, &text, 0..0).0, commented);
        assert_eq!(toggled_on(Surrealdb, &commented, 0..0).0, text);
    }
}

#[test]
fn a_comment_with_code_behind_its_end_is_not_yet_commented_out() {
    let (out, sel) = toggled_on(Postgres, "-- a\rb", 0..0);
    assert_eq!(out, "-- -- a\r-- b");
    assert_eq!(toggled_on(Postgres, &out, sel).0, "-- a\rb");
    assert_eq!(toggled_on(Sqlite, "-- a\rb", 0..0).0, "a\rb");
}

#[test]
fn dashes_mysql_reads_as_two_minus_signs_are_commented_out() {
    assert_eq!(toggled_on(Mysql, "--1", 0..0).0, "-- --1");
    assert_eq!(toggled_on(Mysql, "--\t1", 0..0).0, "\t1");
    assert_eq!(toggled_on(Mysql, "--", 0..0).0, "");
}

#[test]
fn a_line_of_blanks_no_engine_skips_is_commented_out() {
    // Postgres reads a no-break space as a name, so left alone the line would still run.
    assert_eq!(toggled_on(Postgres, "\u{a0}", 0..0).0, "-- \u{a0}");
}

#[test]
fn a_line_of_blanks_the_engine_skips_is_left_alone() {
    for engine in [Postgres, Duckdb, Mysql] {
        assert_eq!(
            toggled_on(engine, "a\n\u{b}\nb", 0..5).0,
            "-- a\n\u{b}\n-- b"
        );
    }
    // SQLite reads a vertical tab as a stray character, so the line would fail if left alone.
    assert_eq!(toggled_on(Sqlite, "\u{b}", 0..0).0, "-- \u{b}");
    for blank in ["\u{b}", "\u{a0}", "\u{2003}"] {
        assert_eq!(
            toggled_on(Mongodb, &format!("a\n{blank}\nb"), 0..4 + blank.len()).0,
            format!("// a\n{blank}\n// b")
        );
    }
}

/// Each engine with its marker and every set of comment ends one of its versions has, written
/// out here so that the toggle is not checked against the table it reads.
const READINGS: [(Engine, &str, &[&[char]]); 11] = [
    (Postgres, "--", &[&['\n', '\r']]),
    (Duckdb, "--", &[&['\n', '\r']]),
    (Mssql, "--", &[&['\n', '\r']]),
    (Sqlite, "--", &[&['\n']]),
    (Libsql, "--", &[&['\n']]),
    (Mysql, "--", &[&['\n']]),
    (Dynamodb, "--", &[&['\n']]),
    (Mongodb, "//", &[&['\n']]),
    (Redis, "#", &[&['\n']]),
    (S3, "#", &[&['\n']]),
    (
        Surrealdb,
        "//",
        &[&['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'], &['\n']],
    ),
];

/// Whether `engine` runs anything of `text`, which opens no string or block comment, when a
/// comment ends at each of `ends`.
fn runs(engine: Engine, marker: &str, ends: &[char], text: &str) -> bool {
    text.split(ends).any(|piece| {
        // SurrealDB and mongosh skip every Unicode blank, some others the vertical tab with the
        // rest of the ASCII ones.
        let code = match engine {
            Surrealdb | Mongodb => piece.trim_start(),
            Postgres | Duckdb | Mysql => {
                piece.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\u{b}')
            }
            Sqlite | Libsql | Mssql | Dynamodb | Redis | S3 => piece.trim_ascii_start(),
        };
        let comment = code.strip_prefix(marker).is_some_and(|after| {
            engine != Mysql || after.is_empty() || after.starts_with(char::is_whitespace)
        });
        !code.is_empty() && !comment
    })
}

/// `new` with its `marker`s taken out wherever `old` does not go on with the same character;
/// equal to `old` when nothing but markers was put in.
fn without_added(old: &str, new: &str, marker: &str) -> String {
    let mut out = String::new();
    let mut rest = new;
    while let Some(c) = rest.chars().next() {
        let added = format!("{marker} ");
        let same = old[out.len()..].starts_with(rest);
        if !same && let Some(after) = rest.strip_prefix(added.as_str()) {
            let kept = old[out.len()..].starts_with(after.chars().next().unwrap_or('\0'));
            if kept {
                rest = after;
                continue;
            }
        }
        if !old[out.len()..].starts_with(c) {
            return format!("{out}<differs>{rest}");
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Every selection in every text here, on every engine: what a toggle comments out no longer
/// runs, only markers are added, the lines around it stay, and a second toggle undoes it.
#[test]
fn nothing_touched_stays_live_and_nothing_but_markers_changes() {
    let ends = [
        "\n", "\r\n", "\r", "\r\r\n", "\u{85}", "\u{2028}", "\u{2029}", "\u{b}", "\u{c}",
    ];
    let shapes = [
        "a@b",
        "  a@\tb@ c",
        "-- a@b",
        "a@-- b",
        "// a@b",
        "# a@b",
        "--a@--b",
        "@ @a",
        "x\nå@  b\ny",
        "\u{a0}@\u{a0}b",
        "a@/* b */@",
    ];
    let mut commented = 0;
    for (engine, marker, readings) in READINGS {
        for (shape, end) in shapes.iter().flat_map(|s| ends.map(|e| (s, e))) {
            let text = shape.replace('@', end);
            let at: Vec<usize> = (0..=text.len())
                .filter(|&i| text.is_char_boundary(i))
                .collect();
            for (from, to) in at
                .iter()
                .flat_map(|&f| at.iter().filter(move |&&t| t >= f).map(move |&t| (f, t)))
            {
                let what = format!("{engine:?} {text:?} {from}..{to}");
                // The lines the selection touches, less one it only reaches the start of.
                let first = text[..from].rfind('\n').map_or(0, |n| n + 1);
                let to_line = to - usize::from(to > from && text[..to].ends_with('\n'));
                let last = text[to_line..]
                    .find('\n')
                    .map_or(text.len(), |n| to_line + n);
                let old = &text[first..last];
                let live = |s: &str| readings.iter().any(|ends| runs(engine, marker, ends, s));

                let Some(edit) = toggle_line_comments(&text, from..to, engine) else {
                    assert!(!live(old), "{what}: left live");
                    continue;
                };
                assert_eq!(edit.range, first..last, "{what}");
                let (out, sel) = toggled_on(engine, &text, from..to);
                if live(old) {
                    commented += 1;
                    assert!(!live(&edit.text), "{what}: {:?} still runs", edit.text);
                    assert_eq!(without_added(old, &edit.text, marker), old, "{what}");
                    assert_eq!(toggled_on(engine, &out, sel).0, text, "{what}: twice");
                } else {
                    // Taking markers off is putting them on, read backwards.
                    let bare = |s: &str| s.replace(marker, "").replace(' ', "");
                    assert_eq!(bare(&edit.text), bare(old), "{what}");
                }
            }
        }
    }
    assert!(commented > 1_000, "only {commented} toggles commented out");
}

/// The window and shell a test drives, from either harness entry point.
struct At {
    win: AnyWindowHandle,
    shell: Entity<Shell>,
}

fn key(cx: &mut TestAppContext, o: &At, k: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(k, cx)).unwrap();
    cx.run_until_parked();
}

fn place(cx: &mut TestAppContext, o: &At, text: &str, sel: Range<usize>) {
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let e = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(text, w, cx));
        e.update(cx, |e, cx| {
            e.focus(w, cx);
            e.set_selected_range(sel, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
}

fn text(cx: &mut TestAppContext, o: &At) -> String {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx))
}

fn selected(cx: &mut TestAppContext, o: &At) -> Range<usize> {
    o.shell.read_with(cx, |s, cx| {
        s.tab().unwrap().read(cx).editor().read(cx).selected_range()
    })
}

const RAW: &str = "select 1;\n  select 2;\nselect 3;";

#[gpui_kit::test]
fn ctrl_slash_comments_the_selected_lines_and_one_undo_restores_them(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let o = At {
        win: o.win,
        shell: o.shell,
    };
    place(cx, &o, RAW, 3..14);
    key(cx, &o, "ctrl-/");
    assert_eq!(text(cx, &o), "-- select 1;\n--   select 2;\nselect 3;");
    key(cx, &o, "ctrl-z");
    assert_eq!(text(cx, &o), RAW);
    assert_eq!(selected(cx, &o), 3..14, "undo puts the selection back");
}

#[gpui_kit::test]
fn ctrl_slash_twice_uncomments_the_caret_line(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let o = At {
        win: o.win,
        shell: o.shell,
    };
    place(cx, &o, RAW, 25..25);
    key(cx, &o, "ctrl-/");
    assert_eq!(text(cx, &o), "select 1;\n  select 2;\n-- select 3;");
    key(cx, &o, "ctrl-/");
    assert_eq!(text(cx, &o), RAW);
    assert_eq!(selected(cx, &o), 25..25);
}

/// A SurrealDB connection that never connects; the tab opens and its preconnect fails quietly.
const SR_CLOSED: &str = "dbento = 1\n[connections.sr]\nengine = \"surrealdb\"\nhost = \"127.0.0.1\"\nport = 9\nnamespace = \"app\"\ndatabase = \"main\"\n";

#[gpui_kit::test]
fn a_surrealdb_tab_comments_with_its_own_marker(cx: &mut TestAppContext) {
    let s = started(cx, SR_CLOSED);
    open_connection_row(cx, s.win, "sr");
    let s = At {
        win: s.win,
        shell: s.shell,
    };
    place(cx, &s, "select * from person", 0..0);
    key(cx, &s, "ctrl-/");
    assert_eq!(text(cx, &s), "// select * from person");
}

#[gpui_kit::test]
fn ctrl_slash_reads_comment_ends_as_the_tabs_engine_does(cx: &mut TestAppContext) {
    let s = started(cx, SR_CLOSED);
    open_connection_row(cx, s.win, "sr");
    let s = At {
        win: s.win,
        shell: s.shell,
    };
    let text_in = "select 1;\rselect 2;\u{2028}select 3;";
    place(cx, &s, text_in, 0..0);
    key(cx, &s, "ctrl-/");
    assert_eq!(
        text(cx, &s),
        "// select 1;\r// select 2;\u{2028}// select 3;"
    );
    key(cx, &s, "ctrl-/");
    assert_eq!(text(cx, &s), text_in);
}
