//! Reference links of one browse row: the far table, its key and the filter that browses it.
use crate::support::{fixture, init_tokio, pg_ready, ready, wait_real};
use dbento_app::record::{RefLink, key_text, references};
use dbento_app::staged::GridRow::{Inserted, Loaded};
use dbento_core::{EditValue, FkDirection, RelationRef};
use gpui_kit::TestAppContext;

const T: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, name TEXT); \
                 CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER REFERENCES a(id), note TEXT); \
                 INSERT INTO a VALUES (1, 'x'), (2, 'y'); \
                 INSERT INTO b VALUES (1, 1, 'n'), (2, NULL, 'm'), (3, 1, 'o');";

fn text(s: &str) -> EditValue {
    EditValue::Text(s.into())
}

#[test]
fn key_text_joins_columns_and_values() {
    assert_eq!(key_text(&[("id".into(), text("1"))]), "id = 1");
    assert_eq!(
        key_text(&[
            ("a".into(), EditValue::Null),
            ("b".into(), EditValue::Bytes(vec![0xab]))
        ]),
        "a = NULL, b = \\xab"
    );
}

#[gpui_kit::test]
fn an_outgoing_link_keys_the_referenced_table_by_the_loaded_value(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "b");
    m.read_with(cx, |m, _| {
        assert_eq!(
            references(m, Loaded(0)),
            vec![RefLink {
                direction: FkDirection::Outgoing,
                relation: RelationRef::new("main", "a"),
                key: vec![("id".to_owned(), text("1"))],
                filter: Some("id = 1".to_owned()),
            }]
        );
        let null = references(m, Loaded(1));
        assert_eq!(null[0].filter, None);
        assert_eq!(key_text(&null[0].key), "id = NULL");
    });
    assert!(m.update(cx, |m, cx| m.set_value(Loaded(0), 1, text("2"), cx)));
    m.read_with(cx, |m, _| {
        assert_eq!(
            references(m, Loaded(0))[0].filter.as_deref(),
            Some("id = 1")
        );
    });
    assert_eq!(m.update(cx, |m, cx| m.add_row(cx)), Some(0));
    m.read_with(cx, |m, _| assert!(references(m, Inserted(0)).is_empty()));
}

#[gpui_kit::test]
fn an_incoming_link_keys_the_referencing_table_by_this_rows_key(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "a");
    m.read_with(cx, |m, _| {
        assert_eq!(
            references(m, Loaded(0)),
            vec![RefLink {
                direction: FkDirection::Incoming,
                relation: RelationRef::new("main", "b"),
                key: vec![("a_id".to_owned(), text("1"))],
                filter: Some("a_id = CAST(1 AS NUMERIC)".to_owned()),
            }]
        );
    });
}

#[gpui_kit::test]
fn a_free_result_has_no_links(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "b");
    m.update(cx, |m, cx| m.run("SELECT * FROM b".into(), cx));
    wait_real(cx, "the free result", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && !m.browse_result() && !m.results().is_empty()
        })
    });
    m.read_with(cx, |m, _| assert!(references(m, Loaded(0)).is_empty()));
}

// A composite key pairs each local column with its own far column, whatever their order.
#[gpui_kit::test]
fn a_composite_key_pairs_columns_in_key_order(cx: &mut TestAppContext) {
    let fx = fixture(
        "CREATE TABLE p(x INTEGER, y INTEGER, PRIMARY KEY(x, y)); \
         CREATE TABLE c(id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, \
                        FOREIGN KEY(a, b) REFERENCES p(y, x)); \
         INSERT INTO p VALUES (1, 2); INSERT INTO c VALUES (1, 2, 1);",
        "",
    );
    let c = ready(cx, &fx, "c");
    c.read_with(cx, |m, _| {
        let out = &references(m, Loaded(0))[0];
        assert_eq!(out.relation, RelationRef::new("main", "p"));
        assert_eq!(out.filter.as_deref(), Some("y = 2 AND x = 1"));
    });
    let p = ready(cx, &fx, "p");
    p.read_with(cx, |m, _| {
        let inc = &references(m, Loaded(0))[0];
        assert_eq!(inc.relation, RelationRef::new("main", "c"));
        assert_eq!(
            inc.filter.as_deref(),
            Some("a = CAST(2 AS NUMERIC) AND b = CAST(1 AS NUMERIC)")
        );
    });
}

// A parent key with no affinity holds 5 and '5' apart, so each child follows the class it holds.
#[gpui_kit::test]
fn a_sqlite_link_writes_a_stored_number_bare_and_a_stored_text_quoted(cx: &mut TestAppContext) {
    let fx = fixture(
        "CREATE TABLE p(id PRIMARY KEY); \
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid REFERENCES p(id)); \
         INSERT INTO p VALUES (5), ('5'); INSERT INTO c VALUES (1, 5), (2, '5');",
        "",
    );
    let m = ready(cx, &fx, "c");
    m.read_with(cx, |m, _| {
        let number = &references(m, Loaded(0))[0];
        assert_eq!(number.filter.as_deref(), Some("id = 5"));
        assert_eq!(number.key, vec![("id".to_owned(), text("5"))]);
        assert_eq!(
            references(m, Loaded(1))[0].filter.as_deref(),
            Some("id = '5'")
        );
    });
}

// Text with a NUL is still a key: both ways of following it reach the one row it names.
#[gpui_kit::test]
fn a_sqlite_link_follows_a_key_that_holds_a_nul(cx: &mut TestAppContext) {
    let fx = fixture(
        "CREATE TABLE p(id TEXT PRIMARY KEY); \
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid TEXT REFERENCES p(id)); \
         INSERT INTO p VALUES ('a' || char(0) || 'b'), ('a'); \
         INSERT INTO c VALUES (1, 'a' || char(0) || 'b'), (2, 'a');",
        "",
    );
    for (from, to) in [("c", "p"), ("p", "c")] {
        let m = ready(cx, &fx, from);
        let filter = m.read_with(cx, |m, _| {
            let row = (0..2).find(|&r| references(m, Loaded(r))[0].key[0].1 == text("a\0b"));
            references(m, Loaded(row.unwrap()))[0].filter.clone()
        });
        let far = ready(cx, &fx, to);
        assert!(far.update(cx, |m, cx| m.apply_filter(&filter.unwrap(), cx)));
        wait_real(cx, "the one row", |cx| {
            far.read_with(cx, |m, _| !m.running() && m.results()[0].store.rows() == 1)
        });
        far.read_with(cx, |m, _| assert_eq!(m.filter_error(), None));
    }
}

// The parent's INTEGER affinity applies to an untyped child, so a child storing '5' is found.
// Rows that refer to no parent are written with foreign keys off.
#[gpui_kit::test]
fn a_sqlite_incoming_link_casts_to_the_numeric_parent_affinity(cx: &mut TestAppContext) {
    let fx = fixture(
        "PRAGMA foreign_keys = OFF; CREATE TABLE p(id INTEGER PRIMARY KEY); \
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid REFERENCES p(id)); \
         INSERT INTO p VALUES (5); INSERT INTO c VALUES (1, '5'), (2, 5), (3, 'x');",
        "",
    );
    let m = ready(cx, &fx, "p");
    let filter = m.read_with(cx, |m, _| references(m, Loaded(0))[0].filter.clone());
    assert_eq!(filter.as_deref(), Some("pid = CAST(5 AS NUMERIC)"));
    assert_eq!(
        fx.count(&format!("SELECT count(*) FROM c WHERE {}", filter.unwrap())),
        2
    );
}

// A TEXT parent compares a child's stored number as its text.
#[gpui_kit::test]
fn a_sqlite_incoming_link_compares_as_text_under_a_text_parent(cx: &mut TestAppContext) {
    let fx = fixture(
        "PRAGMA foreign_keys = OFF; CREATE TABLE p(id TEXT PRIMARY KEY); \
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid REFERENCES p(id)); \
         INSERT INTO p VALUES ('5'); INSERT INTO c VALUES (1, '5'), (2, 5), (3, '05');",
        "",
    );
    let m = ready(cx, &fx, "p");
    let filter = m.read_with(cx, |m, _| references(m, Loaded(0))[0].filter.clone());
    assert_eq!(
        filter.as_deref(),
        Some(
            "CAST(pid AS TEXT) = '5' COLLATE BINARY AND typeof(pid) IN ('integer', 'real', 'text')"
        )
    );
    assert_eq!(
        fx.count(&format!("SELECT count(*) FROM c WHERE {}", filter.unwrap())),
        2
    );
}

// A NOCASE parent key accepts a child that differs only in case, so its link finds that child.
#[gpui_kit::test]
fn a_sqlite_incoming_link_compares_under_the_parent_collation(cx: &mut TestAppContext) {
    let fx = fixture(
        "PRAGMA foreign_keys = OFF; CREATE TABLE p(id TEXT COLLATE NOCASE PRIMARY KEY); \
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid TEXT REFERENCES p(id)); \
         INSERT INTO p VALUES ('abc'); INSERT INTO c VALUES (1, 'abc'), (2, 'ABC'), (3, 'abd');",
        "",
    );
    let m = ready(cx, &fx, "p");
    let filter = m.read_with(cx, |m, _| references(m, Loaded(0))[0].filter.clone());
    assert_eq!(
        filter.as_deref(),
        Some(
            "CAST(pid AS TEXT) = 'abc' COLLATE NOCASE AND typeof(pid) IN ('integer', 'real', 'text')"
        )
    );
    assert_eq!(
        fx.count(&format!("SELECT count(*) FROM c WHERE {}", filter.unwrap())),
        2
    );
}

#[gpui_kit::test]
fn a_postgres_link_quotes_a_number_as_before(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (_db, _dir, m) = pg_ready(
        cx,
        &rt,
        "CREATE TABLE a(id int PRIMARY KEY); \
         CREATE TABLE b(id int PRIMARY KEY, a_id int REFERENCES a(id)); \
         INSERT INTO a VALUES (5); INSERT INTO b VALUES (1, 5);",
        "b",
    );
    m.read_with(cx, |m, _| {
        assert_eq!(
            references(m, Loaded(0))[0].filter.as_deref(),
            Some("id = '5'")
        );
    });
    let (_db, _dir, a) = pg_ready(
        cx,
        &rt,
        "CREATE TABLE a(id int PRIMARY KEY); \
         CREATE TABLE b(id int PRIMARY KEY, a_id int REFERENCES a(id)); \
         INSERT INTO a VALUES (5);",
        "a",
    );
    a.read_with(cx, |m, _| {
        assert_eq!(
            references(m, Loaded(0))[0].filter.as_deref(),
            Some("a_id = '5'")
        );
    });
}
