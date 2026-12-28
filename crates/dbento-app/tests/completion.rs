use dbento_app::catalog::{CatalogData, CatalogQuery, CatalogReply};
use dbento_app::completion::{CandidateKind, Completion, MAX_ITEMS, complete};
use dbento_app::redis_completion::{RedisArg, RedisDoc, signature};
use dbento_app::schema_tree::{CatalogTree, LoadRequest};
use dbento_core::{
    ColumnMeta, Engine, Relation, RelationKind, RelationList, RelationRef, SchemaInfo,
};

fn put(t: &mut CatalogTree, conn: &str, query: CatalogQuery, data: CatalogData) {
    let generation = t.generation();
    t.apply(
        conn,
        CatalogReply {
            generation,
            query,
            result: Ok(data),
        },
    );
}
fn col(name: &str, ty: &str) -> ColumnMeta {
    ColumnMeta::new(name, ty, true, None, None)
}
fn rels(items: &[(&str, RelationKind)]) -> CatalogData {
    let items = items.iter().map(|(n, k)| Relation::new(*n, *k)).collect();
    CatalogData::Relations(RelationList::new(items, false))
}
fn relations_of(schema: &str) -> CatalogQuery {
    CatalogQuery::Relations {
        schema: schema.into(),
    }
}
/// `lite`: schemas main and aux; main holds Album, Artist and the view "Recent Tracks".
fn lite() -> CatalogTree {
    let mut t = CatalogTree::new();
    let schemas = vec![SchemaInfo::new("main"), SchemaInfo::new("aux")];
    put(
        &mut t,
        "lite",
        CatalogQuery::Schemas,
        CatalogData::Schemas(schemas),
    );
    put(
        &mut t,
        "lite",
        relations_of("main"),
        rels(&[
            ("Album", RelationKind::Table),
            ("Artist", RelationKind::Table),
            ("Recent Tracks", RelationKind::View),
        ]),
    );
    put(
        &mut t,
        "lite",
        relations_of("aux"),
        rels(&[("Notes", RelationKind::Table)]),
    );
    let album = vec![
        col("AlbumId", "INTEGER"),
        col("Title", "NVARCHAR(160)"),
        col("ArtistId", "INTEGER"),
    ];
    put(
        &mut t,
        "lite",
        CatalogQuery::Columns {
            rel: RelationRef::new("main", "Album"),
        },
        CatalogData::Columns(album),
    );
    let artist = vec![col("ArtistId", "INTEGER"), col("Name", "TEXT")];
    put(
        &mut t,
        "lite",
        CatalogQuery::Columns {
            rel: RelationRef::new("main", "Artist"),
        },
        CatalogData::Columns(artist),
    );
    t
}
fn at_end(tree: &CatalogTree, sql: &str) -> Completion {
    complete(Engine::Sqlite, sql, sql.len(), tree, "lite", Some("main"))
}
fn labels(c: &Completion) -> Vec<&str> {
    c.items.iter().map(|i| i.label.as_str()).collect()
}

#[test]
fn a_where_prefix_offers_the_from_relations_columns() {
    let c = at_end(&lite(), "SELECT * FROM Album WHERE Ti");
    assert_eq!(labels(&c), ["Title"]);
    assert_eq!(
        (c.items[0].kind, c.items[0].detail.as_str()),
        (CandidateKind::Column, "NVARCHAR(160)")
    );
    assert_eq!(c.replace, 26..28);
}

#[test]
fn after_from_only_relations_and_schemas_are_offered() {
    let c = at_end(&lite(), "SELECT * FROM A");
    assert_eq!(labels(&c), ["Album", "Artist", "aux"]);
    let kinds: Vec<_> = c.items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        [
            CandidateKind::Relation,
            CandidateKind::Relation,
            CandidateKind::Schema
        ]
    );
    assert_eq!(
        (c.items[0].detail.as_str(), c.items[2].detail.as_str()),
        ("table", "schema")
    );
}

#[test]
fn keywords_follow_the_case_of_the_prefix() {
    assert_eq!(labels(&at_end(&lite(), "sel")), ["select"]);
    assert_eq!(labels(&at_end(&lite(), "SEL")), ["SELECT"]);
    assert_eq!(labels(&at_end(&lite(), "Sel")), ["SELECT"]);
    let c = at_end(&lite(), "sel");
    let i = &c.items[0];
    assert_eq!(
        (i.kind, i.insert.as_str(), i.detail.as_str()),
        (CandidateKind::Keyword, "select", "keyword")
    );
}

#[test]
fn columns_come_from_every_from_and_join_relation_once() {
    let sql = "SELECT A FROM Album JOIN Artist USING (ArtistId)";
    let c = complete(Engine::Sqlite, sql, 8, &lite(), "lite", Some("main"));
    let l = labels(&c);
    assert_eq!(&l[..5], ["AlbumId", "ArtistId", "Album", "Artist", "aux"]);
    assert_eq!(l.iter().filter(|x| **x == "ArtistId").count(), 1);
    assert!(
        l[5..]
            .iter()
            .all(|k| k.chars().all(|ch| ch.is_ascii_uppercase())),
        "then keywords: {l:?}"
    );
    assert_eq!(c.replace, 7..8);
}

#[test]
fn a_schema_qualifier_lists_its_relations() {
    let c = at_end(&lite(), "SELECT * FROM aux.");
    assert_eq!(labels(&c), ["Notes"]);
    assert_eq!(c.replace, 18..18);
    assert_eq!(labels(&at_end(&lite(), "SELECT * FROM AUX.n")), ["Notes"]);
}

#[test]
fn a_relation_qualifier_lists_its_columns() {
    let c = complete(
        Engine::Sqlite,
        "SELECT Album. FROM Album",
        13,
        &lite(),
        "lite",
        Some("main"),
    );
    assert_eq!(labels(&c), ["AlbumId", "ArtistId", "Title"]);
}

#[test]
fn unloaded_levels_are_wanted_while_known_items_return() {
    let c = at_end(&CatalogTree::new(), "SELECT * FROM Album WHERE Al");
    assert_eq!(labels(&c), ["ALL", "ALTER"]);
    assert!(c.wants.contains(&CatalogQuery::Schemas), "{:?}", c.wants);
    assert!(c.wants.contains(&relations_of("main")), "{:?}", c.wants);
    let mut t = CatalogTree::new();
    put(
        &mut t,
        "lite",
        relations_of("main"),
        rels(&[("Album", RelationKind::Table)]),
    );
    let c = at_end(&t, "SELECT * FROM album WHERE Al");
    let album = CatalogQuery::Columns {
        rel: RelationRef::new("main", "Album"),
    };
    assert!(c.wants.contains(&album), "{:?}", c.wants);
}

#[test]
fn postgres_defaults_to_public_and_matches_names_without_case() {
    let mut t = CatalogTree::new();
    put(
        &mut t,
        "pg",
        relations_of("public"),
        rels(&[("album", RelationKind::Table)]),
    );
    let sql = "SELECT * FROM Album WHERE ti";
    let columns = CatalogQuery::Columns {
        rel: RelationRef::new("public", "album"),
    };
    let c = complete(Engine::Postgres, sql, sql.len(), &t, "pg", Some("public"));
    assert!(c.wants.contains(&columns), "{:?}", c.wants);
    put(
        &mut t,
        "pg",
        columns,
        CatalogData::Columns(vec![col("title", "text")]),
    );
    let c = complete(Engine::Postgres, sql, sql.len(), &t, "pg", Some("public"));
    assert_eq!(labels(&c), ["title"]);
}

#[test]
fn nothing_completes_inside_strings_comments_or_quoted_names() {
    for (engine, sql) in [
        (Engine::Sqlite, "SELECT 'Al"),
        (Engine::Sqlite, "SELECT 1 -- Al"),
        (Engine::Sqlite, "SELECT \"Al"),
        (Engine::Sqlite, "/* Al"),
        (Engine::Postgres, "SELECT $$Al"),
    ] {
        let default = Some(if engine == Engine::Postgres {
            "public"
        } else {
            "main"
        });
        let c = complete(engine, sql, sql.len(), &lite(), "lite", default);
        assert!(c.items.is_empty(), "{sql}: {:?}", labels(&c));
    }
    assert!(
        at_end(&lite(), "SELECT 1 ").items.is_empty(),
        "no prefix opens nothing"
    );
    assert!(
        at_end(&lite(), "SELECT 1").items.is_empty(),
        "a number is no prefix"
    );
}

#[test]
fn only_the_current_statement_names_relations() {
    let sql = "SELECT Na FROM Album; SELECT 1 FROM Artist";
    assert!(
        complete(Engine::Sqlite, sql, 9, &lite(), "lite", Some("main"))
            .items
            .is_empty()
    );
    let sql = "SELECT 1 FROM Album; SELECT Na FROM Artist";
    let at = sql.find("Na").unwrap() + 2;
    assert_eq!(
        labels(&complete(
            Engine::Sqlite,
            sql,
            at,
            &lite(),
            "lite",
            Some("main")
        )),
        ["Name"]
    );
}

#[test]
fn names_that_need_quotes_insert_quoted() {
    let c = at_end(&lite(), "SELECT * FROM Re");
    assert_eq!(labels(&c), ["Recent Tracks"]);
    assert_eq!(
        (c.items[0].insert.as_str(), c.items[0].detail.as_str()),
        ("\"Recent Tracks\"", "view")
    );
    assert_eq!(
        at_end(&lite(), "SELECT * FROM Alb").items[0].insert,
        "Album"
    );
}

#[test]
fn at_most_max_items_return() {
    let mut t = CatalogTree::new();
    let items = (0..150)
        .map(|i| Relation::new(format!("t{i:03}"), RelationKind::Table))
        .collect();
    put(
        &mut t,
        "lite",
        relations_of("main"),
        CatalogData::Relations(RelationList::new(items, false)),
    );
    let c = at_end(&t, "SELECT * FROM t");
    assert_eq!(
        (c.items.len(), c.items[0].label.as_str()),
        (MAX_ITEMS, "t000")
    );
}

#[test]
fn ensure_loads_a_level_once_without_expanding_it() {
    let mut t = CatalogTree::new();
    let want = LoadRequest {
        conn: "lite".into(),
        generation: 0,
        query: CatalogQuery::Schemas,
    };
    assert_eq!(t.ensure("lite", &CatalogQuery::Schemas), Some(want));
    assert_eq!(
        t.ensure("lite", &CatalogQuery::Schemas),
        None,
        "already loading"
    );
    assert!(t.rows("lite", 0, "").is_empty(), "nothing expanded");
    let failed = CatalogReply {
        generation: 0,
        query: CatalogQuery::Schemas,
        result: Err("down".into()),
    };
    t.apply("lite", failed);
    assert_eq!(
        t.ensure("lite", &CatalogQuery::Schemas),
        None,
        "Retry or Refresh reloads a failure"
    );
    t.refresh();
    assert_eq!(
        t.ensure("lite", &CatalogQuery::Schemas)
            .map(|r| r.generation),
        Some(1)
    );
}

/// `shop`: Postgres schema public with orders(id, status) and customers(id, name).
fn shop() -> CatalogTree {
    let mut t = CatalogTree::new();
    put(
        &mut t,
        "pg",
        CatalogQuery::Schemas,
        CatalogData::Schemas(vec![SchemaInfo::new("public")]),
    );
    put(
        &mut t,
        "pg",
        relations_of("public"),
        rels(&[
            ("orders", RelationKind::Table),
            ("customers", RelationKind::Table),
        ]),
    );
    for (rel, cols) in [
        ("orders", vec![col("id", "int4"), col("status", "text")]),
        ("customers", vec![col("id", "int4"), col("name", "text")]),
    ] {
        put(
            &mut t,
            "pg",
            CatalogQuery::Columns {
                rel: RelationRef::new("public", rel),
            },
            CatalogData::Columns(cols),
        );
    }
    t
}
fn pg_at(sql: &str, caret: &str) -> Vec<String> {
    let off = sql.find(caret).expect("caret marker") + caret.len();
    let c = complete(Engine::Postgres, sql, off, &shop(), "pg", Some("public"));
    c.items.into_iter().map(|i| i.label).collect()
}

#[test]
fn an_alias_qualifies_completion_to_its_tables_columns() {
    let sql = "SELECT * FROM orders o WHERE o.st";
    assert_eq!(pg_at(sql, "o.st"), ["status"]);
    let sql = "SELECT * FROM orders AS o WHERE o.st";
    assert_eq!(pg_at(sql, "o.st"), ["status"]);
    let sql = "SELECT * FROM customers c JOIN orders AS o ON o.id = c.id WHERE o.";
    assert_eq!(pg_at(sql, "WHERE o."), ["id", "status"]);
}

#[test]
fn an_alias_of_a_schema_qualified_table_resolves() {
    let sql = "SELECT * FROM public.orders o WHERE o.st";
    assert_eq!(pg_at(sql, "o.st"), ["status"]);
}

#[test]
fn several_aliases_complete_the_one_named() {
    let sql = "SELECT c.n, o.s FROM orders o, customers c";
    assert_eq!(pg_at(sql, "c.n"), ["name"]);
    assert_eq!(pg_at(sql, "o.s"), ["status"]);
    let sql = "SELECT c. FROM orders o JOIN customers AS c ON true";
    assert_eq!(pg_at(sql, "c."), ["id", "name"]);
}

#[test]
fn an_alias_declared_later_in_the_text_resolves() {
    let sql = "SELECT o. FROM orders o";
    assert_eq!(pg_at(sql, "o."), ["id", "status"]);
}

#[test]
fn a_table_name_qualifier_still_completes_beside_aliases() {
    let sql = "SELECT orders.st FROM orders JOIN customers c ON true";
    assert_eq!(pg_at(sql, "orders.st"), ["status"]);
}

#[test]
fn a_quoted_alias_resolves() {
    let sql = r#"SELECT "O".st FROM orders "O""#;
    assert_eq!(pg_at(sql, r#""O".st"#), ["status"]);
    let sql = r#"SELECT "my o".st FROM orders AS "my o""#;
    assert_eq!(pg_at(sql, r#""my o".st"#), ["status"]);
}

#[test]
fn an_alias_does_not_disturb_keyword_or_table_completion() {
    let sql = "SELECT * FROM orders o WH";
    assert_eq!(pg_at(sql, "o WH"), ["WHEN", "WHERE"]);
    let sql = "SELECT * FROM orders o JOIN cu";
    assert_eq!(pg_at(sql, "JOIN cu"), ["customers"]);
    let sql = "SELECT * FROM orders o WHERE st";
    assert_eq!(pg_at(sql, "WHERE st"), ["status"]);
}

/// `my`: schemas shop and other; shop holds orders and customers.
fn shop_my() -> CatalogTree {
    let mut t = CatalogTree::new();
    let schemas = vec![SchemaInfo::new("shop"), SchemaInfo::new("other")];
    put(
        &mut t,
        "my",
        CatalogQuery::Schemas,
        CatalogData::Schemas(schemas),
    );
    put(
        &mut t,
        "my",
        relations_of("shop"),
        rels(&[
            ("orders", RelationKind::Table),
            ("customers", RelationKind::Table),
        ]),
    );
    t
}
fn my(sql: &str, default: Option<&str>) -> Vec<String> {
    let c = complete(Engine::Mysql, sql, sql.len(), &shop_my(), "my", default);
    labels(&c).into_iter().map(str::to_owned).collect()
}
fn offers(got: &[String], label: &str) -> bool {
    got.iter().any(|l| l == label)
}

#[test]
fn mysql_completes_unqualified_names_from_the_connections_database() {
    assert!(offers(&my("SELECT * FROM ord", Some("shop")), "orders"));
    let none = my("SELECT * FROM ord", None);
    assert!(!offers(&none, "orders"), "{none:?}");
    // Without a database there is no default schema to load relations from.
    let sql = "SELECT * FROM ord";
    let c = complete(Engine::Mysql, sql, sql.len(), &shop_my(), "my", None);
    assert!(c.wants.is_empty(), "{:?}", c.wants);
    assert!(offers(&my("SELECT * FROM sh", None), "shop"));
    assert!(offers(&my("SELECT * FROM `shop`.ord", None), "orders"));
}

#[test]
fn mysql_comments_and_strings_lex_as_the_server_reads_them() {
    let shop = Some("shop");
    for inside in [
        "SELECT 1 # FROM ord",
        "SELECT 1 -- FROM ord",
        "SELECT 1 --\tFROM ord",
    ] {
        assert!(my(inside, shop).is_empty(), "{inside}");
    }
    for after in [
        "SELECT 2 --FROM ord",
        "SELECT 'it\\'s' FROM ord",
        "SELECT \"a\\\"b\" FROM ord",
        "/* a /* b */ SELECT * FROM ord",
        "SELECT a[ FROM ord",
    ] {
        assert!(
            offers(&my(after, shop), "orders"),
            "{after}: {:?}",
            my(after, shop)
        );
    }
}

/// `duck`: schema main holding Album, as DuckDB's catalog lists it.
fn duck_tree() -> CatalogTree {
    let mut t = CatalogTree::new();
    put(
        &mut t,
        "duck",
        CatalogQuery::Schemas,
        CatalogData::Schemas(vec![SchemaInfo::new("main")]),
    );
    put(
        &mut t,
        "duck",
        relations_of("main"),
        rels(&[("Album", RelationKind::Table)]),
    );
    t
}
fn duck(sql: &str) -> Vec<String> {
    let c = complete(
        Engine::Duckdb,
        sql,
        sql.len(),
        &duck_tree(),
        "duck",
        Some("main"),
    );
    labels(&c).into_iter().map(str::to_owned).collect()
}

#[test]
fn completion_works_behind_an_escape_string_and_stays_out_of_one() {
    assert_eq!(duck(r"SELECT E'it\'s' FROM Al"), ["Album"]);
    assert_eq!(duck(r"SELECT E'it\' FROM Al"), [""; 0]);
}

#[test]
fn duckdb_reads_strings_and_comments_as_postgres_does() {
    for inside in [
        "SELECT 'Al",
        "SELECT 1 -- Al",
        "SELECT \"Al",
        "SELECT $$Al",
        "SELECT $q$ x $q$ || $q$Al",
        "/* a /* b */ Al",
    ] {
        let got = duck(inside);
        assert!(got.is_empty(), "{inside}: {got:?}");
    }
    // A bracket opens a DuckDB list, not a quoted name, so the word after it completes.
    let after_bracket = duck("SELECT [Tr");
    assert!(offers(&after_bracket, "TRUE"), "{after_bracket:?}");
    assert!(offers(&duck("SELECT * FROM Al"), "Album"));
}

/// `ms`: schemas dbo and sales; dbo holds orders (id, status) and "Order Lines".
fn ms_tree() -> CatalogTree {
    let mut t = CatalogTree::new();
    let schemas = vec![SchemaInfo::new("dbo"), SchemaInfo::new("sales")];
    put(
        &mut t,
        "ms",
        CatalogQuery::Schemas,
        CatalogData::Schemas(schemas),
    );
    put(
        &mut t,
        "ms",
        relations_of("dbo"),
        rels(&[
            ("orders", RelationKind::Table),
            ("Order Lines", RelationKind::Table),
        ]),
    );
    put(
        &mut t,
        "ms",
        CatalogQuery::Columns {
            rel: RelationRef::new("dbo", "orders"),
        },
        CatalogData::Columns(vec![col("id", "int"), col("status", "nvarchar(20)")]),
    );
    t
}
fn ms(sql: &str) -> Vec<String> {
    let c = complete(Engine::Mssql, sql, sql.len(), &ms_tree(), "ms", Some("dbo"));
    labels(&c).into_iter().map(str::to_owned).collect()
}

fn ms_at(sql: &str, caret: &str) -> Vec<String> {
    let off = sql.find(caret).expect("caret marker") + caret.len();
    let c = complete(Engine::Mssql, sql, off, &ms_tree(), "ms", Some("dbo"));
    c.items.into_iter().map(|i| i.label).collect()
}

#[test]
fn sql_server_strings_names_and_comments_lex_as_the_server_reads_them() {
    for inside in [
        "SELECT 'it''s or",
        "SELECT N'Al",
        "SELECT N'a''b",
        "SELECT [Al",
        "SELECT [x]] FROM ord",
        "SELECT \"Al",
        "SELECT 1 -- Al",
        "/* a /* b */ Al",
    ] {
        let got = ms(inside);
        assert!(got.is_empty(), "{inside}: {got:?}");
    }
    for after in [
        "SELECT [a]]b] FROM ord",
        "SELECT N'it''s' FROM ord",
        "SELECT \"x\"\"y\" FROM ord",
        "/* a /* b */ c */ SELECT * FROM ord",
        "SELECT 1 -- c\rSELECT * FROM ord",
        "SELECT `a FROM ord",
        "SELECT * FROM [dbo].ord",
    ] {
        let got = ms(after);
        assert!(offers(&got, "orders"), "{after}: {got:?}");
    }
}

#[test]
fn sql_server_variables_and_temp_tables_are_words_not_catalog_prefixes() {
    for sql in ["SELECT @o", "SELECT * FROM #o", "SELECT * FROM ##o"] {
        let got = ms(sql);
        assert!(got.is_empty(), "{sql}: {got:?}");
    }
}

#[test]
fn a_bracketed_alias_with_an_escaped_bracket_resolves() {
    assert_eq!(
        ms_at("SELECT [o]]x].st FROM dbo.orders AS [o]]x]", "].st"),
        ["status"]
    );
    assert_eq!(
        ms_at("SELECT o.st FROM [dbo].[orders] o", "o.st"),
        ["status"]
    );
}

#[test]
fn sql_server_inserts_names_in_brackets() {
    let sql = "SELECT * FROM Ord";
    let c = complete(Engine::Mssql, sql, sql.len(), &ms_tree(), "ms", Some("dbo"));
    let got: Vec<(&str, &str)> = c
        .items
        .iter()
        .map(|i| (i.label.as_str(), i.insert.as_str()))
        .collect();
    assert_eq!(
        got,
        [("Order Lines", "[Order Lines]"), ("orders", "[orders]")]
    );
}

/// `sr`: database app holds orders (id, status) and "Order Lines".
fn sr_tree() -> CatalogTree {
    let mut t = CatalogTree::new();
    put(
        &mut t,
        "sr",
        CatalogQuery::Schemas,
        CatalogData::Schemas(vec![SchemaInfo::new("app")]),
    );
    put(
        &mut t,
        "sr",
        relations_of("app"),
        rels(&[
            ("orders", RelationKind::Table),
            ("Order Lines", RelationKind::Table),
        ]),
    );
    put(
        &mut t,
        "sr",
        CatalogQuery::Columns {
            rel: RelationRef::new("app", "orders"),
        },
        CatalogData::Columns(vec![col("id", "record"), col("status", "string")]),
    );
    t
}
fn sr(sql: &str) -> Vec<String> {
    let c = complete(
        Engine::Surrealdb,
        sql,
        sql.len(),
        &sr_tree(),
        "sr",
        Some("app"),
    );
    labels(&c).into_iter().map(str::to_owned).collect()
}

#[test]
fn surrealql_strings_names_and_comments_lex_as_the_server_reads_them() {
    for inside in [
        "SELECT 'it\\'s or",
        "SELECT \"Al",
        "SELECT \"a\\\"b",
        "SELECT r'Al",
        "SELECT d'2024",
        "SELECT `Al",
        "SELECT ⟨Al",
        "SELECT 1 -- Al",
        "SELECT 1 // Al",
        "SELECT 1 # Al",
    ] {
        let got = sr(inside);
        assert!(got.is_empty(), "{inside}: {got:?}");
    }
    for after in [
        "SELECT * FROM ord",
        "SELECT 'it\\'s' FROM ord",
        "SELECT \"x\\\"y\" FROM ord",
        "SELECT r\"x\" FROM ord",
        "SELECT `a\\`b` FROM ord",
        "SELECT ⟨a`b⟩ FROM ord",
        "/* a /* b */ SELECT * FROM ord",
        "SELECT * // c\nFROM ord",
        "SELECT * # c\rFROM ord",
        "SELECT [1, 2] FROM ord",
    ] {
        let got = sr(after);
        assert!(offers(&got, "orders"), "{after}: {got:?}");
    }
}

#[test]
fn surrealql_offers_its_own_keywords_and_function_paths() {
    assert_eq!(sr("SELECT string::lo"), ["string::lowercase"]);
    assert_eq!(
        sr("SELECT math::m"),
        ["math::max", "math::mean", "math::min"]
    );
    assert!(offers(&sr("UPS"), "UPSERT"));
    assert!(offers(&sr("rel"), "relate"));
    assert!(sr("ANALY").is_empty(), "SQL-only keywords stay out");
    assert!(
        sr("SELECT * FROM $or").is_empty(),
        "a parameter is no catalog name"
    );
    let pg = complete(Engine::Postgres, "UPS", 3, &sr_tree(), "sr", Some("app"));
    assert!(labels(&pg).is_empty(), "SQL engines keep the SQL list");
}

#[test]
fn surrealql_inserts_names_in_backticks() {
    let sql = "SELECT * FROM Ord";
    let c = complete(
        Engine::Surrealdb,
        sql,
        sql.len(),
        &sr_tree(),
        "sr",
        Some("app"),
    );
    let got: Vec<(&str, &str)> = c
        .items
        .iter()
        .map(|i| (i.label.as_str(), i.insert.as_str()))
        .collect();
    assert_eq!(
        got,
        [("Order Lines", "`Order Lines`"), ("orders", "`orders`")]
    );
    let sql = "SELECT orders.st FROM orders";
    let c = complete(Engine::Surrealdb, sql, 16, &sr_tree(), "sr", Some("app"));
    assert_eq!(labels(&c), ["status"]);
}

/// `mg`: database app holds orders, "order lines" and the view recent; logs holds events.
fn mg_tree() -> CatalogTree {
    let mut t = CatalogTree::new();
    let dbs = vec![SchemaInfo::new("app"), SchemaInfo::new("logs")];
    put(
        &mut t,
        "mg",
        CatalogQuery::Schemas,
        CatalogData::Schemas(dbs),
    );
    put(
        &mut t,
        "mg",
        relations_of("app"),
        rels(&[
            ("orders", RelationKind::Table),
            ("order lines", RelationKind::Table),
            ("recent", RelationKind::View),
        ]),
    );
    put(
        &mut t,
        "mg",
        relations_of("logs"),
        rels(&[("events", RelationKind::Table)]),
    );
    t
}
fn mg_at(text: &str, tree: &CatalogTree) -> Completion {
    complete(Engine::Mongodb, text, text.len(), tree, "mg", Some("app"))
}
fn mg(text: &str) -> Vec<String> {
    let mut got: Vec<String> = labels(&mg_at(text, &mg_tree()))
        .into_iter()
        .map(str::to_owned)
        .collect();
    got.sort();
    got
}

#[test]
fn a_collection_is_labelled_a_collection_and_a_view_a_view() {
    let c = mg_at("db.", &mg_tree());
    let mut got: Vec<(&str, &str)> = (c.items.iter())
        .filter(|i| i.kind == CandidateKind::Relation)
        .map(|i| (i.label.as_str(), i.detail.as_str()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("order lines", "collection"),
            ("orders", "collection"),
            ("recent", "view")
        ]
    );
}

#[test]
fn db_dot_offers_the_collections_and_the_database_methods() {
    assert_eq!(mg("db.ord"), ["order lines", "orders"]);
    let all = mg("db.");
    for want in [
        "orders",
        "order lines",
        "recent",
        "getCollection",
        "getSiblingDB",
        "getCollectionNames",
        "createCollection",
        "dropDatabase",
        "stats",
        "runCommand",
    ] {
        assert!(offers(&all, want), "{want}: {all:?}");
    }
    assert!(!offers(&all, "find"), "{all:?}");
    assert_eq!(mg("db.getSiblingDB(\"logs\").ev"), ["events"]);
    let c = mg_at("db.ord", &mg_tree());
    let inserts: Vec<(&str, &str)> = c
        .items
        .iter()
        .map(|i| (i.label.as_str(), i.insert.as_str()))
        .collect();
    assert!(inserts.contains(&("orders", "orders")), "{inserts:?}");
    assert!(
        inserts.contains(&("order lines", "getCollection(\"order lines\")")),
        "{inserts:?}"
    );
    assert_eq!(c.replace, 3..6);
}

#[test]
fn a_collection_named_like_a_database_method_inserts_through_get_collection() {
    let mut t = mg_tree();
    put(
        &mut t,
        "mg",
        relations_of("app"),
        rels(&[
            ("stats", RelationKind::Table),
            ("version", RelationKind::Table),
        ]),
    );
    let c = mg_at("db.st", &t);
    let relation = c
        .items
        .iter()
        .find(|i| i.label == "stats" && i.kind == CandidateKind::Relation)
        .expect("the stats collection is offered");
    assert_eq!(relation.insert, "getCollection(\"stats\")");
    let c = mg_at("db.ver", &t);
    let relation = c
        .items
        .iter()
        .find(|i| i.label == "version" && i.kind == CandidateKind::Relation)
        .expect("the version collection is offered");
    assert_eq!(relation.insert, "getCollection(\"version\")");
}

#[test]
fn an_unloaded_database_asks_for_its_collections() {
    let c = mg_at("db.", &CatalogTree::new());
    assert!(c.wants.contains(&relations_of("app")), "{:?}", c.wants);
}

#[test]
fn a_collection_offers_its_methods_and_a_find_its_cursor_methods() {
    for text in [
        "db.orders.",
        "db[\"order lines\"].",
        "db.getCollection('order lines').",
        "db.getSiblingDB(\"logs\").events.",
    ] {
        let got = mg(text);
        for want in [
            "find",
            "findOne",
            "aggregate",
            "insertMany",
            "updateMany",
            "deleteMany",
            "findOneAndUpdate",
            "createIndex",
            "drop",
        ] {
            assert!(offers(&got, want), "{text} {want}: {got:?}");
        }
        assert!(
            !offers(&got, "orders") && !offers(&got, "sort"),
            "{text}: {got:?}"
        );
    }
    assert_eq!(mg("db.orders.count"), ["countDocuments"]);
    assert_eq!(mg("db.orders.find({}).so"), ["sort"]);
    assert_eq!(mg("db.orders.find({a: 1})\n  .limit(5).sk"), ["skip"]);
    assert!(mg("db.orders.insertOne({}).").is_empty());
}

#[test]
fn a_dollar_word_offers_operators_and_stages() {
    assert_eq!(mg("db.orders.find({qty: {$gt"), ["$gt", "$gte"]);
    assert!(offers(&mg("db.orders.aggregate([{$mat"), "$match"));
    let set = mg("db.orders.updateMany({}, {$se");
    assert!(
        offers(&set, "$set") && offers(&set, "$setOnInsert"),
        "{set:?}"
    );
    assert_eq!(mg_at("db.orders.find({$o", &mg_tree()).replace, 16..18);
}

#[test]
fn a_bare_word_offers_helpers_in_arguments_and_db_or_use_at_the_start() {
    assert_eq!(mg("db.orders.find({_id: Obj"), ["ObjectId"]);
    assert_eq!(mg("db.orders.find({at: {$gt: ISO"), ["ISODate"]);
    assert_eq!(mg("db.orders.insertOne({n: NumberL"), ["NumberLong"]);
    assert_eq!(mg("d"), ["db"]);
    assert_eq!(mg("us"), ["use"]);
    assert_eq!(mg("use lo"), ["logs"]);
}

#[test]
fn strings_comments_and_regexes_complete_nothing() {
    for inside in [
        "db.orders.find({s: \"db.",
        "db.orders.find({s: 'it\\'s $g",
        "db.orders.find({s: \"a\\\"b $g",
        "// db.",
        "/* db.",
        "db.orders.find({s: /db.",
    ] {
        let got = mg(inside);
        assert!(got.is_empty(), "{inside}: {got:?}");
    }
    for after in [
        "db.orders.find({s: \"x\"}).so",
        "// note\ndb.orders.find().so",
        "db.orders.find({s: /a\\/b/i}).so",
        "/* c */ db.orders.find().so",
    ] {
        assert_eq!(mg(after), ["sort"], "{after}");
    }
}

fn arg(name: &str, token: Option<&str>, optional: bool, multiple: bool) -> RedisArg {
    RedisArg {
        name: name.into(),
        token: token.map(Into::into),
        optional,
        multiple,
    }
}
fn rdoc(name: &str, args: Vec<RedisArg>, subcommands: Vec<RedisDoc>) -> RedisDoc {
    RedisDoc {
        name: name.into(),
        summary: format!("{name} summary"),
        args,
        subcommands,
    }
}
/// `rd`'s COMMAND DOCS: get, hget, hgetall, del, set with four tokens, config get and set.
fn rd_tree() -> CatalogTree {
    let key = || arg("key", None, false, false);
    let docs = vec![
        rdoc("get", vec![key()], vec![]),
        rdoc(
            "hget",
            vec![key(), arg("field", None, false, false)],
            vec![],
        ),
        rdoc("hgetall", vec![key()], vec![]),
        rdoc("del", vec![arg("key", None, false, true)], vec![]),
        rdoc(
            "set",
            vec![
                key(),
                arg("value", None, false, false),
                arg("nx", Some("NX"), true, false),
                arg("xx", Some("XX"), true, false),
                arg("seconds", Some("EX"), true, false),
                arg("get", Some("GET"), true, false),
            ],
            vec![],
        ),
        rdoc(
            "config",
            vec![],
            vec![
                rdoc(
                    "config|get",
                    vec![arg("parameter", None, false, true)],
                    vec![],
                ),
                rdoc(
                    "config|set",
                    vec![
                        arg("parameter", None, false, false),
                        arg("value", None, false, false),
                    ],
                    vec![],
                ),
            ],
        ),
    ];
    let mut t = CatalogTree::new();
    put(
        &mut t,
        "rd",
        CatalogQuery::CommandDocs,
        CatalogData::CommandDocs(docs.into()),
    );
    t
}
fn rd_at(text: &str, tree: &CatalogTree) -> Completion {
    complete(Engine::Redis, text, text.len(), tree, "rd", None)
}
fn rd(text: &str) -> Vec<String> {
    let mut got: Vec<String> = labels(&rd_at(text, &rd_tree()))
        .into_iter()
        .map(str::to_owned)
        .collect();
    got.sort();
    got
}

#[test]
fn the_first_word_offers_commands_with_their_signature() {
    assert_eq!(rd("hg"), ["HGET", "HGETALL"]);
    assert_eq!(rd("HGETA"), ["HGETALL"]);
    let c = rd_at("GET a\nhg", &rd_tree());
    assert_eq!(c.replace, 6..8);
    let hget = c.items.iter().find(|i| i.label == "HGET").unwrap();
    assert_eq!(
        (hget.insert.as_str(), hget.kind, hget.detail.as_str()),
        ("HGET", CandidateKind::Keyword, "HGET key field")
    );
    assert!(offers(&rd("c"), "CONFIG"));
    assert!(
        !rd("c").iter().any(|l| l.contains('|')),
        "subcommands are not commands"
    );
}

#[test]
fn signatures_bracket_options_and_repeat_multiples() {
    let t = rd_tree();
    let docs = t.command_docs("rd").unwrap();
    let find = |n: &str| docs.iter().find(|d| d.name == n).unwrap();
    assert_eq!(
        signature(find("set")),
        "SET key value [NX] [XX] [EX seconds] [GET]"
    );
    assert_eq!(signature(find("del")), "DEL key [key ...]");
    assert_eq!(
        signature(&find("config").subcommands[0]),
        "CONFIG GET parameter [parameter ...]"
    );
}

#[test]
fn the_second_word_offers_subcommands_and_later_words_argument_tokens() {
    assert_eq!(rd("CONFIG g"), ["GET"]);
    assert_eq!(rd("config "), ["GET", "SET"]);
    assert_eq!(rd("SET k v e"), ["EX"]);
    assert_eq!(rd("SET k v "), ["EX", "GET", "NX", "XX"]);
    let c = rd_at("set k v n", &rd_tree());
    assert_eq!(
        (c.replace.clone(), c.items[0].insert.as_str()),
        (8..9, "NX")
    );
    assert!(rd("GET k ").is_empty(), "GET takes no tokens");
}

#[test]
fn comments_quotes_and_unknown_commands_complete_nothing() {
    assert!(rd("# hg").is_empty());
    assert!(rd("GET \"hg").is_empty());
    assert!(rd("GET 'a b").is_empty());
    assert!(rd("NOPE x").is_empty());
    assert!(rd("").is_empty());
}

#[test]
fn completion_asks_for_command_docs_while_they_are_missing() {
    let c = complete(Engine::Redis, "hg", 2, &CatalogTree::new(), "rd", None);
    assert!(c.items.is_empty());
    assert_eq!(c.wants, [CatalogQuery::CommandDocs]);
    assert!(rd_at("hg", &rd_tree()).wants.is_empty());
}

#[test]
fn a_connection_refresh_drops_only_its_command_docs() {
    let mut t = rd_tree();
    put(
        &mut t,
        "other",
        CatalogQuery::CommandDocs,
        CatalogData::CommandDocs(Vec::new().into()),
    );
    t.refresh_connection("rd");
    assert!(t.command_docs("rd").is_none());
    assert!(
        t.command_docs("other").is_some(),
        "other connections keep theirs"
    );
    assert_eq!(rd_at("hg", &t).wants, [CatalogQuery::CommandDocs]);
}
