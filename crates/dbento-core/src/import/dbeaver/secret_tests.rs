//! A login typed into any field of a DBeaver project stays out of the import, and the rule
//! tables every importer shares, read through the DBeaver reader.
use super::credentials::encrypt;
use super::{DBeaverOptions, DBeaverRead, read_dbeaver};
use crate::MemoryStore;
use crate::import::leak_check::{Field, MARK, field, host, leaks, skips, sweep, warnings};
use crate::import::{OnConflict, plan, store_secrets};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use tempfile::TempDir;

const SOURCES: &str = r#"{
"folders":{"EU":{"parent":"Prod"}},
"network-profiles":{"corp":{"handlers":{"ssh_tunnel":{"enabled":true,"user":"edge","password":"fake",
  "properties":{"host":"gate.example","authType":"PASSWORD"}}}}},
"connection-types":{"qa":{"color":"250,207,207"}},
"connections":{
"pg":{"provider":"postgresql","driver":"postgres-jdbc","name":"Shop","folder":"EU","configuration":{
  "host":"db.example","port":"5433","database":"shop","type":"qa","configurationType":"MANUAL","auth-model":"native",
  "properties":{"currentSchema":"app","ApplicationName":"desk","loggerLevel":"OFF"},
  "handlers":{
    "postgre_ssl":{"enabled":true,"properties":{"sslMode":"require","ssl.ca.cert":"/nonexistent/ca.pem",
      "ssl.client.cert":"/nonexistent/c.pem","ssl.client.key":"/nonexistent/k.pem"}},
    "ssh_tunnel":{"enabled":true,"user":"ops","password":"fake","properties":{"host":"jump.example","port":"22",
      "authType":"PUBLIC_KEY","keyPath":"/k","keyValue":"fake","jumpServer.count":"1","jumpServer0.enabled":"true",
      "jumpServer0.host":"outer.example","jumpServer0.port":"2200","jumpServer0.name":"edge",
      "jumpServer0.authType":"PASSWORD","jumpServer0.keyPath":"/j"}}}}},
"plain":{"provider":"postgresql","driver":"postgres-jdbc","name":"Plain","configuration":{
  "host":"db.example","database":"shop","properties":{"user":"clerk","currentSchema":"app"}}},
"my":{"provider":"mysql","driver":"mysql8","name":"Orders","folder":"Test","configuration":{
  "host":"db.example","port":"3307","database":"orders","color":"0,0,255","properties":{"user":"clerk"}}},
"web":{"provider":"mysql","driver":"mysql8","name":"Web","configuration":{
  "configurationType":"URL","url":"jdbc:mysql://clerk@db.example/web"}},
"lite":{"provider":"sqlite","driver":"sqlite_jdbc","name":"Lite","configuration":{"database":"data/app.db"}},
"weburl":{"provider":"sqlite","driver":"sqlite_jdbc","name":"Lite url","configuration":{"url":"jdbc:sqlite:data/b.db"}},
"prof":{"provider":"postgresql","driver":"postgres-jdbc","name":"Profiled","configuration":{
  "host":"db.example","database":"shop","config-profile":"corp","properties":{"user":"clerk"}}}
}}"#;

const CREDS: &str = r##"{"pg":{"#connection":{"user":"clerk","password":"fake"},
"network/ssh_tunnel":{"user":"ops","password":"fake","jumpServer0.password":"fake"}}}"##;

const METADATA: &str = r#"{"resources":{"Scripts/top.sql":{"default-datasource":"pg"}}}"#;

/// Every string of the fixture, as `<document><JSON pointer>`.
const FIELDS: &[Field] = &[
    field("sources/folders/EU/parent"),
    field("sources/network-profiles/corp/handlers/ssh_tunnel/user"),
    field("sources/network-profiles/corp/handlers/ssh_tunnel/password"),
    host("sources/network-profiles/corp/handlers/ssh_tunnel/properties/host"),
    field("sources/network-profiles/corp/handlers/ssh_tunnel/properties/authType"),
    field("sources/connection-types/qa/color"),
    field("sources/connections/pg/provider"),
    field("sources/connections/pg/driver"),
    field("sources/connections/pg/name"),
    field("sources/connections/pg/folder"),
    host("sources/connections/pg/configuration/host"),
    field("sources/connections/pg/configuration/port"),
    field("sources/connections/pg/configuration/database"),
    field("sources/connections/pg/configuration/type"),
    field("sources/connections/pg/configuration/configurationType"),
    field("sources/connections/pg/configuration/auth-model"),
    field("sources/connections/pg/configuration/properties/currentSchema"),
    field("sources/connections/pg/configuration/properties/ApplicationName"),
    field("sources/connections/pg/configuration/properties/loggerLevel"),
    field("sources/connections/pg/configuration/handlers/postgre_ssl/properties/sslMode"),
    field("sources/connections/pg/configuration/handlers/postgre_ssl/properties/ssl.ca.cert"),
    field("sources/connections/pg/configuration/handlers/postgre_ssl/properties/ssl.client.cert"),
    field("sources/connections/pg/configuration/handlers/postgre_ssl/properties/ssl.client.key"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/user"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/password"),
    host("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/host"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/port"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/authType"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/keyPath"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/keyValue"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/jumpServer.count"),
    field(
        "sources/connections/pg/configuration/handlers/ssh_tunnel/properties/jumpServer0.enabled",
    ),
    host("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/jumpServer0.host"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/jumpServer0.port"),
    field("sources/connections/pg/configuration/handlers/ssh_tunnel/properties/jumpServer0.name"),
    field(
        "sources/connections/pg/configuration/handlers/ssh_tunnel/properties/jumpServer0.authType",
    ),
    field(
        "sources/connections/pg/configuration/handlers/ssh_tunnel/properties/jumpServer0.keyPath",
    ),
    field("sources/connections/plain/provider"),
    field("sources/connections/plain/driver"),
    field("sources/connections/plain/name"),
    host("sources/connections/plain/configuration/host"),
    field("sources/connections/plain/configuration/database"),
    field("sources/connections/plain/configuration/properties/user"),
    field("sources/connections/plain/configuration/properties/currentSchema"),
    field("sources/connections/my/provider"),
    field("sources/connections/my/driver"),
    field("sources/connections/my/name"),
    field("sources/connections/my/folder"),
    host("sources/connections/my/configuration/host"),
    field("sources/connections/my/configuration/port"),
    field("sources/connections/my/configuration/database"),
    field("sources/connections/my/configuration/color"),
    field("sources/connections/my/configuration/properties/user"),
    field("sources/connections/web/provider"),
    field("sources/connections/web/driver"),
    field("sources/connections/web/name"),
    field("sources/connections/web/configuration/configurationType"),
    host("sources/connections/web/configuration/url"),
    field("sources/connections/lite/provider"),
    field("sources/connections/lite/driver"),
    field("sources/connections/lite/name"),
    field("sources/connections/lite/configuration/database"),
    field("sources/connections/weburl/provider"),
    field("sources/connections/weburl/driver"),
    field("sources/connections/weburl/name"),
    field("sources/connections/weburl/configuration/url"),
    field("sources/connections/prof/provider"),
    field("sources/connections/prof/driver"),
    field("sources/connections/prof/name"),
    host("sources/connections/prof/configuration/host"),
    field("sources/connections/prof/configuration/database"),
    field("sources/connections/prof/configuration/config-profile"),
    field("sources/connections/prof/configuration/properties/user"),
    field("creds/pg/#connection/user"),
    field("creds/pg/#connection/password"),
    field("creds/pg/network~1ssh_tunnel/user"),
    field("creds/pg/network~1ssh_tunnel/password"),
    field("creds/pg/network~1ssh_tunnel/jumpServer0.password"),
    field("metadata/resources/Scripts~1top.sql/default-datasource"),
];

/// The fixture's documents, under the names `FIELDS` uses.
fn documents() -> Value {
    let read = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    json!({"sources": read(SOURCES), "creds": read(CREDS), "metadata": read(METADATA)})
}

/// The fixture with `changes` made, each a field and its new text, as a project on disk.
fn project(changes: &[(&str, &str)]) -> TempDir {
    let mut docs = documents();
    for (at, text) in changes {
        let place = docs.pointer_mut(&format!("/{at}")).expect("a known field");
        *place = Value::String((*text).to_owned());
    }
    let dir = TempDir::new().unwrap();
    let put = |rel: &str, bytes: &[u8]| {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    let text = |doc: &str| docs[doc].to_string().into_bytes();
    put(".dbeaver/data-sources.json", &text("sources"));
    let creds = encrypt(&text("creds"), [3; 16]);
    put(".dbeaver/credentials-config.json", &creds);
    put(".dbeaver/project-metadata.json", &text("metadata"));
    put("Scripts/top.sql", b"select 1;\n");
    dir
}

fn read(dir: &Path) -> DBeaverRead {
    read_dbeaver(dir, &DBeaverOptions::new()).unwrap()
}

/// The skips the fixture gives with one field changed.
fn skipped(at: &str, text: &str) -> Vec<String> {
    skips(read(project(&[(at, text)]).path()).set())
}

/// Checks a rule's table: `refused` texts skip with `reason`, `accepted` ones import.
fn rule(at: &str, reason: &str, refused: &[&str], accepted: &[&str]) {
    let mut wrong = Vec::new();
    for text in refused {
        let got = skipped(at, text);
        if got != [reason] {
            wrong.push(format!("{text:?} gave {got:?}, not {reason}"));
        }
    }
    for text in accepted {
        let got = skipped(at, text);
        if !got.is_empty() {
            wrong.push(format!("{text:?} gave {got:?}, not an import"));
        }
    }
    assert!(wrong.is_empty(), "{at}:\n{}", wrong.join("\n"));
}

#[test]
fn the_fixture_as_written_imports_whole() {
    let dir = project(&[]);
    let read = read(dir.path());
    assert_eq!(skips(read.set()), [""; 0]);
    assert_eq!(read.set().connections().len(), 7);
    assert_eq!(leaks(read.set()), [""; 0]);
}

#[test]
fn a_login_in_any_field_reaches_no_file_path_or_report() {
    sweep(FIELDS, |at, shape| {
        let read = read(project(&[(at, shape)]).path());
        // A saved password may be the shape itself; only the ids of those may print.
        assert!(!format!("{:?}", read.secrets()).contains(MARK), "{at}");
        read.into_parts().0
    });
}

#[test]
fn every_string_of_the_fixture_is_swept() {
    fn walk(value: &Value, at: &str, out: &mut BTreeSet<String>) {
        match value {
            Value::String(_) => {
                out.insert(at.trim_start_matches('/').to_owned());
            }
            Value::Object(map) => {
                for (key, value) in map {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    walk(value, &format!("{at}/{key}"), out);
                }
            }
            Value::Array(items) => {
                for (i, value) in items.iter().enumerate() {
                    walk(value, &format!("{at}/{i}"), out);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    let mut found = BTreeSet::new();
    walk(&documents(), "", &mut found);
    let listed: BTreeSet<String> = FIELDS.iter().map(|f| f.at.to_owned()).collect();
    assert_eq!(found, listed);
}

#[test]
fn a_host_is_a_name_an_address_or_a_socket() {
    rule(
        "sources/connections/plain/configuration/host",
        "may_hold_secret:host",
        &[
            "u:x@h",
            "x@h",
            "u%3Ax%40h",
            "h;password=x",
            "db:5432",
            "db/shop",
            "ab:cafe",
            "[ab:cafe]",
            "::1%a@b",
            "::1%40x",
            "/tmp/x@h",
            "/tmp/u%3Ax%40h",
            "/tmp?password=x",
            "//u:x@h",
        ],
        &[
            "db.example",
            "db_1-2.example",
            "b\u{fc}cher.example",
            "10.0.0.5",
            "::1",
            "[::1]",
            "fe80::1%eth0",
            "fe80::1%be0",
            "/var/run/postgresql",
            "/cloudsql/p:r:i",
        ],
    );
}

#[test]
fn a_user_holds_no_colon_and_no_login() {
    rule(
        "sources/connections/plain/configuration/properties/user",
        "may_hold_secret:user",
        &["u:x", "u%3Ax", "u:x@h", "h;password=x", "postgres://u@h/d"],
        &["user@server", "DOMAIN\\me", "postgres.ref", "50%"],
    );
}

#[test]
fn a_database_holds_no_login_and_no_options() {
    rule(
        "sources/connections/plain/configuration/database",
        "may_hold_secret:database",
        &[
            "u:x@h",
            "d?password=x",
            "d;pass=x",
            "d&key=x",
            "d%3Fkey%3Dx",
            "postgres://h/d",
        ],
        &["shop", "my shop", "a&b", "what?", "a=b", "50%", "a@b"],
    );
}

#[test]
fn a_session_setting_holds_no_login() {
    rule(
        "sources/connections/plain/configuration/properties/currentSchema",
        "may_hold_secret:settings",
        &["u:x@h", "app;password=x"],
        &["\"$user\", public", "app,audit"],
    );
}

#[test]
fn an_application_name_that_holds_a_login_is_left_out_and_the_connection_kept() {
    let at = "sources/connections/pg/configuration/properties/ApplicationName";
    let dir = project(&[(at, "Team: me@host")]);
    let read = read(dir.path());
    let c = read
        .set()
        .connections()
        .iter()
        .find(|c| c.source_id() == "pg");
    let settings = c.expect("imported").draft().settings();
    let names: Vec<&str> = settings.keys().map(String::as_str).collect();
    assert_eq!(names, ["search_path"]);
    assert!(warnings(read.set()).contains(&"left_out:settings".to_owned()));
}

#[test]
fn a_list_of_plain_hosts_is_no_secret() {
    let at = "sources/connections/plain/configuration/host";
    let lists = ["a,b", "a.example:5432, b.example:5433", "[::1]:5432,::1"];
    rule(at, "multi_host", &lists, &[]);
    let others = ["a,pw@b", "a:pw,b", "a,", "a,b;password=x"];
    rule(at, "may_hold_secret:host", &others, &[]);
}

#[test]
fn a_sqlite_path_holds_no_login() {
    rule(
        "sources/connections/lite/configuration/database",
        "may_hold_secret:path",
        &[
            "u:x@h",
            "u%3Ax%40h",
            "x;password=1",
            "//u:x@h/d",
            "//u:pa?ss@h",
            "u:pa?ss%40h",
        ],
        &[
            "data/app.db",
            "data/app.db?cache=shared",
            "/srv/my data/app.db",
            "C:\\a@b.db",
            "C:/a@b.db",
            "\\\\server\\share\\app.db",
        ],
    );
}

#[cfg(unix)] // Windows allows no `:` in a name
#[test]
fn an_existing_sqlite_file_imports_whatever_its_name() {
    let dir = project(&[(
        "sources/connections/lite/configuration/database",
        "a:b@c.db",
    )]);
    std::fs::write(dir.path().join("a:b@c.db"), "").unwrap();
    let read = read(dir.path());
    assert_eq!(skips(read.set()), [""; 0]);
    let paths: Vec<_> = read
        .set()
        .connections()
        .iter()
        .map(|c| c.draft().path())
        .collect();
    let file = dir.path().join("a:b@c.db");
    assert!(paths.contains(&file.to_str()), "{paths:?}");
}

const TUNNEL: &str = "sources/connections/pg/configuration/handlers/ssh_tunnel/properties";

#[test]
fn an_ssh_host_with_a_colon_is_an_address() {
    rule(
        &format!("{TUNNEL}/host"),
        "may_hold_secret:ssh_host",
        &["admin:pw", "ab:cafe", "gate.example:pw", "u:x@h"],
        &["gate.example", "fe80::1", "10.0.0.5"],
    );
}

#[test]
fn an_ssh_user_holds_no_colon_and_no_login() {
    // The credentials' login comes first, so the change goes there.
    rule(
        "creds/pg/network~1ssh_tunnel/user",
        "may_hold_secret:ssh_user",
        &["ops:pw", "ops%3Apw", "h;password=x"],
        &["ops", "ops@corp.example", "CORP\\ops"],
    );
}

#[test]
fn a_jump_host_never_takes_a_password_for_its_user() {
    rule(
        &format!("{TUNNEL}/jumpServer0.host"),
        "may_hold_secret:ssh_jump",
        &["pw@h", "u:pw@h", "ab:cafe", "admin:pw"],
        &["outer.example", "::1", "[::1]"],
    );
    rule(
        &format!("{TUNNEL}/jumpServer0.name"),
        "may_hold_secret:ssh_jump",
        &["edge:pw", "h;password=x"],
        &["edge", "edge@corp.example"],
    );
}

#[test]
fn an_identity_file_is_a_path_and_no_key() {
    rule(
        &format!("{TUNNEL}/keyPath"),
        "may_hold_secret:ssh_identity_file",
        &[
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "/k\nabc",
            "u:x@h",
            "k?password=x",
        ],
        &["~/.ssh/id_ed25519", "/k", "C:\\Users\\a@b\\id"],
    );
}

#[test]
fn urls_are_judged_part_by_part() {
    let at = "sources/connections/web/configuration/url";
    rule(
        at,
        "invalid_url",
        &[
            "jdbc:mysql://u:12/w@host",
            "jdbc:mysql://u:12?x=w@host/d",
            "jdbc:mysql://u:12?x%40host/d",
            "jdbc:mysql://c@h/d?user=c&w@host",
        ],
        &[
            "jdbc:mysql://h/d?user=me@server",
            "jdbc:mysql://c@h/d%40b",
            "jdbc:mysql://c@[::1]:3307/d",
        ],
    );
    rule(
        at,
        "may_hold_secret:host",
        &["jdbc:mysql://c@[ab:cafe]/d"],
        &[],
    );
    rule(
        at,
        "may_hold_secret:database",
        &["jdbc:mysql://c@h/d%3Fkey%3Dx", "jdbc:mysql://c@h/u%3Ax%40h"],
        &[],
    );
}

/// The names the import says it dropped from a `web` URL that ends in `query`.
fn dropped(query: &str) -> Vec<String> {
    let url = format!("jdbc:mysql://c@db.example/d?{query}");
    let dir = project(&[("sources/connections/web/configuration/url", &url)]);
    let read = read(dir.path());
    let of_web = read
        .set()
        .warnings()
        .iter()
        .filter(|w| w.subject() == "Web");
    let dropped = of_web.filter(|w| w.kind().code() == "dropped_parameter");
    dropped
        .map(|w| w.kind().detail().unwrap().to_owned())
        .collect()
}

#[test]
fn a_dropped_parameter_is_named_only_when_the_name_is_no_piece_of_a_password() {
    for (query, want) in [
        ("connectTimeout=5", vec!["connectTimeout"]),
        ("whatever=5&password=x", vec!["whatever"]),
        ("password=ab&cd", vec!["unnamed"]),
        ("password=ab&cd=ef", vec!["unnamed"]),
        ("password=ab&loginTimeout=5", vec!["loginTimeout"]),
        ("cd", vec!["unnamed"]),
        ("a%3Ab=1", vec!["unnamed"]),
        (
            "trustStorePassword=ab&cd=ef",
            vec!["trustStorePassword", "unnamed"],
        ),
    ] {
        assert_eq!(dropped(query), want, "{query}");
    }
}

#[test]
fn a_property_with_a_login_for_its_name_is_not_named() {
    let mut docs: Value = serde_json::from_str(SOURCES).unwrap();
    for id in ["plain", "my"] {
        docs["connections"][id]["configuration"]["properties"]["u:zq9marker7@h"] = json!("1");
    }
    docs["connections"]["lite"]["configuration"]["properties"] = json!({"u:zq9marker7@h": "1"});
    let dir = project(&[]);
    std::fs::write(
        dir.path().join(".dbeaver/data-sources.json"),
        docs.to_string(),
    )
    .unwrap();
    let read = read(dir.path());
    assert_eq!(leaks(read.set()), [""; 0]);
    let unnamed = warnings(read.set());
    let unnamed = unnamed.iter().filter(|w| *w == "dropped_parameter:unnamed");
    assert_eq!(unnamed.count(), 3);
}

#[test]
fn a_placeholder_inside_a_password_is_not_named() {
    let at = "sources/connections/plain/configuration/host";
    for (text, want) in [
        ("${DB_HOST}", "unknown_macro:${DB_HOST}"),
        ("u:pa${zq9marker7}@h", "unknown_macro:${"),
        ("pa${zq9marker7}@h", "unknown_macro:${"),
    ] {
        assert_eq!(skipped(at, text), [want], "{text}");
    }
    let url = "jdbc:mysql://c@h/d?password=${zq9marker7}";
    let got = skipped("sources/connections/web/configuration/url", url);
    assert_eq!(got, ["unknown_macro:${"]);
}

#[test]
fn driver_auth_model_and_colour_print_only_as_plain_words() {
    let pg = "sources/connections/plain";
    assert_eq!(
        skipped(&format!("{pg}/driver"), "h;password=x"),
        ["unsupported_driver:postgresql/unnamed"]
    );
    let of = |at: &str, text: &str| warnings(read(project(&[(at, text)]).path()).set());
    let model = of("sources/connections/pg/configuration/auth-model", "u:x@h");
    assert!(
        model.contains(&"auth_model:unnamed".to_owned()),
        "{model:?}"
    );
    let colour = of("sources/connections/my/configuration/color", "u:x@h");
    assert!(
        colour.contains(&"color_unknown:unnamed".to_owned()),
        "{colour:?}"
    );
}

#[test]
fn a_connection_named_like_a_login_imports_under_a_stand_in() {
    let at = "sources/connections/plain/name";
    for (text, name, shown) in [
        ("u:x@h", "datasource", "(name withheld #2)"),
        ("shop;password=x", "datasource", "(name withheld #2)"),
        ("shop@localhost", "shop-localhost", "shop@localhost"),
    ] {
        let read = read(project(&[(at, text)]).path());
        let set = read.set();
        let c = set.connections().iter().find(|c| c.source_id() == "plain");
        let c = c.expect("imported");
        assert_eq!((c.name(), c.source_name()), (name, shown), "{text}");
        let left_out = warnings(set)
            .iter()
            .filter(|w| *w == "left_out:name")
            .count();
        assert_eq!(left_out, usize::from(name == "datasource"), "{text}");
    }
    // A skipped connection is withheld the same way.
    let dir = project(&[(at, "u:x@h"), ("sources/connections/plain/driver", "other")]);
    let read = read(dir.path());
    assert_eq!(read.set().skipped()[0].subject(), "(name withheld #2)");
}

#[test]
fn a_folder_that_holds_a_login_is_left_out_and_the_connection_kept() {
    let dir = project(&[("sources/connections/my/folder", "Prod/u:x@h")]);
    let read = read(dir.path());
    let c = read
        .set()
        .connections()
        .iter()
        .find(|c| c.source_id() == "my");
    assert_eq!(c.expect("imported").draft().folder(), None);
    assert!(warnings(read.set()).contains(&"left_out:folder".to_owned()));
}

#[test]
fn one_bad_connection_is_reported_and_all_else_imports() {
    let dir = project(&[(
        "sources/connections/pg/configuration/host",
        "u:zq9marker7@h",
    )]);
    std::fs::write(dir.path().join("Scripts/more.sql"), "select 2;\n").unwrap();
    let read = read(dir.path());
    let set = read.set();
    assert_eq!(skips(set), ["may_hold_secret:host"]);
    assert_eq!(set.skipped()[0].subject(), "Shop");
    let mut ids: Vec<&str> = set.connections().iter().map(|c| c.source_id()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["lite", "my", "plain", "prof", "web", "weburl"]);
    // The script of the skipped connection still imports, bound to none.
    let queries = set
        .queries()
        .iter()
        .map(|q| (q.relative().to_str(), q.connection()));
    let queries: Vec<_> = queries.collect();
    assert_eq!(queries, [(Some("more.sql"), None), (Some("top.sql"), None)]);
    assert_eq!(leaks(set), [""; 0]);
}

#[test]
fn withheld_names_are_told_apart_by_their_place_in_the_source() {
    // They are read in the order of their ids, but counted as the file lists them.
    let dir = project(&[
        ("sources/connections/pg/name", "u:x@h"),
        ("sources/connections/my/name", "u:x@h"),
        ("sources/connections/my/driver", "other"),
    ]);
    let read = read(dir.path());
    let c = read
        .set()
        .connections()
        .iter()
        .find(|c| c.source_id() == "pg");
    assert_eq!(c.expect("imported").source_name(), "(name withheld #1)");
    assert_eq!(read.set().skipped()[0].subject(), "(name withheld #3)");
}

#[cfg(unix)] // Windows allows no `:` in a name
#[test]
fn a_neighbour_project_named_like_a_login_is_not_suggested() {
    let dir = TempDir::new().unwrap();
    for name in ["Work", "u:zq9marker7@h"] {
        let meta = dir.path().join(name).join(".dbeaver");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(meta.join("data-sources.json"), "{}").unwrap();
    }
    let e = read_dbeaver(dir.path(), &DBeaverOptions::new()).err();
    let e = e.expect("no project");
    assert!(e.to_string().contains("Work"), "{e}");
    assert!(!format!("{e} {e:?}").contains(MARK), "{e}");
}

#[cfg(unix)] // Windows allows no `:` in a name
#[test]
fn a_script_or_folder_named_like_a_login_is_skipped_under_its_parent() {
    let dir = project(&[]);
    let scripts = dir.path().join("Scripts");
    std::fs::write(scripts.join("u:zq9marker7@h.sql"), "select 1;").unwrap();
    std::fs::write(scripts.join("u:zq9marker7@h.txt"), "no query").unwrap();
    std::fs::create_dir(scripts.join("x;password=zq9marker7")).unwrap();
    std::fs::write(scripts.join("x;password=zq9marker7/a.sql"), "select 1;").unwrap();
    let read = read(dir.path());
    let set = read.set();
    assert_eq!(leaks(set), [""; 0]);
    assert_eq!(skips(set), ["may_hold_secret:query_name"; 2]);
    let parent = scripts.display().to_string();
    assert!(set.skipped().iter().all(|s| s.subject() == parent));
    assert_eq!(set.queries().len(), 1, "top.sql is still there");
}

#[test]
fn a_refused_host_leaves_no_connection_and_no_keychain_entry() {
    let mut sources: Value = serde_json::from_str(SOURCES).unwrap();
    let only = sources["connections"]["pg"].take();
    sources["connections"] = json!({"pg": only});
    sources["connections"]["pg"]["configuration"]["host"] = json!("u:zq9marker7@h");
    let dir = project(&[]);
    std::fs::write(
        dir.path().join(".dbeaver/data-sources.json"),
        sources.to_string(),
    )
    .unwrap();
    std::fs::remove_dir_all(dir.path().join("Scripts")).unwrap();
    let read = read(dir.path());
    assert!(read.set().connections().is_empty());
    assert!(read.secrets().is_empty() && read.secrets().ssh_ids().next().is_none());

    let ws = TempDir::new().unwrap();
    let planned = plan(ws.path(), read.set(), OnConflict::Skip).unwrap();
    let imported = planned.imported().to_vec();
    planned.apply().unwrap();
    assert!(!ws.path().join("dbento.toml").exists(), "nothing to write");
    let store = MemoryStore::new();
    let stored = store_secrets(ws.path(), &imported, read.secrets(), &store, &|_| None);
    assert!(stored.outcomes().is_empty());
}

#[test]
fn importing_over_a_workspace_that_already_holds_a_login_leaves_its_bytes() {
    let old = "dbento = 1\n\n[connections.shop]\nengine = \"mysql\"\nhost = \"u:zq9marker7@h\"\n\
               user = \"clerk\"\n";
    let ws = TempDir::new().unwrap();
    let file = ws.path().join("dbento.toml");
    std::fs::write(&file, old).unwrap();
    let mut sources: Value = serde_json::from_str(SOURCES).unwrap();
    let mut only = sources["connections"]["my"].take();
    only["name"] = json!("Shop");
    only["configuration"]["host"] = json!("u:zq9marker7@h");
    sources["connections"] = json!({"my": only});
    let dir = project(&[]);
    std::fs::write(
        dir.path().join(".dbeaver/data-sources.json"),
        sources.to_string(),
    )
    .unwrap();
    std::fs::remove_dir_all(dir.path().join("Scripts")).unwrap();
    let read = read(dir.path());
    let planned = plan(ws.path(), read.set(), OnConflict::Rename).unwrap();
    // The plan keeps the old file's text to notice a change, so only its decisions are looked at.
    assert!(planned.actions().is_empty(), "{:?}", planned.actions());
    planned.apply().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), old);
}
