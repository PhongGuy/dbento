//! Discarding the tabs left closed because their connection is gone, once the user agrees.

use super::*;
use crate::drafts::claim::Claim;
use crate::restore::{discard_question, discardable, kept_back, not_discarded};
use crate::session_share::{cannot_tell, kept_changed, kept_in_use};

const BAD_TOML: &str = "dbento.toml can't be read right now. Fix it, then discard the tabs.";

impl Shell {
    // The tabs left closed whose connection does not resolve now.
    fn discardable_tabs(&self) -> Vec<LeftOutTab> {
        let Some(ws) = &self.workspace else {
            return Vec::new();
        };
        discardable(&self.left_out, |name| ws.connection(name).is_some())
    }

    /// Asks, then discards the tabs left closed whose connection is still gone; says so when
    /// there are none.
    pub(super) fn discard_left_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing || self.toml_unread(window, cx) {
            return;
        }
        let tabs = self.discardable_tabs();
        let dir = self.workspace.as_ref().map(|ws| ws.dir().to_path_buf());
        let (Some(dir), Some((title, mut detail))) = (dir, discard_question(&tabs)) else {
            let text = "No left-closed tabs to discard.".to_owned();
            let kind = ui::NoticeKind::Info;
            ui::notice(window, cx, ui::Notice { text, kind });
            return;
        };
        let store = self.draft_store();
        let told = unprotected(&store, &tabs);
        if told {
            detail = format!("{detail} {}", cannot_tell(tabs.len()));
        }
        // What each draft is now: one written again before the answer is not what was agreed to.
        let made = tabs.iter().map(|l| store.saved_at_ms(&l.tab.draft));
        let asked: Vec<_> = tabs.iter().cloned().zip(made).collect();
        let spec = Ask {
            title: title.into(),
            detail: Some(detail.into()),
            sql: None,
            language: "sql",
            choices: vec![
                Choice {
                    id: "keep-left-tabs",
                    label: "Keep".into(),
                    danger: false,
                },
                Choice {
                    id: "discard-left-tabs",
                    label: "Discard".into(),
                    danger: true,
                },
            ],
            default: 0,
            cancel: 0,
        };
        let answer = confirm::ask(spec, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if answer.recv().await != Ok(1) {
                return;
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                if !shell.closing && shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    shell.drop_left_tabs(&asked, told, window, cx);
                }
            });
        })
        .detach();
    }

    // Whether dbento.toml has a problem, saying so: the workspace loaded before it may lack a
    // connection that the file has again, so nothing is deleted on its word.
    fn toml_unread(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let unread = self.toml_problem.is_some();
        if unread {
            let (text, kind) = (BAD_TOML.to_owned(), ui::NoticeKind::Warning);
            ui::notice(window, cx, ui::Notice { text, kind });
        }
        unread
    }

    // Discards the tabs of `asked`, each with the time its draft was made, that are still closed
    // for want of their connection. One another window has open or has written meanwhile is kept,
    // and one that cannot be claimed unless the question `told` so. Each draft goes before its
    // entry, since a draft no session names comes back.
    fn drop_left_tabs(
        &mut self,
        asked: &[(LeftOutTab, Option<u64>)],
        told: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.toml_unread(window, cx) {
            return;
        }
        let drafts = self.draft_store();
        let (mut failed, mut gone, mut in_use, mut changed) = (0, 0, 0, 0);
        for tab in self.discardable_tabs().into_iter().map(|l| l.tab) {
            let Some((_, made)) = asked.iter().find(|(l, _)| l.tab.draft == tab.draft) else {
                continue;
            };
            gone += 1;
            // Held until its draft is gone, so no window can open the tab in between.
            let claim = drafts.claim(&tab.draft);
            if matches!(claim, Claim::Busy) {
                in_use += 1;
                // Its entry in the session is the other window's now.
                self.left_out.retain(|l| l.tab.draft != tab.draft);
                continue;
            }
            // Nothing is deleted on a guess, unless the question said that nothing can tell.
            let guess = matches!(claim, Claim::Unprotected) && !told;
            let unknown = guess && drafts.path_of(&tab.draft).is_some();
            if unknown || matches!(claim, Claim::NoAnswer) {
                failed += 1;
                continue;
            }
            // One that can't be read any more counts as changed; one that is gone does not.
            let path = drafts.path_of(&tab.draft);
            let there = path.is_some_and(|p| std::fs::symlink_metadata(p).is_ok());
            if there && drafts.saved_at_ms(&tab.draft) != *made {
                changed += 1;
                continue;
            }
            // From here its entry is this window's to drop.
            self.sharing.claimed.insert(tab.draft.clone());
            // An id that names no file has no draft to remove.
            let removed = match drafts.path_of(&tab.draft) {
                Some(_) => drafts.remove(&tab.draft),
                None => Ok(()),
            };
            match removed {
                Ok(()) => self.left_out.retain(|l| l.tab != tab),
                Err(e) => {
                    failed += 1;
                    eprintln!("dbento: cannot remove the draft of a closed tab: {e}");
                }
            }
        }
        if gone == 0 {
            let tabs: Vec<_> = asked.iter().map(|(l, _)| l.clone()).collect();
            let (text, kind) = (kept_back(&tabs), ui::NoticeKind::Info);
            ui::notice(window, cx, ui::Notice { text, kind });
            return;
        }
        self.save_session(cx);
        let kept = [kept_in_use(in_use), kept_changed(changed)];
        let kept: Vec<String> = kept.into_iter().flatten().collect();
        if !kept.is_empty() {
            let (text, kind) = (kept.join(" "), ui::NoticeKind::Info);
            ui::notice(window, cx, ui::Notice { text, kind });
        }
        if let Some(text) = not_discarded(failed) {
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
    }
}

// Whether locks do not work, so nothing can tell if another window has `tabs` open. One tab that
// is not in use answers for all, since the lock files share a folder.
fn unprotected(store: &Drafts, tabs: &[LeftOutTab]) -> bool {
    let ids = tabs.iter().map(|l| &l.tab.draft);
    let mut claims = ids
        .filter(|id| store.path_of(id).is_some())
        .map(|id| store.claim(id));
    let told = claims.find(|c| !matches!(c, Claim::Busy | Claim::NoAnswer));
    matches!(told, Some(Claim::Unprotected))
}
