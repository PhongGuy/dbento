use crate::support;

use crate::support::present;
use dbento_app::connection_dialog::{ConnectionForm, Field};
use dbento_core::{ConnectionSpec, Engine, Folder, Workspace};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, Entity, TestAppContext};

const RED: usize = 0;
const GREEN: usize = 3;

fn open(
    cx: &mut TestAppContext,
    existing: Option<(&str, ConnectionSpec)>,
    folders: Vec<Folder>,
) -> (AnyWindowHandle, Entity<ConnectionForm>) {
    support::init(cx);
    let existing = existing.map(|(n, s)| (n.to_owned(), s));
    support::open_window(cx, Default::default(), |window, cx| {
        cx.new(|cx| ConnectionForm::new(existing, folders, false, window, cx))
    })
    .unwrap()
}
fn click(cx: &mut TestAppContext, win: AnyWindowHandle, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(win, |_, w, cx| w.click(id, cx)).unwrap();
    cx.run_until_parked();
}
fn ticked(cx: &mut TestAppContext, f: &Entity<ConnectionForm>) -> bool {
    f.read_with(cx, |f, cx| f.asks_before_writes(cx))
}
fn saved(cx: &mut TestAppContext, f: &Entity<ConnectionForm>) -> Option<bool> {
    f.read_with(cx, |f, cx| f.edit(cx))
        .unwrap()
        .1
        .confirm_writes
}
fn lite(confirm_writes: Option<bool>) -> ConnectionSpec {
    let mut s = ConnectionSpec::new(Engine::Sqlite);
    (s.path, s.confirm_writes) = (Some("a.db".into()), confirm_writes);
    s
}
// The folders of a workspace whose `Prod` folder is red.
fn red_prod() -> Vec<Folder> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[folders.\"Prod\"]\ncolor = \"red\"\n",
    )
    .unwrap();
    Workspace::open(dir.path()).unwrap().folders().to_vec()
}

#[gpui_kit::test]
fn picking_red_ticks_the_box_without_writing_the_key(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("s", lite(None))), Vec::new());
    assert!(present(cx, win, "conn-confirm-writes"));
    assert!(!ticked(cx, &f));
    click(cx, win, ("conn-color", RED));
    assert!(ticked(cx, &f));
    assert_eq!(saved(cx, &f), None);
    assert!(!present(cx, win, "conn-confirm-writes-warn"));
}

#[gpui_kit::test]
fn ticking_back_to_the_colour_default_writes_nothing(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("s", lite(None))), Vec::new());
    click(cx, win, "conn-confirm-writes");
    assert!(ticked(cx, &f));
    assert_eq!(saved(cx, &f), Some(true));
    click(cx, win, "conn-confirm-writes");
    assert!(!ticked(cx, &f));
    assert_eq!(saved(cx, &f), None, "a later red still asks");
}

#[gpui_kit::test]
fn unticking_a_red_connection_writes_false_and_warns(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("s", lite(None))), Vec::new());
    click(cx, win, ("conn-color", RED));
    click(cx, win, "conn-confirm-writes");
    assert!(!ticked(cx, &f));
    assert_eq!(saved(cx, &f), Some(false));
    assert!(present(cx, win, "conn-confirm-writes-warn"));
    click(cx, win, ("conn-color", GREEN));
    assert!(!present(cx, win, "conn-confirm-writes-warn"));
    assert_eq!(
        saved(cx, &f),
        Some(false),
        "a colour change keeps the choice"
    );
}

#[gpui_kit::test]
fn a_typed_red_folder_ticks_the_box(cx: &mut TestAppContext) {
    let (win, f) = open(cx, Some(("s", lite(None))), red_prod());
    let folder = f.read_with(cx, |f, _| f.input(Field::Folder).clone());
    cx.update_window(win, |_, w, cx| {
        folder.update(cx, |s, cx| s.set_value("Prod/Eu".to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(ticked(cx, &f));
    assert_eq!(saved(cx, &f), None);
}

#[gpui_kit::test]
fn a_loaded_false_shows_unticked_and_saves_unchanged(cx: &mut TestAppContext) {
    let mut red = lite(Some(false));
    red.color = Some(dbento_core::Color::Red);
    let (win, f) = open(cx, Some(("s", red.clone())), Vec::new());
    assert!(!ticked(cx, &f));
    assert!(present(cx, win, "conn-confirm-writes-warn"));
    assert_eq!(f.read_with(cx, |f, cx| f.edit(cx)), Ok(("s".into(), red)));
}

#[gpui_kit::test]
fn a_reload_moves_an_untouched_box_and_keeps_a_touched_one(cx: &mut TestAppContext) {
    let rebase = |cx: &mut TestAppContext,
                  win: AnyWindowHandle,
                  f: &Entity<ConnectionForm>,
                  now: Option<bool>| {
        cx.update_window(win, |_, w, cx| {
            f.update(cx, |f, cx| f.rebase(Some(lite(now)), Vec::new(), w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    let (win, f) = open(cx, Some(("s", lite(None))), Vec::new());
    rebase(cx, win, &f, Some(true));
    assert!(ticked(cx, &f));
    assert_eq!(saved(cx, &f), Some(true));

    let (win, f) = open(cx, Some(("s", lite(None))), Vec::new());
    click(cx, win, "conn-confirm-writes");
    rebase(cx, win, &f, Some(false));
    assert!(ticked(cx, &f));
    assert_eq!(
        saved(cx, &f),
        Some(true),
        "the user's tick outlives the reload"
    );
}
