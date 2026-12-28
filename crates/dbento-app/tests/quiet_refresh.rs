//! The refresh nobody asked for: rows stay until their replies land.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use crate::support::{Opened, click_id, exec, label_of, launched, wait_real};
use dbento_app::catalog::{CatalogData, CatalogQuery, CatalogReply};
use dbento_app::explorer::part_id;
use dbento_app::schema_tree::{CatalogTree, LoadRequest, NodeKey, RowKind};
use dbento_core::{
    ColumnMeta, IndexInfo, Relation, RelationKind, RelationList, RelationObjects, RelationRef,
    SchemaInfo, SchemaObjects, Workspace,
};
use gpui_kit::TestAppContext;

fn conn(name: &str) -> NodeKey {
    NodeKey::Connection(name.into())
}
fn schema(c: &str) -> NodeKey {
    NodeKey::Schema {
        conn: c.into(),
        schema: "main".into(),
    }
}
fn a() -> RelationRef {
    RelationRef::new("main", "a")
}
fn rel(c: &str) -> NodeKey {
    NodeKey::Relation {
        conn: c.into(),
        rel: a(),
    }
}
fn reply(t: &mut CatalogTree, req: &LoadRequest, result: Result<CatalogData, String>) {
    t.apply(
        &req.conn,
        CatalogReply {
            generation: req.generation,
            query: req.query.clone(),
            result,
        },
    );
}
/// What a database holding `tables`, each with column `id` and one index, answers.
fn data(q: &CatalogQuery, tables: &[&str]) -> CatalogData {
    match q {
        CatalogQuery::Schemas => CatalogData::Schemas(vec![SchemaInfo::new("main")]),
        CatalogQuery::Databases => CatalogData::Databases(vec!["app".into()]),
        CatalogQuery::Relations { .. } => CatalogData::Relations(RelationList::new(
            tables
                .iter()
                .map(|n| Relation::new(*n, RelationKind::Table))
                .collect(),
            false,
        )),
        CatalogQuery::Columns { .. } => {
            CatalogData::Columns(vec![ColumnMeta::new("id", "INTEGER", true, None, None)])
        }
        CatalogQuery::RelationObjects { rel } => {
            let index = IndexInfo::new(
                rel.clone(),
                "a_id",
                vec!["id".to_owned()],
                false,
                false,
                false,
                None,
            );
            CatalogData::RelationObjects(RelationObjects::new(vec![index], vec![], vec![]))
        }
        CatalogQuery::SchemaObjects { .. } => {
            CatalogData::SchemaObjects(SchemaObjects::new(vec![], vec![], false))
        }
        other @ (CatalogQuery::Count { .. }
        | CatalogQuery::Definition { .. }
        | CatalogQuery::Keys { .. }
        | CatalogQuery::CommandDocs
        | CatalogQuery::Objects { .. }) => panic!("{other:?}"),
    }
}
fn reply_all(t: &mut CatalogTree, reqs: &[LoadRequest], tables: &[&str]) {
    for r in reqs {
        let d = data(&r.query, tables);
        reply(t, r, Ok(d));
    }
}
/// Expands `c`, its schema and table `a` in `t`, objects included, every load answered.
fn open(t: &mut CatalogTree, c: &str, tables: &[&str]) {
    for key in [conn(c), schema(c), rel(c)] {
        let req = t.toggle(&key).expect("a first expand loads");
        reply_all(t, &[req], tables);
    }
    let objects = t.objects_to_load();
    reply_all(t, &objects, tables);
}
fn loaded() -> CatalogTree {
    let mut t = CatalogTree::new();
    open(&mut t, "lite", &["a", "b"]);
    t
}
fn shape(t: &CatalogTree, c: &str) -> Vec<String> {
    t.rows(c, 1, "").into_iter().map(|r| r.aria).collect()
}
fn queries(reqs: &[LoadRequest]) -> HashSet<CatalogQuery> {
    reqs.iter().map(|r| r.query.clone()).collect()
}
fn relations() -> CatalogQuery {
    CatalogQuery::Relations {
        schema: "main".into(),
    }
}
fn find<'a>(reqs: &'a [LoadRequest], q: &CatalogQuery) -> &'a LoadRequest {
    reqs.iter().find(|r| r.query == *q).expect("asked for")
}

#[test]
fn expanded_levels_keep_their_rows_until_answered() {
    let mut t = loaded();
    let before = shape(&t, "lite");
    let reqs = t.refresh_quietly("lite");
    assert_eq!(reqs.len(), 5, "each level is asked once: {reqs:?}");
    assert_eq!(
        queries(&reqs),
        HashSet::from([
            CatalogQuery::Schemas,
            relations(),
            CatalogQuery::Columns { rel: a() },
            CatalogQuery::RelationObjects { rel: a() },
            CatalogQuery::SchemaObjects {
                schema: "main".into()
            },
        ])
    );
    assert_eq!(shape(&t, "lite"), before, "nothing flickers");
    assert_eq!(t.relation_objects("lite", &a()).unwrap().indexes().len(), 1);
    reply_all(&mut t, &reqs, &["a", "b", "c"]);
    assert!(shape(&t, "lite").contains(&"lite.main.c".to_owned()));
}

#[test]
fn a_loading_or_failed_level_starts_again() {
    let mut t = loaded();
    let reqs = t.refresh_quietly("lite");
    reply(
        &mut t,
        find(&reqs, &CatalogQuery::Columns { rel: a() }),
        Err("boom".into()),
    );
    let failed = |t: &CatalogTree| {
        t.rows("lite", 1, "")
            .iter()
            .any(|r| matches!(r.kind, RowKind::Failed { .. }))
    };
    let loading = |t: &CatalogTree| {
        t.rows("lite", 1, "")
            .iter()
            .any(|r| r.kind == RowKind::Loading)
    };
    assert!(failed(&t), "a failed reply shows, as after a click");
    let reqs = t.refresh_quietly("lite");
    assert!(!failed(&t) && loading(&t), "a failed level loads again");
    let again = t.refresh_quietly("lite");
    assert!(loading(&t), "a loading level stays loading");
    assert_eq!(queries(&again), queries(&reqs));
}

#[test]
fn a_failed_reply_can_be_retried() {
    let mut t = loaded();
    let reqs = t.refresh_quietly("lite");
    reply(&mut t, find(&reqs, &relations()), Err("boom".into()));
    let retry = t.retry(&schema("lite")).expect("a failed level retries");
    assert_eq!(retry.query, relations());
}

#[test]
fn a_cached_level_that_is_not_expanded_is_dropped() {
    let mut t = loaded();
    assert!(t.toggle(&rel("lite")).is_none(), "collapsed");
    assert!(t.columns("lite", &a()).is_some());
    let reqs = t.refresh_quietly("lite");
    assert!(t.columns("lite", &a()).is_none());
    assert!(t.relation_objects("lite", &a()).is_none());
    assert!(!queries(&reqs).contains(&CatalogQuery::Columns { rel: a() }));
}

#[test]
fn a_second_refresh_outdates_the_first_and_the_rows_stay() {
    let mut t = loaded();
    let before = shape(&t, "lite");
    let first = t.refresh_quietly("lite");
    let second = t.refresh_quietly("lite");
    reply_all(&mut t, &first, &["stale"]);
    assert_eq!(shape(&t, "lite"), before);
    reply_all(&mut t, &second, &["a", "new"]);
    assert!(shape(&t, "lite").contains(&"lite.main.new".to_owned()));
}

#[test]
fn a_disconnect_midway_leaves_nothing_to_ask_and_a_new_refresh_works() {
    let mut t = loaded();
    let _ = t.refresh_quietly("lite");
    t.forget("lite");
    assert!(t.refresh_quietly("lite").is_empty(), "never reconnects");
    open(&mut t, "lite", &["a"]);
    let reqs = t.refresh_quietly("lite");
    reply_all(&mut t, &reqs, &["a", "new"]);
    assert!(shape(&t, "lite").contains(&"lite.main.new".to_owned()));
}

#[test]
fn a_manual_refresh_midway_still_drops_first_and_a_new_refresh_works() {
    let mut t = loaded();
    let quiet = t.refresh_quietly("lite");
    let loud = t.refresh_connection("lite");
    assert_eq!(shape(&t, "lite"), ["lite:loading"]);
    reply_all(&mut t, &quiet, &["stale"]);
    assert_eq!(shape(&t, "lite"), ["lite:loading"]);
    reply_all(&mut t, &loud, &["a"]);
    let reqs = t.refresh_quietly("lite");
    reply_all(&mut t, &reqs, &["a", "new"]);
    assert!(shape(&t, "lite").contains(&"lite.main.new".to_owned()));
}

const PG: &str =
    "engine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n";
fn server() -> (tempfile::TempDir, Arc<Workspace>) {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n[connections.srv]\n{PG}databases = \"all\"\n");
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Arc::new(Workspace::open(dir.path()).unwrap());
    (dir, ws)
}

#[test]
fn a_workspace_reload_midway_outdates_it_and_a_new_refresh_works() {
    let (_dir, ws) = server();
    let mut t = CatalogTree::new();
    t.set_workspace(Arc::clone(&ws));
    let req = t.toggle(&conn("srv")).unwrap();
    reply_all(&mut t, &[req], &[]);
    open(&mut t, "srv/app", &["a"]);
    let quiet = t.refresh_quietly("srv");
    t.set_workspace(ws);
    let reload = t.reload();
    reply_all(&mut t, &quiet, &["stale"]);
    assert!(!shape(&t, "srv").contains(&"srv/app.main.stale".to_owned()));
    reply_all(&mut t, &reload, &["a"]);
    let reqs = t.refresh_quietly("srv/app");
    reply_all(&mut t, &reqs, &["a", "new"]);
    assert!(shape(&t, "srv").contains(&"srv/app.main.new".to_owned()));
}

#[test]
fn a_servers_database_list_keeps_its_rows_too() {
    let (_dir, ws) = server();
    let mut t = CatalogTree::new();
    t.set_workspace(ws);
    let req = t.toggle(&conn("srv")).unwrap();
    reply_all(&mut t, &[req], &[]);
    open(&mut t, "srv/app", &["a"]);
    let before = shape(&t, "srv");
    let reqs = t.refresh_quietly("srv");
    assert_eq!(shape(&t, "srv"), before);
    let of = |c: &str| reqs.iter().filter(|r| r.conn == c).count();
    assert_eq!((of("srv"), of("srv/app")), (1, 5));
    let list = CatalogData::Databases(vec!["app".into(), "extra".into()]);
    reply(&mut t, find(&reqs, &CatalogQuery::Databases), Ok(list));
    assert!(shape(&t, "srv").contains(&"srv/extra".to_owned()));
    let child = t.refresh_quietly("srv/app");
    assert!(child.iter().all(|r| r.conn == "srv/app"), "{child:?}");
}

fn tree(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    (0usize..)
        .map_while(|i| label_of(cx, o.win, ("tree-row", i)))
        .collect()
}

#[gpui_kit::test]
fn the_explorer_keeps_its_rows_and_selection(cx: &mut TestAppContext) {
    let o = launched(cx, "CREATE TABLE m(x);", "");
    click_id(cx, o.win, part_id("connection-toggle", "lite"));
    wait_real(cx, "table m", |cx| tree(cx, &o).len() == 3);
    click_id(cx, o.win, ("tree-row", 2usize));
    let sidebar = o.shell.read_with(cx, |s, _| s.sidebar().cloned().unwrap());
    let selected = sidebar.read_with(cx, |s, _| s.selected_node());
    assert!(selected.is_some());
    exec(&o.fx, "CREATE TABLE a(x)");
    sidebar.update(cx, |s, cx| s.refresh_quietly("lite", cx));
    let mut seen = Vec::new();
    wait_real(cx, "table a", |cx| {
        let now = tree(cx, &o);
        let done = now.len() == 4;
        seen.push(now);
        done
    });
    assert!(seen.iter().all(|rows| rows.len() >= 3), "{seen:?}");
    assert_eq!(tree(cx, &o)[2], "lite.main.a", "the new row sorts first");
    assert_eq!(sidebar.read_with(cx, |s, _| s.selected_node()), selected);
}

/// Times a quiet refresh with 10,000 tables expanded. Run with `--ignored --nocapture`.
#[test]
#[ignore]
fn time_a_quiet_refresh_of_ten_thousand_tables() {
    let names: Vec<String> = (0..10_000).map(|n| format!("t{n:05}")).collect();
    let mut tables: Vec<&str> = names.iter().map(String::as_str).collect();
    tables[0] = "a";
    let mut t = CatalogTree::new();
    open(&mut t, "lite", &tables);
    let start = Instant::now();
    let reqs = t.refresh_quietly("lite");
    let asked = start.elapsed();
    let answers: Vec<_> = reqs.iter().map(|r| data(&r.query, &tables)).collect();
    let start = Instant::now();
    for (r, d) in reqs.iter().zip(answers) {
        reply(&mut t, r, Ok(d));
    }
    let applied = start.elapsed();
    let start = Instant::now();
    let rows = t.rows("lite", 1, "").len();
    println!(
        "ask {asked:?}, apply {applied:?}, rebuild {rows} rows {:?}",
        start.elapsed()
    );
}
