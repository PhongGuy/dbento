//! Discarding the tabs left closed because their connection is gone, once the user agrees.

use super::*;
use crate::restore::{discard_question, discardable, not_discarded};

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
        if self.closing {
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
        let asked: Vec<String> = tabs.into_iter().map(|l| l.tab.draft).collect();
        let answer = confirm::ask(spec, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if answer.recv().await != Ok(1) {
                return;
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                if !shell.closing && shell.still_in(&dir, STALE_DIALOG, window, cx) {
                    shell.drop_left_tabs(&asked, window, cx);
                }
            });
        })
        .detach();
    }

    // Discards the tabs among the draft ids `asked` that are still closed for want of their
    // connection. Each draft goes before its entry, since a draft no session names comes back.
    fn drop_left_tabs(&mut self, asked: &[String], window: &mut Window, cx: &mut Context<Self>) {
        let drafts = Drafts::new(self.services.paths.drafts.clone());
        let mut failed = 0;
        for tab in self.discardable_tabs().into_iter().map(|l| l.tab) {
            if !asked.contains(&tab.draft) {
                continue;
            }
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
        self.save_session(cx);
        if let Some(text) = not_discarded(failed) {
            let kind = ui::NoticeKind::Warning;
            ui::notice(window, cx, ui::Notice { text, kind });
        }
    }
}
