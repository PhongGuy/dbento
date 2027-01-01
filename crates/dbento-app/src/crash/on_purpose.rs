//! Crashes the app on request, so that each way it can end can be seen for real.

use std::hint::black_box;

use gpui_kit::{App, AppContext as _};

use crate::tokio_bridge;

const _: () = assert!(
    option_env!("DBENTO_RELEASE_BUILD").is_none(),
    "a release is never built with the crash-test feature"
);

/// Names the crash to make.
const CRASH: &str = "DBENTO_CRASH";

/// Does what `DBENTO_CRASH` says: `main`, `task` and `background` panic in a foreground task, a
/// tokio task and a GPUI background job that a foreground task awaits; `stack` overflows the main
/// thread's stack and `abort` aborts. Anything else, or nothing, does nothing.
pub fn crash(cx: &mut App) {
    match std::env::var(CRASH).as_deref() {
        Ok("main") => cx.spawn(async |_| panics()).detach(),
        Ok("task") => tokio_bridge::spawn(cx, async { panics() }).detach(),
        Ok("background") => {
            let job = cx.background_spawn(async { panics() });
            cx.spawn(async move |_| job.await).detach();
        }
        Ok("stack") => {
            black_box(deeper(0));
        }
        Ok("abort") => std::process::abort(),
        _ => {}
    }
}

fn panics() {
    panic!("a crash on purpose");
}

// Uses its frame after the call, so no build turns the recursion into a loop.
fn deeper(depth: u64) -> u64 {
    let frame = black_box([depth; 64]);
    if black_box(false) {
        return depth;
    }
    deeper(depth + 1) + frame[0]
}
