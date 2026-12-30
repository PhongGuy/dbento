//! Two Dbento windows on one workspace: a tab the other has open is not opened, listed or
//! discarded here, and stays in the saved session. A claim the test holds is the other process.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use crate::support::{click_id, label_of, present, services, start, wait_real};
use dbento_app::app::{AppPaths, LeftOutTab, SavedState, TabState, WorkspaceSession};
use dbento_app::drafts::claim::{Claim, DraftOwner, MAX_CLAIMS};
use dbento_app::drafts::{DRAFT_DEBOUNCE, Draft, Drafts};
use dbento_app::file_lock::{Locker, try_take};
use dbento_app::launch::Target;
use dbento_app::palette::PaletteCommand;
use dbento_app::persist::{load_json, save_json};
use dbento_app::session_share::{
    cannot_tell, in_use, keep_others, kept_apart, kept_changed, kept_in_use, listed_ids, only_mine,
    state_at, unread_apart, unread_closed,
};
use dbento_app::shell::Shell;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

const LITE: &str = "[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";
const DISCARD: &str = "discard-left-tabs";

fn tab(conn: &str, draft: &str) -> TabState {
    TabState {
        connection: conn.into(),
        draft: draft.into(),
        ..Default::default()
    }
}
fn closed(conn: &str, draft: &str) -> LeftOutTab {
    LeftOutTab {
        tab: tab(conn, draft),
        told: true,
    }
}
fn session(tabs: Vec<TabState>, active: Option<usize>, left: Vec<LeftOutTab>) -> WorkspaceSession {
    WorkspaceSession {
        workspace: "/ws".into(),
        tabs,
        active,
        left_out: left,
        ..Default::default()
    }
}
fn ids(s: &WorkspaceSession) -> (Vec<&str>, Vec<&str>) {
    let tabs = s.tabs.iter().map(|t| t.draft.as_str());
    let left = s.left_out.iter().map(|l| l.tab.draft.as_str());
    (tabs.collect(), left.collect())
}

/// A workspace, the app's state folder, and the other window's hold on the drafts.
struct Disk {
    dir: tempfile::TempDir,
    files: tempfile::TempDir,
    other: Drafts,
}
/// A workspace declaring `lite` whose saved session has `tabs`, the last one active, each with
/// the draft "SELECT '<id>'".
fn disk(tabs: &[(&str, &str)]) -> Disk {
    let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{LITE}"),
    )
    .unwrap();
    let folder = AppPaths::in_dir(files.path()).drafts;
    let other = Drafts::with_owner(folder, Arc::new(DraftOwner::default()));
    let d = Disk { dir, files, other };
    for (conn, id) in tabs {
        d.write(conn, id, &format!("SELECT '{id}'"));
    }
    let tabs: Vec<_> = tabs.iter().map(|(conn, id)| tab(conn, id)).collect();
    d.change(|s| {
        s.active = tabs.len().checked_sub(1);
        s.tabs = tabs;
    });
    d
}
impl Disk {
    fn root(&self) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap()
    }
    fn state(&self) -> PathBuf {
        AppPaths::in_dir(self.files.path()).state
    }
    fn saved(&self) -> WorkspaceSession {
        let s: SavedState = load_json(&self.state()).value;
        s.session(&self.root()).cloned().unwrap_or_default()
    }
    // Changes the saved session as another window's save does.
    fn change(&self, f: impl FnOnce(&mut WorkspaceSession)) {
        let mut s: SavedState = load_json(&self.state()).value;
        let mut session = self.saved();
        session.workspace = self.root();
        f(&mut session);
        s.put_session(session);
        save_json(&self.state(), &s).unwrap();
    }
    fn write(&self, conn: &str, id: &str, sql: &str) {
        let mut d = Draft::new(id, &self.root(), conn, None, sql);
        // Two drafts of one millisecond would look unchanged.
        d.saved_at_ms += self.other.saved_at_ms(id).map_or(0, |_| 1000);
        self.other.write(&d).unwrap();
    }
    fn has(&self, id: &str) -> bool {
        self.other.path_of(id).unwrap().exists()
    }
    fn hold(&self, id: &str) -> Claim {
        let claim = self.other.claim(id);
        assert!(matches!(claim, Claim::Held(_)), "{id} is free to take");
        claim
    }
    fn launch(&self, cx: &mut TestAppContext) -> App {
        self.launch_on(cx, self.dir.path())
    }
    fn launch_on(&self, cx: &mut TestAppContext, dir: &Path) -> App {
        crate::support::init(cx);
        crate::support::init_tokio(cx);
        let target = Some(Target::Workspace(dir.into()));
        let (win, shell) = start(cx, services(self.files.path()), target).unwrap();
        assert!(present(cx, win, "connection-list"), "the workspace opens");
        App { win, shell }
    }
}

struct App {
    win: AnyWindowHandle,
    shell: Entity<Shell>,
}
impl App {
    fn act(
        &self,
        cx: &mut TestAppContext,
        f: impl FnOnce(&mut Shell, &mut gpui_kit::Window, &mut gpui_kit::Context<Shell>),
    ) {
        cx.update_window(self.win, |_, w, cx| {
            self.shell.update(cx, |s, cx| f(s, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    }
    fn sqls(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.shell.read_with(cx, |s, cx| {
            s.tabs().iter().map(|t| t.read(cx).sql(cx)).collect()
        })
    }
    fn titles(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.shell.read_with(cx, |s, cx| {
            s.tabs().iter().map(|t| t.read(cx).title()).collect()
        })
    }
    fn active(&self, cx: &mut TestAppContext) -> Option<usize> {
        self.shell.read_with(cx, |s, _| s.active())
    }
    fn notice(&self, cx: &mut TestAppContext) -> Option<String> {
        label_of(cx, self.win, "notice")
    }
    fn discard(&self, cx: &mut TestAppContext) {
        self.act(cx, |s, w, cx| {
            s.run_palette_command(PaletteCommand::DiscardLeftTabs, w, cx)
        });
    }
    fn set(&self, cx: &mut TestAppContext, ix: usize, sql: &str) {
        self.act(cx, |s, w, cx| {
            s.tabs()[ix].update(cx, |t, cx| t.set_sql(sql, w, cx))
        });
    }
    fn new_tab(&self, cx: &mut TestAppContext) {
        self.act(cx, |s, w, cx| s.open_connection_named("lite", w, cx));
    }
}
fn pass(cx: &mut TestAppContext, ms: u64) {
    for _ in 0..ms / 250 {
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
    }
}

/// A disk that holds back its answers about locks until `open`, once `quick` were given.
struct Gate {
    open: AtomicBool,
    quick: AtomicUsize,
}
impl Gate {
    fn new(quick: usize) -> Arc<Gate> {
        Arc::new(Gate {
            open: AtomicBool::new(false),
            quick: AtomicUsize::new(quick),
        })
    }
    fn owner(self: &Arc<Self>) -> Arc<DraftOwner> {
        let gate = Arc::clone(self);
        Arc::new(DraftOwner::with_locker(Locker::with_try(move |path| {
            let spend = |n: usize| n.checked_sub(1);
            let (set, get) = (Ordering::SeqCst, Ordering::SeqCst);
            if gate.quick.try_update(set, get, spend).is_err() {
                while !gate.open.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            try_take(path)
        })))
    }
}
/// Opens its gate when the test ends, so no helper thread waits on.
struct Opens(Arc<Gate>);
impl Drop for Opens {
    fn drop(&mut self) {
        self.0.open.store(true, Ordering::SeqCst);
    }
}

// A window on `d`, come from another workspace, that claims drafts through `gate`.
fn launch_slow(cx: &mut TestAppContext, d: &Disk, gate: &Arc<Gate>) -> App {
    let first = disk(&[]);
    let a = d.launch_on(cx, first.dir.path());
    let (dir, owner) = (d.dir.path().to_path_buf(), gate.owner());
    a.act(cx, |s, w, cx| {
        s.claim_drafts_as(owner);
        s.switch_workspace(dir, w, cx);
    });
    a
}

#[test]
fn a_tab_left_closed_is_saved_as_the_file_has_it() {
    let file = |id: &str| TabState {
        file: Some("queries/a.sql".into()),
        ..tab("b", id)
    };
    let untold = |id: &str| LeftOutTab {
        told: false,
        ..closed("b", id)
    };
    let old = session(
        vec![file("opened"), tab("b", "first")],
        Some(0),
        vec![closed("b", "still")],
    );
    let left = ["opened", "still", "shut", "first"].map(untold).to_vec();
    let mut ours = session(vec![tab("a", "mine")], Some(0), left.clone());
    let claimed = ["mine", "first"].map(String::from).into();
    keep_others(&mut ours, Some(&old), &claimed);
    assert_eq!(ids(&ours), (vec!["mine", "opened"], vec!["still", "first"]));
    assert_eq!(ours.tabs[1], file("opened"), "the other window's entry");
    assert!(ours.left_out[0].told, "told in either");
    let mut alone = session(vec![], None, left);
    keep_others(&mut alone, None, &claimed);
    assert_eq!(alone.left_out.len(), 4, "no session to go by");
}

#[gpui_kit::test]
fn what_another_window_did_with_a_left_closed_tab_stands(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0"), ("orders", "d1"), ("lite", "d2")]);
    let a = d.launch(cx);
    assert_eq!(ids(&d.saved()), (vec!["d2"], vec!["d0", "d1"]));
    // The other window has `orders`: it opened d0 with a file and closed d1 for good.
    let opened = TabState {
        file: Some("queries/a.sql".into()),
        ..tab("orders", "d0")
    };
    d.change(|s| {
        s.left_out.clear();
        s.tabs.push(opened.clone());
    });
    a.new_tab(cx);
    let saved = d.saved();
    assert!(saved.tabs.contains(&opened), "{saved:?}");
    assert!(saved.left_out.is_empty(), "{saved:?}");
}

#[gpui_kit::test]
fn a_discarded_tab_stays_discarded_over_later_saves(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0"), ("lite", "d1")]);
    let a = d.launch(cx);
    a.discard(cx);
    click_id(cx, a.win, DISCARD);
    a.new_tab(cx);
    let saved = d.saved();
    assert!(saved.left_out.is_empty(), "{saved:?}");
    assert!(!ids(&saved).0.contains(&"d0"), "{saved:?}");
}

#[gpui_kit::test]
fn a_tab_whose_lock_gets_no_answer_waits_and_then_opens(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let gate = Gate::new(0);
    let _opens = Opens(Arc::clone(&gate));
    let a = launch_slow(cx, &d, &gate);
    assert!(a.sqls(cx).is_empty(), "nobody said it is free");
    pass(cx, 3000);
    assert!(a.sqls(cx).is_empty());
    pass(cx, 1000);
    assert_eq!(a.sqls(cx), ["SELECT 'd0'"]);
    assert_eq!(a.notice(cx), None);
    // The disk answers again, so the next draft write claims it.
    gate.open.store(true, Ordering::SeqCst);
    wait_real(cx, "the late claim", |cx| {
        a.set(cx, 0, "SELECT 1");
        cx.executor().advance_clock(DRAFT_DEBOUNCE);
        cx.run_until_parked();
        matches!(d.other.claim("d0"), Claim::Busy)
    });
}

#[gpui_kit::test]
fn a_tab_whose_lock_file_cannot_be_opened_opens_and_still_overwrites_nothing(
    cx: &mut TestAppContext,
) {
    let d = disk(&[("lite", "d0")]);
    let lock = d.other.path_of("d0").unwrap().with_extension("lock");
    std::fs::create_dir(lock).unwrap();
    let a = d.launch(cx);
    assert_eq!(a.sqls(cx), ["SELECT 'd0'"]);
    d.write("lite", "d0", "SELECT 'newer'");
    a.set(cx, 0, "SELECT 'ours'");
    pass(cx, 500);
    let mut kept: Vec<_> = (d.other.load(&d.root()).into_iter())
        .map(|d| d.sql)
        .collect();
    kept.sort();
    assert_eq!(kept, ["SELECT 'newer'", "SELECT 'ours'"]);
}

#[gpui_kit::test]
fn a_discard_says_that_one_of_the_tabs_may_be_in_use(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0"), ("orders", "d1")]);
    let lock = d.other.path_of("d1").unwrap().with_extension("lock");
    std::fs::create_dir(lock).unwrap();
    let a = d.launch(cx);
    a.discard(cx);
    let detail = label_of(cx, a.win, "confirm-detail").unwrap_or_default();
    assert!(detail.contains(&cannot_tell(2)), "{detail}");
    click_id(cx, a.win, DISCARD);
    assert!(!d.has("d0") && !d.has("d1"), "both go, as agreed");
}

#[gpui_kit::test]
fn tabs_over_the_share_of_claims_open_and_still_overwrite_nothing(cx: &mut TestAppContext) {
    let names: Vec<String> = (0..MAX_CLAIMS + 2).map(|n| format!("d{n:03}")).collect();
    let tabs: Vec<_> = names.iter().map(|id| ("lite", id.as_str())).collect();
    let d = disk(&tabs);
    let last = names.last().unwrap();
    let over = &names[MAX_CLAIMS];
    let other = d.hold(last);
    let a = d.launch(cx);
    assert_eq!(a.sqls(cx).len(), MAX_CLAIMS + 1, "all but the one in use");
    assert!(matches!(d.other.claim(over), Claim::Held(_)), "unclaimed");
    drop(other);
    pass(cx, 4000);
    assert_eq!(a.sqls(cx).len(), MAX_CLAIMS + 2);
    assert_ne!(a.notice(cx), in_use(1), "it was given up");
    d.write("lite", over, "SELECT 'newer'");
    a.set(cx, MAX_CLAIMS, "SELECT 'ours'");
    pass(cx, 500);
    let kept: Vec<_> = (d.other.load(&d.root()).into_iter())
        .map(|d| d.sql)
        .collect();
    for sql in ["SELECT 'newer'", "SELECT 'ours'"] {
        assert!(kept.iter().any(|k| k == sql), "{sql} is lost");
    }
}

// The order of what is due at one moment differs with each seed.
#[gpui_kit::test(iterations = 40)]
fn a_text_that_moves_during_a_recheck_opens_no_second_tab(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    let other = d.hold("d0");
    let a = d.launch(cx);
    d.write("lite", "d1", "SELECT 'newer'");
    // Its write is due with the second round, the first to find d0 free.
    a.set(cx, 0, "SELECT 'ours'");
    pass(cx, 250);
    drop(other);
    pass(cx, 1000);
    let mut ids: Vec<String> = a.shell.read_with(cx, |s, cx| {
        let ids = s.tabs().iter().map(|t| t.read(cx).draft_id());
        ids.flatten().map(str::to_owned).collect()
    });
    ids.sort();
    let all = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), all, "{:?}", a.sqls(cx));
}

#[gpui_kit::test]
fn closing_an_unclaimed_tab_asks_who_has_its_draft(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    let gate = Gate::new(0);
    let _opens = Opens(Arc::clone(&gate));
    let a = launch_slow(cx, &d, &gate);
    pass(cx, 4000);
    assert_eq!(a.sqls(cx).len(), 2);
    let _other = d.hold("d0");
    gate.open.store(true, Ordering::SeqCst);
    // Long enough for the request that hung to end.
    std::thread::sleep(Duration::from_millis(200));
    a.act(cx, |s, w, cx| {
        let all: Vec<_> = s.tabs().iter().map(|t| t.entity_id()).collect();
        s.remove_tabs(&all, None, w, cx);
    });
    wait_real(cx, "the free draft to go", |_| !d.has("d1"));
    assert!(d.has("d0"), "the other window has it");
}

#[gpui_kit::test]
fn a_tab_in_use_stays_closed_when_the_disk_stops_answering(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let _other = d.hold("d0");
    let gate = Gate::new(1);
    let _opens = Opens(Arc::clone(&gate));
    let a = launch_slow(cx, &d, &gate);
    pass(cx, 4000);
    assert!(a.sqls(cx).is_empty());
    assert_eq!(a.notice(cx), in_use(1));
}

#[gpui_kit::test]
fn a_quit_leaves_a_draft_another_dbento_changed(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let a = d.launch(cx);
    d.write("lite", "d0", "SELECT 'newer'");
    let tab = a.shell.read_with(cx, |s, _| s.tabs()[0].clone());
    cx.update_window(a.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 'old'", w, cx))
    })
    .unwrap();
    cx.quit();
    let mut kept: Vec<_> = (d.other.load(&d.root()).into_iter())
        .map(|d| d.sql)
        .collect();
    kept.sort();
    assert_eq!(kept, ["SELECT 'newer'", "SELECT 'old'"]);
}

#[gpui_kit::test]
fn a_draft_another_dbento_changed_gives_this_text_a_tab_of_its_own(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let a = d.launch(cx);
    d.write("lite", "d0", "SELECT 'newer'");
    a.set(cx, 0, "SELECT 'ours'");
    pass(cx, 500);
    let title = a.shell.read_with(cx, |s, cx| s.tabs()[0].read(cx).title());
    assert_eq!(a.notice(cx), kept_apart(1, &title));
    let id = a.shell.read_with(cx, |s, cx| {
        let id = s.tabs()[0].read(cx).draft_id().map(str::to_owned);
        id.unwrap()
    });
    assert_ne!(id, "d0");
    assert_eq!(ids(&d.saved()).0, [&id, "d0"], "both come back");
    let sql = |id: &str| {
        let all = d.other.load(&d.root());
        all.into_iter().find(|d| d.id == id).map(|d| d.sql)
    };
    assert_eq!(sql("d0").as_deref(), Some("SELECT 'newer'"));
    assert_eq!(sql(&id).as_deref(), Some("SELECT 'ours'"));
}

#[gpui_kit::test]
fn two_texts_of_one_tab_come_back_under_two_names(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    let a = d.launch(cx);
    assert_eq!(a.titles(cx), ["Query 1", "Query 2"]);
    d.write("lite", "d0", "SELECT 'newer'");
    a.set(cx, 0, "SELECT 'ours'");
    pass(cx, 500);
    // The other text comes back last, so it is the one that gets a new number.
    for start in ["the first", "the second"] {
        let a = d.launch(cx);
        let sqls = ["SELECT 'ours'", "SELECT 'd1'", "SELECT 'newer'"];
        assert_eq!(a.sqls(cx), sqls, "{start} restart");
        let titles = ["Query 1", "Query 2", "Query 3"];
        assert_eq!(a.titles(cx), titles, "{start} restart");
    }
}

#[gpui_kit::test]
fn a_tab_given_up_later_takes_no_open_tabs_name(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    d.change(|s| s.tabs.iter_mut().for_each(|t| t.number = Some(1)));
    let other = d.hold("d0");
    let a = d.launch(cx);
    assert_eq!(a.titles(cx), ["Query 1"]);
    drop(other);
    pass(cx, 1000);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'", "SELECT 'd0'"]);
    assert_eq!(a.titles(cx), ["Query 1", "Query 2"]);
    let again = d.launch(cx);
    assert_eq!(again.titles(cx), ["Query 1", "Query 2"]);
}

// The number under a file's name shows again once the tab lets go of the file.
#[gpui_kit::test]
fn a_number_under_a_file_name_is_no_other_tabs(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1"), ("lite", "d2")]);
    let queries = d.dir.path().join("queries");
    std::fs::create_dir(&queries).unwrap();
    for name in ["a.sql", "b.sql"] {
        std::fs::write(queries.join(name), "SELECT 1").unwrap();
    }
    d.change(|s| {
        s.tabs.iter_mut().for_each(|t| t.number = Some(1));
        s.tabs[0].file = Some("queries/a.sql".into());
        s.tabs[2].file = Some("queries/b.sql".into());
    });
    let a = d.launch(cx);
    let numbers: Vec<_> = a.shell.read_with(cx, |s, cx| {
        s.tabs().iter().map(|t| t.read(cx).number()).collect()
    });
    assert_eq!(numbers, [Some(1), Some(2), Some(3)]);
    assert_eq!(a.titles(cx), ["a.sql", "Query 2", "b.sql"]);
}

#[gpui_kit::test]
fn a_left_closed_tab_is_listed_once_after_a_recheck(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1"), ("orders", "d2")]);
    let other = d.hold("d0");
    let a = d.launch(cx);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'"]);
    drop(other);
    pass(cx, 4500);
    assert_eq!(a.sqls(cx).len(), 2);
    a.new_tab(cx);
    assert_eq!(ids(&d.saved()).1, ["d2"]);
    assert_ne!(a.notice(cx), in_use(1), "no other window has it");
}

#[gpui_kit::test]
fn an_unreadable_draft_is_left_alone_and_its_tab_does_not_come_back(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let d0 = d.other.path_of("d0").unwrap();
    std::fs::write(&d0, "{").unwrap();
    let a = d.launch(cx);
    let title =
        |cx: &mut TestAppContext| a.shell.read_with(cx, |s, cx| s.tabs()[0].read(cx).title());
    a.set(cx, 0, "SELECT 'ours'");
    pass(cx, 500);
    let name = title(cx);
    assert_eq!(a.notice(cx), unread_apart(1, &name));
    let saved = d.saved();
    assert_eq!(saved.tabs.len(), 1, "{saved:?}");
    assert_ne!(saved.tabs[0].draft, "d0");
    a.act(cx, |s, w, cx| {
        s.remove_tabs(&[s.tabs()[0].entity_id()], None, w, cx)
    });
    assert!(d.saved().tabs.is_empty());
    assert_eq!(std::fs::read(&d0).unwrap(), b"{");
}

#[gpui_kit::test]
fn closing_a_tab_whose_draft_is_unreadable_leaves_only_the_file(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let d0 = d.other.path_of("d0").unwrap();
    std::fs::write(&d0, "{").unwrap();
    let a = d.launch(cx);
    let name = a.shell.read_with(cx, |s, cx| s.tabs()[0].read(cx).title());
    a.act(cx, |s, w, cx| {
        s.remove_tabs(&[s.tabs()[0].entity_id()], None, w, cx)
    });
    assert_eq!(a.notice(cx), unread_closed(1, &name));
    assert!(d.saved().tabs.is_empty());
    assert_eq!(std::fs::read(&d0).unwrap(), b"{");
}

#[gpui_kit::test]
fn closing_a_tab_keeps_a_draft_another_dbento_changed(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let a = d.launch(cx);
    d.write("lite", "d0", "SELECT 'newer'");
    a.act(cx, |s, w, cx| {
        s.remove_tabs(&[s.tabs()[0].entity_id()], None, w, cx)
    });
    assert!(a.sqls(cx).is_empty());
    assert!(d.has("d0"));
    assert_eq!(ids(&d.saved()).0, ["d0"]);
}

#[gpui_kit::test]
fn a_closed_tab_is_given_up_only_once_the_session_is_written(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let a = d.launch(cx);
    cx.update_window(a.win, |_, w, cx| {
        a.shell.update(cx, |s, cx| {
            s.remove_tabs(&[s.tabs()[0].entity_id()], None, w, cx)
        });
    })
    .unwrap();
    let at_once = d.other.claim("d0");
    let listed = !d.saved().tabs.is_empty();
    assert!(listed, "the session is written behind the close");
    assert!(matches!(at_once, Claim::Busy));
    wait_real(cx, "the tab to be given up", |cx| {
        present(cx, a.win, "connection-list");
        matches!(d.other.claim("d0"), Claim::Held(_))
    });
    assert!(d.saved().tabs.is_empty());
}

#[test]
fn a_session_is_cut_down_to_the_tabs_a_window_has() {
    let tabs = vec![tab("a", "d0"), tab("a", "d1"), tab("a", "d2")];
    let s = session(tabs, Some(2), vec![closed("b", "d3"), closed("b", "d4")]);
    let mine = only_mine(&s, |id| id != "d0" && id != "d3");
    assert_eq!(ids(&mine), (vec!["d1", "d2"], vec!["d4"]));
    assert_eq!(mine.active, Some(1), "still d2");
    assert_eq!(only_mine(&s, |id| id != "d2").active, None);
    let orphan = Draft::new("d9", Path::new("/ws"), "a", None, "x");
    let known = Draft::new("d1", Path::new("/ws"), "a", None, "x");
    assert_eq!(
        listed_ids(Some(&s), &[orphan, known]),
        ["d0", "d1", "d2", "d3", "d4", "d9"]
    );
}

#[test]
fn a_save_keeps_what_another_window_saved_and_drops_what_this_one_closed() {
    let old = session(
        vec![tab("a", "theirs"), tab("a", "mine"), tab("a", "shut")],
        Some(0),
        vec![closed("b", "left"), closed("b", "gone")],
    );
    let mut ours = session(vec![tab("a", "new"), tab("a", "mine")], Some(1), vec![]);
    let claimed = ["new", "mine", "shut", "gone"].map(String::from).into();
    keep_others(&mut ours, Some(&old), &claimed);
    assert_eq!(ids(&ours), (vec!["new", "mine", "theirs"], vec!["left"]));
    assert_eq!(ours.active, Some(1));
    let mut none = session(vec![], None, vec![]);
    keep_others(&mut none, Some(&old), &claimed);
    assert_eq!((ids(&none).0, none.active), (vec!["theirs"], Some(0)));
    let mut listed = session(vec![tab("a", "theirs")], Some(0), vec![]);
    keep_others(&mut listed, Some(&old), &claimed);
    assert_eq!(ids(&listed).0, ["theirs"], "listed once");
}

#[test]
fn the_notices_read_right_for_one_tab_and_for_many() {
    let says = |t: Option<String>| t.unwrap_or_default();
    assert_eq!(
        (in_use(0), kept_in_use(0), kept_changed(0)),
        (None, None, None)
    );
    assert_eq!(
        says(in_use(1)),
        "1 tab is open in another Dbento window, so it was not opened here."
    );
    assert_eq!(
        says(in_use(2)),
        "2 tabs are open in another Dbento window, so they were not opened here."
    );
    assert_eq!(
        says(kept_in_use(1)),
        "1 tab is open in another Dbento window and was kept."
    );
    assert_eq!(
        says(kept_in_use(2)),
        "2 tabs are open in another Dbento window and were kept."
    );
    assert_eq!(
        says(kept_changed(1)),
        "1 tab was changed in another Dbento window and was kept."
    );
    assert_eq!(
        says(kept_changed(2)),
        "2 tabs were changed in another Dbento window and were kept."
    );
    assert_eq!(
        says(kept_apart(1, "Query 1")),
        "\"Query 1\" was changed in another Dbento window, so the text here is kept as a tab of \
         its own."
    );
    assert_eq!(
        says(kept_apart(2, "Query 1")),
        "2 tabs were changed in another Dbento window, so their text here is kept in tabs of \
         their own."
    );
    assert_eq!(kept_apart(0, ""), None);
    assert_eq!(
        says(unread_apart(1, "Query 1")),
        "The saved text of \"Query 1\" could not be read. Its file was left as it is, and the \
         text here is saved in a new one."
    );
    assert_eq!(
        says(unread_apart(2, "Query 1")),
        "The saved text of 2 tabs could not be read. Their files were left as they are, and the \
         text here is saved in new ones."
    );
    assert_eq!(
        says(unread_closed(1, "Query 1")),
        "The saved text of \"Query 1\" could not be read, so its file was left as it is."
    );
    assert_eq!(
        says(unread_closed(2, "Query 1")),
        "The saved text of 2 closed tabs could not be read, so their files were left as they are."
    );
    assert_eq!((unread_apart(0, ""), unread_closed(0, "")), (None, None));
    assert!(cannot_tell(1).ends_with("window uses it."));
    assert!(cannot_tell(2).ends_with("window uses them."));
}

#[gpui_kit::test]
fn a_tab_another_window_has_open_is_not_listed_as_left_closed(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0")]);
    let _other = d.hold("d0");
    let a = d.launch(cx);
    assert_eq!(a.notice(cx), None);
    a.discard(cx);
    assert!(!present(cx, a.win, DISCARD), "nothing is offered");
    assert!(d.has("d0"));
}

#[gpui_kit::test]
fn a_tab_in_use_is_not_opened_and_stays_in_the_session(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1"), ("lite", "d2")]);
    let _other = d.hold("d0");
    let a = d.launch(cx);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'", "SELECT 'd2'"]);
    assert_eq!(a.active(cx), Some(1), "the saved active tab");
    a.new_tab(cx);
    let mine = a.shell.read_with(cx, |s, cx| {
        let id = s.tabs()[2].read(cx).draft_id().map(str::to_owned);
        id.unwrap()
    });
    let saved = d.saved();
    assert_eq!(ids(&saved).0, ["d1", "d2", &mine, "d0"]);
    assert_eq!(saved.active, Some(2));
    pass(cx, 4000);
    assert_eq!(
        a.notice(cx).as_deref(),
        Some("1 tab is open in another Dbento window, so it was not opened here.")
    );
    assert_eq!(a.sqls(cx).len(), 3);
}

#[gpui_kit::test]
fn a_tab_given_up_soon_opens_with_its_newest_text_and_takes_no_focus(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    let other = d.hold("d0");
    let a = d.launch(cx);
    let focus = cx.update_window(a.win, |_, w, cx| w.focused(cx)).unwrap();
    assert!(focus.is_some());
    pass(cx, 1000);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'"]);
    d.write("lite", "d0", "SELECT 'newest'");
    drop(other);
    pass(cx, 250);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'", "SELECT 'newest'"]);
    assert_eq!(a.active(cx), Some(0));
    let now = cx.update_window(a.win, |_, w, cx| w.focused(cx)).unwrap();
    assert_eq!(now, focus);
    pass(cx, 4000);
    assert_eq!(a.notice(cx), None, "nothing is in use any more");
    assert_eq!(ids(&d.saved()).0, ["d1", "d0"]);
}

#[gpui_kit::test]
fn a_window_reopened_while_the_old_one_closes_gets_its_active_tab_back(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    let other = [d.hold("d0"), d.hold("d1")];
    let a = d.launch(cx);
    assert!(a.sqls(cx).is_empty());
    drop(other);
    pass(cx, 250);
    assert_eq!(a.sqls(cx), ["SELECT 'd0'", "SELECT 'd1'"]);
    assert_eq!(a.active(cx), Some(1));
}

#[gpui_kit::test]
fn the_wait_for_a_tab_ends_with_its_workspace(cx: &mut TestAppContext) {
    let (d, next) = (disk(&[("lite", "d0")]), disk(&[]));
    let other = d.hold("d0");
    let a = d.launch(cx);
    let dir = next.dir.path().to_path_buf();
    a.act(cx, |s, w, cx| s.switch_workspace(dir, w, cx));
    drop(other);
    pass(cx, 5000);
    assert!(a.sqls(cx).is_empty());
    assert_eq!(a.notice(cx), None);
    assert_eq!(ids(&d.saved()).0, ["d0"]);
}

#[gpui_kit::test]
fn a_tab_given_up_opens_only_once_no_question_is_on_screen(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1"), ("orders", "d2")]);
    let other = d.hold("d0");
    let a = d.launch(cx);
    a.discard(cx);
    assert!(present(cx, a.win, DISCARD));
    drop(other);
    pass(cx, 6000);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'"]);
    click_id(cx, a.win, "keep-left-tabs");
    // The answered dialog stays mounted for a moment.
    pass(cx, 1000);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'", "SELECT 'd0'"]);
}

#[gpui_kit::test]
fn a_closing_window_opens_no_tab_that_is_given_up(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    let other = d.hold("d0");
    let a = d.launch(cx);
    let closed = cx
        .update_window(a.win, |_, w, cx| {
            a.shell.update(cx, |s, cx| s.request_close(w, cx))
        })
        .unwrap();
    assert!(!closed, "a session is waited for");
    drop(other);
    cx.executor().advance_clock(Duration::from_millis(250));
    let open = a.shell.read_with(cx, |s, _| s.tabs().len());
    assert_eq!(open, 1);
    assert_eq!(ids(&d.saved()).0, ["d1", "d0"]);
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_state_file_that_cannot_be_written_costs_no_tab_on_a_switch_back(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let (d, next) = (disk(&[("lite", "d0")]), disk(&[]));
    let a = d.launch(cx);
    let mode = |m| {
        let to = std::fs::Permissions::from_mode(m);
        std::fs::set_permissions(d.files.path(), to).unwrap();
    };
    mode(0o500);
    a.new_tab(cx);
    for to in [&next, &d] {
        let dir = to.dir.path().to_path_buf();
        a.act(cx, |s, w, cx| s.switch_workspace(dir, w, cx));
    }
    let open = a.sqls(cx).len();
    mode(0o700);
    assert_eq!(open, 2);
}

#[test]
fn a_state_file_that_cannot_be_read_is_left_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    assert!(state_at(&path).is_none());
    std::fs::write(&path, "{").unwrap();
    assert!(state_at(&path).is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    std::fs::write(&path, "{}").unwrap();
    assert_eq!(state_at(&path), Some(SavedState::default()));
}

#[gpui_kit::test]
fn a_tab_taken_while_the_question_is_open_is_kept(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0"), ("orders", "d1")]);
    let a = d.launch(cx);
    a.discard(cx);
    assert!(present(cx, a.win, DISCARD));
    let _other = d.hold("d0");
    click_id(cx, a.win, DISCARD);
    assert!(d.has("d0"));
    assert!(!d.has("d1"), "nobody has the other one");
    assert_eq!(
        a.notice(cx).as_deref(),
        Some("1 tab is open in another Dbento window and was kept.")
    );
    assert_eq!(ids(&d.saved()).1, ["d0"], "the session still names it");
    a.discard(cx);
    assert!(!present(cx, a.win, DISCARD), "it is not this window's");
}

#[gpui_kit::test]
fn a_tab_written_while_the_question_is_open_is_kept(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0")]);
    let a = d.launch(cx);
    a.discard(cx);
    d.write("orders", "d0", "SELECT 'newer'");
    click_id(cx, a.win, DISCARD);
    assert!(d.has("d0"));
    assert_eq!(
        a.notice(cx).as_deref(),
        Some("1 tab was changed in another Dbento window and was kept.")
    );
    a.discard(cx);
    click_id(cx, a.win, DISCARD);
    assert!(!d.has("d0"), "asked about as it is now");
}

#[gpui_kit::test]
fn a_draft_that_cannot_be_read_after_the_question_is_kept(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0")]);
    let a = d.launch(cx);
    a.discard(cx);
    std::fs::write(d.other.path_of("d0").unwrap(), "{").unwrap();
    click_id(cx, a.win, DISCARD);
    assert!(d.has("d0"));
}

#[gpui_kit::test]
fn a_tab_is_kept_when_locks_stop_working_after_the_question(cx: &mut TestAppContext) {
    let d = disk(&[("orders", "d0")]);
    let a = d.launch(cx);
    a.discard(cx);
    // No lock file can be made below a file.
    let folder = AppPaths::in_dir(d.files.path()).drafts;
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::write(&folder, "").unwrap();
    click_id(cx, a.win, DISCARD);
    assert_eq!(
        a.notice(cx).as_deref(),
        Some("1 closed tab could not be discarded.")
    );
    assert_eq!(ids(&d.saved()).1, ["d0"]);
}

#[gpui_kit::test]
fn the_question_says_when_nothing_can_tell_whether_a_tab_is_in_use(cx: &mut TestAppContext) {
    const UNSURE: &str = "Dbento can't tell whether another window uses it.";
    for locks in [true, false] {
        let d = disk(&[("orders", "d0")]);
        if !locks {
            // No lock file can be made below a file.
            let folder = AppPaths::in_dir(d.files.path()).drafts;
            std::fs::remove_dir_all(&folder).unwrap();
            std::fs::write(&folder, "").unwrap();
        }
        let a = d.launch(cx);
        a.discard(cx);
        let detail = label_of(cx, a.win, "confirm-detail").unwrap_or_default();
        assert!(detail.contains("deleted for good"), "{detail}");
        assert_eq!(detail.ends_with(UNSURE), !locks, "{detail}");
    }
}

#[gpui_kit::test]
fn a_tab_closed_here_stays_closed_while_the_others_are_kept(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0"), ("lite", "d1")]);
    let _other = d.hold("d1");
    let a = d.launch(cx);
    d.change(|s| s.tabs.push(tab("lite", "d2")));
    a.act(cx, |s, w, cx| s.close_tabs_except(None, w, cx));
    if present(cx, a.win, "discard-close") {
        click_id(cx, a.win, "discard-close");
    }
    assert!(a.sqls(cx).is_empty());
    assert_eq!(ids(&d.saved()).0, ["d1", "d2"]);
    assert!(!d.has("d0"));
}

#[gpui_kit::test]
fn a_tab_another_window_took_while_this_one_was_elsewhere_keeps_its_entry(cx: &mut TestAppContext) {
    let (d, next) = (disk(&[("lite", "d0"), ("lite", "d1")]), disk(&[]));
    let a = d.launch(cx);
    let go = |cx: &mut TestAppContext, to: &Disk| {
        let dir = to.dir.path().to_path_buf();
        a.act(cx, |s, w, cx| s.switch_workspace(dir, w, cx));
    };
    go(cx, &next);
    wait_real(cx, "the tab to be given up", |cx| {
        present(cx, a.win, "connection-list");
        matches!(d.other.claim("d0"), Claim::Held(_))
    });
    let _other = d.hold("d0");
    go(cx, &d);
    assert_eq!(a.sqls(cx), ["SELECT 'd1'"]);
    a.new_tab(cx);
    let saved = d.saved();
    assert!(ids(&saved).0.contains(&"d0"), "{:?}", ids(&saved));
}

#[gpui_kit::test]
fn a_new_tab_is_claimed_and_given_up_when_it_closes(cx: &mut TestAppContext) {
    let d = disk(&[]);
    let a = d.launch(cx);
    a.new_tab(cx);
    let id = a.shell.read_with(cx, |s, cx| {
        let id = s.tabs()[0].read(cx).draft_id().map(str::to_owned);
        id.unwrap()
    });
    assert!(matches!(d.other.claim(&id), Claim::Busy));
    a.act(cx, |s, w, cx| s.close_tab_at(0, w, cx));
    wait_real(cx, "the tab to be given up", |cx| {
        present(cx, a.win, "connection-list");
        matches!(d.other.claim(&id), Claim::Held(_))
    });
}

#[gpui_kit::test]
fn a_start_deletes_lock_files_a_crash_left(cx: &mut TestAppContext) {
    let d = disk(&[("lite", "d0")]);
    let lock = AppPaths::in_dir(d.files.path()).drafts.join("old.lock");
    std::fs::write(&lock, "").unwrap();
    d.launch(cx);
    wait_real(cx, "the sweep", |_| !lock.exists());
}
