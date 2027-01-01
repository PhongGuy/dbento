//! Import data from the explorer: the menu item, the picker, the dialog, the run and the prompt.
use std::path::PathBuf;

use std::time::Duration;

use crate::support::{Opened, browsing, click_id, label_of, launched, present, wait_real};
use dbento_app::explorer::part_id;
use dbento_app::runner::{RunnerTuning, StatementEnd};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, SharedString, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT DEFAULT 'none');";

/// The app on `T` with `extra` in `lite`'s table, open down to table `t` at tree row 2.
pub(crate) fn opened(cx: &mut TestAppContext, extra: &str) -> Opened {
    opened_on(cx, T, extra)
}
/// [`opened`] on the setup SQL `setup`.
fn opened_on(cx: &mut TestAppContext, setup: &str, extra: &str) -> Opened {
    let o = launched(cx, setup, extra);
    click_id(cx, o.win, part_id("connection-toggle", "lite"));
    wait_real(cx, "the table row", |cx| {
        label_of(cx, o.win, ("tree-row", 2usize)).as_deref() == Some("lite.main.t")
    });
    o
}
fn csv(o: &Opened, text: &str) -> PathBuf {
    let path = o.files.path().join("in.csv");
    std::fs::write(&path, text).unwrap();
    path
}
/// Table `t`'s rows as `id:name` pairs, NULL as `-`.
pub(crate) fn table(o: &Opened) -> String {
    rusqlite::Connection::open(o.fx.dir.path().join("data/app.db"))
        .unwrap()
        .query_row(
            "SELECT coalesce(group_concat(id || ':' || coalesce(name, '-'), ' '), '') FROM t",
            [],
            |r| r.get(0),
        )
        .unwrap()
}
/// Right-clicks table `t` and picks Import data...
fn menu(cx: &mut TestAppContext, o: &Opened) {
    let row: ElementId = ("tree-row", 2usize).into();
    cx.update_window(o.win, |_, w, cx| w.right_click(row, cx))
        .unwrap();
    cx.run_until_parked();
    click_id(cx, o.win, "tree-menu-import");
}
fn picked(cx: &mut TestAppContext, o: &Opened) -> Option<PathBuf> {
    o.shell
        .read_with(cx, |s, cx| s.import_form(cx).map(|f| f.path().to_owned()))
}

#[gpui_kit::test]
fn picking_a_file_describes_the_table(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    let path = csv(&o, "id,name\n1,a\n");
    menu(cx, &o);
    assert!(cx.did_prompt_for_paths(), "the menu item opens the picker");
    let answer = path.clone();
    cx.simulate_path_prompt_response(move |_| Some(vec![answer.clone()]));
    wait_real(cx, "the described table", |cx| {
        picked(cx, &o) == Some(path.clone())
    });
    let columns = o
        .shell
        .read_with(cx, |s, cx| s.import_form(cx).unwrap().table_columns());
    assert_eq!(
        columns,
        ["id", "name"],
        "the form holds the table's columns"
    );
}

#[gpui_kit::test]
fn a_cancelled_picker_does_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    menu(cx, &o);
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();
    assert_eq!(picked(cx, &o), None, "no form after a cancelled pick");
}

#[gpui_kit::test]
fn a_read_only_connection_greys_the_item_out(cx: &mut TestAppContext) {
    let o = opened(cx, "read_only = true");
    menu(cx, &o);
    assert!(!cx.did_prompt_for_paths(), "a greyed item opens no picker");
}

/// Opens the dialog on `text` through the menu and the picker, and waits for its first preview.
pub(crate) fn dialog(cx: &mut TestAppContext, o: &Opened, text: &str) {
    let path = csv(o, text);
    menu(cx, o);
    cx.simulate_path_prompt_response(move |_| Some(vec![path.clone()]));
    wait_real(cx, "the import dialog", |cx| {
        present(cx, o.win, "import-dialog")
    });
}
/// Preview row `r` as its cells' labels joined " | ", or None before it shows.
fn row(cx: &mut TestAppContext, o: &Opened, r: usize) -> Option<String> {
    let cell = |c: usize| SharedString::from(format!("import-preview-cell-{r}-{c}"));
    let cells: Vec<String> = (0..).map_while(|c| label_of(cx, o.win, cell(c))).collect();
    (!cells.is_empty()).then(|| cells.join(" | "))
}
fn head(cx: &mut TestAppContext, o: &Opened, c: usize) -> Option<String> {
    label_of(cx, o.win, ("import-preview-head", c))
}
fn map(cx: &mut TestAppContext, o: &Opened, i: usize) -> Option<String> {
    label_of(cx, o.win, ("import-map", i))
}

#[gpui_kit::test]
fn the_dialog_previews_the_file_and_maps_by_header(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "ID,name\n1,\"a, b\"\n2,\n");
    wait_real(cx, "the preview", |cx| {
        row(cx, &o, 1).as_deref() == Some("2 | NULL")
    });
    assert_eq!(row(cx, &o, 0).as_deref(), Some("1 | a, b"));
    assert_eq!(
        (head(cx, &o, 0).as_deref(), head(cx, &o, 1).as_deref()),
        (Some("ID"), Some("name")),
        "the file's column names head the preview"
    );
    assert_eq!(
        (map(cx, &o, 0).as_deref(), map(cx, &o, 1).as_deref()),
        (Some("id"), Some("name"))
    );
    assert!(!present(cx, o.win, "import-error"));
}

#[gpui_kit::test]
fn turning_the_header_off_maps_by_position(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "1,a\n2,b\n");
    click_id(cx, o.win, "import-header-off");
    click_id(cx, o.win, "import-header-on");
    click_id(cx, o.win, "import-header-off");
    wait_real(cx, "the headerless preview", |cx| {
        row(cx, &o, 1).as_deref() == Some("2 | b")
    });
    assert_eq!(row(cx, &o, 0).as_deref(), Some("1 | a"));
    assert_eq!(map(cx, &o, 1).as_deref(), Some("name"));
}

#[gpui_kit::test]
fn delimiter_quote_and_null_marker_re_read_the_preview(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id;name\n1;'a;b'\n2;\\N\n");
    wait_real(cx, "the unmapped error", |cx| {
        label_of(cx, o.win, "import-error").as_deref()
            == Some("no file column is mapped to a table column")
    });
    click_id(cx, o.win, "import-delim-semicolon");
    wait_real(cx, "the ragged error", |cx| {
        label_of(cx, o.win, "import-error").as_deref()
            == Some("record 1 (line 2): record has 3 fields, expected 2")
    });
    click_id(cx, o.win, "import-quote-single");
    wait_real(cx, "the quoted preview", |cx| {
        row(cx, &o, 0).as_deref() == Some("1 | a;b")
    });
    assert_eq!(row(cx, &o, 1).as_deref(), Some("2 | \\N"));
    click_id(cx, o.win, "import-null-backslash");
    wait_real(cx, "the NULL marker", |cx| {
        row(cx, &o, 1).as_deref() == Some("2 | NULL")
    });
    assert!(!present(cx, o.win, "import-error"));
}

#[gpui_kit::test]
fn a_mapping_is_changed_from_its_dropdown(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    wait_real(cx, "the mapping", |cx| {
        map(cx, &o, 1).as_deref() == Some("name")
    });
    click_id(cx, o.win, ("import-map", 1usize));
    assert_eq!(
        label_of(cx, o.win, ("import-map-pick", 0usize)).as_deref(),
        Some("skip")
    );
    assert_eq!(
        label_of(cx, o.win, ("import-map-pick", 2usize)).as_deref(),
        Some("name")
    );
    click_id(cx, o.win, ("import-map-pick", 0usize));
    assert_eq!(map(cx, &o, 1).as_deref(), Some("skip"));
    click_id(cx, o.win, ("import-map", 0usize));
    click_id(cx, o.win, ("import-map-pick", 0usize));
    assert_eq!(
        label_of(cx, o.win, "import-error").as_deref(),
        Some("no file column is mapped to a table column")
    );
}

#[gpui_kit::test]
fn a_bad_file_shows_its_error_and_close_closes(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1\n");
    wait_real(cx, "the error", |cx| {
        label_of(cx, o.win, "import-error").as_deref()
            == Some("record 1 (line 2): record has 1 fields, expected 2")
    });
    click_id(cx, o.win, "import-close");
    assert!(!present(cx, o.win, "import-dialog"));
    assert_eq!(picked(cx, &o), None, "closing the dialog drops its form");
    assert_eq!(table(&o), "");
}

#[gpui_kit::test]
fn run_waits_for_the_preview_of_the_current_options(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    let run_disabled = |w: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        w.render_frame(cx);
        // The tree marks only a disabled button; an enabled one carries no flag.
        w.try_find("import-run").map(|e| e.disabled() == Some(true))
    };
    wait_real(cx, "Run enabled on the first preview", |cx| {
        cx.update_window(o.win, |_, w, cx| run_disabled(w, cx))
            .unwrap()
            == Some(false)
    });
    // The click and the check share one turn, so the re-read cannot have landed yet.
    let before = cx
        .update_window(o.win, |_, w, cx| {
            w.click("import-header-off", cx);
            run_disabled(w, cx)
        })
        .unwrap();
    assert_eq!(before, Some(true), "Run waits while the preview is re-read");
    wait_real(cx, "the headerless preview", |cx| {
        row(cx, &o, 0).as_deref() == Some("id | name")
    });
    let after = cx
        .update_window(o.win, |_, w, cx| run_disabled(w, cx))
        .unwrap();
    assert_eq!(after, Some(false), "Run is back once the new preview is in");
}

#[gpui_kit::test]
fn escape_closes_the_dialog_and_drops_its_form(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    assert!(!present(cx, o.win, "import-dialog"));
    assert_eq!(picked(cx, &o), None, "Escape drops the form too");
}

/// Opens the dialog on `text`, waits for its preview and clicks Import.
pub(crate) fn run(cx: &mut TestAppContext, o: &Opened, text: &str) {
    dialog(cx, o, text);
    wait_real(cx, "the preview", |cx| row(cx, o, 0).is_some());
    click_id(cx, o.win, "import-run");
}
fn notice(cx: &mut TestAppContext, o: &Opened, want: &str) {
    wait_real(cx, want, |cx| {
        label_of(cx, o.win, "notice").as_deref() == Some(want)
    });
}

#[gpui_kit::test]
fn commit_adds_the_rows_and_says_so(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    run(cx, &o, "id,name\n1,a\n2,b\n");
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("2 rows added. Locks are held until you choose.")
    );
    assert_eq!(table(&o), "", "nothing is visible before commit");
    click_id(cx, o.win, "apply-commit");
    notice(cx, &o, "2 rows added to t");
    assert_eq!(table(&o), "1:a 2:b");
}

#[gpui_kit::test]
fn roll_back_leaves_the_table_empty(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    run(cx, &o, "id,name\n1,a\n");
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-rollback")
    });
    click_id(cx, o.win, "apply-rollback");
    notice(cx, &o, "Import into t rolled back");
    assert_eq!(table(&o), "");
}

#[gpui_kit::test]
fn a_skipped_column_takes_its_default(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    wait_real(cx, "the mapping", |cx| {
        map(cx, &o, 1).as_deref() == Some("name")
    });
    click_id(cx, o.win, ("import-map", 1usize));
    click_id(cx, o.win, ("import-map-pick", 0usize));
    click_id(cx, o.win, "import-run");
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    click_id(cx, o.win, "apply-commit");
    notice(cx, &o, "1 row added to t");
    assert_eq!(table(&o), "1:none");
}

#[gpui_kit::test]
fn a_refused_value_stays_in_the_dialog(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    run(cx, &o, "id,name\n1,a\n1,b\n");
    wait_real(cx, "the error", |cx| {
        label_of(cx, o.win, "import-error").as_deref()
            == Some("record 2, column \"id\": UNIQUE constraint failed: t.id")
    });
    assert!(present(cx, o.win, "import-dialog") && !present(cx, o.win, "apply-commit"));
    assert_eq!(table(&o), "");
}

#[gpui_kit::test]
fn production_asks_first_and_notes_it_in_the_prompt(cx: &mut TestAppContext) {
    let o = opened(cx, "color = \"red\"");
    run(cx, &o, "id,name\n1,a\n");
    wait_real(cx, "the production ask", |cx| {
        present(cx, o.win, "import-ask-cancel")
    });
    click_id(cx, o.win, "import-ask-cancel");
    assert!(present(cx, o.win, "import-dialog") && !present(cx, o.win, "apply-commit"));
    click_id(cx, o.win, "import-run");
    wait_real(cx, "the production ask again", |cx| {
        present(cx, o.win, "import-ask-run")
    });
    click_id(cx, o.win, "import-ask-run");
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("1 row added. Locks are held until you choose.")
    );
    click_id(cx, o.win, "apply-commit");
    notice(cx, &o, "1 row added to t");
}

pub(crate) fn million() -> String {
    (1..=1_000_000).fold(String::from("id,name\n"), |s, i| s + &format!("{i},n\n"))
}

#[gpui_kit::test]
fn stop_rolls_back_a_running_import(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    run(cx, &o, &million());
    wait_real(cx, "the Stop button", |cx| {
        present(cx, o.win, "import-stop")
    });
    click_id(cx, o.win, "import-stop");
    wait_real(cx, "the cancel", |cx| {
        label_of(cx, o.win, "import-error").is_some_and(|e| e.starts_with("cancelled after"))
    });
    assert!(!present(cx, o.win, "apply-commit"));
    assert_eq!(table(&o), "");
}

#[gpui_kit::test]
fn the_options_and_mapping_are_locked_while_an_import_runs(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    run(cx, &o, &million());
    wait_real(cx, "the run", |cx| present(cx, o.win, "import-progress"));
    let form = |cx: &mut TestAppContext| {
        o.shell.read_with(cx, |s, cx| {
            let f = s.import_form(cx).unwrap();
            (f.header, f.delimiter, f.mapping().to_vec())
        })
    };
    let before = form(cx);
    click_id(cx, o.win, "import-header-off");
    click_id(cx, o.win, "import-delim-semicolon");
    assert_eq!(
        form(cx),
        before,
        "a click on an option does nothing mid-run"
    );
    let map_disabled = cx
        .update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            w.try_find(("import-map", 1usize))
                .map(|e| e.disabled() == Some(true))
        })
        .unwrap();
    assert_eq!(map_disabled, Some(true), "the mapping is disabled mid-run");
    click_id(cx, o.win, "import-stop");
    wait_real(cx, "the cancel", |cx| {
        label_of(cx, o.win, "import-error").is_some_and(|e| e.starts_with("cancelled after"))
    });
    click_id(cx, o.win, "import-header-off");
    assert!(!form(cx).0, "the options are back once the run has ended");
}

#[gpui_kit::test]
fn closing_a_running_import_rolls_it_back(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    run(cx, &o, &million());
    wait_real(cx, "the run", |cx| present(cx, o.win, "import-progress"));
    click_id(cx, o.win, "import-close");
    cx.run_until_parked();
    assert!(!present(cx, o.win, "apply-commit"));
    wait_real(cx, "the rollback", |_| table(&o).is_empty());
}

/// `n` rows of `id,name` numbered from `from`.
fn numbered(from: u64, n: u64) -> String {
    (from..from + n).fold(String::from("id,name\n"), |s, i| s + &format!("{i},n\n"))
}

#[gpui_kit::test]
fn an_import_lets_a_parked_browse_of_its_file_go_first(cx: &mut TestAppContext) {
    let setup = format!(
        "{T} INSERT INTO t(id) WITH RECURSIVE c(i) AS \
         (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 5000) SELECT i FROM c;"
    );
    let o = opened_on(cx, &setup, "");
    // A browse of `t` paused on its first rows, holding the file's shared lock.
    let tuning = RunnerTuning {
        idle_complete: Duration::from_secs(120),
        ..RunnerTuning::default()
    };
    let reader = browsing(cx, &o.fx, "t", tuning, "");
    reader.update(cx, |m, _| m.set_max_rows(Some(100_000)));
    wait_real(cx, "the paused browse", |cx| {
        reader.read_with(cx, |m, _| m.paused().is_some())
    });
    // Big enough that the insert spills its page cache, which a parked read would hold up.
    run(cx, &o, &numbered(100_001, 300_000));
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    // The import let the browse go before it began, so the browse ran on to its end.
    wait_real(cx, "the released browse", |cx| {
        reader.read_with(cx, |m, _| {
            matches!(m.results()[0].store.end(), Some(StatementEnd::Complete(_)))
        })
    });
    click_id(cx, o.win, "apply-commit");
    notice(cx, &o, "300000 rows added to t");
}

/// Opens the dialog on a file `name` holding `bytes`, and waits for it.
fn dialog_on(cx: &mut TestAppContext, o: &Opened, name: &str, bytes: &[u8]) {
    let path = o.files.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    menu(cx, o);
    cx.simulate_path_prompt_response(move |_| Some(vec![path.clone()]));
    wait_real(cx, "the import dialog", |cx| {
        present(cx, o.win, "import-dialog")
    });
}
fn run_enabled(cx: &mut TestAppContext, o: &Opened) -> bool {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find("import-run").map(|e| e.disabled() != Some(true))
    })
    .unwrap()
        == Some(true)
}

#[gpui_kit::test]
fn a_json_lines_file_presets_its_format_and_shows_the_json_options(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog_on(
        cx,
        &o,
        "in.jsonl",
        b"{\"id\": 1, \"name\": \"a\"}\n{\"id\": 2, \"name\": true}\n",
    );
    wait_real(cx, "the JSON preview", |cx| {
        row(cx, &o, 1).as_deref() == Some("2 | true")
    });
    assert_eq!(row(cx, &o, 0).as_deref(), Some("1 | a"));
    assert_eq!(
        (map(cx, &o, 0).as_deref(), map(cx, &o, 1).as_deref()),
        (Some("id"), Some("name"))
    );
    assert!(present(cx, o.win, "import-missing-null") && present(cx, o.win, "import-ignore-extra"));
    assert!(!present(cx, o.win, "import-delim-comma") && !present(cx, o.win, "import-header-on"));
    click_id(cx, o.win, "import-format-csv");
    wait_real(cx, "the CSV options", |cx| {
        present(cx, o.win, "import-delim-comma")
    });
    assert!(!present(cx, o.win, "import-missing-null"));
}

#[gpui_kit::test]
fn a_missing_key_fails_until_missing_keys_are_null(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog_on(
        cx,
        &o,
        "in.jsonl",
        b"{\"id\": 1, \"name\": \"a\"}\n{\"id\": 2}\n",
    );
    wait_real(cx, "the preview", |cx| {
        row(cx, &o, 1).as_deref() == Some("2 | NULL")
    });
    click_id(cx, o.win, "import-run");
    wait_real(cx, "the missing key", |cx| {
        label_of(cx, o.win, "import-error").as_deref()
            == Some(
                "record 2 (line 2): the record has no key \"name\"; tick \"Missing keys are NULL\" to read it as NULL",
            )
    });
    click_id(cx, o.win, "import-missing-null");
    wait_real(cx, "Run after the re-read", |cx| run_enabled(cx, &o));
    assert!(!present(cx, o.win, "import-error"));
    click_id(cx, o.win, "import-run");
    wait_real(cx, "the commit prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    click_id(cx, o.win, "apply-commit");
    notice(cx, &o, "2 rows added to t");
    assert_eq!(table(&o), "1:a 2:-");
}

#[gpui_kit::test]
fn choosing_an_encoding_re_reads_the_preview(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog_on(cx, &o, "in.csv", b"id,name\n1,caf\xe9\n");
    wait_real(cx, "the UTF-8 error", |cx| {
        label_of(cx, o.win, "import-error").as_deref()
            == Some("record 1 (line 2): the file is not valid UTF-8 at byte 13")
    });
    assert_eq!(
        label_of(cx, o.win, "import-encoding").as_deref(),
        Some("Auto (BOM, else UTF-8)")
    );
    click_id(cx, o.win, "import-encoding");
    assert_eq!(
        label_of(cx, o.win, ("import-encoding-pick", 6usize)).as_deref(),
        Some("Windows-1252 (Latin-1)")
    );
    click_id(cx, o.win, ("import-encoding-pick", 6usize));
    wait_real(cx, "the decoded preview", |cx| {
        row(cx, &o, 0).as_deref() == Some("1 | caf\u{e9}")
    });
    assert!(!present(cx, o.win, "import-error"));
}

#[gpui_kit::test]
fn table_column_names_show_escaped_in_the_mapping(cx: &mut TestAppContext) {
    let o = opened_on(
        cx,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, \"na\u{202e}me\" TEXT);",
        "",
    );
    dialog(cx, &o, "id,na\u{202e}me\n1,a\n");
    wait_real(cx, "the mapping", |cx| map(cx, &o, 1).is_some());
    assert_eq!(map(cx, &o, 1).as_deref(), Some("na\\u{202e}me"));
    click_id(cx, o.win, ("import-map", 1usize));
    assert_eq!(
        label_of(cx, o.win, ("import-map-pick", 2usize)).as_deref(),
        Some("na\\u{202e}me")
    );
    // The escaped label is only shown: picking it still maps the real column.
    click_id(cx, o.win, ("import-map-pick", 2usize));
    let mapping = o
        .shell
        .read_with(cx, |s, cx| s.import_form(cx).unwrap().mapping().to_vec());
    assert_eq!(
        mapping,
        [Some("id".to_owned()), Some("na\u{202e}me".to_owned())]
    );
}

#[gpui_kit::test]
fn a_second_import_keeps_the_open_dialog(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    click_id(cx, o.win, "import-header-off");
    let rel = dbento_core::RelationRef::new("main", "t");
    cx.update_window(o.win, |_, w, cx| {
        o.shell
            .update(cx, |s, cx| s.import_data("lite", rel, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        !cx.did_prompt_for_paths(),
        "no second picker while one is open"
    );
    let header = o
        .shell
        .read_with(cx, |s, cx| s.import_form(cx).map(|f| f.header));
    assert_eq!(header, Some(false), "the open dialog keeps its settings");
}

#[gpui_kit::test]
fn a_workspace_closed_during_the_pick_is_not_used(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    let path = csv(&o, "id,name\n1,a\n");
    menu(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.close_workspace(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    cx.simulate_path_prompt_response(move |_| Some(vec![path.clone()]));
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(300));
    cx.run_until_parked();
    assert_eq!(picked(cx, &o), None, "no dialog on a closed workspace");
    assert!(!present(cx, o.win, "import-dialog"));
}

#[gpui_kit::test]
fn a_connection_removed_during_the_pick_says_so(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    let path = csv(&o, "id,name\n1,a\n");
    menu(cx, &o);
    std::fs::write(
        o.fx.dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.other]\nengine = \"sqlite\"\npath = \"data/app.db\"\n",
    )
    .unwrap();
    crate::support::files_changed(cx, &o);
    cx.simulate_path_prompt_response(move |_| Some(vec![path.clone()]));
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("lite is no longer in this workspace, so nothing was opened.")
    );
    assert!(!present(cx, o.win, "import-dialog"));
}

#[gpui_kit::test]
fn picking_the_encoding_in_use_keeps_the_mapping(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    wait_real(cx, "the mapping", |cx| {
        map(cx, &o, 1).as_deref() == Some("name")
    });
    click_id(cx, o.win, ("import-map", 1usize));
    click_id(cx, o.win, ("import-map-pick", 0usize));
    assert_eq!(map(cx, &o, 1).as_deref(), Some("skip"));
    // The menu opens on the encoding in use, so either key picks that one again.
    for key in ["enter", "space"] {
        click_id(cx, o.win, "import-encoding");
        cx.update_window(o.win, |_, w, cx| w.press(key, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            !present(cx, o.win, ("import-encoding-pick", 0usize)),
            "{key} picks and closes the menu"
        );
        wait_real(cx, "a settled preview", |cx| run_enabled(cx, &o));
        assert_eq!(map(cx, &o, 1).as_deref(), Some("skip"), "{key}");
    }
}

#[gpui_kit::test]
fn picking_the_encoding_in_use_reads_a_failed_file_again(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,\"a\n");
    wait_real(cx, "the read error", |cx| {
        present(cx, o.win, "import-error") && !run_enabled(cx, &o)
    });
    csv(&o, "id,name\n1,a\n");
    click_id(cx, o.win, "import-encoding");
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    wait_real(cx, "the preview of the repaired file", |cx| {
        row(cx, &o, 0).as_deref() == Some("1 | a")
    });
    assert!(!present(cx, o.win, "import-error"));
}
