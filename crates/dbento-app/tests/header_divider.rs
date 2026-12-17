//! The result grid's header dividers: visible at rest, plain on hover, in both modes.
use crate::support::{self, Opened, contrast, opened};
use dbento_app::grid::ResultsDelegate;
use dbento_app::theme;
use gpui_kit::component::table::TableState;
use gpui_kit::component::{ActiveTheme as _, ThemeMode};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Entity, InputEvent as _, MouseButton, MouseDownEvent, MouseExitEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, Point, TestAppContext, point, px,
};

#[gpui_kit::test]
fn dividers_read_on_the_header_and_the_selected_column(cx: &mut TestAppContext) {
    support::init(cx);
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        cx.update(|cx| {
            theme::set_mode(mode, None, cx);
            let t = cx.theme().clone();
            let (idle, hover) = (theme::header_divider(cx), theme::header_divider_hover(cx));
            let (on_head, on_active) =
                (contrast(idle, t.table_head), contrast(idle, t.table_active));
            assert!(
                (1.5..=3.0).contains(&on_head),
                "{mode:?} idle on head {on_head}"
            );
            assert!(
                (1.3..=3.0).contains(&on_active),
                "{mode:?} idle on active {on_active}"
            );
            assert!(
                contrast(hover, t.table_head) >= 3.0,
                "{mode:?} hover on head"
            );
            assert!(
                contrast(hover, t.table_active) >= 3.0,
                "{mode:?} hover on active"
            );
        });
    }
}

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";

/// The app with `SELECT id, name` shown, and its grid's table.
fn grid(cx: &mut TestAppContext) -> (Opened, Entity<TableState<ResultsDelegate>>) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t");
    o.idle(cx);
    let table = o.shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().clone();
        pane.read(cx).table().clone()
    });
    (o, table)
}

fn lit(cx: &mut TestAppContext, table: &Entity<TableState<ResultsDelegate>>) -> Option<usize> {
    table.read_with(cx, |t, _| t.delegate().divider_hover.get())
}

/// Data column `data`'s header edge and the header's middle, after a fresh frame.
fn edge(cx: &mut TestAppContext, o: &Opened, data: usize) -> Point<Pixels> {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let b = w.find(("result-col-divider", data)).bounds();
        point(b.right(), b.center().y)
    })
    .unwrap()
}

fn send(cx: &mut TestAppContext, o: &Opened, event: PlatformInput) {
    cx.update_window(o.win, |_, w, cx| {
        w.dispatch_event(event, cx);
        w.render_frame(cx);
    })
    .unwrap();
}

fn moved(position: Point<Pixels>, pressed: Option<MouseButton>) -> PlatformInput {
    MouseMoveEvent {
        position,
        pressed_button: pressed,
        modifiers: Default::default(),
    }
    .to_platform_input()
}

#[gpui_kit::test]
fn leaving_the_window_from_a_band_puts_the_divider_out(cx: &mut TestAppContext) {
    let (o, table) = grid(cx);
    let at = edge(cx, &o, 0);
    send(cx, &o, moved(at - point(px(2.), px(0.)), None));
    assert_eq!(lit(cx, &table), Some(0), "the band lights its divider");
    let exit = MouseExitEvent {
        position: at,
        ..Default::default()
    };
    send(cx, &o, exit.to_platform_input());
    assert_eq!(lit(cx, &table), None, "leaving the window puts it out");
}

#[gpui_kit::test]
fn a_resize_drag_keeps_its_own_divider_lit(cx: &mut TestAppContext) {
    let (o, table) = grid(cx);
    // Dragging name's edge left past its narrowest width carries the pointer onto id's band.
    let start = edge(cx, &o, 1) - point(px(2.), px(0.));
    let target = edge(cx, &o, 0);
    send(cx, &o, moved(start, None));
    let down = MouseDownEvent {
        button: MouseButton::Left,
        position: start,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    };
    send(cx, &o, down.to_platform_input());
    let left = Some(MouseButton::Left);
    let steps = 20;
    for i in 1..=steps {
        let x = start.x + (target.x - start.x) * (i as f32 / steps as f32);
        send(cx, &o, moved(point(x, start.y), left));
    }
    assert!(
        cx.update(|cx| cx.has_active_drag()),
        "the press became a resize drag"
    );
    assert_eq!(lit(cx, &table), Some(1), "the dragged divider stays lit");
    let up = MouseUpEvent {
        button: MouseButton::Left,
        position: target,
        modifiers: Default::default(),
        click_count: 1,
    };
    send(cx, &o, up.to_platform_input());
}
