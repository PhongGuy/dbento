//! Loaded rows written through core's encoders, without the GPUI pane.
#[cfg(unix)]
use crate::file_locks::{in_a_child_with_small_files, told};
use crate::support;
use dbento_app::export::{
    Done, Failed, Rest, Written, export_file_name, export_kind, export_notice, export_rows,
    failed_notice, land_error_text,
};
use dbento_app::results::ResultStore;
use dbento_core::LandError;
use dbento_core::export::{ExportFormat, ExportFormatKind};
use dbento_core::file_look::EngineHold;
use std::path::Path;

fn store(sql: &str) -> ResultStore {
    let (columns, batches) = support::batches(sql);
    let mut s = ResultStore::new(columns);
    for b in batches {
        s.push(b);
    }
    s
}

/// What `dir` holds, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn exported(store: &ResultStore, format: ExportFormat) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out");
    export_rows(store, &format, &path, false, None).unwrap();
    std::fs::read_to_string(&path).unwrap()
}

#[test]
fn loaded_rows_escape_formulas_only_when_asked() {
    let s = store("SELECT '=1+1' AS f, -5 AS n");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out");
    export_rows(&s, &ExportFormat::Csv, &path, true, None).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "f,n\n'=1+1,-5\n");
    assert_eq!(exported(&s, ExportFormat::Csv), "f,n\n=1+1,-5\n");
}

#[test]
fn loaded_rows_write_through_core_and_end_in_a_newline() {
    let s = store("SELECT 1 AS a, 'x,y' AS b UNION ALL SELECT 2, NULL");
    assert_eq!(exported(&s, ExportFormat::Csv), "a,b\n1,\"x,y\"\n2,\n");
    assert_eq!(
        exported(&s, ExportFormat::Json),
        "[\n  {\"a\": 1, \"b\": \"x,y\"},\n  {\"a\": 2, \"b\": null}\n]\n"
    );
    assert_eq!(
        exported(&s, ExportFormat::Markdown),
        "| a | b |\n| --- | --- |\n| 1 | x,y |\n| 2 | NULL |\n"
    );
    assert_eq!(
        exported(&s, ExportFormat::JsonLines),
        "{\"a\": 1, \"b\": \"x,y\"}\n{\"a\": 2, \"b\": null}\n"
    );
}

#[test]
fn a_tsv_export_matches_the_tsv_copy() {
    let s = store("SELECT 1 AS a, 'x\ty' AS b, '' AS c UNION ALL SELECT 2, NULL, 'z'");
    assert_eq!(
        exported(&s, ExportFormat::Tsv),
        "a\tb\tc\n1\t\"x\ty\"\t\n2\t\tz\n"
    );
}

#[test]
fn csv_export_quotes_empty_text_and_leaves_null_bare() {
    let s = store(
        "SELECT 1 AS a, '' AS b, NULL AS c UNION ALL SELECT 2, 'a,\"b\"' || char(10) || 'c', 'æø 日本'",
    );
    assert_eq!(
        exported(&s, ExportFormat::Csv),
        "a,b,c\n1,\"\",\n2,\"a,\"\"b\"\"\nc\",æø 日本\n"
    );
    assert_eq!(
        exported(&s, ExportFormat::Json),
        "[\n  {\"a\": 1, \"b\": \"\", \"c\": null},\n  {\"a\": 2, \"b\": \"a,\\\"b\\\"\\nc\", \"c\": \"æø 日本\"}\n]\n"
    );
}

#[test]
fn an_xlsx_export_is_a_workbook() {
    let s = store("SELECT 1 AS a UNION ALL SELECT 2");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.xlsx");
    let written = export_rows(&s, &ExportFormat::Xlsx, &path, false, None).unwrap();
    assert_eq!(
        written,
        Written {
            rows: 2,
            sheet_full: false,
            cells_cut: 0
        }
    );
    assert!(
        std::fs::read(&path).unwrap().starts_with(b"PK\x03\x04"),
        "a zip"
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "no temp file left"
    );
}

#[test]
fn a_known_extension_wins_over_the_chosen_kind() {
    use ExportFormatKind as K;
    assert_eq!(export_kind(K::Csv, Path::new("/w/r.json")), K::Json);
    assert_eq!(export_kind(K::Markdown, Path::new("/w/r.txt")), K::Markdown);
    assert_eq!(export_kind(K::Json, Path::new("/w/r.XLSX")), K::Xlsx);
    assert_eq!(export_kind(K::Insert, Path::new("/w/t.csv")), K::Csv);
    assert_eq!(export_kind(K::Tsv, Path::new("/w/r")), K::Tsv);
    assert_eq!(export_file_name(Some("orders"), K::Markdown), "orders.md");
    assert_eq!(export_file_name(None, K::Xlsx), "result.xlsx");
}

#[test]
fn the_notice_says_what_was_left_out() {
    let done = |rows, rest| Done {
        rows,
        rest,
        whole: false,
        sheet_full: false,
        cells_cut: 0,
        left_out: None,
        unsearched: 0,
    };
    assert_eq!(
        export_notice(&done(2, Rest::None), "rows.json"),
        "Exported 2 rows to rows.json"
    );
    assert_eq!(
        export_notice(&done(1_230, Rest::Fetchable), "orders.tsv"),
        "Exported the 1,230 loaded rows to orders.tsv; the result has more. Fetch all first to export everything."
    );
    assert_eq!(
        export_notice(&done(1, Rest::Withheld), "orders.tsv"),
        "Exported the 1 loaded row to orders.tsv; the result has more."
    );
    let full = Done {
        rows: 268_435_200,
        rest: Rest::None,
        whole: false,
        sheet_full: true,
        cells_cut: 0,
        left_out: None,
        unsearched: 0,
    };
    assert_eq!(
        export_notice(&full, "big.xlsx"),
        "Exported 268,435,200 rows to big.xlsx. XLSX holds no more sheets; the rest was left out."
    );
    let cut = Done {
        rows: 2,
        rest: Rest::None,
        whole: false,
        sheet_full: false,
        cells_cut: 3,
        left_out: None,
        unsearched: 0,
    };
    assert_eq!(
        export_notice(&cut, "r.xlsx"),
        "Exported 2 rows to r.xlsx. 3 cells were cut to 32,767 characters, the XLSX limit."
    );
    assert_eq!(
        export_notice(
            &Done {
                cells_cut: 1,
                ..cut
            },
            "r.xlsx"
        ),
        "Exported 2 rows to r.xlsx. 1 cell was cut to 32,767 characters, the XLSX limit."
    );
    assert_eq!(
        failed_notice(0, "out.csv", "No such file or directory (os error 2)"),
        "Export failed after 0 rows: No such file or directory (os error 2); out.csv was not changed"
    );
}

#[test]
fn a_partial_export_points_at_whole_result_when_it_is_offered() {
    let done = |rest| Done {
        rows: 1_000,
        rest,
        whole: true,
        sheet_full: false,
        cells_cut: 0,
        left_out: None,
        unsearched: 0,
    };
    let more = "Exported the 1,000 loaded rows to o.csv; the result has more. \
        Pick Whole result in Export to write everything.";
    assert_eq!(export_notice(&done(Rest::Fetchable), "o.csv"), more);
    assert_eq!(export_notice(&done(Rest::Withheld), "o.csv"), more);
    assert_eq!(
        export_notice(&done(Rest::None), "o.csv"),
        "Exported 1,000 rows to o.csv",
        "a complete export suggests nothing"
    );
}

#[test]
fn a_snapshot_renders_the_same_export_on_another_thread() {
    let mut s = store("SELECT 1 AS a, 'x' AS b UNION ALL SELECT 3, 'z' UNION ALL SELECT 2, NULL");
    s.sort_local(0, true);
    let want = (
        exported(&s, ExportFormat::Csv),
        exported(&s, ExportFormat::Json),
    );
    let snap = s.snapshot();
    for b in support::batches("SELECT 9 AS a, 'late' AS b").1 {
        s.push(b);
    }
    let got = std::thread::spawn(move || {
        (
            exported(&snap, ExportFormat::Csv),
            exported(&snap, ExportFormat::Json),
        )
    })
    .join()
    .unwrap();
    assert_eq!(got, want);
    assert_eq!(got.0, "a,b\n3,z\n2,\n1,x\n");
}

#[test]
fn a_failed_export_leaves_the_old_file_and_no_temp() {
    let s = store("SELECT 1 AS a");
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.csv");
    std::fs::write(&p, "old").unwrap();
    export_rows(&s, &ExportFormat::Csv, &p, false, None).unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\n1\n");
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "no temp file left"
    );
    let failed: Failed = export_rows(
        &s,
        &ExportFormat::Csv,
        &dir.path().join("missing/out.csv"),
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(failed.rows, 0);
    assert!(!failed.reason.is_empty(), "the reason is named");
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["out.csv"], "the old file stays and no temp is left");
}

#[cfg(unix)]
#[test]
fn a_folder_that_takes_no_file_is_named_and_the_old_file_stays() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = store("SELECT 1 AS a");
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.csv");
    std::fs::write(&p, "old").unwrap();
    // A read-only folder refuses the temp sibling, so the export fails before the rename.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let probe = std::fs::write(dir.path().join("probe"), "");
    let failed = export_rows(&s, &ExportFormat::Csv, &p, false, None);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(probe.is_err(), "run this as a user, not root");
    let says = failed.unwrap_err().reason;
    let starts = format!(
        "no file can be created in {}, so choose another folder",
        dir.path().display()
    );
    assert!(says.starts_with(&starts), "{says}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "old");
    assert_eq!(names(dir.path()), ["out.csv"]);
}

/// A full disk, as a limit on the size of a file in a process of its own.
#[cfg(unix)]
#[test]
fn an_export_that_fails_halfway_leaves_the_old_file_whole() {
    use std::os::unix::fs::PermissionsExt as _;
    const NAME: &str = "export_rows::an_export_that_fails_halfway_leaves_the_old_file_whole";
    if let Some(p) = told() {
        let many = store(
            "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 50000) \
             SELECT x, 'some text' AS t FROM r",
        );
        let failed = export_rows(&many, &ExportFormat::Csv, &p, false, None).unwrap_err();
        assert!(failed.rows > 0, "{failed:?}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.csv");
    std::fs::write(&p, "old").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    in_a_child_with_small_files(NAME, &p);
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "old");
    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o640, "got {mode:o}");
    assert_eq!(names(dir.path()), ["out.csv"], "no temp file left");
}

#[cfg(unix)]
#[test]
fn an_export_creates_a_new_file_through_the_umask() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("new.csv");
    // SAFETY: umask has no memory-safety preconditions.
    let old = unsafe { libc::umask(0o027) };
    let written = export_rows(&store("SELECT 1 AS a"), &ExportFormat::Csv, &p, false, None);
    unsafe { libc::umask(old) };
    written.unwrap();
    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o666 & !0o027, "got {mode:o}");
}

#[cfg(unix)]
#[test]
fn an_export_keeps_an_overwritten_files_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.csv");
    std::fs::write(&p, "old").unwrap();
    for keeps in [0o640, 0o600] {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(keeps)).unwrap();
        export_rows(&store("SELECT 1 AS a"), &ExportFormat::Csv, &p, false, None).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, keeps, "got {mode:o}");
    }
}

/// The connection's last write commits after the refusal, and its rows are where others find them.
#[test]
fn an_export_never_replaces_an_open_database_or_its_working_files() {
    let one = store("SELECT 1 AS a");
    for (end, mode, says) in [
        ("", "DELETE", "app.db is a database file"),
        ("", "WAL", "app.db is a database file"),
        ("-wal", "WAL", "app.db-wal belongs to the database app.db"),
        ("-shm", "WAL", "app.db-shm belongs to the database app.db"),
        (
            "-journal",
            "DELETE",
            "app.db-journal belongs to the database app.db",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.db");
        let hold = EngineHold::new();
        let c = rusqlite::Connection::open(&file).unwrap();
        c.execute_batch(&format!(
            "PRAGMA journal_mode = {mode}; CREATE TABLE t(a); \
             BEGIN IMMEDIATE; INSERT INTO t VALUES (1)"
        ))
        .unwrap();
        let to = dir.path().join(format!("app.db{end}"));
        assert!(to.exists(), "{mode} {end}");
        let failed = export_rows(&one, &ExportFormat::Csv, &to, false, None).unwrap_err();
        assert_eq!(failed.rows, 0);
        assert!(failed.reason.starts_with(says), "{}", failed.reason);
        c.execute_batch("COMMIT").unwrap();
        drop(c);
        drop(hold);
        let c = rusqlite::Connection::open(&file).unwrap();
        let rows = c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0));
        assert_eq!(rows, Ok(1), "{mode} {end}");
        drop(c);
        assert_eq!(names(dir.path()), ["app.db"], "no temp file left");
    }
}

#[cfg(unix)]
#[test]
fn an_export_through_a_link_keeps_the_link() {
    let one = store("SELECT 1 AS a");
    let dir = tempfile::tempdir().unwrap();
    let at = |n: &str| dir.path().join(n);
    std::fs::write(at("plain.csv"), "old").unwrap();
    std::os::unix::fs::symlink(at("plain.csv"), at("link.csv")).unwrap();
    std::os::unix::fs::symlink(at("missing.csv"), at("dangling.csv")).unwrap();
    export_rows(&one, &ExportFormat::Csv, &at("link.csv"), false, None).unwrap();
    assert_eq!(std::fs::read_to_string(at("plain.csv")).unwrap(), "a\n1\n");
    let failed =
        export_rows(&one, &ExportFormat::Csv, &at("dangling.csv"), false, None).unwrap_err();
    let says = "dangling.csv is a link to a file that does not exist";
    assert!(failed.reason.starts_with(says), "{}", failed.reason);
    for link in ["link.csv", "dangling.csv"] {
        assert!(std::fs::symlink_metadata(at(link)).unwrap().is_symlink());
    }
    assert_eq!(names(dir.path()), ["dangling.csv", "link.csv", "plain.csv"]);
}

#[test]
fn a_file_that_could_not_be_replaced_is_said_to_be_unchanged() {
    let failed = |kind: std::io::ErrorKind| {
        land_error_text(&LandError::Io {
            path: "/w/out.csv".into(),
            source: kind.into(),
        })
    };
    assert_eq!(
        failed(std::io::ErrorKind::StorageFull),
        "cannot write out.csv: no storage space; out.csv was not changed"
    );
    let hint = if cfg!(windows) {
        "; close it in other programs"
    } else {
        ""
    };
    assert_eq!(
        failed(std::io::ErrorKind::PermissionDenied),
        format!("cannot write out.csv: permission denied{hint}; out.csv was not changed")
    );
}

#[test]
fn two_exports_to_one_file_leave_one_of_them_whole() {
    let stores = ["a", "b"].map(|t| {
        store(&format!(
            "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2000) \
             SELECT '{t}' AS t FROM r"
        ))
    });
    let whole = stores.each_ref().map(|s| exported(s, ExportFormat::Csv));
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.csv");
    for _ in 0..20 {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for s in stores.each_ref().map(ResultStore::snapshot) {
                let (barrier, p) = (&barrier, &p);
                scope.spawn(move || {
                    barrier.wait();
                    // Windows may deny the rename while the other export has the file open.
                    match export_rows(&s, &ExportFormat::Csv, p, false, None) {
                        Err(e) if cfg!(windows) && e.reason.contains("permission denied") => {}
                        ended => drop(ended.unwrap()),
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(whole.contains(&text), "torn");
    }
    assert_eq!(names(dir.path()), ["out.csv"], "no temp file left");
}

#[test]
fn the_notice_of_a_filtered_export_counts_what_was_left_out() {
    let done = |rows, left_out, rest| Done {
        rows,
        rest,
        whole: false,
        sheet_full: false,
        cells_cut: 0,
        left_out: Some(left_out),
        unsearched: 0,
    };
    assert_eq!(
        export_notice(&done(12, 988, Rest::None), "x.csv"),
        "Exported 12 filtered rows to x.csv; the column filters left out 988 loaded rows."
    );
    assert_eq!(
        export_notice(&done(1, 1, Rest::Fetchable), "x.csv"),
        "Exported 1 filtered row to x.csv; the column filters left out 1 loaded row. \
         More rows are not loaded."
    );
    assert_eq!(
        export_notice(&done(3, 0, Rest::Withheld), "x.csv"),
        "Exported 3 filtered rows to x.csv; the column filters left out 0 loaded rows. \
         More rows are not loaded."
    );
}
