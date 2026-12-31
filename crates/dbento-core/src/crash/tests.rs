use std::time::Duration;

use super::*;

const REGISTRY: &str = "/cargo/registry/0123456789abcdef/async-task-4.8.0/src/task.rs";
const RUSTC: &str = "/rustc/0123456789abcdef0123456789abcdef01234567";

fn report() -> Report {
    Report::new(ThreadKind::Main, Place::new(REGISTRY, 463, 46))
}
fn earlier() -> Earlier {
    let place = Place::new("crates/dbento-app/src/export.rs", 212, 18);
    Earlier::new(ThreadKind::Background, place, Duration::from_millis(3))
}
fn names(n: usize, of: &str) -> Vec<String> {
    (0..n)
        .map(|i| format!("dbento_app::{of}::step_{i}"))
        .collect()
}
/// The `logs` field of a link, decoded.
fn logs(url: &str) -> String {
    let (_, logs) = url.split_once("&logs=").expect("a logs field");
    let text = percent_encoding::percent_decode_str(logs);
    text.decode_utf8().expect("text").into_owned()
}

#[test]
fn a_build_path_is_shown_without_its_hash() {
    let rustc = format!("{RUSTC}/library/core/src/option.rs");
    let windows = format!("{RUSTC}\\library\\core\\src\\option.rs");
    for (file, shown) in [
        (REGISTRY, "/cargo/registry/async-task-4.8.0/src/task.rs"),
        (rustc.as_str(), "/rustc/library/core/src/option.rs"),
        (windows.as_str(), "/rustc/library/core/src/option.rs"),
        ("/cargo/git/a-1/src/b.rs", "/cargo/git/a-1/src/b.rs"),
        ("/cargo/deps/a/src/b.rs", "/cargo/deps/a/src/b.rs"),
        ("/cargo/build-dir/a/out/b.rs", "/cargo/build-dir/a/out/b.rs"),
        ("library/std/src/io.rs", "library/std/src/io.rs"),
        (
            "crates\\dbento-app\\src\\a.rs",
            "crates/dbento-app/src/a.rs",
        ),
        ("vendor/tiberius/src/a+b.rs", "vendor/tiberius/src/a+b.rs"),
    ] {
        let place = Place::new(file, 7, 9);
        assert_eq!(place.to_string(), format!("{shown}:7:9"), "{file}");
        // What a file holds is checked by the same rule.
        assert_eq!(Place::new(shown, 7, 9), place, "{file}");
    }
}

#[test]
fn any_other_path_is_left_out_and_keeps_its_line() {
    let long = format!("crates/{}.rs", "a".repeat(200));
    for file in [
        "/home/canary/work/crates/a.rs",
        "C:\\Users\\canary\\a.rs",
        "crates/../../home/canary/a.rs",
        "crates\\..\\canary.rs",
        "crates/a b.rs",
        "crates/\u{e9}.rs",
        "crates/a.rs\nWhere: canary",
        "xcrates/a.rs",
        long.as_str(),
        "",
    ] {
        let place = Place::new(file, 7, 9).to_string();
        assert_eq!(place, "(path left out):7:9", "{file}");
    }
    let fits = format!("crates/{}.rs", "a".repeat(190));
    assert_eq!(Place::new(&fits, 1, 2).to_string(), format!("{fits}:1:2"));
}

#[test]
fn the_text_says_what_the_design_shows() {
    let r = report()
        .with_earlier(earlier())
        .with_stack(vec!["dbento_app::export::run".into(), "main".into()]);
    let want = format!(
        "Dbento {} crashed.\nSystem: {} {}\n\
         Where: /cargo/registry/async-task-4.8.0/src/task.rs:463:46 (main thread)\n\
         Shortly before: crates/dbento-app/src/export.rs:212:18 (background thread, 3 ms earlier)\n\
         The error text is left out because it can quote data.\n\n\
         Stack:\n  dbento_app::export::run\n  (native code)\n\n\
         Stack of the earlier error:\n  not available in this build",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    assert_eq!(r.text(), want);
}

#[test]
fn without_an_earlier_panic_nothing_is_said_of_one() {
    let text = report().text();
    assert!(!text.contains("Shortly before"), "{text}");
    assert!(!text.contains("earlier"), "{text}");
    assert!(
        text.ends_with("Stack:\n  not available in this build"),
        "{text}"
    );
}

#[test]
fn an_old_survived_panic_is_dated_in_seconds() {
    let place = Place::new("crates/a.rs", 1, 1);
    let old = Earlier::new(ThreadKind::Background, place, Duration::from_secs(7200));
    let text = report().with_earlier(old).text();
    assert!(
        text.contains("(background thread, 7200 s earlier)"),
        "{text}"
    );
}

const BACKTRACE: &str = "   0: dbento_app::crash::hook::on_panic
             at ./crates/dbento-app/src/crash/hook.rs:10:5
   1: std::panicking::panic_with_hook
   2: std::panicking::panic_handler::{closure#0}
   3: std::sys::backtrace::__rust_end_short_backtrace::<closure, !>
   4: __rustc::rust_begin_unwind
   5: core::panicking::panic_fmt
             at /rustc/abc/library/core/src/panicking.rs:80:14
   6: core::option::unwrap_failed
   7: dbento_app::export::run
             at /home/canary/export.rs:1:2
   8: <unknown>
   9: duckdb_query
  10: <dbento_app::shell::Shell>::render
  11: core::panicking::panic_fmt
  12: std::sys::backtrace::__rust_begin_short_backtrace::<fn(), ()>
  13: std::rt::lang_start::<()>
  14: main
";

#[test]
fn frames_start_at_the_code_that_panicked_and_end_at_its_thread() {
    let want = [
        "dbento_app::export::run",
        "(native code)",
        "<dbento_app::shell::Shell>::render",
        "core::panicking::panic_fmt",
    ];
    assert_eq!(frames(BACKTRACE), want);
}

#[test]
fn a_panic_with_a_payload_of_its_own_starts_at_its_code_too() {
    let text = "   0: a::hook\n   1: std::panicking::panic_with_hook\n   \
                2: std::panicking::begin_panic::<&str>::{closure#0}\n   \
                3: std::sys::backtrace::__rust_end_short_backtrace::<x, !>\n   \
                4: std::panicking::begin_panic::<&str>\n   5: a::b\n";
    assert_eq!(frames(text), ["a::b"]);
}

#[test]
fn a_build_without_names_gives_no_frames() {
    for text in [
        "",
        "disabled backtrace",
        "   0: <unknown>\n   1: <unknown>\n",
    ] {
        assert!(frames(text).is_empty(), "{text}");
    }
}

#[test]
fn a_name_is_bounded_and_printable() {
    let long = format!("a::{}", "b".repeat(300));
    let odd = "a::\u{e9}";
    let text = format!("   0: {long}\n   1: {odd}\n   2: a::b\u{7}\n");
    let got = frames(&text);
    assert_eq!(got[0].len(), 163);
    assert!(got[0].ends_with("bbb..."), "{}", got[0]);
    assert_eq!(got[1..], ["(native code)", "(native code)"]);
    let many: String = (0..100).map(|n| format!("  {n}: a::b\n")).collect();
    assert_eq!(frames(&many).len(), 64);
}

#[test]
fn a_real_backtrace_names_the_function_that_captured_it() {
    #[inline(never)]
    fn captured() -> String {
        std::hint::black_box(std::backtrace::Backtrace::force_capture().to_string())
    }
    let got = frames(&captured());
    // A build without names has none to show, which is no failure.
    let named = got.iter().any(|f| f.contains("captured"));
    assert!(named || cfg!(windows), "{got:?}");
}

#[test]
fn the_link_fills_in_the_form_and_holds_the_text() {
    let r = report().with_stack(names(3, "a"));
    let url = r.issue_url();
    let want = format!(
        "https://github.com/PhongGuy/dbento/issues/new?template=1-bug.yml&version={}&os={}%20{}&logs=",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    assert!(url.starts_with(&want), "{url}");
    assert_eq!(logs(&url), r.text());
    assert_eq!(r.lines_cut(), 0);
    let query = url.split_once('?').unwrap().1;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~%&=".contains(&b);
    assert!(query.bytes().all(plain), "{url}");
}

#[test]
fn a_long_stack_is_cut_in_the_link_only() {
    let r = report().with_stack(names(64, "a"));
    let url = r.issue_url();
    let cut = r.lines_cut();
    assert!(url.len() <= 2000 && url.len() > 1900, "{}", url.len());
    assert!(cut > 0);
    let said = format!("\n({cut} more lines did not fit in the link. Copy details has them all.)");
    let logs = logs(&url);
    let kept = logs.strip_suffix(&said).expect("the cut is told last");
    assert!(r.text().starts_with(kept), "whole lines, from the end");
    assert_eq!(kept.matches("::step_").count(), 64 - cut);
    assert!(r.text().contains("step_63"));
}

#[test]
fn one_line_that_is_cut_is_told_as_one() {
    // The notice takes room too, so only some widths leave out exactly one line.
    let r = (100..140)
        .flat_map(|width| (1..20).map(move |n| names(n, &"a".repeat(width))))
        .map(|stack| report().with_stack(stack))
        .find(|r| r.lines_cut() == 1)
        .expect("a stack with one line too many");
    let logs = logs(&r.issue_url());
    let said = "\n(1 more line did not fit in the link. Copy details has them all.)";
    assert!(logs.ends_with(said), "{logs}");
}

#[test]
fn two_long_stacks_share_the_link() {
    let long = |of| names(64, of);
    let r = report()
        .with_stack(long("late"))
        .with_earlier(earlier().with_stack(long("first")));
    let shown = logs(&r.issue_url());
    let lines = |of: &str| shown.matches(of).count();
    let (late, first) = (lines("::late::"), lines("::first::"));
    assert!(
        late > 0 && first > 0 && late.abs_diff(first) <= 1,
        "{shown}"
    );
    // A short one is kept whole, and the other takes the room it leaves.
    let r = report()
        .with_stack(long("late"))
        .with_earlier(earlier().with_stack(names(2, "first")));
    assert_eq!(
        super::tests::logs(&r.issue_url())
            .matches("::first::")
            .count(),
        2
    );
}

#[test]
fn the_longest_places_still_fit_the_link() {
    let long = format!("crates/{}.rs", "+".repeat(190));
    let old = Duration::from_millis(u64::MAX);
    let e = Earlier::new(
        ThreadKind::Background,
        Place::new(&long, u32::MAX, u32::MAX),
        old,
    );
    let r = Report::new(
        ThreadKind::Background,
        Place::new(&long, u32::MAX, u32::MAX),
    )
    .with_earlier(e.with_stack(names(64, "a")))
    .with_stack(names(64, "b"));
    let url = r.issue_url();
    assert!(url.len() <= 2000, "{}", url.len());
    assert!(url.contains("&logs="), "{url}");
}
