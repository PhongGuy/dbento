//! The colour behind the rows of a coloured folder or connection: contrast, whose colour a row
//! takes, and which look it gets.
use crate::support::{Started, click_id, contrast, init, label_of, started, wait_real};
use dbento_app::explorer::part_id;
use dbento_app::row_color::{RowLook, drop_wash, guide_on, name_color, row_look, tint_on};
use dbento_app::settings::{self, Settings};
use dbento_app::sidebar::MENU_COLORS;
use dbento_app::{settings_store, theme};
use dbento_core::Color;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, TestAppContext};

/// Runs `check` once per theme.
fn in_both_themes(cx: &mut TestAppContext, check: impl Fn(ThemeMode, &App)) {
    init(cx);
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        cx.update(|cx| {
            theme::set_mode(mode, None, cx);
            check(mode, cx);
        });
    }
}

#[gpui_kit::test]
fn every_text_colour_of_the_explorer_reads_on_every_tint(cx: &mut TestAppContext) {
    in_both_themes(cx, |mode, cx| {
        let t = Theme::global(cx);
        let texts = [
            ("text", t.sidebar_foreground),
            ("muted", t.muted_foreground),
            ("dim", theme::dim(cx)),
            ("danger", t.danger),
            ("accent", t.primary),
        ];
        for color in MENU_COLORS {
            let tint = tint_on(t.sidebar, color);
            assert_eq!(tint.a, 1., "{mode:?} {color:?}: the tint is opaque");
            for (name, text) in texts {
                let got = contrast(text, tint);
                assert!(got >= 4.5, "{mode:?} {color:?}: {name} is {got:.2}");
            }
        }
    });
}

#[gpui_kit::test]
fn the_searchs_text_reads_on_tinted_plain_and_highlighted_rows(cx: &mut TestAppContext) {
    in_both_themes(cx, |mode, cx| {
        let t = Theme::global(cx);
        for color in MENU_COLORS {
            let tint = tint_on(t.popover, color);
            let name = name_color(color, cx);
            let ring = contrast(t.primary, tint);
            assert!(ring >= 3., "{mode:?} {color:?}: the ring is {ring:.2}");
            for (what, text, fill) in [
                ("text", t.popover_foreground, tint),
                ("muted", t.muted_foreground, tint),
                ("name", name, tint),
                ("name on a plain row", name, t.popover),
                ("name on the highlight", name, t.accent),
            ] {
                let got = contrast(text, fill);
                assert!(got >= 4.5, "{mode:?} {color:?}: {what} is {got:.2}");
            }
        }
    });
}

#[gpui_kit::test]
fn guides_and_the_selection_ring_show_on_every_tint(cx: &mut TestAppContext) {
    in_both_themes(cx, |mode, cx| {
        let t = Theme::global(cx);
        for color in MENU_COLORS {
            let tint = tint_on(t.sidebar, color);
            let guide = contrast(guide_on(tint, cx), tint);
            assert!(guide >= 1.2, "{mode:?} {color:?}: a guide is {guide:.2}");
            let ring = contrast(t.primary, tint);
            assert!(ring >= 3., "{mode:?} {color:?}: the ring is {ring:.2}");
        }
    });
}

#[gpui_kit::test]
fn a_drop_target_differs_from_the_selection_and_every_tint(cx: &mut TestAppContext) {
    in_both_themes(cx, |mode, cx| {
        let t = Theme::global(cx);
        let wash = drop_wash(cx);
        assert_eq!(wash.a, 1., "{mode:?}");
        assert_ne!(wash, t.list_active, "{mode:?}");
        for color in MENU_COLORS {
            assert_ne!(wash, tint_on(t.sidebar, color), "{mode:?} {color:?}");
        }
        let text = contrast(t.sidebar_foreground, wash);
        assert!(text >= 4.5, "{mode:?}: a name is {text:.2}");
    });
}

#[test]
fn a_coloured_row_is_tinted_or_ringed_only_while_backgrounds_are_on() {
    let red = Some(Color::Red);
    assert_eq!(row_look(red, false, true), RowLook::Tinted(Color::Red));
    assert_eq!(row_look(red, true, true), RowLook::Ringed);
    assert_eq!(row_look(red, false, false), RowLook::Plain);
    assert_eq!(row_look(red, true, false), RowLook::Plain);
    assert_eq!(row_look(None, false, true), RowLook::Plain);
    assert_eq!(row_look(None, true, true), RowLook::Plain);
}

const NESTED: &str = "dbento = 1\n[folders.prod]\ncolor = \"red\"\n[folders.\"prod/eu\"]\n\
[connections.inherits]\nengine = \"sqlite\"\npath = \"a.db\"\nfolder = \"prod/eu\"\n\
[connections.own]\nengine = \"sqlite\"\npath = \"b.db\"\nfolder = \"prod/eu\"\ncolor = \"green\"\n\
[connections.plain]\nengine = \"sqlite\"\npath = \"c.db\"\n";

fn colors(cx: &mut TestAppContext, s: &Started) -> Vec<Option<Color>> {
    let sidebar = s.sidebar(cx);
    sidebar.read_with(cx, |sb, _| (0..).map_while(|ix| sb.row_color(ix)).collect())
}

#[gpui_kit::test]
fn the_nearest_colour_wins(cx: &mut TestAppContext) {
    let s = started(cx, NESTED);
    assert_eq!(
        colors(cx, &s),
        [
            Some(Color::Red),
            Some(Color::Red),
            Some(Color::Red),
            Some(Color::Green),
            None
        ],
        "prod, prod/eu, inherits, own, plain"
    );
}

#[gpui_kit::test]
fn child_databases_take_their_parents_colour(cx: &mut TestAppContext) {
    let s = started(
        cx,
        "dbento = 1\n[connections.srv]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\n\
         database = \"x\"\nuser = \"x\"\ndatabases = [\"app\", \"booking\"]\ncolor = \"red\"\n",
    );
    click_id(cx, s.win, part_id("connection-toggle", "srv"));
    wait_real(cx, "the child databases", |cx| {
        label_of(cx, s.win, ("tree-row", 1usize)).as_deref() == Some("srv/booking")
    });
    assert_eq!(colors(cx, &s), [Some(Color::Red); 3]);
}

#[gpui_kit::test]
fn the_setting_applies_as_soon_as_it_changes(cx: &mut TestAppContext) {
    let _s = started(cx, NESTED);
    assert!(cx.update(|cx| settings::color_backgrounds(cx)));
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    let off = |s: &mut Settings| s.color_backgrounds = false;
    store.update(cx, |s, cx| s.change(cx, off));
    cx.run_until_parked();
    assert!(!cx.update(|cx| settings::color_backgrounds(cx)));
}
