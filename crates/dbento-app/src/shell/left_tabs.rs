//! Discarding the tabs left closed because their connection is gone, once the user agrees.

use super::*;
use crate::restore::{discard_question, discardable, kept_back, not_discarded};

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
        let (Some(dir), Some((title, detail))) = (dir, discard_question(&tabs)) else {
            let text = "No left-closed tabs to discard.".to_owned();
            let kind = ui::NoticeKind::Info;
            ui::notice(window, cx, ui::Notice { text, kind });
            return;
        };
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
                    shell.drop_left_tabs(&tabs, window, cx);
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

    // Discards the tabs of `asked` that are still closed for want of their connection. Each draft
    // goes before its entry, since a draft no session names comes back.
    fn drop_left_tabs(
        &mut self,
        asked: &[LeftOutTab],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.toml_unread(window, cx) {
            return;
        }
        let drafts = Drafts::new(self.services.paths.drafts.clone());
        let (mut failed, mut gone) = (0, 0);
        for tab in self.discardable_tabs().into_iter().map(|l| l.tab) {
            if !asked.iter().any(|l| l.tab.draft == tab.draft) {
                continue;
            }
            gone += 1;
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
            let (text, kind) = (kept_back(asked), ui::NoticeKind::Info);
            ui::notice(window, cx, ui::Notice { text, kind });
            return;
        }
        self.save_session(cx);
        if let Some(text) = not_discarded(failed) {
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
    }
}
