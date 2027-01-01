//! The definition panel on its own: states, buttons, notes and titles.
use crate::support;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use crate::support::{click_id, label_of, present};
use dbento_app::definition_panel::{
    DefinitionPanel, DefinitionPanelEvent, MYSQL_INDEX_NOTE, cap_words, definition_note,
    definition_title, source_note,
};
use dbento_core::{
    ConstraintInfo, ConstraintKind, DEFINITION_CAP, Definition, IndexInfo, ObjectRef, RelationRef,
    RoutineInfo, RoutineKind, TriggerInfo, TriggerState, TypeInfo, TypeKind,
};
use gpui_kit::component::Theme;
use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, Focusable as _, InputEvent as _, MouseMoveEvent,
    Pixels, ScrollDelta, ScrollEvent, TestAppContext, WindowHandle, point, px,
};

// fixture
fn def(text: &str, truncated: bool, composed: bool) -> Definition {
    Definition::new(text, truncated, composed)
}
fn v() -> ObjectRef {
    ObjectRef::relation(RelationRef::new("main", "v"))
}
fn hosted(cx: &mut TestAppContext) -> (WindowHandle<DefinitionPanel>, Entity<DefinitionPanel>) {
    support::init(cx);
    let win = cx.add_window(|_, cx| DefinitionPanel::new(cx));
    let panel = win.update(cx, |_, _, cx| cx.entity()).unwrap();
    (win, panel)
}
fn show(
    cx: &mut TestAppContext,
    win: WindowHandle<DefinitionPanel>,
    conn: &str,
    object: &ObjectRef,
    result: Result<Definition, String>,
) -> bool {
    let took = win
        .update(cx, |p, w, cx| p.show(conn, object, result, w, cx))
        .unwrap();
    cx.run_until_parked();
    took
}
fn events(
    cx: &mut TestAppContext,
    panel: &Entity<DefinitionPanel>,
) -> Rc<RefCell<Vec<DefinitionPanelEvent>>> {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let out = Rc::clone(&seen);
    cx.update(|cx| {
        cx.subscribe(panel, move |_, e: &DefinitionPanelEvent, _| {
            out.borrow_mut().push(e.clone())
        })
        .detach()
    });
    seen
}

#[gpui_kit::test]
fn the_panel_loads_shows_and_drops_replies_for_other_objects(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let any: AnyWindowHandle = win.into();
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    assert!(present(cx, any, "definition-loading"));
    assert_eq!(
        label_of(cx, any, "definition-title").as_deref(),
        Some("Relation main.v")
    );
    let w = ObjectRef::relation(RelationRef::new("main", "w"));
    let other = Ok(def("CREATE VIEW w AS SELECT 2;", false, false));
    assert!(
        !show(cx, win, "lite", &w, other.clone()),
        "another object is dropped"
    );
    assert!(
        !show(cx, win, "other", &v(), other),
        "so is another connection"
    );
    assert!(present(cx, any, "definition-loading"));
    let text = "CREATE VIEW v AS SELECT 1;";
    assert!(show(cx, win, "lite", &v(), Ok(def(text, false, false))));
    assert!(!present(cx, any, "definition-loading"));
    assert!(!present(cx, any, "definition-note"));
    assert_eq!(
        panel
            .read_with(cx, |p, _| p.text().map(str::to_owned))
            .as_deref(),
        Some(text)
    );
    assert_eq!(
        label_of(cx, any, "definition-editor").as_deref(),
        Some(text)
    );
    let state = panel.read_with(cx, |p, _| p.editor().cloned()).unwrap();
    state.read_with(cx, |s, _| {
        assert!(s.presentation().is_readonly());
        assert_eq!(s.language_name().to_string(), "sql");
    });
}

#[gpui_kit::test]
fn typing_into_the_definition_changes_nothing(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let text = "CREATE VIEW v AS SELECT 1;";
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    show(cx, win, "lite", &v(), Ok(def(text, false, false)));
    let state = panel.read_with(cx, |p, _| p.editor().cloned()).unwrap();
    // Keys go through `update_window`: inside the root's own update they would double-lease it.
    cx.update_window(win.into(), |_, w, cx| {
        state.read(cx).focus_handle(cx).focus(w, cx);
        w.input("zz", cx);
        w.press("backspace", cx);
        w.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(state.read_with(cx, |s, _| s.value().to_string()), text);
}

#[gpui_kit::test]
fn a_failure_shows_its_message_and_the_buttons_emit(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let any: AnyWindowHandle = win.into();
    let seen = events(cx, &panel);
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    let gone = "main.v no longer exists; refresh the explorer to see the current objects";
    show(cx, win, "lite", &v(), Err(gone.into()));
    assert_eq!(label_of(cx, any, "definition-error").as_deref(), Some(gone));
    assert!(!present(cx, any, "definition-editor"));
    assert!(!present(cx, any, "definition-copy"));
    click_id(cx, any, "definition-reload");
    let text = "CREATE VIEW v AS SELECT 1;";
    show(cx, win, "lite", &v(), Ok(def(text, false, false)));
    click_id(cx, any, "definition-copy");
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some(text));
    click_id(cx, any, "definition-open-tab");
    click_id(cx, any, "definition-close");
    assert_eq!(
        *seen.borrow(),
        [
            DefinitionPanelEvent::Reload {
                connection: "lite".into(),
                object: v()
            },
            DefinitionPanelEvent::OpenInTab {
                connection: "lite".into(),
                sql: text.into()
            },
            DefinitionPanelEvent::Close,
        ]
    );
}

#[gpui_kit::test]
fn reload_shows_while_loading_so_a_lost_reply_can_be_retried(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let any: AnyWindowHandle = win.into();
    let seen = events(cx, &panel);
    assert!(!present(cx, any, "definition-reload"), "nothing to reload");
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    click_id(cx, any, "definition-reload");
    assert_eq!(
        *seen.borrow(),
        [DefinitionPanelEvent::Reload {
            connection: "lite".into(),
            object: v()
        }]
    );
}

#[test]
fn notes_say_when_text_is_composed_or_cut() {
    let composed = "Reconstructed from the catalog; may not run as is";
    let cut = format!("First {} shown", cap_words(DEFINITION_CAP));
    assert_eq!(definition_note(&def("x;", false, false)), None);
    assert_eq!(
        definition_note(&def("x;", false, true)).as_deref(),
        Some(composed)
    );
    assert_eq!(definition_note(&def("x", true, false)), Some(cut.clone()));
    assert_eq!(
        definition_note(&def("x", true, true)),
        Some(format!("{composed} \u{b7} {cut}"))
    );
    assert_eq!(cap_words(1 << 20), "1 MiB");
    assert_eq!(cap_words(1 << 18), "256 KiB");
}

#[test]
fn titles_name_the_kind_and_the_object() {
    let t = RelationRef::new("public", "t");
    let one = |s: &str| vec![s.to_owned()];
    // fixture: core constructors
    let index = IndexInfo::new(t.clone(), "t_idx", one("a"), false, false, false, None);
    let pk = ConstraintInfo::new(t.clone(), None, ConstraintKind::PrimaryKey, one("id"), None);
    let trig = TriggerInfo::new(t.clone(), "t_on", TriggerState::Enabled);
    let ty = TypeInfo::new("public", "mood", TypeKind::Enum);
    let add = RoutineInfo::new(
        "public",
        "add",
        RoutineKind::Function,
        "a integer, b integer",
        Some("integer".to_owned()),
    );
    let titles = [
        definition_title(&ObjectRef::relation(t.clone())),
        definition_title(&index.object_ref()),
        definition_title(&pk.object_ref()),
        definition_title(&trig.object_ref()),
        definition_title(&ty.object_ref()),
        definition_title(&add.object_ref()),
    ];
    assert_eq!(
        titles,
        [
            "Relation public.t",
            "Index t_idx on public.t",
            "Constraint PRIMARY KEY on public.t",
            "Trigger t_on on public.t",
            "Type public.mood",
            "Routine public.add(a integer, b integer)",
        ]
    );
}

#[gpui_kit::test]
fn the_editor_is_named_by_its_first_line_cut_to_200_chars(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let first = format!("CREATE VIEW v AS SELECT '{}' AS x", "y".repeat(300));
    let text = format!("{first}\nFROM t;");
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    show(cx, win, "lite", &v(), Ok(def(&text, false, false)));
    let label = label_of(cx, win.into(), "definition-editor").expect("a labelled editor");
    assert_eq!(label, first.chars().take(200).collect::<String>());
}

#[gpui_kit::test]
fn a_reload_reply_keeps_focus_in_the_editor(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    show(
        cx,
        win,
        "lite",
        &v(),
        Ok(def("CREATE VIEW v AS SELECT 1;", false, false)),
    );
    let old = panel.read_with(cx, |p, _| p.editor().cloned()).unwrap();
    cx.update_window(win.into(), |_, w, cx| {
        old.read(cx).focus_handle(cx).focus(w, cx)
    })
    .unwrap();
    cx.run_until_parked();
    let held = cx
        .update_window(win.into(), |_, w, cx| {
            old.read(cx).focus_handle(cx).is_focused(w)
        })
        .unwrap();
    assert!(held, "the first editor holds focus");
    // Reload names the same object again, then its reply lands.
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    cx.run_until_parked();
    show(
        cx,
        win,
        "lite",
        &v(),
        Ok(def("CREATE VIEW v AS SELECT 2;", false, false)),
    );
    let new = panel.read_with(cx, |p, _| p.editor().cloned()).unwrap();
    assert_ne!(new.entity_id(), old.entity_id(), "a fresh editor per reply");
    let focused = cx
        .update_window(win.into(), |_, w, cx| {
            new.read(cx).focus_handle(cx).is_focused(w)
        })
        .unwrap();
    assert!(focused, "focus follows into the new editor");
}

/// The ready editor's vertical scroll offset.
fn editor_y(cx: &mut TestAppContext, panel: &Entity<DefinitionPanel>) -> Pixels {
    panel.read_with(cx, |p, cx| p.editor().unwrap().read(cx).scroll_offset().y)
}

/// Advances the clock by `dt`, runs the frame callbacks the last draw asked for and draws.
fn frame(cx: &mut TestAppContext, win: AnyWindowHandle, dt: Duration) {
    cx.executor().advance_clock(dt);
    cx.update_window(win, |_, w, cx| {
        w.simulate_next_frame(cx);
        w.render_frame(cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_wheel_notch_over_the_editor_eases_like_the_grid(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let any: AnyWindowHandle = win.into();
    let text: Vec<String> = (0..300).map(|i| format!("SELECT {i};")).collect();
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    show(
        cx,
        win,
        "lite",
        &v(),
        Ok(def(&text.join("\n"), false, false)),
    );
    for _ in 0..2 {
        cx.update_window(any, |_, w, cx| w.render_frame(cx))
            .unwrap();
    }
    let line = panel
        .read_with(cx, |p, cx| p.editor().unwrap().read(cx).line_height())
        .expect("the editor is laid out");
    cx.update_window(any, |_, w, cx| {
        let at = w.find("definition-editor").bounds().center();
        w.dispatch_event(
            MouseMoveEvent {
                position: at,
                pressed_button: None,
                modifiers: Default::default(),
            }
            .to_platform_input(),
            cx,
        );
        w.dispatch_event(
            ScrollEvent {
                position: at,
                delta: ScrollDelta::Lines(point(0., -3.)),
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        w.render_frame(cx);
    })
    .unwrap();
    let mut last = editor_y(cx, &panel);
    assert!(last > line * -3.0, "the notch jumped: {last:?}");
    for i in 0..13 {
        frame(cx, any, Duration::from_millis(7));
        let y = editor_y(cx, &panel);
        assert!(
            y <= last && y > line * -3.0,
            "frame {i}: {y:?} after {last:?}"
        );
        last = y;
    }
    assert!(last < px(0.), "the editor never moved");
    frame(cx, any, Duration::from_millis(20));
    frame(cx, any, Duration::from_millis(7));
    assert_eq!(editor_y(cx, &panel), line * -3.0);
}

#[gpui_kit::test]
fn a_long_line_wraps_inside_the_panel(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let text = format!("CREATE VIEW v AS SELECT {};", vec!["a"; 400].join(", "));
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    show(cx, win, "lite", &v(), Ok(def(&text, false, false)));
    let state = panel.read_with(cx, |p, _| p.editor().cloned()).unwrap();
    // One stored line: the caret sits lower at its end only when the line wrapped.
    let top = |cx: &mut TestAppContext, key: &str| {
        cx.update_window(win.into(), |_, w, cx| {
            state.read(cx).focus_handle(cx).focus(w, cx);
            w.press(key, cx);
            w.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        state.read_with(cx, |s, _| s.cursor_layout().unwrap().0.top())
    };
    let first = top(cx, "ctrl-home");
    let last = top(cx, "ctrl-end");
    assert!(last > first, "{first:?} {last:?}");
}

#[gpui_kit::test]
fn an_index_shown_as_its_create_table_says_why(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let any: AnyWindowHandle = win.into();
    let customers = RelationRef::new("shop", "customers");
    // fixture: core constructor
    let index = IndexInfo::new(customers, "PRIMARY", vec![], true, true, false, None).object_ref();
    let table = "CREATE TABLE `customers` (\n  `id` int NOT NULL,\n  PRIMARY KEY (`id`)\n);";
    panel.update(cx, |p, cx| p.loading("my", index.clone(), cx));
    show(cx, win, "my", &index, Ok(def(table, false, false)));
    assert_eq!(
        label_of(cx, any, "definition-source").as_deref(),
        Some(MYSQL_INDEX_NOTE)
    );
    cx.update_window(any, |_, w, cx| {
        w.render_frame(cx);
        let note = w.find("definition-source").bounds();
        let editor = w.find("definition-editor").bounds();
        assert!(note.bottom() <= editor.top(), "{note:?} {editor:?}");
    })
    .unwrap();
    // A stored CREATE INDEX, or a CREATE TABLE for anything but an index, needs no word.
    let own = "CREATE INDEX i ON t(a);";
    show(cx, win, "my", &index, Ok(def(own, false, false)));
    assert!(!present(cx, any, "definition-source"));
    assert_eq!(source_note(&index, &def(own, false, false)), None);
    assert_eq!(source_note(&v(), &def(table, false, false)), None);
}

#[gpui_kit::test]
fn a_quiet_reload_keeps_the_editor_until_the_text_changes(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    assert_eq!(panel.read_with(cx, |p, _| p.reload_target()), None);
    win.update(cx, |p, _, cx| p.loading("lite", v(), cx))
        .unwrap();
    let one = def("CREATE VIEW v AS SELECT 1", false, false);
    assert!(show(cx, win, "lite", &v(), Ok(one.clone())));
    let editor =
        |cx: &mut TestAppContext| panel.read_with(cx, |p, _| p.editor().map(|e| e.entity_id()));
    let first = editor(cx);
    let target = panel.read_with(cx, |p, _| p.reload_target());
    assert_eq!(target, Some(("lite".to_owned(), v())));
    assert_eq!(editor(cx), first, "the text stays while the reply is out");
    assert!(show(cx, win, "lite", &v(), Ok(one)));
    assert_eq!(
        editor(cx),
        first,
        "the same text keeps its scroll and selection"
    );
    let two = def("CREATE VIEW v AS SELECT 2", false, false);
    assert!(show(cx, win, "lite", &v(), Ok(two)));
    assert_ne!(editor(cx), first);
    let text = panel.read_with(cx, |p, _| p.text().map(str::to_owned));
    assert_eq!(text.as_deref(), Some("CREATE VIEW v AS SELECT 2"));
}

#[gpui_kit::test]
fn a_quiet_reload_moves_focus_only_from_the_old_editor(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    for (n, held) in [(1, false), (2, false), (3, true)] {
        if held {
            let old = panel.read_with(cx, |p, _| p.editor().cloned()).unwrap();
            cx.update_window(win.into(), |_, w, cx| {
                old.read(cx).focus_handle(cx).focus(w, cx)
            })
            .unwrap();
            cx.run_until_parked();
        }
        let text = format!("CREATE VIEW v AS SELECT {n}");
        show(cx, win, "lite", &v(), Ok(def(&text, false, false)));
        let new = panel.read_with(cx, |p, _| p.editor().cloned()).unwrap();
        let focused = cx
            .update_window(win.into(), |_, w, cx| {
                new.read(cx).focus_handle(cx).is_focused(w)
            })
            .unwrap();
        assert_eq!(focused, held, "reply {n}");
    }
}

#[gpui_kit::test]
fn an_eased_notch_shows_the_editors_scrollbar(cx: &mut TestAppContext) {
    let (win, panel) = hosted(cx);
    let any: AnyWindowHandle = win.into();
    cx.update(|cx| Theme::set_scrollbar_mode(ScrollbarMode::Scrolling, cx));
    let text: Vec<String> = (0..300).map(|i| format!("SELECT {i};")).collect();
    panel.update(cx, |p, cx| p.loading("lite", v(), cx));
    show(
        cx,
        win,
        "lite",
        &v(),
        Ok(def(&text.join("\n"), false, false)),
    );
    for _ in 0..2 {
        frame(cx, any, Duration::from_millis(7));
    }
    support::press_track(cx, any, "definition-editor");
    assert_eq!(
        editor_y(cx, &panel),
        px(0.),
        "no bar before the user scrolls"
    );
    support::notch_over(cx, any, "definition-editor");
    support::press_track(cx, any, "definition-editor");
    let there = editor_y(cx, &panel);
    assert!(there < px(-1_000.), "the track took no press: {there:?}");
}
