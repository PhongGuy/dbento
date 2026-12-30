//! The quiet note about files that a sync leaves on this machine: the chip, a row for each reason
//! and its Hide.
use dbento_app::explorer::part_id;
use dbento_app::team::TeamView;
use dbento_app::team_view::{LEFT_OUT_HEIGHT, chip_detail};
use dbento_core::{Found, LeftOut, LeftOutWhy, SyncFailure, SyncState};
use gpui_kit::{ElementId, TestAppContext};

use crate::scroll_layout::bounds;
use crate::support::team::{
    TeamFx, TeamStarted, show, team_fx, team_started, touch, wait_view, write,
};
use crate::support::{centred_banner, click_id, label_of, present};

const NOTE: &str = "2 files stay on this machine: queries/b.sql, queries/c.sql. Line 1 of \
                    .gitignore, \"queries/\", ";

/// The app on a folder where a rule of the team hides two new queries.
fn hidden(cx: &mut TestAppContext) -> (TeamFx, TeamStarted, TeamView) {
    let fx = team_fx("write");
    fx.local_commit(".gitignore", "queries/\n*.db\n");
    write(&fx.ws, "queries/b.sql", "select 2;\n");
    write(&fx.ws, "queries/c.sql", "select 3;\n");
    let s = team_started(cx, &fx);
    let view = wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    (fx, s, view)
}

fn id(part: &'static str, at: usize) -> ElementId {
    part_id(part, &at.to_string())
}

fn text(cx: &mut TestAppContext, s: &TeamStarted, at: usize) -> Option<String> {
    label_of(cx, s.win, id("team-left-out-text", at))
}

fn chip(cx: &mut TestAppContext, s: &TeamStarted) -> String {
    label_of(cx, s.win, "team-status").unwrap()
}

/// `view` with `left` and in `state`.
fn with(view: &TeamView, state: SyncState, left: &[&LeftOut]) -> TeamView {
    TeamView {
        state,
        left_out: left.iter().copied().cloned().collect(),
        ..view.clone()
    }
}

/// `left` for another line `pattern` of the same file.
fn other(left: &LeftOut, at: u32, rule: &str) -> LeftOut {
    let mut left = left.clone();
    let LeftOutWhy::Rule { line, pattern, .. } = &mut left.why else {
        panic!("{left:?}");
    };
    (*line, *pattern) = (at, rule.to_owned());
    left
}

#[gpui_kit::test]
fn the_chip_counts_them_and_a_row_says_why_until_the_line_is_gone(cx: &mut TestAppContext) {
    let (fx, s, view) = hidden(cx);
    assert_eq!(chip(cx, &s), "Synced, 2 only here");
    let said = text(cx, &s, 0).unwrap();
    assert!(said.starts_with(NOTE), "{said}");
    assert_eq!(
        chip_detail(&view),
        Some(said),
        "a hidden row can be read there"
    );
    write(&fx.ws, ".gitignore", "*.db\n");
    touch(cx, &s);
    wait_view(cx, &s, "synced", |v| {
        v.state == SyncState::Synced && !v.waiting && v.left_out.is_empty()
    });
    assert!(!present(cx, s.win, "team-left-out"));
    // They are still only here, and now the user is asked about them.
    assert_eq!(chip(cx, &s), "Synced, 2 only here");
    assert!(present(cx, s.win, "team-held-back"));
    assert_eq!(fx.origin_show("queries/b.sql"), None, "nobody has said yes");
}

#[gpui_kit::test]
fn the_row_stays_put_while_syncs_run_and_only_the_synced_chip_counts(cx: &mut TestAppContext) {
    let (_fx, s, view) = hidden(cx);
    let left: Vec<&LeftOut> = view.left_out.iter().collect();
    let place = bounds(cx, s.win, "team-left-out");
    for (state, says) in [
        (SyncState::Committing, "Saving"),
        (SyncState::Pulling, "Pulling"),
        (SyncState::Pushing, "Pushing"),
        (SyncState::Busy, "Busy"),
        (SyncState::Offline, "Offline"),
        (SyncState::Synced, "Synced, 2 only here"),
    ] {
        show(cx, &s, with(&view, state, &left));
        assert_eq!(chip(cx, &s), says);
        assert_eq!(bounds(cx, s.win, "team-left-out"), place, "{says}");
    }
    let mut waiting = view.clone();
    waiting.waiting = true;
    show(cx, &s, waiting);
    assert_eq!(chip(cx, &s), "Not synced yet");
    // The question tells what the next sync does, so advice for later would be in its way.
    let blocked = SyncState::BackBlocked { paths: Vec::new() };
    show(cx, &s, with(&view, blocked, &left));
    assert!(!present(cx, s.win, "team-left-out"));
}

#[gpui_kit::test]
fn hide_is_for_one_reason_as_long_as_it_stands(cx: &mut TestAppContext) {
    let (_fx, s, view) = hidden(cx);
    let first = &view.left_out[0];
    let second = &other(first, 2, "*.js");
    show(cx, &s, with(&view, SyncState::Synced, &[first, second]));
    assert!(text(cx, &s, 1).unwrap().contains("Line 2 of .gitignore"));
    click_id(cx, s.win, id("team-left-out-hide", 0));
    assert!(text(cx, &s, 0).unwrap().contains("Line 2 of .gitignore"));
    assert_eq!(text(cx, &s, 1), None);
    assert_eq!(chip(cx, &s), "Synced, 4 only here", "the chip stays true");

    // More files, or the same rule on another line, are no new reason.
    let mut more = other(first, 9, "queries/");
    more.paths.push("queries/d.sql".to_owned());
    show(cx, &s, with(&view, SyncState::Pulling, &[&more]));
    assert!(!present(cx, s.win, "team-left-out"));
    let changed = other(first, 1, "queries/*");
    show(cx, &s, with(&view, SyncState::Synced, &[&changed]));
    assert!(text(cx, &s, 0).unwrap().contains("\"queries/*\""));
    // It was over, so the hidden one is news again.
    show(cx, &s, with(&view, SyncState::Synced, &[first]));
    assert!(text(cx, &s, 0).unwrap().starts_with(NOTE));
}

#[gpui_kit::test]
fn a_hidden_row_stays_so_when_the_rule_hides_one_more_file(cx: &mut TestAppContext) {
    let (fx, s, _) = hidden(cx);
    click_id(cx, s.win, id("team-left-out-hide", 0));
    assert!(!present(cx, s.win, "team-left-out"));
    write(&fx.ws, "queries/d.sql", "x\n");
    touch(cx, &s);
    wait_view(cx, &s, "the other file", |v| {
        v.left_out[0].to_string().contains("queries/d.sql")
    });
    assert!(!present(cx, s.win, "team-left-out"));
}

#[gpui_kit::test]
fn each_hide_says_what_it_hides(cx: &mut TestAppContext) {
    let (_fx, s, view) = hidden(cx);
    let of = |why| {
        let mut left = view.left_out[0].clone();
        left.why = why;
        left
    };
    let all = [
        view.left_out[0].clone(),
        of(LeftOutWhy::Link),
        of(LeftOutWhy::Repository),
        of(LeftOutWhy::Unreadable),
        {
            let mut root = of(LeftOutWhy::Root(Found::Link));
            root.paths = vec!["snippets".to_owned()];
            root
        },
    ];
    let all: Vec<&LeftOut> = all.iter().collect();
    show(cx, &s, with(&view, SyncState::Synced, &all));
    let names: Vec<_> = (0..5)
        .filter_map(|at| label_of(cx, s.win, id("team-left-out-hide", at)))
        .collect();
    assert_eq!(
        names,
        [
            "Hide the note about \"queries/\" in .gitignore",
            "Hide the note about links",
            "Hide the note about git repositories",
            "Hide the note about folders that cannot be read",
            "Hide the note about snippets",
        ]
    );
}

#[gpui_kit::test]
fn a_look_that_failed_is_no_failed_sync(cx: &mut TestAppContext) {
    let (_fx, s, view) = hidden(cx);
    let why = "cannot tell which files stay on this machine: boom";
    let mut failed = SyncFailure::new(std::time::SystemTime::now(), why);
    failed.look = true;
    for state in [SyncState::Synced, SyncState::Pulling] {
        let mut view = with(&view, state, &[]);
        view.failed = Some(failed.clone());
        show(cx, &s, view);
        assert_eq!(
            label_of(cx, s.win, "team-failure-text").as_deref(),
            Some(why)
        );
        let button = label_of(cx, s.win, "team-failure-retry");
        assert_eq!(button.as_deref(), Some("Retry"));
    }
}

#[gpui_kit::test]
fn the_row_is_centred_and_many_leave_the_window_its_room(cx: &mut TestAppContext) {
    let (_fx, s, view) = hidden(cx);
    let texts = [id("team-left-out-text", 0)];
    let buttons = [id("team-left-out-hide", 0)];
    for width in [1280., 560.] {
        let row = id("team-left-out-row", 0);
        let height = centred_banner(cx, s.win, width, row, &texts, &buttons);
        assert!(height > 32., "it wraps at {width}: {height}");
    }
    let many: Vec<LeftOut> = (0..20)
        .map(|n| other(&view.left_out[0], n, &format!("{n}*")))
        .collect();
    let many: Vec<&LeftOut> = many.iter().collect();
    show(cx, &s, with(&view, SyncState::Synced, &many));
    let tip = chip_detail(&with(&view, SyncState::Synced, &many)).unwrap();
    assert_eq!(tip.lines().count(), 4, "{tip}");
    assert!(tip.ends_with("\nand 17 more reasons"), "{tip}");
    let height = f32::from(bounds(cx, s.win, "team-left-out").size.height);
    assert!((height - LEFT_OUT_HEIGHT).abs() <= 1., "{height}");
}
