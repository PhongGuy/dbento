use super::{WriteQuestion, write_question};
use crate::Engine;
use crate::classify::pg_classification;
use crate::session::{Classification, Writes};

fn pg(sql: &str) -> Option<WriteQuestion> {
    write_question(
        Engine::Postgres,
        sql,
        &pg_classification(sql).classification,
    )
}

fn literal(writes: Writes) -> Classification {
    Classification {
        writes,
        unguarded: Vec::new(),
        transaction_control: false,
        categories: Vec::new(),
        implicit_commit: false,
    }
}

/// The label for `src` with its real Mongo classification.
#[cfg(feature = "mongodb")]
fn mongo(src: &str) -> Option<String> {
    let mut all = crate::mongo::parse::parse_script(src);
    let s = all
        .remove(0)
        .unwrap_or_else(|e| panic!("{src}: {}", e.message));
    let c = crate::mongo::classify::mongo_classification(&s.op);
    write_question(Engine::Mongodb, src, &c).map(|q| q.label)
}

fn partiql(text: &str) -> Option<WriteQuestion> {
    let mut all = crate::dynamo::statement::parse_script(text);
    let c = crate::dynamo::classify::partiql_classification(&all.remove(0).unwrap());
    write_question(Engine::Dynamodb, text, &c)
}

#[test]
fn postgres_reads_ask_nothing_and_writes_name_their_keyword() {
    assert_eq!(pg("SELECT 1"), None);
    assert_eq!(
        pg("update t set x = 1 where id = 2"),
        Some(WriteQuestion::new("UPDATE", false))
    );
    assert_eq!(
        pg("-- why\n/* c */ DELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
}

#[test]
fn a_delete_inside_a_cte_asks_as_a_statement() {
    assert_eq!(
        pg("WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone"),
        Some(WriteQuestion::new("statement", false))
    );
}

#[test]
fn an_unparseable_statement_asks_as_unreadable() {
    assert!(pg("UPDAT t SET x = 1").unwrap().unreadable);
}

#[cfg(feature = "mongodb")]
#[test]
fn mongo_names_the_method_its_parser_finds() {
    assert_eq!(
        mongo("db.users.insertOne({name: 'a'})").as_deref(),
        Some("insertOne")
    );
    // A parenthesis inside a string and a trailing comment do not move the label.
    assert_eq!(
        mongo("db.t.insertOne({a: 'x(y'}); // note").as_deref(),
        Some("insertOne")
    );
    assert_eq!(
        mongo("db.getCollection('a').b.deleteOne({x: 1})").as_deref(),
        Some("deleteOne")
    );
    assert_eq!(
        mongo("db.getSiblingDB('admin').runCommand({drop: 't'})").as_deref(),
        Some("runCommand")
    );
    assert_eq!(mongo("db.users.find({name: 'a'})"), None);
}

#[cfg(feature = "mongodb")]
#[test]
fn a_mongo_modifier_chain_labels_its_method_not_the_last_call() {
    // Only `find` takes modifiers and it reads, so the classification is forced to Yes to
    // see the label the chain would get.
    let src = "db.t.find({a: 'x(y'}).sort({a: 1}).limit(1)";
    assert_eq!(
        write_question(Engine::Mongodb, src, &literal(Writes::Yes)),
        Some(WriteQuestion::new("find", false))
    );
}

#[test]
fn an_unparseable_mongo_statement_asks_as_unreadable() {
    assert_eq!(
        write_question(
            Engine::Mongodb,
            "db.t.insertOne(",
            &literal(Writes::Unknown)
        ),
        Some(WriteQuestion::new("statement", true))
    );
}

#[test]
fn redis_names_the_command_and_unknown_commands_ask() {
    assert_eq!(
        write_question(Engine::Redis, "  set k v", &literal(Writes::Yes)),
        Some(WriteQuestion::new("SET", false))
    );
    assert!(
        write_question(Engine::Redis, "frob k", &literal(Writes::Unknown))
            .unwrap()
            .unreadable
    );
    assert_eq!(
        write_question(Engine::Redis, "get k", &literal(Writes::No)),
        None
    );
}

#[test]
fn partiql_writes_ask_and_selects_do_not() {
    assert_eq!(
        partiql("INSERT INTO t VALUE {'pk': 'a'}"),
        Some(WriteQuestion::new("INSERT", false))
    );
    assert_eq!(partiql("SELECT * FROM t"), None);
}

#[test]
fn s3_never_asks() {
    assert_eq!(
        write_question(Engine::S3, "s3://b/k", &literal(Writes::No)),
        None
    );
}

fn mysql(sql: &str) -> Option<WriteQuestion> {
    write_question(
        Engine::Mysql,
        sql,
        &crate::classify::mysql_classification(sql),
    )
}

#[test]
fn mysql_skips_hash_comments_to_name_the_write() {
    assert_eq!(
        mysql("# cleanup\nDELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
    assert_eq!(
        mysql("-- why\n# and why\nupdate t set x = 1 where id = 2"),
        Some(WriteQuestion::new("UPDATE", false))
    );
}

#[test]
fn an_explained_write_names_the_write_it_runs() {
    assert_eq!(
        pg("EXPLAIN ANALYZE DELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
    assert_eq!(
        pg("explain (analyze, format json) /* c */ update t set x = 1 where id = 2"),
        Some(WriteQuestion::new("UPDATE", false))
    );
    assert_eq!(
        mysql("# go\nEXPLAIN ANALYZE FORMAT=TREE INSERT INTO t VALUES (1)"),
        Some(WriteQuestion::new("INSERT", false))
    );
    // A WITH hides what its body does, and EXPLAIN alone names nothing it wraps.
    assert_eq!(
        write_question(
            Engine::Postgres,
            "EXPLAIN ANALYZE WITH g AS (DELETE FROM t RETURNING *) SELECT * FROM g",
            &literal(Writes::Yes)
        ),
        Some(WriteQuestion::new("statement", false))
    );
    assert_eq!(
        write_question(Engine::Mysql, "EXPLAIN t", &literal(Writes::Unknown)),
        Some(WriteQuestion::new("EXPLAIN", true))
    );
}

#[test]
fn a_mariadb_analyze_names_the_statement_it_runs() {
    let ask = |engine, sql| write_question(engine, sql, &literal(Writes::Yes));
    assert_eq!(
        ask(Engine::Mysql, "ANALYZE DELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
    assert_eq!(
        ask(
            Engine::Mysql,
            "# go\nanalyze update t set x = 1 where id = 2"
        ),
        Some(WriteQuestion::new("UPDATE", false))
    );
    assert_eq!(
        ask(
            Engine::Mysql,
            "ANALYZE FORMAT=JSON DELETE FROM t WHERE id = 1"
        ),
        Some(WriteQuestion::new("DELETE", false))
    );
    // ANALYZE TABLE gathers statistics, and Postgres's bare ANALYZE is that command too.
    assert_eq!(
        ask(Engine::Mysql, "ANALYZE TABLE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
    assert_eq!(
        ask(Engine::Mysql, "ANALYZE NO_WRITE_TO_BINLOG TABLE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
    assert_eq!(
        ask(Engine::Postgres, "ANALYZE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
    assert_eq!(
        ask(Engine::Postgres, "ANALYZE VERBOSE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
}
