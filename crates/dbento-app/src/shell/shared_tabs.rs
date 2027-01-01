//! Tabs another running Dbento may have open: each saved tab is claimed before it is read, and
//! one in use is asked for again for a while, since a closing window gives its tabs up late.

use std::collections::BTreeMap;
use std::time::Instant;

use super::*;
use crate::drafts::claim::{DraftClaim, DraftOwner};
use crate::drafts::{Dropped, Moved, Why};
use crate::quit_save::{Job, report};
use crate::session_share::{
    entries, in_use, keep_others, kept_apart, listed_ids, only_mine, state_at, unread_apart,
    unread_closed,
};

/// How often tabs in use are asked for again.
const RECHECK_EVERY: Duration = Duration::from_millis(250);
/// How long tabs in use are asked for; a closing window waits less for its sessions.
const RECHECK_FOR: Duration = Duration::from_secs(4);
/// How long the first claims may hold the window up, and each later round.
const CLAIM_LIMIT: Duration = Duration::from_secs(1);
const RECHECK_LIMIT: Duration = Duration::from_millis(250);

/// What the open workspace shares with other windows.
#[derive(Default)]
pub(super) struct Sharing {
    /// The draft ids this window has had since the workspace opened. A saved tab with one of
    /// them is this window's to drop; any other is left in the session.
    pub(super) claimed: HashSet<String>,
    // The saved tabs not opened yet, asked for again for a while, and whether another window was
    // seen to have each. One without ever an answer is opened unclaimed in the end.
    waiting: BTreeMap<String, bool>,
    recheck: Option<Task<()>>,
    // The state file could not take this window's changes, so its own memory is newer.
    file_behind: bool,
    // The workspaces whose session this window has saved, each with the number of its last save
    // among the state's changes; kept from one to the next.
    saved: HashMap<PathBuf, u64>,
    // Drafts of closed tabs, kept claimed until the session without them is written.
    held: Vec<DraftSlot>,
    // Unclaimed drafts of closed tabs, with their text, until their removal has run.
    leaving: Vec<(u64, DraftSlot, Draft)>,
    leaves: u64,
    // The tabs whose text went to a new draft since the last notice, and why.
    moved: Vec<(String, Why)>,
    // The closed tabs whose draft could not be read, since the last notice.
    unread: Vec<String>,
    // Who this window claims drafts as, None for the process.
    owner: Option<Arc<DraftOwner>>,
}

impl Sharing {
    /// Starts over for another workspace.
    pub(super) fn reset(&mut self) {
        let old = std::mem::take(self);
        *self = Sharing {
            saved: old.saved,
            held: old.held,
            leaving: old.leaving,
            leaves: old.leaves,
            owner: old.owner,
            ..Sharing::default()
        };
    }

    /// Every session save so far has ended, so the drafts it dropped are given up.
    pub(super) fn session_written(&mut self) {
        self.held.clear();
    }
}

/// What one round of asking for tabs in use came to.
enum Round {
    /// No other round is due.
    Done,
    /// Some are still in use.
    Again,
    /// Nothing was asked for, since the window has a question or is closing.
    PutOff,
}

/// Saved tabs that are this window's to open, read under their claims.
pub(super) struct Mine {
    pub(super) session: Option<WorkspaceSession>,
    pub(super) drafts: Vec<Draft>,
    pub(super) claims: HashMap<String, Option<Arc<DraftClaim>>>,
}

impl Shell {
    pub(super) fn draft_store(&self) -> Drafts {
        let dir = self.services.paths.drafts.clone();
        match &self.sharing.owner {
            Some(owner) => Drafts::with_owner(dir, Arc::clone(owner)),
            None => Drafts::new(dir),
        }
    }

    /// Claims drafts as `owner` from the next workspace on, so to any other owner this window
    /// is another process.
    pub fn claim_drafts_as(&mut self, owner: Arc<DraftOwner>) {
        self.sharing.owner = Some(owner);
    }

    /// Removes the draft of `tab`, which is closing, unless another Dbento changed it.
    pub(super) fn leave_draft(
        &mut self,
        tab: &Entity<QueryTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.follow_draft(tab, cx);
        let Some((slot, text)) = tab.update(cx, |t, cx| t.leave_draft(cx)) else {
            return;
        };
        let title = tab.read(cx).title();
        self.sharing.held.push(slot.clone());
        if slot.claimed() {
            match slot.remove_later(text, false)() {
                Ok(Dropped::Gone) => {}
                // Whoever changed it may have the tab, so its entry stays in the session.
                Ok(Dropped::Kept) => drop(self.sharing.claimed.remove(slot.id())),
                Ok(Dropped::Unreadable) => {
                    self.sharing.unread.push(title);
                    // Later, so closing many tabs gives one notice.
                    cx.defer_in(window, |s, window, cx| s.tell_moved(window, cx));
                }
                Err(e) => report(&format!("cannot remove a draft: {e}")),
            }
            return;
        }
        // Asking who owns it can take a moment, so that goes off the main thread; a quit before
        // it is done removes the draft without asking.
        self.sharing.leaves += 1;
        let (n, remove) = (self.sharing.leaves, slot.remove_later(text.clone(), true));
        self.sharing.leaving.push((n, slot, text));
        cx.spawn_in(window, async move |this, cx| {
            let removed = cx.background_spawn(async move { remove() }).await;
            if let Err(e) = &removed {
                report(&format!("cannot remove a draft: {e}"));
            }
            let _ = this.update_in(cx, |s, window, cx| {
                s.sharing.leaving.retain(|l| l.0 != n);
                if matches!(removed, Ok(Dropped::Unreadable)) {
                    s.sharing.unread.push(title);
                    s.tell_moved(window, cx);
                }
            });
        })
        .detach();
    }

    /// The removals of closed tabs' drafts that a quit still owes.
    pub(super) fn leaving_jobs(&self) -> Vec<Job> {
        let leaving = self.sharing.leaving.iter();
        let job = |(_, slot, text): &(u64, DraftSlot, Draft)| -> Job {
            let remove = slot.remove_later(text.clone(), false);
            Box::new(move || {
                if let Err(e) = remove() {
                    report(&format!("cannot remove a draft: {e}"));
                }
            })
        };
        leaving.map(job).collect()
    }

    // Why the text of `tab` went to a new draft, which is this window's from now on; None when it
    // did not. The old one's entry stays in the session, unless it was this window's and nobody
    // could read it: that would only bring back an empty tab.
    fn follow_draft(&mut self, tab: &Entity<QueryTab>, cx: &mut Context<Self>) -> Option<Why> {
        let Moved { id, why, ours } = tab.update(cx, |t, _| t.follow_draft())?;
        if !(ours && why == Why::Unreadable) {
            self.sharing.claimed.remove(&id);
        }
        let new = tab.read(cx).draft_id().map(str::to_owned);
        self.sharing.claimed.extend(new);
        Some(why)
    }

    /// Takes over every new draft a tab's text went to and saves the session with them.
    pub(super) fn follow_drafts(&mut self, cx: &mut Context<Self>) {
        let mut moved = false;
        for tab in self.tabs.clone() {
            if let Some(why) = self.follow_draft(&tab, cx) {
                moved = true;
                self.sharing.moved.push((tab.read(cx).title(), why));
            }
        }
        if moved {
            self.save_session(cx);
        }
    }

    /// Says which tabs had their text go to a new draft, and which closed ones left a file that
    /// could not be read, once for each.
    pub(super) fn tell_moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let moved = std::mem::take(&mut self.sharing.moved);
        let of = |why| {
            let tabs = moved.iter().filter(move |m| m.1 == why);
            tabs.map(|m| m.0.clone()).collect::<Vec<_>>()
        };
        let unread = std::mem::take(&mut self.sharing.unread);
        let told = [
            (of(Why::Changed), kept_apart as fn(usize, &str) -> _),
            (of(Why::Unreadable), unread_apart),
            (unread, unread_closed),
        ];
        for (tabs, text) in told {
            let title = tabs.first().map_or("", String::as_str);
            let Some(text) = text(tabs.len(), title) else {
                continue;
            };
            let kind = ui::NoticeKind::Info;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
    }

    /// Reopens the workspace's saved tabs and its unclaimed drafts without running anything;
    /// only the activated tab connects. Those another window has open are left to it, and are
    /// opened here if it gives them up soon.
    pub(super) fn restore_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            return;
        };
        self.sharing.reset();
        self.left_out = Vec::new();
        let store = self.draft_store();
        let session = self.session_on_disk(ws.dir());
        // New tabs count on past every saved number, the other windows' included.
        let numbers = session.iter().flat_map(entries).filter_map(|t| t.number);
        self.next_query = numbers.max().unwrap_or(0) + 1;
        let ids = listed_ids(session.as_ref(), &store.load(ws.dir()));
        let mine = self.claim_tabs(ids, CLAIM_LIMIT, false, ws.dir());
        self.open_mine(mine, window, cx);
        cx.background_spawn(async move { store.sweep() }).detach();
        self.ask_again(window, cx);
    }

    // The session of `dir` as the file has it once this window's own changes are in it, which
    // another window may have written since; the one known here when the file can't be trusted.
    fn session_on_disk(&mut self, dir: &Path) -> Option<WorkspaceSession> {
        // Only a session saved here can still be on its way to the file.
        if let Some(&save) = self.sharing.saved.get(dir) {
            // The flush succeeds with nothing to do when a job took the save before it and failed.
            let landed = self.flush_saved() && self.state_file.kept(save);
            self.sharing.file_behind |= !landed;
        }
        let file = (!self.sharing.file_behind)
            .then(|| state_at(&self.services.paths.state))
            .flatten();
        let file = file.as_ref().and_then(|s| s.session(dir));
        file.or(self.saved.session(dir)).cloned()
    }

    // Claims `ids`, then reads the session and the drafts again: what was read before a claim
    // may be older than what its last owner wrote. What is not claimed waits, unless it is the
    // `last` round: then those without ever an answer are opened as they are.
    fn claim_tabs(&mut self, ids: Vec<String>, limit: Duration, last: bool, dir: &Path) -> Mine {
        let store = self.draft_store();
        // A tab's text may have moved to a new draft that the round before took for another's.
        let claimed = &self.sharing.claimed;
        let ids = ids.into_iter().filter(|id| !claimed.contains(id)).collect();
        let before = std::mem::take(&mut self.sharing.waiting);
        let used = |id: &String| before.get(id) == Some(&true);
        let mut claims = store.claim_all(ids, limit);
        let mut waiting: BTreeMap<String, bool> = BTreeMap::new();
        waiting.extend(claims.busy.into_iter().map(|id| (id, true)));
        // Another window had these a moment ago, so it takes a claim to say it gave them up.
        claims.free.retain(|id, claim| {
            let unsure = claim.is_none() && used(id);
            if unsure {
                waiting.insert(id.clone(), true);
            }
            !unsure
        });
        claims
            .free
            .extend(claims.full.into_iter().map(|id| (id, None)));
        for id in claims.silent {
            match used(&id) {
                false if last => drop(claims.free.insert(id, None)),
                used => drop(waiting.insert(id, used)),
            }
        }
        let mut mine = Mine {
            session: None,
            drafts: Vec::new(),
            claims: claims.free,
        };
        if mine.claims.is_empty() {
            self.sharing.waiting = waiting;
            return mine;
        }
        self.sharing.claimed.extend(mine.claims.keys().cloned());
        let session = self.session_on_disk(dir);
        mine.drafts = store.load(dir);
        // Those that wait and are still listed, and those another window has listed only since.
        // This window's own left-closed tabs are neither, though it no longer claims them.
        for id in listed_ids(session.as_ref(), &mine.drafts) {
            let left = self.left_out.iter().any(|l| l.tab.draft == id);
            if !left && !self.sharing.claimed.contains(&id) {
                let used = waiting.get(&id).copied().unwrap_or(true);
                self.sharing.waiting.insert(id, used);
            }
        }
        mine.drafts.retain(|d| mine.claims.contains_key(&d.id));
        mine.session = session.map(|s| only_mine(&s, |id| mine.claims.contains_key(id)));
        mine
    }

    /// Saves `session` as the open workspace's, beside the tabs other windows have in it.
    pub(super) fn put_shared_session(&mut self, session: WorkspaceSession, cx: &mut Context<Self>) {
        let workspace = session.workspace.clone();
        let (in_file, claimed) = (self.file.is_some(), self.sharing.claimed.clone());
        self.update_saved(
            move |s| {
                let mut session = session.clone();
                let saved = s.session(&session.workspace);
                keep_others(&mut session, saved, &claimed);
                if in_file {
                    s.put_file_session(session);
                } else {
                    s.put_session(session);
                }
            },
            cx,
        );
        let save = self.state_file.newest();
        self.sharing.saved.insert(workspace, save);
        // Written once, a tab left closed is any window's, so later saves go by the file.
        for l in &self.left_out {
            self.sharing.claimed.remove(&l.tab.draft);
        }
    }

    // Asks again for the tabs in use every `RECHECK_EVERY`; the task goes with the workspace.
    fn ask_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sharing.waiting.is_empty() {
            return;
        }
        self.sharing.recheck = Some(cx.spawn_in(window, async move |this, cx| {
            let mut waited = Duration::ZERO;
            loop {
                cx.background_executor().timer(RECHECK_EVERY).await;
                let last = waited + RECHECK_EVERY >= RECHECK_FOR;
                // Real time beside the timer's, since a slow disk takes its time within a round.
                let start = Instant::now();
                match this.update_in(cx, |s, window, cx| s.recheck(last, window, cx)) {
                    Ok(Round::Again) => waited += RECHECK_EVERY + start.elapsed(),
                    Ok(Round::PutOff) => {}
                    Ok(Round::Done) | Err(_) => return,
                }
            }
        }));
    }

    // One more round for the tabs that wait; the `last` one tells of those still in use. No tab
    // opens under a question, which names what is open now, nor while the window closes, which
    // Keep open may take back.
    fn recheck(&mut self, last: bool, window: &mut Window, cx: &mut Context<Self>) -> Round {
        let Some(ws) = self.workspace.clone() else {
            return Round::Done;
        };
        let asking = self.question_up(cx) || self.telling > 0 || window.has_active_dialog(cx);
        if self.closing || asking {
            return Round::PutOff;
        }
        let mine = self.claim_tabs(
            self.sharing.waiting.keys().cloned().collect(),
            RECHECK_LIMIT,
            last,
            ws.dir(),
        );
        if !mine.claims.is_empty() {
            let focus = window.focused(cx);
            self.open_mine(mine, window, cx);
            match focus {
                Some(focus) => window.focus(&focus, cx),
                None => window.blur(cx),
            }
            cx.notify();
        }
        let Some(text) = in_use(self.sharing.waiting.len()) else {
            return Round::Done;
        };
        if !last {
            return Round::Again;
        }
        let kind = ui::NoticeKind::Info;
        ui::notice(window, cx, ui::Notice { text, kind });
        Round::Done
    }
}
