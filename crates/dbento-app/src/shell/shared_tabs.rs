//! Tabs another running Dbento may have open: each saved tab is claimed before it is read, and
//! one in use is asked for again for a while, since a closing window gives its tabs up late.

use super::*;
use crate::drafts::claim::DraftClaim;
use crate::session_share::{entries, in_use, keep_others, listed_ids, only_mine, state_at};

/// How often tabs in use are asked for again.
const RECHECK_EVERY: Duration = Duration::from_millis(250);
/// How long tabs in use are asked for; a closing window waits less for its sessions.
const RECHECK_FOR: Duration = Duration::from_secs(4);
/// How long one round of claims may hold the window up.
const CLAIM_LIMIT: Duration = Duration::from_secs(1);

/// What the open workspace shares with other windows.
#[derive(Default)]
pub(super) struct Sharing {
    /// The draft ids this window has had since the workspace opened. A saved tab with one of
    /// them is this window's to drop; any other is left in the session.
    pub(super) claimed: HashSet<String>,
    // The saved tabs another window has, asked for again for a while.
    waiting: Vec<String>,
    recheck: Option<Task<()>>,
    // The state file could not take this window's changes, so its own memory is newer.
    file_behind: bool,
    // The workspaces whose session this window has saved, kept from one to the next.
    saved: HashSet<PathBuf>,
}

impl Sharing {
    /// Starts over for another workspace.
    pub(super) fn reset(&mut self) {
        let saved = std::mem::take(&mut self.saved);
        *self = Sharing {
            saved,
            ..Sharing::default()
        };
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
        Drafts::new(self.services.paths.drafts.clone())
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
        let mine = self.claim_tabs(ids, ws.dir());
        self.open_mine(mine, window, cx);
        cx.background_spawn(async move { store.sweep() }).detach();
        self.ask_again(window, cx);
    }

    // The session of `dir` as the file has it once this window's own changes are in it, which
    // another window may have written since; the one known here when the file can't be trusted.
    fn session_on_disk(&mut self, dir: &Path) -> Option<WorkspaceSession> {
        // Only a session saved here can still be on its way to the file.
        if self.sharing.saved.contains(dir) {
            self.sharing.file_behind |= !self.flush_saved();
        }
        let file = (!self.sharing.file_behind)
            .then(|| state_at(&self.services.paths.state))
            .flatten();
        let file = file.as_ref().and_then(|s| s.session(dir));
        file.or(self.saved.session(dir)).cloned()
    }

    // Claims `ids`, then reads the session and the drafts again: what was read before a claim
    // may be older than what its last owner wrote. What is not claimed waits.
    fn claim_tabs(&mut self, ids: Vec<String>, dir: &Path) -> Mine {
        let store = self.draft_store();
        let again = !self.sharing.waiting.is_empty();
        let mut claims = store.claim_all(ids, CLAIM_LIMIT);
        if again {
            // Another window had these a moment ago, so it takes a claim to say it gave them up.
            let free = std::mem::take(&mut claims.free);
            let (free, unsure) = free.into_iter().partition(|(_, claim)| claim.is_some());
            claims.free = free;
            claims.busy.extend(HashMap::into_keys(unsure));
        }
        self.sharing.waiting = claims.busy;
        let mut mine = Mine {
            session: None,
            drafts: Vec::new(),
            claims: claims.free,
        };
        if mine.claims.is_empty() {
            return mine;
        }
        self.sharing.claimed.extend(mine.claims.keys().cloned());
        let session = self.session_on_disk(dir);
        mine.drafts = store.load(dir);
        // Those in use that are still listed, and those listed only since.
        self.sharing.waiting = listed_ids(session.as_ref(), &mine.drafts);
        let claimed = &self.sharing.claimed;
        self.sharing.waiting.retain(|id| !claimed.contains(id));
        mine.drafts.retain(|d| mine.claims.contains_key(&d.id));
        mine.session = session.map(|s| only_mine(&s, |id| mine.claims.contains_key(id)));
        mine
    }

    /// Saves `session` as the open workspace's, beside the tabs other windows have in it.
    pub(super) fn put_shared_session(&mut self, session: WorkspaceSession, cx: &mut Context<Self>) {
        self.sharing.saved.insert(session.workspace.clone());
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
                match this.update_in(cx, |s, window, cx| s.recheck(last, window, cx)) {
                    Ok(Round::Again) => waited += RECHECK_EVERY,
                    Ok(Round::PutOff) => {}
                    Ok(Round::Done) | Err(_) => return,
                }
            }
        }));
    }

    // One more round for the tabs in use; the `last` one tells of those still in use. No tab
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
        let mine = self.claim_tabs(self.sharing.waiting.clone(), ws.dir());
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
