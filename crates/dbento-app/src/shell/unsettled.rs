//! Renames whose saved passwords could not be moved yet. The connection list they are told from
//! is kept, in the session too, until a check of the keychain gets through.

use dbento_core::SecretRename;

use super::*;
use crate::confirm::ask_closable;
use crate::open_work::DialogSlot;
use crate::rename_secret::{Waits, waits_ask};

/// The connection list renames are still told from; the session keeps it in place of the
/// installed one.
pub(super) struct Unsettled {
    list: String,
    // How many checks run now.
    running: usize,
    // Why a check could not reach the keychain. While set, only the user starts another one, so
    // an unlock prompt they declined does not come back by itself.
    waits: Option<SecretError>,
    // The question about it.
    question: Option<DialogSlot>,
}

/// How one check of the keychain ended.
#[derive(Default)]
pub(super) struct Ended {
    /// It found no rename at all.
    pub nothing: bool,
    /// What it could not finish.
    pub waits: Option<Waits>,
    /// The variables to rename.
    pub lines: Vec<String>,
}

impl Shell {
    /// Keeps `list` until a check gets through, unless an older one is kept already.
    pub(super) fn keep_list(&mut self, list: Option<String>) {
        if self.unsettled.is_none() {
            self.unsettled = list.map(|list| Unsettled {
                list,
                running: 0,
                waits: None,
                question: None,
            });
        }
    }

    /// The connection list the session keeps.
    pub(super) fn list_to_save(&self) -> Option<String> {
        let kept = self.unsettled.as_ref().map(|u| &u.list);
        kept.or(self.seen.as_ref()).cloned()
    }

    /// Counts a check in and answers the workspace generation it runs for; None while an earlier
    /// one waits for the user.
    pub(super) fn begin_check(&mut self) -> Option<u64> {
        if let Some(kept) = &mut self.unsettled {
            if kept.waits.is_some() {
                return None;
            }
            kept.running += 1;
        }
        Some(self.watch_generation)
    }

    /// Settles the check from `old` that began in `generation`: the list is forgotten once
    /// nothing waits, and what does is asked about.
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
        match (&mut self.unsettled, ended.waits) {
            // The list was too long to keep, so there is nothing to try again from.
            (None, Some(waits)) => {
                for rename in waits.renames {
                    let detail = not_moved_text(&waits.why, &rename.to, None);
                    show_error("Password not moved", detail, window, cx);
                }
            }
            (None, None) => {}
            (Some(kept), waits) => {
                kept.running = kept.running.saturating_sub(1);
                match waits {
                    // The keychain was never asked, so only a list without a rename is done with.
                    _ if in_memory => {
                        let whole = matches!(old, OldList::Stored(_)) && ended.nothing;
                        if whole && kept.running == 0 {
                            self.forget_list(cx);
                        }
                    }
                    Some(_) if kept.waits.is_some() => {
                        return self.tell_new_renames(old, window, cx);
                    }
                    Some(waits) => {
                        kept.waits = Some(waits.why);
                        return self.ask_waiting(&waits.renames, &[], window, cx);
                    }
                    // The check that ends the wait lists the variables again.
                    None if kept.waits.is_some() => return,
                    None if kept.running == 0 => self.forget_list(cx),
                    None => {}
                }
            }
        }
        if !ended.lines.is_empty() {
            let _ = ask(env_notice(&ended.lines), window, cx);
        }
    }

    fn forget_list(&mut self, cx: &mut Context<Self>) {
        let kept = self.unsettled.take();
        if kept.is_some_and(|u| Some(&u.list) != self.seen.as_ref()) {
            self.save_session(cx);
        }
    }

    /// Closes the question about waiting passwords, whose workspace is going away.
    pub(super) fn close_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question = self.unsettled.as_mut().and_then(|u| u.question.take());
        if let Some(question) = question {
            question.close(window, cx);
        }
    }

    /// Asks again, without reading the keychain, when the change from `old` renamed something
    /// while earlier renames wait. Does nothing when it did not.
    pub(super) fn tell_new_renames(
        &mut self,
        old: OldList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(new), Some(kept)) = (self.workspace.clone(), &self.unsettled) else {
            return;
        };
        let generation = self.watch_generation;
        let list = OldList::Stored(kept.list.clone());
        let home = self.services.ssh.home().cloned();
        let compared = cx.background_spawn(async move {
            let renames = |list: &OldList| {
                let Listed { pairs, crowded } = list.renames(&new, home.as_ref());
                let renames: Vec<_> = pairs.into_iter().map(|(rename, _)| rename).collect();
                (renames, crowded)
            };
            let (fresh, _) = renames(&old);
            (renames(&list), fresh, old)
        });
        cx.spawn_in(window, async move |this, cx| {
            let ((waiting, crowded), fresh, old) = compared.await;
            let _ = this.update_in(cx, |s, w, cx| {
                if s.watch_generation != generation || fresh.is_empty() {
                    return;
                }
                let Some(kept) = s.unsettled.as_mut().filter(|u| u.waits.is_some()) else {
                    // The user tried again meanwhile, so this one is checked like any other.
                    s.keep_list(old.to_keep());
                    return s.carry_renamed_secrets(old, w, cx);
                };
                if !waiting.is_empty() {
                    let known = |r: &SecretRename| waiting.iter().any(|k| k.from == r.from);
                    let late: Vec<_> = fresh.into_iter().filter(|r| !known(r)).collect();
                    return s.ask_waiting(&waiting, &late, w, cx);
                }
                // Nothing in the kept list waits any more, so the newer one takes its place.
                if let Some(list) = old.to_keep() {
                    kept.list = list;
                    s.save_session(cx);
                }
                if let Some(detail) = left_behind_text(&[], None, &crowded) {
                    show_error("Passwords not moved", detail, w, cx);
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
            1 if !self.closing => {
                kept.waits = None;
                let list = OldList::Stored(kept.list.clone());
                self.carry_renamed_secrets(list, window, cx);
            }
            2 => self.forget_list(cx),
            _ => {}
        }
    }
}
