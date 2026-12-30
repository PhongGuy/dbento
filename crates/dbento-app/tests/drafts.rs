use dbento_app::drafts::{Draft, DraftSlot, Drafts, Dropped, Moved, Why};
use std::fs;
use std::path::Path;

fn store() -> (tempfile::TempDir, Drafts) {
    let dir = tempfile::tempdir().unwrap();
    let drafts = Drafts::new(dir.path().join("drafts"));
    (dir, drafts)
}
fn draft(id: &str, sql: &str) -> Draft {
    Draft::new(id, Path::new("/ws"), "lite", None, sql)
}
fn sqls(d: &[Draft]) -> Vec<&str> {
    d.iter().map(|d| d.sql.as_str()).collect()
}

#[test]
fn a_draft_round_trips_privately_and_leaves_no_temp_file() {
    let (dir, drafts) = store();
    let d = Draft::new(
        &Drafts::new_id(),
        Path::new("/ws"),
        "lite",
        Some(Path::new("queries/lite/a.sql")),
        "SELECT 1",
    );
    drafts.write(&d).unwrap();
    assert_eq!(drafts.load(Path::new("/ws")), vec![d.clone()]);
    let names: Vec<String> = fs::read_dir(dir.path().join("drafts"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [format!("{}.json", d.id)]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&drafts.path_of(&d.id).unwrap()), 0o600);
        assert_eq!(mode(&dir.path().join("drafts")), 0o700);
    }
}

#[test]
fn a_draft_file_holds_only_the_known_fields() {
    let (_dir, drafts) = store();
    let d = draft(&Drafts::new_id(), "SELECT 1");
    drafts.write(&d).unwrap();
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(drafts.path_of(&d.id).unwrap()).unwrap()).unwrap();
    let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "connection",
            "file",
            "id",
            "saved_at_ms",
            "sql",
            "v",
            "workspace"
        ]
    );
    assert_eq!(v["v"], 1);
}

#[test]
fn load_keeps_one_workspace_oldest_first() {
    let (_dir, drafts) = store();
    let mut a = draft("a1", "SELECT newer");
    a.saved_at_ms = 20;
    let mut b = draft("b2", "SELECT older");
    b.saved_at_ms = 10;
    let mut c = Draft::new("c3", Path::new("/other"), "lite", None, "SELECT elsewhere");
    c.saved_at_ms = 5;
    for d in [&a, &b, &c] {
        drafts.write(d).unwrap();
    }
    assert_eq!(
        sqls(&drafts.load(Path::new("/ws"))),
        ["SELECT older", "SELECT newer"]
    );
}

#[test]
fn ids_cannot_leave_the_drafts_folder() {
    let (dir, drafts) = store();
    let long = "a".repeat(65);
    for bad in ["../x", "a/b", "", "UPPER", long.as_str()] {
        assert_eq!(drafts.path_of(bad), None, "{bad}");
        let e = drafts.write(&draft(bad, "SELECT 1")).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }
    assert!(!dir.path().join("x").exists());
    let (a, b) = (Drafts::new_id(), Drafts::new_id());
    assert_ne!(a, b);
    assert!(drafts.path_of(&a).is_some());
}

#[test]
fn load_skips_corrupt_foreign_and_linked_files() {
    let (dir, drafts) = store();
    drafts.write(&draft("good", "SELECT 1")).unwrap();
    let folder = dir.path().join("drafts");
    fs::write(folder.join("broken.json"), "{").unwrap();
    fs::write(folder.join("future.json"), r#"{"v":2,"id":"future","workspace":"/ws","connection":"lite","file":null,"sql":"x","saved_at_ms":1}"#).unwrap();
    fs::write(folder.join("named.json"), r#"{"v":1,"id":"other","workspace":"/ws","connection":"lite","file":null,"sql":"x","saved_at_ms":1}"#).unwrap();
    fs::write(folder.join("notes.txt"), "hello").unwrap();
    #[cfg(unix)]
    {
        let outside = dir.path().join("outside.json");
        fs::write(&outside, r#"{"v":1,"id":"link","workspace":"/ws","connection":"lite","file":null,"sql":"x","saved_at_ms":1}"#).unwrap();
        std::os::unix::fs::symlink(&outside, folder.join("link.json")).unwrap();
    }
    assert_eq!(sqls(&drafts.load(Path::new("/ws"))), ["SELECT 1"]);
}

#[test]
fn removing_a_missing_draft_is_fine() {
    let (_dir, drafts) = store();
    drafts.remove(&Drafts::new_id()).unwrap();
}

#[test]
fn a_superseded_write_does_nothing() {
    let (_dir, drafts) = store();
    let slot = DraftSlot::new(drafts.clone(), Drafts::new_id(), None);
    let stale = slot.write_later(draft(slot.id(), "SELECT old"), false);
    let remove = slot.remove_later(draft(slot.id(), ""), false);
    remove().unwrap();
    stale().unwrap();
    assert!(drafts.load(Path::new("/ws")).is_empty());
    let older = slot.write_later(draft(slot.id(), "SELECT 1"), false);
    let newer = slot.write_later(draft(slot.id(), "SELECT 2"), false);
    newer().unwrap();
    older().unwrap();
    assert_eq!(sqls(&drafts.load(Path::new("/ws"))), ["SELECT 2"]);
}

#[test]
fn a_draft_already_on_disk_is_not_written_again() {
    let (_dir, drafts) = store();
    let slot = DraftSlot::new(drafts.clone(), Drafts::new_id(), None);
    let at = |saved_at_ms, sql: &str, label| {
        let d = draft(slot.id(), sql).with_label(label);
        Draft { saved_at_ms, ..d }
    };
    let on_disk = || drafts.load(Path::new("/ws")).pop();
    let first = at(1, "SELECT 1", None);
    slot.write_later(first.clone(), false)().unwrap();
    slot.write_later(at(2, "SELECT 1", None), false)().unwrap();
    assert_eq!(on_disk(), Some(first), "the same text");
    // Any change is written, and so is the same draft once its file is gone.
    for d in [
        at(3, "SELECT 2", None),
        at(4, "SELECT 2", Some("named")),
        at(5, "SELECT 2", None),
    ] {
        slot.write_later(d.clone(), false)().unwrap();
        assert_eq!(on_disk(), Some(d));
    }
    let path = drafts.path_of(slot.id()).unwrap();
    fs::remove_file(&path).unwrap();
    slot.write_later(at(6, "SELECT 2", None), false)().unwrap();
    assert_eq!(on_disk(), Some(at(6, "SELECT 2", None)), "a missing file");
}

// The slot of a tab that shows `SELECT base`, and what its file holds since.
fn changed(drafts: &Drafts, now: &str) -> DraftSlot {
    let base = draft("d0", "SELECT base");
    drafts.write(&base).unwrap();
    let slot = DraftSlot::read(drafts.clone(), "d0".into(), None, Some(base));
    fs::write(drafts.path_of("d0").unwrap(), now).unwrap();
    slot
}
fn json(sql: &str) -> String {
    serde_json::to_string(&draft("d0", sql)).unwrap()
}

#[test]
fn a_write_never_replaces_a_text_the_slot_does_not_know() {
    for (theirs, why) in [
        (json("SELECT theirs"), Why::Changed),
        ("{".to_owned(), Why::Unreadable),
    ] {
        let (_dir, drafts) = store();
        let mut slot = changed(&drafts, &theirs);
        let d0 = drafts.path_of("d0").unwrap();
        slot.write_later(draft("d0", "SELECT ours"), false)().unwrap();
        assert_eq!(fs::read_to_string(&d0).unwrap(), theirs);
        let old = Moved {
            id: "d0".into(),
            why,
            ours: false,
        };
        assert_eq!(slot.follow(), Some(old), "nobody asked who has it");
        assert_eq!(slot.follow(), None, "told once");
        let new = slot.id().to_owned();
        assert_ne!(new, "d0");
        let sql_of = |id: &str| {
            let all = drafts.load(Path::new("/ws"));
            all.into_iter().find(|d| d.id == id).map(|d| d.sql)
        };
        assert_eq!(sql_of(&new).as_deref(), Some("SELECT ours"));
        slot.write_later(draft("d0", "SELECT more"), false)().unwrap();
        assert_eq!(sql_of(&new).as_deref(), Some("SELECT more"));
        assert_eq!(slot.follow(), None, "the new draft is its own");
    }
}

#[test]
fn a_write_takes_a_file_that_is_as_it_was_or_already_holds_the_text() {
    let (_dir, drafts) = store();
    for (now, ours) in [("SELECT base", "SELECT ours"), ("SELECT x", "SELECT x")] {
        let mut slot = changed(&drafts, &json(now));
        slot.write_later(draft("d0", ours), false)().unwrap();
        slot.write_later(draft("d0", "SELECT more"), false)().unwrap();
        assert_eq!(slot.follow(), None);
        assert_eq!(sqls(&drafts.load(Path::new("/ws"))), ["SELECT more"]);
    }
}

#[cfg(unix)]
#[test]
fn a_write_that_landed_though_it_failed_is_known_to_the_next() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_dir, drafts) = store();
    let mut slot = changed(&drafts, &json("SELECT base"));
    let d0 = drafts.path_of("d0").unwrap();
    let mode = |mode| {
        fs::set_permissions(d0.parent().unwrap(), fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o500);
    let written = slot.write_later(draft("d0", "SELECT 1"), false)();
    mode(0o700);
    assert!(written.is_err());
    fs::write(&d0, json("SELECT 1")).unwrap();
    slot.write_later(draft("d0", "SELECT 2"), false)().unwrap();
    assert_eq!(slot.follow(), None);
    assert_eq!(sqls(&drafts.load(Path::new("/ws"))), ["SELECT 2"]);
}

#[test]
fn a_removal_keeps_a_text_the_slot_does_not_know() {
    let (_dir, drafts) = store();
    let base = json("SELECT base");
    for (now, dropped) in [
        (json("SELECT theirs"), Dropped::Kept),
        ("{".to_owned(), Dropped::Unreadable),
        (json("SELECT ours"), Dropped::Gone),
        (base, Dropped::Gone),
    ] {
        let slot = changed(&drafts, &now);
        let got = slot.remove_later(draft("d0", "SELECT ours"), false)().unwrap();
        assert_eq!(got, dropped, "{now}");
        let there = drafts.path_of("d0").unwrap().exists();
        assert_eq!(there, dropped != Dropped::Gone, "{now}");
    }
}

#[cfg(unix)]
#[test]
fn load_skips_a_fifo_without_blocking() {
    let (dir, drafts) = store();
    drafts.write(&draft("good", "SELECT 1")).unwrap();
    let fifo = dir.path().join("drafts/fifo.json");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    // A blocking open of a FIFO with no writer would hang, so the load runs on a thread.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(sqls(&drafts.load(Path::new("/ws"))).len()).unwrap());
    let loaded = rx.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(loaded, Ok(1), "loading blocked on the FIFO");
}
