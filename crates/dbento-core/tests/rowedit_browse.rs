use crate::support::paging::{assert_pages_match, cursor, typed_rows};
use crate::support::{PgFixture, pg_fixture, run, sqlite_fixture, text};
use dbento_core::{
    Browse, BrowseError, EditTarget, Engine, FormatOptions, Limits, Session, SessionOptions, Sort,
    browse_count_sql, browse_sql, check_filter, format_sql,
};

const PG_SETUP: &str = r#"
CREATE TABLE t(id int PRIMARY KEY, "Sort Me" text);
INSERT INTO t VALUES (1, 'b'), (2, 'a'), (3, 'c');
CREATE TABLE par(a int);
CREATE TABLE kid() INHERITS (par);
INSERT INTO par VALUES (1);
INSERT INTO kid VALUES (2);
"#;

fn browse(filter: Option<&str>, sort: Option<(&str, bool)>) -> Browse {
    Browse::new(
        filter.map(str::to_owned),
        sort.map(|(c, d)| Sort::new(c, d)),
    )
}

async fn pg_setup() -> PgFixture {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(PG_SETUP).await.unwrap();
    fx
}

#[tokio::test]
async fn postgres_browse_sql_has_locators_only_filter_and_sort() {
    let fx = pg_setup().await;
    let t = fx.target("public", "t").await;
    let par = fx.target("public", "par").await;
    assert_eq!(
        browse_sql(&t, &Browse::default()).unwrap(),
        "SELECT *\nFROM public.t\nORDER BY id ASC"
    );
    assert_eq!(
        browse_sql(&t, &browse(Some("   "), None)).unwrap(),
        "SELECT *\nFROM public.t\nORDER BY id ASC"
    );
    assert_eq!(
        browse_sql(&t, &browse(None, Some(("id", false)))).unwrap(),
        "SELECT *\nFROM public.t\nORDER BY id ASC"
    );
    assert_eq!(
        browse_sql(
            &t,
            &browse(Some("id > 1 -- trailing"), Some(("Sort Me", true)))
        )
        .unwrap(),
        "SELECT *\nFROM public.t\nWHERE (\nid > 1 -- trailing\n)\nORDER BY \"Sort Me\" DESC, id DESC"
    );
    assert_eq!(
        browse_sql(&par, &Browse::default()).unwrap(),
        "SELECT ctid, xmin, *\nFROM ONLY public.par"
    );
    assert_eq!(
        browse_sql(&par, &browse(None, Some(("ctid", true)))).unwrap(),
        "SELECT ctid, xmin, *\nFROM ONLY public.par\nORDER BY ctid DESC"
    );
    // xid has no ordering operator, so a browse sorted by xmin could never run.
    assert!(par.sortable("ctid") && par.sortable("a") && !par.sortable("xmin"));
    assert_eq!(
        browse_sql(&par, &browse(None, Some(("xmin", false)))),
        Err(BrowseError::Unsortable {
            column: "xmin".to_owned()
        })
    );
}

#[tokio::test]
async fn browse_sql_of_a_pk_table_is_the_formatted_select() {
    let fx = pg_setup().await;
    let t = fx.target("public", "t").await;
    assert_eq!(
        browse_sql(&t, &Browse::default()).unwrap(),
        format!(
            "{}\nORDER BY id ASC",
            format_sql(
                Engine::Postgres,
                "SELECT * FROM public.t",
                &FormatOptions::default()
            )
        )
    );
    let lite = sqlite_fixture("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);", "");
    assert_eq!(
        browse_sql(&lite.target("t").await, &Browse::default()).unwrap(),
        format!(
            "{}\nORDER BY id ASC",
            format_sql(
                Engine::Sqlite,
                "SELECT * FROM main.t",
                &FormatOptions::default()
            )
        )
    );
}

fn assert_unterminated(t: &EditTarget) {
    for filter in [
        "id > 1) /*",
        "id > 1 /* note",
        "name = 'x",
        "id > 1) --\n/*",
    ] {
        for sort in [None, Some(("id", false))] {
            assert_eq!(
                browse_sql(t, &browse(Some(filter), sort)),
                Err(BrowseError::Unterminated),
                "{filter} {sort:?}"
            );
        }
    }
    for filter in ["id > 1 /* note */", "id > 1 -- note", "name = 'a''b'"] {
        assert!(
            browse_sql(t, &browse(Some(filter), Some(("id", false)))).is_ok(),
            "{filter}"
        );
    }
}

#[tokio::test]
async fn a_filter_that_leaves_a_comment_or_quote_open_is_refused() {
    let fx = pg_setup().await;
    let pg = fx.target("public", "t").await;
    assert_unterminated(&pg);
    // Dollar quotes are Postgres strings too, tagged or not.
    for filter in ["name = $$x", "name = $q$x$$", "name = $q$x"] {
        assert_eq!(
            browse_sql(&pg, &browse(Some(filter), Some(("id", false)))),
            Err(BrowseError::Unterminated),
            "{filter}"
        );
    }
    for filter in ["name = $$x$$", "name = $q$x$$y$q$"] {
        assert!(
            browse_sql(&pg, &browse(Some(filter), Some(("id", false)))).is_ok(),
            "{filter}"
        );
    }
    let lite = sqlite_fixture("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);", "");
    assert_unterminated(&lite.target("t").await);
}

#[tokio::test]
async fn postgres_browse_runs_with_locators_first_and_parent_rows_only() {
    let fx = pg_setup().await;
    let mut s = fx.session(SessionOptions::default()).await;
    let par = fx.target("public", "par").await;
    let ran = run(
        &mut s,
        &browse_sql(&par, &Browse::default()).unwrap(),
        Limits::default(),
    )
    .await
    .remove(0)
    .unwrap();
    let names: Vec<&str> = ran.columns.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["ctid", "xmin", "a"]);
    assert_eq!(ran.rows.len(), 1);
    assert_eq!(ran.rows[0][2], text("1"));
    let t = fx.target("public", "t").await;
    let sql = browse_sql(
        &t,
        &browse(Some("id > 1 -- trailing"), Some(("Sort Me", true))),
    )
    .unwrap();
    let ran = run(&mut s, &sql, Limits::default())
        .await
        .remove(0)
        .unwrap();
    let ids: Vec<_> = ran.rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, [text("3"), text("2")]);
}

fn assert_filters(t: &EditTarget) {
    for filter in [
        "1=1; DELETE FROM t",
        "1=1); DELETE FROM t; SELECT (1",
        "id = 1;",
    ] {
        assert_eq!(
            browse_sql(t, &browse(Some(filter), None)),
            Err(BrowseError::MultipleStatements),
            "{filter}"
        );
    }
    assert!(
        browse_sql(t, &browse(Some("id <> 0 OR 'a;b' = 'a;b'"), None)).is_ok(),
        "a quoted semicolon is not a second statement"
    );
    assert_eq!(
        browse_sql(t, &browse(None, Some(("nope", false)))),
        Err(BrowseError::UnknownSort {
            column: "nope".to_owned()
        }),
        "an unknown sort column is refused"
    );
}

#[tokio::test]
async fn a_filter_cannot_add_a_statement() {
    let fx = pg_setup().await;
    assert_filters(&fx.target("public", "t").await);
    let lite = sqlite_fixture("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);", "");
    assert_filters(&lite.target("t").await);
}

#[tokio::test]
async fn sqlite_browse_uses_the_rowid_alias_and_runs() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c');
         CREATE TABLE plain(a, b); INSERT INTO plain VALUES (1, 'p');",
        "",
    );
    let plain = fx.target("plain").await;
    let t = fx.target("t").await;
    assert_eq!(
        browse_sql(&plain, &Browse::default()).unwrap(),
        "SELECT rowid, *\nFROM main.plain\nORDER BY rowid ASC"
    );
    let sql = browse_sql(&t, &browse(Some("id > 1"), Some(("id", true)))).unwrap();
    assert_eq!(
        sql,
        "SELECT *\nFROM main.t\nWHERE (\nid > 1\n)\nORDER BY id DESC"
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let ran = run(
        &mut s,
        &browse_sql(&plain, &Browse::default()).unwrap(),
        Limits::default(),
    )
    .await
    .remove(0)
    .unwrap();
    let names: Vec<&str> = ran.columns.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["rowid", "a", "b"]);
    let ran = run(&mut s, &sql, Limits::default())
        .await
        .remove(0)
        .unwrap();
    let ids: Vec<_> = ran.rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, [text("3"), text("2")]);
}

const LEAK_SETUP_LITE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); \
    INSERT INTO t VALUES (1,1),(2,2),(3,3),(4,4),(5,5),(6,6),(7,7),(8,8),(9,9),(10,10); \
    CREATE TABLE d(id INTEGER PRIMARY KEY DESC, v INTEGER); INSERT INTO d SELECT id, v FROM t;";
const LEAK_SETUP_PG: &str = "CREATE TABLE t(id int PRIMARY KEY, v int); \
    INSERT INTO t SELECT x, x FROM generate_series(1, 10) x;";

/// Filters that leave the parentheses around them, each beside its condition written balanced.
const LEAKS: [(&str, &str); 2] = [
    ("id > 5) OR (id < 3", "(id > 5) OR (id < 3)"),
    ("id < 3) OR (id > 5", "(id < 3) OR (id > 5)"),
];

/// Every builder refuses each of `LEAKS` on `t`, and its balanced form pages like one full run.
async fn assert_stays_inside(s: &mut Session, t: &EditTarget, sort: Option<(&str, bool)>) {
    let engine = t.engine();
    for (leak, balanced) in LEAKS {
        let leaking = browse(Some(leak), sort);
        for refused in [
            browse_sql(t, &leaking).map(drop),
            browse_count_sql(t, &leaking).map(drop),
            check_filter(engine, leak),
        ] {
            assert_eq!(refused, Err(BrowseError::Unbalanced), "{engine:?} {leak}");
        }
        // Four rows a page put a cursor between the seven rows of either condition.
        assert_pages_match(s, t, &browse(Some(balanced), sort), 4).await;
    }
}

#[tokio::test]
async fn a_filter_cannot_leave_its_parentheses() {
    let lite = sqlite_fixture(LEAK_SETUP_LITE, "");
    let mut s = lite.session(SessionOptions::default()).await;
    let t = lite.target("t").await;
    assert_stays_inside(&mut s, &t, None).await;
    assert_stays_inside(&mut s, &t, Some(("id", true))).await;
    // A nullable key sorted descending continues through the wrapped union.
    let d = lite.target("d").await;
    let last = &typed_rows(&mut s, "SELECT * FROM d WHERE id = 9", None).await[0];
    let next = browse(None, Some(("id", true))).with_after(cursor(&d, last, Some("id")).unwrap());
    assert!(browse_sql(&d, &next).unwrap().contains("UNION ALL"));
    assert_stays_inside(&mut s, &d, Some(("id", true))).await;
    let pg = pg_fixture("").await;
    pg.db
        .admin()
        .await
        .batch_execute(LEAK_SETUP_PG)
        .await
        .unwrap();
    let mut s = pg.session(SessionOptions::default()).await;
    let t = pg.target("public", "t").await;
    assert_stays_inside(&mut s, &t, None).await;
    assert_stays_inside(&mut s, &t, Some(("id", true))).await;
}

#[test]
fn sqlite_reads_a_named_parameter_and_its_suffix_as_one_token() {
    let c = rusqlite::Connection::open_in_memory().unwrap();
    // Were the suffix code, either text would end with a parenthesis left open.
    for sql in [
        "SELECT 1 WHERE (\n$a(() IS NULL ) OR (1\n)",
        "SELECT 1 WHERE (\n#a::b(() IS NULL ) OR (1\n)",
    ] {
        assert_eq!(c.prepare(sql).unwrap().parameter_count(), 1, "{sql}");
    }
}

#[cfg(feature = "duckdb")]
#[test]
fn duckdb_does_not_keep_the_escapes_of_a_string_on_the_next_line() {
    let c = duckdb::Connection::open_in_memory().unwrap();
    let read = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0));
    // Were they kept, the backslash would hide the last quote and the string would never end.
    assert_eq!(read("SELECT E'a'\n'\\'").unwrap(), "a\\");
}
