//! A followed link, a Back or a Forward that cannot load leaves its tab as it was: the name, the
//! SQL, the WHERE bar and the rows stay of one table, and no step is left behind.
use crate::support::{Opened, exec, files_changed, label_of, launched, rewrite, wait_real};
use dbento_app::shell::Shell;
use dbento_app::tab_model::{Fence, fence_text};
use dbento_core::{RelationKind, RelationRef};
use gpui_kit::{AppContext as _, Context, TestAppContext, Window};

const T: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT); \
                 CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER REFERENCES a(id), note TEXT); \
                 INSERT INTO a VALUES (1, 'x'), (2, 'y'); \
                 INSERT INTO b VALUES (1, 1, 'n'), (2, NULL, 'm'), (3, 1, 'o');";
const B: &str = "SELECT *\nFROM main.b\nORDER BY id ASC";
const A1: &str = "SELECT *\nFROM main.a\nWHERE (\nid = 1\n)\nORDER BY id ASC";

fn act<R>(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) -> R,
) -> R {
    let shell = o.shell.clone();
    let done = cx
        .update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
    done
}
fn follow(cx: &mut TestAppContext, o: &Opened, rel: &str, filter: &str) -> bool {
    let rel = RelationRef::new("main", rel);
    act(cx, o, |s, w, cx| {
        s.open_filtered("lite", &rel, filter.to_owned(), w, cx)
    })
}
// b, then a followed link to a's first row in the preview.
fn on_a(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "b", RelationKind::Table);
    o.wait_browse(cx, B);
    assert!(follow(cx, &o, "a", "id = 1"), "the link opens");
    o.wait_browse(cx, A1);
    o
}
/// What the active tab says it shows.
#[derive(Debug, PartialEq)]
struct Shown {
    title: String,
    origin: Option<RelationRef>,
    sql: String,
    bar: String,
    columns: Vec<String>,
    rows: u64,
    step: String,
    back: bool,
    forward: bool,
}
fn shown(cx: &mut TestAppContext, o: &Opened) -> Shown {
    let m = o.model(cx);
    let (columns, rows) = m.read_with(cx, |m, _| {
        m.results().first().map_or((Vec::new(), 0), |r| {
            let names = r.store.columns().iter().map(|c| c.name().to_owned());
            (names.collect(), r.store.rows())
        })
    });
    o.shell.read_with(cx, |s, cx| {
        let t = s.tab().unwrap().read(cx);
        let pane = t.results_pane().read(cx);
        let step = t.nav().current();
        Shown {
            title: t.title(),
            origin: t.origin().cloned(),
            sql: t.sql(cx),
            bar: pane.filter_input().read(cx).value().to_string(),
            columns,
            rows,
            step: step.map_or_else(String::new, |h| {
                format!("{} {}", h.relation.name(), h.filter)
            }),
            back: t.nav().can_back(),
            forward: t.nav().can_forward(),
        }
    })
}
// Waits until the tab says that `rel` did not open, and returns its words.
fn not_opened(cx: &mut TestAppContext, o: &Opened, rel: &str) -> String {
    let m = o.model(cx);
    let start = format!("{rel} did not open: ");
    let says = |cx: &mut TestAppContext| {
        let notice = m.read_with(cx, |m, _| m.notice().map(str::to_owned));
        notice.filter(|n| n.starts_with(&start))
    };
    wait_real(cx, "the reason", |cx| says(cx).is_some());
    cx.run_until_parked();
    says(cx).unwrap()
}

// The stale session takes no load until Reconnect.
#[gpui_kit::test]
fn a_hop_in_a_tab_that_needs_reconnect_changes_nothing_and_says_why(cx: &mut TestAppContext) {
    for back in [false, true] {
        let o = on_a(cx);
        let before = shown(cx, &o);
        rewrite(&o.fx, "statement_timeout = \"5s\"", "");
        files_changed(cx, &o);
        let fence = o.model(cx).read_with(cx, |m, _| m.fence());
        assert!(matches!(fence, Some(Fence::Changed { .. })), "{fence:?}");
        let went = match back {
            true => act(cx, &o, |s, w, cx| s.nav_back(w, cx)),
            false => follow(cx, &o, "b", "a_id = 1"),
        };
        assert_eq!(shown(cx, &o), before, "back: {back}");
        assert!(!went, "back: {back}");
        assert_eq!(
            label_of(cx, o.win, "notice").as_deref(),
            fence.map(fence_text),
            "back: {back}"
        );
    }
}

#[gpui_kit::test]
fn a_link_refused_within_the_table_leaves_no_step(cx: &mut TestAppContext) {
    let o = on_a(cx);
    let before = shown(cx, &o);
    follow(cx, &o, "a", "id = 'x");
    let m = o.model(cx);
    let refused = m.read_with(cx, |m, _| m.filter_error().is_some());
    assert!(refused, "the reason shows");
    // The refused text stands in the bar beside its reason.
    let bar = "id = 'x".to_owned();
    assert_eq!(shown(cx, &o), Shown { bar, ..before });
    assert!(act(cx, &o, |s, w, cx| s.nav_back(w, cx)));
    o.wait_browse(cx, B);
}

#[gpui_kit::test]
fn a_link_to_a_table_dropped_meanwhile_leaves_the_tab_as_it_was(cx: &mut TestAppContext) {
    let o = on_a(cx);
    let before = shown(cx, &o);
    exec(&o.fx, "DROP TABLE b");
    follow(cx, &o, "b", "a_id = 1");
    not_opened(cx, &o, "b");
    assert_eq!(shown(cx, &o), before);
    // Back loads the same table without a filter, so its plain SQL must not run either.
    assert!(act(cx, &o, |s, w, cx| s.nav_back(w, cx)));
    not_opened(cx, &o, "b");
    assert_eq!(shown(cx, &o), before);
}

#[gpui_kit::test]
fn a_link_whose_connection_fails_leaves_the_tab_as_it_was(cx: &mut TestAppContext) {
    let o = on_a(cx);
    let before = shown(cx, &o);
    act(cx, &o, |s, w, cx| s.disconnect("lite", w, cx));
    let m = o.model(cx);
    wait_real(cx, "the disconnect", |cx| {
        m.read_with(cx, |m, _| m.events().is_none())
    });
    let file = o.fx.dir.path().join("data/app.db");
    std::fs::remove_file(&file).unwrap();
    follow(cx, &o, "b", "a_id = 1");
    not_opened(cx, &o, "b");
    assert_eq!(shown(cx, &o), before);
}

// The SQL itself fails, so the tab has left its rows, and Back is the way to them.
#[gpui_kit::test]
fn back_from_a_link_whose_sql_failed_shows_what_was_there_before(cx: &mut TestAppContext) {
    for rel in ["a", "b"] {
        let o = on_a(cx);
        let before = shown(cx, &o);
        let m = o.model(cx);
        let run = m.read_with(cx, |m, _| m.run_id());
        follow(cx, &o, rel, "nosuch = 1");
        wait_real(cx, "the failure", |cx| {
            m.read_with(cx, |m, _| m.run_id() != run && !m.running())
        });
        cx.run_until_parked();
        assert_eq!(shown(cx, &o).step, format!("{rel} nosuch = 1"));
        assert!(act(cx, &o, |s, w, cx| s.nav_back(w, cx)), "{rel}");
        o.wait_browse(cx, A1);
        let after = shown(cx, &o);
        assert_eq!(
            after,
            Shown {
                forward: true,
                ..before
            },
            "{rel}"
        );
    }
}
