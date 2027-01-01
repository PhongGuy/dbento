//! The temporary files that exports and downloads which were cut off left in the user's folders.

use std::cell::Cell;
use std::path::Path;
use std::time::Duration;

use dbento_core::{KeptTemp, KeptWhy, TempRecords};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::{Notification, NotificationType};
use gpui_kit::{
    Anchor, AnyWindowHandle, App, AppContext as _, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Task,
    TestSupportExt as _, Window, div,
};

/// How often the notice looks whether the others are gone.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// Removes the leftovers noted in `records` in the background; `window` gets one notice, element
/// `temp-files-notice`, about those that stay. Nobody waits for it, as a disk may not answer.
pub fn sweep(records: TempRecords, window: AnyWindowHandle, cx: &mut App) {
    let earlier = records.clone();
    let swept = in_background(move || earlier.sweep(), cx);
    cx.spawn(async move |cx| {
        let mut kept = swept.await.kept;
        kept.retain(|left| warning(&left.path, &left.why).is_some());
        // One that cannot be removed comes up at every start, so it never hides another.
        kept.sort_by(|a, b| (rank(&a.why), &a.path).cmp(&(rank(&b.why), &b.path)));
        let more = kept.len().saturating_sub(1);
        let mut first = kept.into_iter().next().map(|left| (records, left));
        // It stays up and would cover the other warnings of the start, which hide by themselves.
        while first.is_some() {
            let looked = window.update(cx, |_, window, cx| {
                if window.notifications(cx).is_empty()
                    && let Some((records, left)) = first.take()
                {
                    tell(records, left, more, window, cx);
                }
            });
            if looked.is_err() {
                return;
            }
            cx.background_executor().timer(LOOK_AGAIN).await;
        }
    })
    .detach();
}

/// What `work` gives, off the main thread.
fn in_background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    cx: &App,
) -> Task<T> {
    cx.background_spawn(async move { work() })
}

/// Shows the notice that names `left` and counts the `more` others. Only the one it names is
/// told, and only once the user closes the notice, so no path is lost with a window that closes.
fn tell(records: TempRecords, left: KeptTemp, more: usize, window: &mut Window, cx: &mut App) {
    struct Leftover;
    let Some(text) = notice_text(&left.path, &left.why, more) else {
        return;
    };
    let text = SharedString::from(text);
    let untold = Cell::new(Some((records, left)));
    let toast = Notification::new()
        .id::<Leftover>()
        .with_type(NotificationType::Warning)
        // Nothing says the path again, so it stays until the user has read it.
        .autohide(false)
        // The rows at the top, such as the crash report's, have buttons it would cover there.
        .placement(Anchor::BottomRight)
        .on_close(move |_, cx| {
            if let Some((records, left)) = untold.take() {
                in_background(move || records.told(&left), cx).detach();
            }
        })
        .content(move |_, _, _| {
            div()
                .id("temp-files-notice")
                .role(Role::Status)
                .aria_label(text.clone())
                .test_support()
                .child(text.clone())
                .into_any_element()
        });
    window.push_notification(toast, cx);
}

/// The order in which leftovers are named.
fn rank(why: &KeptWhy) -> u8 {
    match why {
        KeptWhy::Finished => 0,
        KeptWhy::OtherOwner => 1,
        KeptWhy::Failed(_) => 2,
        _ => 3,
    }
}

/// The notice about the leftover at `path` and how many `more` there are; None for a reason
/// this version does not know.
fn notice_text(path: &Path, why: &KeptWhy, more: usize) -> Option<String> {
    let mut text = warning(path, why)?;
    if more > 0 {
        let files = if more == 1 { "file was" } else { "files were" };
        text.push_str(&format!("\n{more} more temporary {files} left."));
        // One that could not be removed is named first again.
        if !matches!(why, KeptWhy::Failed(_)) {
            text.push_str(" Dbento names the next one when it starts again.");
        }
    }
    Some(text)
}

/// What the notice says of the leftover at `path`.
fn warning(path: &Path, why: &KeptWhy) -> Option<String> {
    let path = dunce::simplified(path).display();
    Some(match why {
        KeptWhy::Finished => format!(
            "A complete export is still under its temporary name: {path}. Rename it to keep it, \
             or delete it."
        ),
        KeptWhy::OtherOwner => format!(
            "{path} was left by a run that was cut off. It belongs to another user, so Dbento \
             leaves it there."
        ),
        KeptWhy::Failed(e) => {
            format!("Could not remove {path}, left by a run that was cut off: {e}")
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt as _;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn the_sweep_keeps_off_the_main_thread(cx: &mut TestAppContext) {
        let executor = cx.executor();
        assert!(executor.is_main_thread());
        let swept = cx.update(|cx| in_background(move || executor.is_main_thread(), cx));
        cx.run_until_parked();
        assert_eq!(swept.now_or_never(), Some(false));
    }

    #[test]
    fn a_leftover_of_another_user_says_why_it_stays() {
        let path = Path::new("/w/.dbento-export-0123456789abcdef");
        assert_eq!(
            notice_text(path, &KeptWhy::OtherOwner, 2).unwrap(),
            "/w/.dbento-export-0123456789abcdef was left by a run that was cut off. It belongs to \
             another user, so Dbento leaves it there.\n2 more temporary files were left. Dbento \
             names the next one when it starts again."
        );
    }

    #[test]
    fn a_count_behind_one_that_cannot_be_removed_promises_no_name() {
        let failed = KeptWhy::Failed(std::io::Error::other("disk"));
        assert_eq!(
            notice_text(Path::new("/w/x"), &failed, 1).unwrap(),
            "Could not remove /w/x, left by a run that was cut off: disk\n1 more temporary file \
             was left."
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_path_is_shown_without_its_verbatim_prefix() {
        let text = notice_text(Path::new(r"\\?\C:\w\x"), &KeptWhy::Finished, 0).unwrap();
        assert!(text.contains(r": C:\w\x."), "{text}");
    }
}
