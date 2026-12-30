//! The AI page's model: paths, the workspace snapshot, the serialized writer and the text helpers.
use dbento_app::ai_settings::{
    AiEditError, AiPageContext, EditQueue, LogConnection, QueuedEdit, ceiling_hint, clip_error,
    edit_stamped, log_row, log_time_in, parse_ceiling, production_text, read_stamped, show_ceiling,
};
use dbento_app::app::AppPaths;
use dbento_core::{
    AuditOutcome, EditPolicyError, Limit, PolicyEdit, TuningAudit, Workspace, WorkspacePolicy,
    append_tuning_audit, read_tuning_log,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const TOML: &str = "dbento = 1\n\
[folders.\"Prod\"]\ncolor = \"red\"\n\
[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n\
[connections.shop]\nengine = \"sqlite\"\npath = \"shop.db\"\nfolder = \"Prod\"\n\
[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\ncolor = \"red\"\ndatabases = [\"app\", \"booking\"]\n";

struct Fx {
    _ws: tempfile::TempDir,
    _state: tempfile::TempDir,
    ctx: AiPageContext,
    dir: PathBuf,
}
fn fx() -> Fx {
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(ws.path().join("dbento.toml"), TOML).unwrap();
    let w = Workspace::open(ws.path()).unwrap();
    let dir = w.dir().to_path_buf();
    let ctx = AiPageContext::new(AppPaths::in_dir(state.path()), Some(Arc::new(w)));
    Fx {
        _ws: ws,
        _state: state,
        ctx,
        dir,
    }
}
fn raw(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn key(dir: &Path) -> String {
    dir.to_string_lossy().into_owned()
}
/// Makes `edit` as a page that shows what the file holds now.
fn edit(f: &Fx, edit: PolicyEdit) -> Result<WorkspacePolicy, AiEditError> {
    let seen = read_stamped(f.ctx.paths(), &f.dir).result;
    edit_stamped(f.ctx.paths(), &f.dir, &seen.unwrap_or_default(), edit).result
}
fn lock_file(f: &Fx) -> PathBuf {
    f.ctx
        .paths()
        .ai_policy
        .with_file_name("ai_policy.json.lock")
}

#[test]
fn app_paths_name_the_policy_and_the_log() {
    let p = AppPaths::in_dir(Path::new("/s"));
    assert_eq!(p.ai_policy, Path::new("/s/ai_policy.json"));
    assert_eq!(p.ai_tuning, Path::new("/s/ai_tuning.jsonl"));
}

#[test]
fn the_context_lists_red_connections_and_classifies_names_like_mcp() {
    let f = fx();
    assert_eq!(f.ctx.dir(), Some(f.dir.as_path()));
    assert_eq!(f.ctx.production(), ["pg", "shop"]);
    assert_eq!(f.ctx.classify(None), LogConnection::Session);
    assert_eq!(f.ctx.classify(Some("lite")), LogConnection::Known);
    assert_eq!(f.ctx.classify(Some("shop")), LogConnection::Production);
    assert_eq!(
        f.ctx.classify(Some("pg/app")),
        LogConnection::Production,
        "a derived child"
    );
    assert_eq!(
        f.ctx.classify(Some("pg/nope")),
        LogConnection::Unknown,
        "not listed"
    );
    assert_eq!(f.ctx.classify(Some("made-up")), LogConnection::Unknown);
    let none = AiPageContext::new(AppPaths::in_dir(Path::new("/s")), None);
    assert_eq!(none.dir(), None);
    assert!(none.production().is_empty());
    assert_eq!(none.classify(Some("lite")), LogConnection::Unknown);
}

#[test]
fn an_edit_changes_only_this_workspace_and_keeps_the_rest() {
    let f = fx();
    let path = &f.ctx.paths().ai_policy;
    let export = json!({"enabled": true, "future": 1});
    std::fs::write(
        path,
        json!({"v": 1, "workspaces": {
        key(&f.dir): {"export": export},
        "/elsewhere": {"enabled": true, "limits": {"cell_cut": {"locked": true}}}}})
        .to_string(),
    )
    .unwrap();
    let saved = edit(&f, PolicyEdit::Enabled(true)).expect("edits");
    assert!(saved.enabled());
    let r = raw(path);
    assert_eq!(r["workspaces"][key(&f.dir)]["enabled"], true);
    assert_eq!(r["workspaces"][key(&f.dir)]["export"], export);
    assert_eq!(r["workspaces"]["/elsewhere"]["enabled"], true);
    assert_eq!(
        r["workspaces"]["/elsewhere"]["limits"]["cell_cut"]["locked"],
        true
    );
}

#[test]
fn each_edit_starts_from_the_file_as_it_is_now() {
    let f = fx();
    let path = f.ctx.paths().ai_policy.clone();
    edit(&f, PolicyEdit::Enabled(true)).unwrap();
    let mut hand = raw(&path);
    hand["workspaces"]["/hand"] = json!({"enabled": true});
    hand["workspaces"][key(&f.dir)]["limits"]["timeout"]["locked"] = json!(true);
    std::fs::write(&path, hand.to_string()).unwrap();
    let saved = edit(&f, PolicyEdit::Locked(Limit::MaxRows, true)).unwrap();
    assert!(saved.locked(Limit::Timeout) && saved.locked(Limit::MaxRows) && saved.enabled());
    assert_eq!(raw(&path)["workspaces"]["/hand"]["enabled"], true);
}

#[test]
fn an_edit_returns_the_clamped_saved_entry() {
    let f = fx();
    let saved = edit(&f, PolicyEdit::Ceiling(Limit::MaxRows, 99_999)).unwrap();
    assert_eq!(saved.ceiling(Limit::MaxRows), Some(5000));
    assert_eq!(
        raw(&f.ctx.paths().ai_policy)["workspaces"][key(&f.dir)]["limits"]["max_rows"]["ceiling"],
        5000
    );
}

#[test]
fn an_unreadable_policy_is_never_written() {
    let f = fx();
    let path = &f.ctx.paths().ai_policy;
    std::fs::write(path, "{\"v\":1,").unwrap();
    let e = edit(&f, PolicyEdit::Enabled(true)).expect_err("unreadable");
    assert!(
        matches!(e, AiEditError::Edit(EditPolicyError::Read(_))),
        "{e:?}"
    );
    let says = e.to_string();
    assert!(
        says.starts_with("The AI settings were not saved: "),
        "{says}"
    );
    assert_eq!(std::fs::read(path).unwrap(), b"{\"v\":1,");
}

#[test]
fn concurrent_edits_lose_nothing() {
    let f = fx();
    let limits = [
        Limit::DefaultRows,
        Limit::MaxRows,
        Limit::ByteBudget,
        Limit::CellCut,
        Limit::Timeout,
    ];
    std::thread::scope(|s| {
        for limit in limits {
            let (paths, dir) = (f.ctx.paths().clone(), f.dir.clone());
            s.spawn(move || {
                for _ in 0..10 {
                    let edit = PolicyEdit::Locked(limit, true);
                    edit_stamped(&paths, &dir, &WorkspacePolicy::default(), edit)
                        .result
                        .unwrap();
                }
            });
        }
    });
    let saved = read_stamped(f.ctx.paths(), &f.dir).result.unwrap();
    for limit in limits {
        assert!(saved.locked(limit), "{limit:?}");
    }
}

#[test]
fn stamps_follow_the_order_edits_reached_the_disk() {
    let f = fx();
    let mut done: Vec<_> = std::thread::scope(|s| {
        let edits = Limit::ALL.map(|limit| {
            let (paths, dir) = (f.ctx.paths(), &f.dir);
            s.spawn(move || {
                let edit = PolicyEdit::Locked(limit, true);
                edit_stamped(paths, dir, &WorkspacePolicy::default(), edit)
            })
        });
        edits.map(|e| e.join().unwrap()).into()
    });
    done.sort_by_key(|d| d.stamp);
    let saved: Vec<_> = done.iter().map(|d| d.result.as_ref().unwrap()).collect();
    for (n, entry) in saved.iter().enumerate() {
        let locks = Limit::ALL.iter().filter(|&&l| entry.locked(l)).count();
        assert_eq!(locks, n + 1, "each edit saw those with a lower stamp");
    }
    let read = read_stamped(f.ctx.paths(), &f.dir);
    assert!(
        read.stamp > done.last().unwrap().stamp,
        "a read takes its place in the same order"
    );
    assert_eq!(
        &read.result.expect("reads"),
        *saved.last().unwrap(),
        "the newest stamp is what is on disk"
    );
}

#[test]
fn queued_edits_run_in_the_order_they_were_made() {
    let f = fx();
    let queue = EditQueue::default();
    let mut seen = WorkspacePolicy::default();
    for (id, rows) in [(1, 2000), (2, 3000), (3, 2500)] {
        let edit = PolicyEdit::Ceiling(Limit::MaxRows, rows);
        let next = seen.with(edit);
        queue.push(QueuedEdit { id, seen, edit });
        seen = next;
    }
    for id in 1..=3 {
        let (ran, done) = queue.run_next(f.ctx.paths(), &f.dir).expect("one waits");
        assert_eq!(ran.id, id);
        done.result.expect("each saw the one before it");
    }
    assert!(queue.run_next(f.ctx.paths(), &f.dir).is_none());
    let saved = read_stamped(f.ctx.paths(), &f.dir).result.unwrap();
    assert_eq!(saved.ceiling(Limit::MaxRows), Some(2500));
}

/// Asserts that no edit, a tightening included, gets past the lock in its way.
fn refuses_all(f: &Fx, is: impl Fn(&AiEditError) -> bool) {
    let path = &f.ctx.paths().ai_policy;
    let before = std::fs::read(path).unwrap();
    for change in [
        PolicyEdit::Enabled(false),
        PolicyEdit::Locked(Limit::MaxRows, true),
        PolicyEdit::Ceiling(Limit::CellCut, 9000),
    ] {
        let e = edit(f, change).expect_err("no lock, no edit");
        assert!(is(&e), "{e:?}");
        assert_eq!(std::fs::read(path).unwrap(), before, "{change:?}");
    }
}

#[test]
fn an_edit_is_refused_while_another_holds_the_lock() {
    let f = fx();
    edit(&f, PolicyEdit::Enabled(true)).unwrap();
    // A second handle keeps this process out just as another process would.
    let held = std::fs::File::create(lock_file(&f)).unwrap();
    held.lock().unwrap();
    refuses_all(&f, |e| {
        matches!(e, AiEditError::Busy) && e.to_string() == "Another window is saving; try again."
    });
    held.unlock().unwrap();
    assert!(!edit(&f, PolicyEdit::Enabled(false)).unwrap().enabled());
}

#[test]
fn an_edit_is_refused_where_the_file_cannot_be_locked() {
    let f = fx();
    edit(&f, PolicyEdit::Enabled(true)).unwrap();
    std::fs::remove_file(lock_file(&f)).unwrap();
    std::fs::create_dir(lock_file(&f)).unwrap();
    refuses_all(&f, |e| {
        matches!(e, AiEditError::LockUnavailable { .. })
            && e.to_string().contains("ai_policy.json by hand")
    });
}

#[test]
fn a_stale_loosening_says_another_window_changed_the_settings() {
    let f = fx();
    let seen = WorkspacePolicy::default();
    edit(&f, PolicyEdit::Ceiling(Limit::MaxRows, 5000)).unwrap();
    let on = PolicyEdit::Enabled(true);
    let e = edit_stamped(f.ctx.paths(), &f.dir, &seen, on)
        .result
        .expect_err("the page showed a lower ceiling");
    assert!(e.is_changed(), "{e:?}");
    assert!(e.to_string().starts_with("Another Dbento window changed"));
    assert_eq!(
        raw(&f.ctx.paths().ai_policy)["workspaces"][key(&f.dir)]["enabled"],
        Value::Null
    );
}

#[test]
fn a_shown_error_is_one_short_plain_line() {
    assert_eq!(clip_error("bad file"), "bad file");
    assert_eq!(clip_error("a\nb\u{7}c"), "a b c");
    assert_eq!(clip_error("a\u{202E}b\u{200B}c\u{2028}d"), "a b c d");
    let long = "é".repeat(1000);
    let clipped = clip_error(&long);
    assert_eq!(clipped.chars().count(), 200);
    assert!(clipped.ends_with('…'));
}

#[test]
fn ceilings_read_and_show_in_rows_or_kib() {
    assert_eq!(parse_ceiling(Limit::MaxRows, " 1500 "), Some(1500));
    assert_eq!(parse_ceiling(Limit::MaxRows, "1.5"), None);
    assert_eq!(parse_ceiling(Limit::ByteBudget, "96"), Some(96 * 1024));
    assert_eq!(parse_ceiling(Limit::CellCut, "1.5"), Some(1536));
    for bad in ["", "abc", "-1", "NaN"] {
        assert_eq!(parse_ceiling(Limit::ByteBudget, bad), None, "{bad}");
    }
    assert_eq!(parse_ceiling(Limit::Timeout, "5"), None);
    assert_eq!(show_ceiling(Limit::MaxRows, 1500), "1500");
    assert_eq!(show_ceiling(Limit::ByteBudget, 65_536), "64");
    assert_eq!(show_ceiling(Limit::CellCut, 5000), "4.9");
    assert_eq!(ceiling_hint(Limit::DefaultRows), "100 to 5000 rows");
    assert_eq!(ceiling_hint(Limit::MaxRows), "1000 to 5000 rows");
    assert_eq!(ceiling_hint(Limit::ByteBudget), "64 to 128 KiB");
    assert_eq!(ceiling_hint(Limit::CellCut), "4 to 64 KiB");
}

#[test]
fn the_production_list_stops_at_eight() {
    assert_eq!(production_text(&[]), "No production connections");
    let names: Vec<String> = (1..=10).map(|n| format!("c{n}")).collect();
    assert_eq!(production_text(&names[..2]), "c1, c2");
    assert_eq!(
        production_text(&names),
        "c1, c2, c3, c4, c5, c6, c7, c8 and 2 more"
    );
}

#[test]
fn a_log_row_is_plain_text_classified_and_dimmed_before_the_reset() {
    let f = fx();
    let log = &f.ctx.paths().ai_tuning;
    let entries = [
        (
            1_700_000_000_000,
            Some("pg/app"),
            vec![
                (Limit::MaxRows, 1500),
                (Limit::ByteBudget, 98_304),
                (Limit::Timeout, 2000),
            ],
            AuditOutcome::Applied,
        ),
        (
            1_700_000_060_000,
            Some("made-up"),
            vec![],
            AuditOutcome::Refused {
                code: "no_connection".to_owned(),
            },
        ),
        (
            1_700_000_120_000,
            None,
            vec![(Limit::CellCut, 8192)],
            AuditOutcome::Applied,
        ),
    ];
    for (at, conn, req, outcome) in entries {
        append_tuning_audit(log, &TuningAudit::new(at, &f.dir, conn, req, outcome)).unwrap();
    }
    let got = read_tuning_log(log, &f.dir).unwrap();
    let utc = jiff::tz::TimeZone::UTC;
    let rows: Vec<_> = got
        .iter()
        .map(|e| log_row(&f.ctx, e, 1_700_000_030_000, &utc))
        .collect();
    assert_eq!(
        rows[0].text,
        "2023-11-14 22:15 · session · cell_cut 8 KiB · applied"
    );
    assert_eq!(
        rows[1].text,
        "2023-11-14 22:14 · made-up (unknown) · no changes · refused: no_connection"
    );
    assert_eq!(
        rows[2].text,
        "2023-11-14 22:13 · pg/app (production) · max_rows 1500, byte_budget 96 KiB, timeout 2000 ms · applied"
    );
    assert_eq!(
        rows.iter().map(|r| r.dimmed).collect::<Vec<_>>(),
        [false, false, true]
    );
    assert_eq!(log_time_in(1_700_000_000_000, &utc), "2023-11-14 22:13");
}
