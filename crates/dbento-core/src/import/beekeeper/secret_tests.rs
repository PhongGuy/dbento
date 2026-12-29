//! A login typed into any column of a Beekeeper Studio data folder stays out of the import.
use super::{BeekeeperOptions, read_beekeeper};
use crate::import::ImportSet;
use crate::import::leak_check::{Field, field, host, leaks, skips, sweep, warnings};
use rusqlite::Connection;
use std::path::Path;
use tempfile::TempDir;

const SCHEMA: &str = "
CREATE TABLE connection_folder (id integer PRIMARY KEY, name varchar, parentId integer);
CREATE TABLE query_folder (id integer PRIMARY KEY, name varchar, parentId integer);
CREATE TABLE favorite_query (id integer PRIMARY KEY, title varchar, text text, queryFolderId integer);
CREATE TABLE saved_connection (id integer PRIMARY KEY, name varchar, connectionType varchar,
  host varchar, port integer, username varchar, defaultDatabase varchar, password varchar,
  sshEnabled boolean, sshHost varchar, sshPort integer, sshUsername varchar, sshMode varchar,
  sshKeyfile varchar, sshPassword varchar, sshKeyfilePassword varchar, sshKeepaliveInterval integer,
  sshBastionHost varchar, sshBastionHostPort integer, sshBastionUsername varchar,
  sshBastionMode varchar, sshBastionKeyfile varchar, sshBastionPassword varchar,
  sshBastionKeyfilePassword varchar, ssl boolean, sslCaFile varchar, sslCertFile varchar,
  sslKeyFile varchar, sslRejectUnauthorized boolean, labelColor varchar, workspaceId integer,
  socketPathEnabled boolean, socketPath varchar, readOnlyMode boolean, iamAuthOptions text,
  azureAuthOptions text, connectionFolderId integer);
INSERT INTO connection_folder VALUES (1, 'Prod', NULL);
INSERT INTO query_folder VALUES (1, 'Reports', NULL);
INSERT INTO favorite_query VALUES (1, 'Top', 'select 1', 1);
INSERT INTO saved_connection (id, name, connectionType, host, port, username, defaultDatabase, password,
  sshEnabled, sshHost, sshPort, sshUsername, sshMode, sshKeyfile, sshBastionHost, sshBastionUsername,
  sshBastionMode, sshBastionKeyfile, ssl, sslCaFile, sslCertFile, sslKeyFile, labelColor,
  iamAuthOptions, azureAuthOptions, connectionFolderId)
VALUES (1, 'Shop', 'postgresql', 'db.example', 5433, 'clerk', 'shop', '', 1, 'gate.example', 22, 'ops',
  'keyfile', '/k', 'outer.example', 'edge', 'keyfile', '/j', 1, '/nonexistent/ca.pem',
  '/nonexistent/c.pem', '/nonexistent/k.pem', 'red', '{}', '{}', 1);
INSERT INTO saved_connection (id, name, connectionType, host, username, defaultDatabase)
VALUES (2, 'Orders', 'mysql', 'db.example', 'clerk', 'orders');
INSERT INTO saved_connection (id, name, connectionType, defaultDatabase)
VALUES (3, 'Lite', 'sqlite', 'data/app.db');
INSERT INTO saved_connection (id, name, connectionType, username, defaultDatabase, socketPathEnabled, socketPath)
VALUES (4, 'Socket', 'postgresql', 'clerk', 'shop', 1, '/var/run/postgresql');
";

/// Every text column, as `table.column`, or `table.column.id` for a row other than the first.
const FIELDS: &[Field] = &[
    field("connection_folder.name"),
    field("query_folder.name"),
    field("favorite_query.title"),
    field("saved_connection.name"),
    field("saved_connection.connectionType"),
    host("saved_connection.host"),
    field("saved_connection.username"),
    field("saved_connection.defaultDatabase"),
    field("saved_connection.password"),
    host("saved_connection.sshHost"),
    field("saved_connection.sshUsername"),
    field("saved_connection.sshMode"),
    field("saved_connection.sshKeyfile"),
    field("saved_connection.sshPassword"),
    field("saved_connection.sshKeyfilePassword"),
    host("saved_connection.sshBastionHost"),
    field("saved_connection.sshBastionUsername"),
    field("saved_connection.sshBastionMode"),
    field("saved_connection.sshBastionKeyfile"),
    field("saved_connection.sshBastionPassword"),
    field("saved_connection.sshBastionKeyfilePassword"),
    field("saved_connection.sslCaFile"),
    field("saved_connection.sslCertFile"),
    field("saved_connection.sslKeyFile"),
    field("saved_connection.labelColor"),
    field("saved_connection.iamAuthOptions"),
    field("saved_connection.azureAuthOptions"),
    host("saved_connection.socketPath.4"),
    host("saved_connection.host.2"),
    field("saved_connection.username.2"),
    field("saved_connection.defaultDatabase.2"),
    field("saved_connection.defaultDatabase.3"),
];

/// The one text column that is not swept: a query is copied byte for byte.
const COPIED: &str = "favorite_query.text";

fn open(dir: &Path) -> Connection {
    Connection::open(dir.join("app.db")).unwrap()
}

/// The fixture on disk with `changes` made, each a field and its new text.
fn folder(changes: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let db = open(dir.path());
    db.execute_batch(SCHEMA).unwrap();
    for (at, text) in changes {
        let parts: Vec<&str> = at.split('.').collect();
        let (table, column) = (parts[0], parts[1]);
        let id = parts.get(2).copied().unwrap_or("1");
        let sql = format!("UPDATE \"{table}\" SET \"{column}\" = ?1 WHERE id = {id}");
        assert_eq!(db.execute(&sql, [text]).unwrap(), 1, "{at}");
    }
    dir
}

fn read(dir: &Path) -> ImportSet {
    let opts = BeekeeperOptions::new();
    read_beekeeper(dir, &opts).unwrap().into_parts().0
}

fn skipped(at: &str, text: &str) -> Vec<String> {
    skips(&read(folder(&[(at, text)]).path()))
}

#[test]
fn the_fixture_as_written_imports_whole() {
    let dir = folder(&[]);
    let set = read(dir.path());
    assert_eq!(skips(&set), [""; 0]);
    let names: Vec<&str> = set.connections().iter().map(|c| c.name()).collect();
    assert_eq!(names, ["shop", "orders", "lite", "socket"]);
    assert_eq!(leaks(&set), [""; 0]);
}

#[test]
fn a_login_in_any_column_reaches_no_file_path_or_report() {
    sweep(FIELDS, |at, shape| read(folder(&[(at, shape)]).path()));
}

#[test]
fn every_text_column_of_the_fixture_is_swept() {
    let dir = folder(&[]);
    let db = open(dir.path());
    let sql = "SELECT m.name || '.' || c.name FROM sqlite_master m, pragma_table_info(m.name) c
               WHERE m.type = 'table' AND (c.type LIKE '%char%' OR c.type LIKE '%text%')";
    let mut query = db.prepare(sql).unwrap();
    let columns = query.query_map([], |row| row.get::<_, String>(0)).unwrap();
    let columns: Vec<String> = columns.map(Result::unwrap).collect();
    assert!(columns.contains(&COPIED.to_owned()));
    // A field of a later row ends in that row's id.
    let name = |f: &Field| f.at.splitn(3, '.').take(2).collect::<Vec<_>>().join(".");
    let listed = |column: &String| FIELDS.iter().any(|f| name(f) == *column);
    let missed: Vec<_> = columns
        .iter()
        .filter(|c| !listed(c) && *c != COPIED)
        .collect();
    assert!(missed.is_empty(), "{missed:?}");
}

#[test]
fn a_login_skips_the_connection_and_names_the_field() {
    for (at, text, want) in [
        ("saved_connection.host", "x@h", "host"),
        ("saved_connection.socketPath.4", "/tmp/x@h", "host"),
        ("saved_connection.host.2", "u:x@h", "host"),
        ("saved_connection.username.2", "u:x", "user"),
        (
            "saved_connection.defaultDatabase.2",
            "d?password=x",
            "database",
        ),
        ("saved_connection.defaultDatabase.3", "x?password=x", "path"),
        ("saved_connection.sshHost", "admin:pw", "ssh_host"),
        ("saved_connection.sshUsername", "ops:pw", "ssh_user"),
        ("saved_connection.sshBastionHost", "pw@h", "ssh_jump"),
        ("saved_connection.sshBastionUsername", "edge:pw", "ssh_jump"),
        (
            "saved_connection.sshKeyfile",
            "-----BEGIN KEY-----",
            "ssh_identity_file",
        ),
    ] {
        let want = format!("may_hold_secret:{want}");
        assert_eq!(skipped(at, text), [want], "{at} = {text}");
    }
}

#[test]
fn one_bad_connection_is_reported_and_all_else_imports() {
    let dir = folder(&[("saved_connection.host", "u:zq9marker7@h")]);
    let more = "INSERT INTO favorite_query VALUES (2, 'More', 'select 2', NULL)";
    open(dir.path()).execute_batch(more).unwrap();
    let set = read(dir.path());
    assert_eq!(skips(&set), ["may_hold_secret:host"]);
    assert_eq!(set.skipped()[0].subject(), "Shop");
    let names: Vec<&str> = set.connections().iter().map(|c| c.name()).collect();
    assert_eq!(names, ["orders", "lite", "socket"]);
    let queries: Vec<_> = set.queries().iter().map(|q| q.relative()).collect();
    assert_eq!(
        queries,
        [Path::new("Reports/Top.sql"), Path::new("More.sql")]
    );
    assert_eq!(leaks(&set), [""; 0]);
}

#[test]
fn a_query_title_or_folder_that_holds_a_login_becomes_query() {
    let changes = [
        ("favorite_query.title", "u:zq9marker7@h"),
        ("query_folder.name", "x?password=zq9marker7"),
    ];
    let dir = folder(&changes);
    let set = read(dir.path());
    assert_eq!(leaks(&set), [""; 0]);
    assert_eq!(set.queries()[0].relative(), Path::new("query/query.sql"));
    let all = warnings(&set);
    for want in ["left_out:query_name", "left_out:folder"] {
        assert_eq!(all.iter().filter(|w| *w == want).count(), 1, "{all:?}");
    }
}

#[test]
fn a_connection_name_or_folder_that_holds_a_login_is_left_out() {
    let changes = [
        ("saved_connection.name", "u:x@h"),
        ("connection_folder.name", "u:x@h"),
    ];
    let dir = folder(&changes);
    let set = read(dir.path());
    let c = &set.connections()[0];
    assert_eq!(
        (c.name(), c.source_name()),
        ("datasource", "(name withheld #1)")
    );
    assert_eq!(c.draft().folder(), None);
    let all = warnings(&set);
    for want in ["left_out:name", "left_out:folder"] {
        assert_eq!(all.iter().filter(|w| *w == want).count(), 1, "{all:?}");
    }
}
