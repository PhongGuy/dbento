//! Renames whose saved passwords could not be moved yet. The connection list they are told from
//! is kept, in the session too, until a check of the keychain gets through.

use dbento_core::SecretRename;

use super::*;
use crate::confirm::ask_closable;
use crate::open_work::DialogSlot;
use crate::rename_secret::{Held, Waits, waits_ask};

/// The connection list renames are still told from; the session keeps it in place of the
/// installed one.
#[derive(Default)]
pub(super) struct Unsettled {
    // None when it is too long to keep, so nothing can be tried again from it.
    list: Option<String>,
    // Whether a check runs. Only one does, so a locked keychain prompts once.
    running: bool,
    // The lists replaced while it ran, oldest first, each still to be checked.
    later: Vec<OldList>,
    // The renames whose secrets the user chose to leave, so checking anew does not ask again.
    declined: Vec<SecretRename>,
    // Why a check could not reach the keychain. While set, only the user starts another one, so
    // an unlock prompt they declined does not come back by itself.
    waits: Option<SecretError>,
    // The question about it, or the running check's about a move.
    question: Option<DialogSlot>,
}

/// How one check of the keychain ended.
pub(super) struct Ended {
    /// The workspace it compared with.
    pub new: Arc<Workspace>,
    /// It found no rename at all.
    pub nothing: bool,
    /// It left a rename alone, since the file no longer said so.
    pub skipped: bool,
    /// What it could not finish.
    pub waits: Option<Waits>,
    /// The variables to rename.
    pub lines: Vec<String>,
}

impl Shell {
    /// Keeps `list` until a check gets through, unless an older one is kept already.
    pub(super) fn keep_list(&mut self, list: Option<String>) {
        self.unsettled.get_or_insert_with(|| Unsettled {
            list,
            ..Unsettled::default()
        });
    }

    /// The connection list the session keeps.
    pub(super) fn list_to_save(&self) -> Option<String> {
        let kept = self.unsettled.as_ref().and_then(|u| u.list.as_ref());
        kept.or(self.seen.as_ref()).cloned()
    }

    /// Whether the check of the change from `old` may start now, and the renames it leaves out.
    /// It comes after the one that runs, and while one waits for the user it is only told.
    pub(super) fn begin_check(
        &mut self,
        old: &OldList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Vec<SecretRename>> {
        let kept = self.unsettled.get_or_insert_default();
        if kept.waits.is_some() {
            self.tell_new_renames(vec![old.clone()], false, window, cx);
            return None;
        }
        if kept.running {
            kept.later.push(old.clone());
            return None;
        }
        kept.running = true;
        Some(kept.declined.clone())
    }

    /// Asks the question of the check that began in `generation` about moving `slots`; None once
    /// another workspace is open, which must not hear of it.
    pub(super) fn ask_move(
        &mut self,
        generation: u64,
        rename: &SecretRename,
        slots: Held,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<async_channel::Receiver<usize>> {
        if generation != self.watch_generation {
            return None;
        }
        let asked = ask_closable(move_ask(rename, slots), window, cx);
        if let Some(kept) = &mut self.unsettled {
            kept.question = Some(asked.dialog);
        }
        Some(asked.answer)
    }

    /// Whether `rename` is to be moved, by the `answer` to [`ask_move`](Self::ask_move). A no is
    /// remembered for as long as the list is kept. None when it answers for a workspace that is
    /// gone: the list in its session asks again.
    pub(super) fn move_answered(
        &mut self,
        generation: u64,
        rename: &SecretRename,
        answer: Option<usize>,
    ) -> Option<bool> {
        if generation != self.watch_generation {
            return None;
        }
        let moves = answer == Some(1);
        if let Some(kept) = &mut self.unsettled {
            kept.question = None;
            if !moves {
                kept.declined.push(rename.clone());
            }
        }
        Some(moves)
    }

    /// Starts the check that a closing window put off, now that it stays open.
    pub(super) fn check_put_off(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kept) = &mut self.unsettled else {
            return;
        };
        if kept.running || kept.waits.is_some() || kept.later.is_empty() {
            return;
        }
        let old = kept.later.remove(0);
        self.carry_renamed_secrets(old, window, cx);
    }

    /// Settles the check from `old` that began in `generation`. What waits is asked about; what
    /// the file changed under is checked anew; the list is forgotten once nothing is left.
    pub(super) fn end_check(
        &mut self,
        generation: u64,
        old: OldList,
        ended: Ended,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A workspace opened since then has its own list; the old one's is still in its session.
        if generation != self.watch_generation {
            return;
        }
        let in_memory = self.services.secrets_in_memory;
        let now = self.workspace.as_ref();
        let changed = !now.is_some_and(|now| Arc::ptr_eq(now, &ended.new));
        let Some(kept) = &mut self.unsettled else {
            return;
        };
        kept.running = false;
        // The next start checks from the kept list, so a closing window begins nothing; one that
        // stays open after all does it over.
        if self.closing {
            kept.later.insert(0, old);
            return;
        }
        let mut later = std::mem::take(&mut kept.later);
        if let Some(waits) = ended.waits.filter(|_| !in_memory) {
            if kept.list.is_none() {
                for rename in waits.renames {
                    let detail = not_moved_text(&waits.why, &rename.to, None);
                    show_error("Password not moved", detail, window, cx);
                }
                return self.forget_list(cx);
            }
            kept.waits = Some(waits.why);
            if changed || !later.is_empty() {
                return self.tell_new_renames(later, true, window, cx);
            }
            return self.ask_waiting(&waits.renames, &[], window, cx);
        }
        // Checked anew only after a change, so this ends once the file stays as it is.
        if changed && (ended.skipped || !ended.lines.is_empty()) {
            kept.later = later;
            return self.carry_renamed_secrets(old, window, cx);
        }
        if !ended.lines.is_empty() {
            let _ = ask(env_notice(&ended.lines), window, cx);
        }
        if !later.is_empty() {
            let next = later.remove(0);
            kept.later = later;
            // This one is done with, so the session goes on from the next. Without a keychain
            // nothing is, and the oldest stays.
            if !in_memory && let Some(list) = next.to_keep() {
                kept.list = Some(list);
                self.save_session(cx);
            }
            return self.carry_renamed_secrets(next, window, cx);
        }
        kept.declined.clear();
        // Without a keychain only a list that has no rename is done with.
        if !in_memory || (matches!(old, OldList::Stored(_)) && ended.nothing) {
            self.forget_list(cx);
        }
    }

    fn forget_list(&mut self, cx: &mut Context<Self>) {
        let kept = self.unsettled.take();
        if kept.is_some_and(|u| u.list != self.seen) {
            self.save_session(cx);
        }
    }

    /// Closes the question that is up, whose workspace is going away.
    pub(super) fn close_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question = self.unsettled.as_mut().and_then(|u| u.question.take());
        if let Some(question) = question {
            question.close(window, cx);
        }
    }

    /// Asks again, without reading the keychain, when the changes from `olds` renamed something
    /// while earlier renames wait, or when those were not asked about yet (`first`).
    fn tell_new_renames(
        &mut self,
        olds: Vec<OldList>,
        first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(new), Some(kept)) = (self.workspace.clone(), &self.unsettled) else {
            return;
        };
        let Some(list) = kept.list.clone().map(OldList::Stored) else {
            return;
        };
        let generation = self.watch_generation;
        let home = self.services.ssh.home().cloned();
        let compared = cx.background_spawn(async move {
            let renames = |list: &OldList| {
                let Listed { pairs, crowded } = list.renames(&new, home.as_ref());
                let renames: Vec<_> = pairs.into_iter().map(|(rename, _)| rename).collect();
                (renames, crowded)
            };
            let fresh: Vec<_> = olds.iter().flat_map(|old| renames(old).0).collect();
            (renames(&list), fresh, olds)
        });
        cx.spawn_in(window, async move |this, cx| {
            let ((mut waiting, crowded), fresh, olds) = compared.await;
            let _ = this.update_in(cx, |s, w, cx| {
                if s.watch_generation != generation || (fresh.is_empty() && !first) {
                    return;
                }
                let Some(kept) = s.unsettled.as_mut().filter(|u| u.waits.is_some()) else {
                    // The user answered meanwhile, so these are checked like any other.
                    for old in olds {
                        s.keep_list(old.to_keep());
                        s.carry_renamed_secrets(old, w, cx);
                    }
                    return;
                };
                waiting.retain(|r| !kept.declined.contains(r));
                if !waiting.is_empty() {
                    let known = |r: &SecretRename| waiting.iter().any(|k| k.from == r.from);
                    let late: Vec<_> = fresh.into_iter().filter(|r| !known(r)).collect();
                    return s.ask_waiting(&waiting, &late, w, cx);
                }
                if let Some(detail) = left_behind_text(&[], None, &crowded) {
                    show_error("Passwords not moved", detail, w, cx);
                }
                if fresh.is_empty() {
                    return s.forget_list(cx);
                }
                // Nothing in the kept list waits any more, so the newer one takes its place.
                if let Some(list) = olds.iter().find_map(OldList::to_keep) {
                    kept.list = Some(list);
                    s.save_session(cx);
                }
                s.ask_waiting(&fresh, &[], w, cx);
            });
        })
        .detach();
    }

    // Asks what to do about `renames`, which wait, in place of an earlier question. `late` are
    // those the kept list knows nothing of.
    fn ask_waiting(
        &mut self,
        renames: &[SecretRename],
        late: &[SecretRename],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_waiting(window, cx);
        let Some(kept) = &mut self.unsettled else {
            return;
        };
        let Some(why) = &kept.waits else {
            return;
        };
        let asked = ask_closable(waits_ask(renames, late, why), window, cx);
        kept.question = Some(asked.dialog);
        let (answer, generation) = (asked.answer, self.watch_generation);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.recv().await else {
                return;
            };
            let _ = this.update_in(cx, |s, w, cx| {
                if s.watch_generation == generation {
                    s.waiting_answered(answer, w, cx);
                }
            });
        })
        .detach();
    }

    fn waiting_answered(&mut self, answer: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kept) = &mut self.unsettled else {
            return;
        };
        kept.question = None;
        match answer {
            1 => {
                kept.waits = None;
                kept.later.extend(kept.list.clone().map(OldList::Stored));
                if !self.closing {
                    self.check_put_off(window, cx);
                }
            }
            2 => self.forget_list(cx),
            _ => {}
        }
    }
}
