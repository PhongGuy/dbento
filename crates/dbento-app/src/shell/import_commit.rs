//! A window close beside an import whose Commit was already sent: the rows are on their way, so
//! the close waits for the answer instead of asking, and stays open when none confirms them.

use super::at_stake::named;
use super::*;
use crate::open_work::Commit;
use futures_util::future::select_all;

// The answers one wait has not got: imports whose Commit failed, and those still silent.
#[derive(Default)]
struct Unconfirmed {
    failed: Vec<String>,
    silent: Vec<(u64, String)>,
}

impl Unconfirmed {
    // Waits for every commit of `sent` under the one `cap`. The first that fails ends the wait,
    // since the close is off then: those still on their way are left for the next close.
    async fn after(mut sent: Vec<Commit>, cap: impl Future<Output = ()>) -> Self {
        let mut cap = std::pin::pin!(cap);
        let (mut capped, mut left) = (false, Self::default());
        loop {
            let mut open = Vec::new();
            for commit in sent {
                match commit.ended.try_recv() {
                    Ok(true) => {}
                    Ok(false) | Err(async_channel::TryRecvError::Closed) => {
                        left.failed.push(commit.table);
                    }
                    Err(async_channel::TryRecvError::Empty) => open.push(commit),
                }
            }
            if !left.failed.is_empty() || open.is_empty() {
                return left;
            }
            if capped {
                left.silent = open.into_iter().map(|c| (c.id, c.table)).collect();
                return left;
            }
            let answers = open.iter().map(|c| Box::pin(c.ended.recv()));
            let first = match select(select_all(answers), cap.as_mut()).await {
                Either::Left(((answer, ix, _), _)) => Some((answer, ix)),
                Either::Right(_) => None,
            };
            match first {
                Some((answer, ix)) => {
                    let commit = open.remove(ix);
                    if answer != Ok(true) {
                        left.failed.push(commit.table);
                    }
                }
                None => capped = true,
            }
            sent = open;
        }
    }

    // Why the close did not go ahead; None when every commit was confirmed.
    fn detail(&self) -> Option<String> {
        let failed: Vec<&str> = self.failed.iter().map(String::as_str).collect();
        let silent: Vec<&str> = self.silent.iter().map(|(_, t)| t.as_str()).collect();
        let failed = named("import", "into", &failed).map(|mut imports| {
            imports.replace_range(..1, "T");
            format!(
                "{imports} did not confirm {} Commit.",
                its(self.failed.len())
            )
        });
        let silent = named("import", "into", &silent).map(|imports| {
            format!(
                "The Commit of {imports} was not answered within {} s. Close again to quit; \
                 whether {} rows were saved will then be unknown.",
                TXN_END_CAP.as_secs(),
                its(self.silent.len())
            )
        });
        let parts: Vec<String> = failed.into_iter().chain(silent).collect();
        (!parts.is_empty()).then(|| format!("{QUIT_ACTION} did not go ahead. {}", parts.join(" ")))
    }
}

fn its(n: usize) -> &'static str {
    if n == 1 { "its" } else { "their" }
}

impl Shell {
    /// Whether the close must first wait for imports whose Commit was sent. The wait then starts
    /// the close over with what was `agreed` and `waived`; one failed Commit keeps the window open
    /// at once, and one that never answered no longer holds up the next close.
    pub(super) fn waits_for_commits(
        &mut self,
        agreed: Option<Stakes>,
        waived: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut sent = open_work::commits(window, cx);
        sent.retain(|c| !self.commits_waived.contains(&c.id));
        let tables: Vec<&str> = sent.iter().map(|c| c.table.as_str()).collect();
        let Some(imports) = named("import", "into", &tables) else {
            return false;
        };
        let are = if sent.len() == 1 { "is" } else { "are" };
        let text = format!("Dbento closes once {imports} {are} committed.");
        let kind = ui::NoticeKind::Info;
        ui::notice(window, cx, ui::Notice { text, kind });
        self.commit_waiting = true;
        let cap = cx.background_executor().timer(TXN_END_CAP);
        cx.spawn_in(window, async move |this, cx| {
            let left = Unconfirmed::after(sent, cap).await;
            let _ = this.update_in(cx, |shell, window, cx| {
                shell.commit_waiting = false;
                let detail = left.detail();
                (shell.commits_waived).extend(left.silent.into_iter().map(|(id, _)| id));
                match detail {
                    Some(detail) => shell.tell_error("Commit not confirmed", detail, window, cx),
                    None => {
                        shell.txn_waived = waived;
                        shell.close_agreed = agreed;
                        shell.title_close(window, cx);
                    }
                }
            });
        })
        .detach();
        true
    }
}
