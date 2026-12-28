//! The DDL builder: exact text and problems per engine, and round trips on real databases.
use crate::support::{code_of, pg_fixture, run, sqlite_fixture, states};
use dbento_core::ddl::{
    DdlField, DdlProblem, DdlProblemKind, IndexColumn, IndexDraft, IndexMethod, create_index,
    support,
};
use dbento_core::{Engine, Limits, RelationRef, SessionOptions, TxnState};

#[tokio::test]
async fn concurrently_runs_through_a_script_in_auto_mode() {
    let fx = pg_fixture("").await;
    let admin = fx.db.admin().await;
    admin
        .batch_execute("CREATE TABLE t(x int); INSERT INTO t VALUES (1), (1)")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let ok = run(
        &mut s,
        "CREATE INDEX CONCURRENTLY t_x ON public.t (x)",
        Limits::default(),
    )
    .await;
    assert!(ok[0].is_ok());

    let sql = "CREATE UNIQUE INDEX CONCURRENTLY t_u ON public.t (x)";
    let failed = run(&mut s, sql, Limits::default()).await.remove(0);
    assert_eq!(failed.err().map(code_of).as_deref(), Some("23505"));
    let valid = "SELECT string_agg(c.relname || '=' || i.indisvalid, ' ' ORDER BY c.relname) \
                 FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
                 WHERE i.indrelid = 'public.t'::regclass";
    assert_eq!(
        fx.db.scalar(valid).await.as_deref(),
        Some("t_u=false t_x=true"),
        "a failed build leaves an invalid index"
    );

    let block = "BEGIN; CREATE INDEX CONCURRENTLY t_b ON public.t (x)";
    assert_eq!(
        states(&mut s, block).await,
        [(true, TxnState::Open), (false, TxnState::Failed)],
        "Postgres refuses it inside a transaction"
    );
    s.close().await.unwrap();
}

fn cols(names: &[&str]) -> Vec<IndexColumn> {
    names.iter().map(|n| IndexColumn::new(*n, false)).collect()
}
fn draft(schema: &str, name: &str, names: &[&str]) -> IndexDraft {
    IndexDraft::new(RelationRef::new(schema, "t"), name, cols(names))
}
fn sql(engine: Engine, d: &IndexDraft) -> String {
    create_index(engine, d).unwrap().sql
}
fn problems(engine: Engine, d: &IndexDraft) -> Vec<(DdlField, DdlProblemKind)> {
    create_index(engine, d)
        .unwrap_err()
        .into_iter()
        .map(|p| (p.at, p.kind))
        .collect()
}

#[test]
fn only_postgres_and_sqlite_have_a_dialog() {
    let pg = support(Engine::Postgres).unwrap();
    assert_eq!(pg.index_methods.len(), 6);
    assert!(pg.identity && pg.concurrently);
    let lite = support(Engine::Sqlite).unwrap();
    assert!(lite.index_methods.is_empty() && !lite.identity && !lite.concurrently);
    for e in [
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
        Engine::Libsql,
    ] {
        assert_eq!(support(e), None, "{e:?}");
        let d = draft("main", "i", &["a"]);
        assert_eq!(
            problems(e, &d),
            [(DdlField::Statement, DdlProblemKind::NotOffered)]
        );
    }
}

#[test]
fn the_statement_is_written_per_engine() {
    let mut d = draft("app", "t_a_idx", &["a", "b"]);
    d.columns[1].descending = true;
    assert_eq!(
        sql(Engine::Postgres, &d),
        "CREATE INDEX t_a_idx ON app.t (a, b DESC)"
    );
    assert_eq!(
        sql(Engine::Sqlite, &d),
        "CREATE INDEX app.t_a_idx ON t (a, b DESC)"
    );
    d.unique = true;
    assert_eq!(
        sql(Engine::Sqlite, &d),
        "CREATE UNIQUE INDEX app.t_a_idx ON t (a, b DESC)"
    );
    d.concurrently = true;
    d.method = Some(IndexMethod::Btree);
    assert_eq!(
        sql(Engine::Postgres, &d),
        "CREATE UNIQUE INDEX CONCURRENTLY t_a_idx ON app.t USING btree (a, b DESC)"
    );
    for m in support(Engine::Postgres).unwrap().index_methods {
        let mut d = draft("app", "t_a_idx", &["a"]);
        d.method = Some(*m);
        let want = format!("CREATE INDEX t_a_idx ON app.t USING {} (a)", m.name());
        assert_eq!(sql(Engine::Postgres, &d), want);
    }
}

#[test]
fn names_are_quoted_per_engine() {
    let d = IndexDraft::new(
        RelationRef::new("My App", "order"),
        "i\"; DROP TABLE x; --",
        cols(&["two\nlines", "select"]),
    );
    assert_eq!(
        sql(Engine::Postgres, &d),
        "CREATE INDEX \"i\"\"; DROP TABLE x; --\" ON \"My App\".\"order\" (\"two\nlines\", \"select\")"
    );
    assert_eq!(
        sql(Engine::Sqlite, &d),
        "CREATE INDEX \"My App\".\"i\"\"; DROP TABLE x; --\" ON \"order\" (`two\nlines`, `select`)"
    );
}

#[test]
fn every_problem_comes_back_at_once_with_its_field() {
    use DdlProblemKind as K;
    let mut d = draft("app", "", &["a", "", "a"]);
    d.columns[0].descending = true;
    d.unique = true;
    d.method = Some(IndexMethod::Hash);
    let got = problems(Engine::Postgres, &d);
    for want in [
        (DdlField::Name, K::NoName),
        (DdlField::Column(1), K::Unpicked),
        (DdlField::Column(2), K::Repeated),
        (DdlField::Unique, K::OnlyBtreeUnique),
        (DdlField::Column(0), K::OnlyBtreeOrders),
        (DdlField::Columns, K::OneColumn),
    ] {
        assert!(got.contains(&want), "{want:?} missing from {got:?}");
    }
    assert_eq!(
        got[0].0,
        DdlField::Name,
        "the first problem is the topmost field"
    );
    assert_eq!(
        problems(Engine::Sqlite, &draft("app", "i", &[])),
        [(DdlField::Columns, K::NoColumns)]
    );
    let mut d = draft("main", "i", &["a"]);
    d.method = Some(IndexMethod::Btree);
    d.concurrently = true;
    assert_eq!(
        problems(Engine::Sqlite, &d),
        [
            (DdlField::Method, K::NotOffered),
            (DdlField::Concurrently, K::NotOffered)
        ]
    );
}

#[test]
fn names_follow_the_engines_rules() {
    use DdlProblemKind as K;
    let name = |e, n: &str| problems(e, &draft("main", n, &["a"]));
    assert_eq!(name(Engine::Postgres, "a\0b"), [(DdlField::Name, K::Nul)]);
    assert_eq!(
        name(Engine::Sqlite, "SQLite_x"),
        [(DdlField::Name, K::Reserved)]
    );
    let long = "\u{e9}".repeat(32);
    assert_eq!(
        name(Engine::Postgres, &long),
        [(DdlField::Name, K::TooLong { bytes: 64 })]
    );
    for (engine, fine) in [
        (Engine::Postgres, "x".repeat(63)),
        (Engine::Postgres, "sqlite_x".to_owned()),
        (Engine::Sqlite, long),
    ] {
        assert!(
            create_index(engine, &draft("main", &fine, &["a"])).is_ok(),
            "{fine}"
        );
    }
    // Postgres tells A from a, SQLite does not.
    let d = draft("main", "i", &["a", "A"]);
    assert!(create_index(Engine::Postgres, &d).is_ok());
    assert_eq!(
        problems(Engine::Sqlite, &d),
        [(DdlField::Column(1), K::Repeated)]
    );
    let spaced = create_index(Engine::Postgres, &draft("main", " i", &["a"])).unwrap();
    assert!(
        matches!(
            spaced.warnings.as_slice(),
            [DdlProblem {
                at: DdlField::Name,
                kind: K::OuterSpace,
                ..
            }]
        ),
        "{:?}",
        spaced.warnings
    );
    assert_eq!(K::NoName.to_string(), "Give the index a name");
}

#[tokio::test]
async fn an_index_reads_back_from_postgres() {
    let fx = pg_fixture("").await;
    fx.db
        .admin()
        .await
        .batch_execute("CREATE SCHEMA \"My App\"; CREATE TABLE \"My App\".t(a int, \"B b\" text)")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let mut d = draft("My App", "My Idx", &["a", "B b"]);
    d.columns[1].descending = true;
    d.unique = true;
    d.concurrently = true;
    let made = run(&mut s, &sql(Engine::Postgres, &d), Limits::default()).await;
    assert!(made[0].is_ok());
    let mut h = draft("My App", "h", &["a"]);
    h.method = Some(IndexMethod::Hash);
    let made = run(&mut s, &sql(Engine::Postgres, &h), Limits::default()).await;
    assert!(made[0].is_ok());

    let objects = s.relation_objects(&d.table).await.unwrap();
    let mut got: Vec<_> = objects
        .indexes()
        .iter()
        .map(|i| (i.name(), i.columns().join(","), i.unique(), i.method()))
        .collect();
    got.sort_unstable();
    assert_eq!(
        got,
        [
            ("My Idx", "a,B b".to_owned(), true, Some("btree")),
            ("h", "a".to_owned(), false, Some("hash")),
        ]
    );
    s.close().await.unwrap();
    let def = "SELECT pg_get_indexdef('\"My App\".\"My Idx\"'::regclass)";
    assert_eq!(
        fx.db.scalar(def).await.as_deref(),
        Some("CREATE UNIQUE INDEX \"My Idx\" ON \"My App\".t USING btree (a, \"B b\" DESC)")
    );
}

#[tokio::test]
async fn an_index_reads_back_from_sqlite() {
    let fx = sqlite_fixture("CREATE TABLE t(a INT, \"B b\" TEXT)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let mut d = draft("main", "My Idx", &["a", "B b"]);
    d.columns[1].descending = true;
    d.unique = true;
    let made = run(&mut s, &sql(Engine::Sqlite, &d), Limits::default()).await;
    assert!(made[0].is_ok());
    let objects = s.relation_objects(&d.table).await.unwrap();
    let i = &objects.indexes()[0];
    assert_eq!((i.name(), i.unique()), ("My Idx", true));
    assert_eq!(i.columns(), ["a", "B b"]);
    s.close().await.unwrap();
    let stored = fx.text("SELECT sql FROM sqlite_master WHERE name = 'My Idx'");
    assert!(stored.ends_with("ON t (a, `B b` DESC)"), "{stored}");
}

#[tokio::test]
async fn a_missing_sqlite_column_fails_and_an_odd_name_is_indexed() {
    // SQLite reads an unknown name in double quotes as text, and would index that constant.
    let fx = sqlite_fixture(
        "CREATE TABLE t(\"unit price\" INT, \"back`;tick\" INT, \"dou\"\"ble\" INT)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let missing = draft("main", "gone", &["net price"]);
    let ran = run(&mut s, &sql(Engine::Sqlite, &missing), Limits::default()).await;
    let why = ran.into_iter().next().unwrap().err().map(|e| e.to_string());
    assert!(
        why.as_deref().is_some_and(|w| w.contains("no such column")),
        "{why:?}"
    );
    let odd = draft("main", "odd", &["unit price", "back`;tick", "dou\"ble"]);
    let ran = run(&mut s, &sql(Engine::Sqlite, &odd), Limits::default()).await;
    assert!(ran.len() == 1 && ran[0].is_ok());
    s.close().await.unwrap();
    let indexed =
        "SELECT group_concat(cid || '=' || name) FROM pragma_index_xinfo('odd') WHERE key";
    assert_eq!(
        fx.text(indexed),
        "0=unit price,1=back`;tick,2=dou\"ble",
        "real columns, not expressions"
    );
}

#[test]
fn the_leading_keyword_says_whether_a_schema_may_change() {
    use dbento_core::ddl::may_change_schema as may;
    let sql = [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Libsql,
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Mysql,
    ];
    for e in sql {
        for s in [
            "CREATE TABLE t(x)",
            "  -- note\n/* x */ alter table t",
            "Drop index i",
        ] {
            assert!(may(e, s), "{e:?} {s}");
        }
        for s in [
            "SELECT 1",
            "INSERT INTO t VALUES ('CREATE')",
            "CREATED",
            "",
            "-- DROP",
        ] {
            assert!(!may(e, s), "{e:?} {s}");
        }
        assert_eq!(may(e, "RENAME TABLE a TO b"), e == Engine::Mysql, "{e:?}");
    }
    for e in [
        Engine::Surrealdb,
        Engine::Mongodb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
    ] {
        assert!(!may(e, "CREATE person SET name = 'a'"), "{e:?}");
    }
}

#[test]
fn problems_come_in_form_order() {
    use DdlProblemKind as K;
    let mut d = draft("app", "", &["a", ""]);
    d.columns[0].descending = true;
    d.unique = true;
    d.method = Some(IndexMethod::Spgist);
    assert_eq!(
        problems(Engine::Postgres, &d),
        [
            (DdlField::Name, K::NoName),
            (DdlField::Unique, K::OnlyBtreeUnique),
            (DdlField::Columns, K::OneColumn),
            (DdlField::Column(0), K::OnlyBtreeOrders),
            (DdlField::Column(1), K::Unpicked),
        ]
    );
}

#[test]
fn spgist_takes_one_column() {
    let mut d = draft("app", "i", &["a", "b"]);
    d.method = Some(IndexMethod::Spgist);
    assert_eq!(
        problems(Engine::Postgres, &d),
        [(DdlField::Columns, DdlProblemKind::OneColumn)]
    );
}

#[test]
fn a_trailing_space_alone_warns() {
    let made = create_index(Engine::Postgres, &draft("main", "i ", &["a"])).unwrap();
    let got: Vec<_> = made.warnings.into_iter().map(|p| (p.at, p.kind)).collect();
    assert_eq!(got, [(DdlField::Name, DdlProblemKind::OuterSpace)]);
}

#[test]
fn a_column_name_holding_nul_is_refused_at_its_row() {
    for e in [Engine::Postgres, Engine::Sqlite] {
        assert_eq!(
            problems(e, &draft("main", "i", &["a", "b\0c"])),
            [(DdlField::Column(1), DdlProblemKind::Nul)],
            "{e:?}"
        );
    }
}
