//! A login typed into any field of a DataGrip project stays out of the import.
use super::{DataGripOptions, read_datagrip};
use crate::import::ImportSet;
use crate::import::leak_check::{Field, field, host, leaks, skips, sweep, warnings};
use roxmltree::Document;
use std::path::Path;
use tempfile::TempDir;

const SOURCES: &str = r#"<project version="4"><component name="DataSourceManagerImpl">
<data-source source="LOCAL" name="{pg.name}" uuid="id-pg" group="{pg.group}">
  <driver-ref>{pg.driver}</driver-ref><jdbc-url>{pg.url}</jdbc-url>
  <driver-properties><property name="currentSchema" value="{pg.schema}"/><property name="{pg.property}" value="{pg.value}"/></driver-properties>
</data-source>
<data-source source="LOCAL" name="{my.name}" uuid="id-my">
  <driver-ref>{my.driver}</driver-ref><jdbc-url>{my.url}</jdbc-url></data-source>
<data-source source="LOCAL" name="{lite.name}" uuid="id-lite">
  <driver-ref>{lite.driver}</driver-ref><jdbc-url>{lite.url}</jdbc-url><working-dir>{lite.dir}</working-dir></data-source>
<data-source source="LOCAL" name="{odd.name}" uuid="id-odd">
  <jdbc-driver>{odd.class}</jdbc-driver><jdbc-url>{odd.url}</jdbc-url></data-source>
</component></project>"#;

const LOCAL: &str = r#"<project version="4"><component name="dataSourceStorageLocal">
<data-source name="{pg.name}" uuid="id-pg">
  <user-name>{pg.user}</user-name><auth-provider>{pg.auth}</auth-provider>
  <ssh-properties><enabled>true</enabled><ssh-config-id>{pg.ssh}</ssh-config-id></ssh-properties>
  <ssl-config><enabled>true</enabled><mode>{pg.tls}</mode><ca-cert>{pg.ca}</ca-cert>
    <client-cert>{pg.cert}</client-cert><client-key>{pg.key}</client-key></ssl-config>
</data-source>
<data-source name="{my.name}" uuid="id-my"><user-name>{my.user}</user-name></data-source>
</component></project>"#;

const SSH: &str = r#"<project version="4"><component name="SshConfigs"><configs>
<sshConfig id="gate" host="{ssh.host}" port="{ssh.port}" username="{ssh.user}" authType="{ssh.auth}"
  keyPath="{ssh.key}" connectionConfig="{ssh.config}"/>
</configs></component></project>"#;

const FOREST: &str = r#"<project version="4"><component name="db-forest-configuration"><data>1:0:f1:{lite.folder}
----------------------------------------
2:1:id-lite</data></component></project>"#;

const COLORS: &str = r#"<project version="4"><component name="DatabaseColorSettings"><colors>
<entry key="id-my" value="{my.color}"/></colors></component></project>"#;

const MAPPING: &str = r#"<project version="4"><component name="DataSourcePerFileMappings">
<file url="{map.url}" value="id-pg"/><file url="file://$PROJECT_DIR$/../{map.outside}.sql" value="id-pg"/>
</component></project>"#;

const FILES: [(&str, &str); 6] = [
    ("dataSources.xml", SOURCES),
    ("dataSources.local.xml", LOCAL),
    ("sshConfigs.xml", SSH),
    ("db-forest-config.xml", FOREST),
    ("databaseColors.xml", COLORS),
    ("data_source_mapping.xml", MAPPING),
];

/// Every `{field}` of the files above with the text it holds as written.
const FIELDS: &[(Field, &str)] = &[
    (field("pg.name"), "Shop"),
    (field("pg.group"), "Prod/EU"),
    (field("pg.driver"), "postgresql"),
    (host("pg.url"), "jdbc:postgresql://db.example/shop"),
    (field("pg.schema"), "app"),
    (field("pg.property"), "loggerLevel"),
    (field("pg.value"), "OFF"),
    (field("pg.user"), "clerk"),
    (field("pg.auth"), "pgpass"),
    (field("pg.ssh"), "gate"),
    (field("pg.tls"), "REQUIRE"),
    (field("pg.ca"), "/nonexistent/ca.pem"),
    (field("pg.cert"), "/nonexistent/c.pem"),
    (field("pg.key"), "/nonexistent/k.pem"),
    (field("my.name"), "Orders"),
    (field("my.driver"), "mysql.8"),
    (host("my.url"), "jdbc:mysql://db.example/orders"),
    (field("my.user"), "clerk"),
    (field("my.color"), "Mauve"),
    (field("lite.name"), "Lite"),
    (field("lite.driver"), "sqlite.xerial"),
    (field("lite.url"), "jdbc:sqlite:app.db"),
    (field("lite.dir"), "data"),
    (field("lite.folder"), "Local"),
    (field("odd.name"), "Odd"),
    (field("odd.class"), "oracle.jdbc.OracleDriver"),
    (host("odd.url"), "jdbc:oracle:x"),
    (host("ssh.host"), "gate.example"),
    (field("ssh.port"), "22"),
    (field("ssh.user"), "ops"),
    (field("ssh.auth"), "KEY_PAIR"),
    (field("ssh.key"), "/k"),
    (field("ssh.config"), "{\"serverAliveInterval\":30}"),
    (field("map.url"), "file://$PROJECT_DIR$/queries/top.sql"),
    (field("map.outside"), "away"),
];

/// Text of the files that is no field a person types, with why it is not swept.
const FIXED: &[(&str, &str)] = &[
    ("project@version", "the file format"),
    ("component@name", "which reader takes the component"),
    ("data-source@source", "written by the client"),
    ("data-source@uuid", "an id the client generates"),
    ("property@name", "a property this fixture needs by name"),
    ("enabled#text", "a flag"),
    ("sshConfig@id", "an id the client generates"),
    ("entry@key", "a data source's id"),
    ("file@value", "a data source's id"),
];

/// The fixture on disk with `changes` made, each a field and its new text.
fn project(changes: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let idea = dir.path().join(".idea");
    std::fs::create_dir_all(&idea).unwrap();
    for (name, template) in FILES {
        let mut xml = template.to_owned();
        for (field, written) in FIELDS {
            let changed = changes.iter().find(|(at, _)| *at == field.at);
            let text = changed.map_or(*written, |(_, text)| text);
            let text = text.replace('&', "&amp;").replace('<', "&lt;");
            let text = text.replace('"', "&quot;");
            xml = xml.replace(&format!("{{{}}}", field.at), &text);
        }
        std::fs::write(idea.join(name), xml).unwrap();
    }
    let queries = dir.path().join("queries");
    std::fs::create_dir(&queries).unwrap();
    std::fs::write(queries.join("top.sql"), "select 1;\n").unwrap();
    dir
}

fn read(dir: &Path) -> ImportSet {
    read_datagrip(dir, &DataGripOptions::new()).unwrap()
}

/// The skips of the fixture with `changes` made, without the two it always has.
fn skipped(changes: &[(&str, &str)]) -> Vec<String> {
    let mut all = skips(&read(project(changes).path()));
    all.retain(|s| s != ODD && s != "outside_root");
    all
}

const ODD: &str = "unsupported_driver:oracle.jdbc.OracleDriver";

#[test]
fn the_fixture_as_written_imports_whole() {
    let dir = project(&[]);
    let set = read(dir.path());
    assert_eq!(skips(&set), [ODD, "outside_root"]);
    let names: Vec<&str> = set.connections().iter().map(|c| c.name()).collect();
    assert_eq!(names, ["shop", "orders", "lite"]);
    assert_eq!(leaks(&set), [""; 0]);
}

#[test]
fn a_login_in_any_field_reaches_no_file_path_or_report() {
    let fields: Vec<Field> = FIELDS
        .iter()
        .map(|(f, _)| Field {
            at: f.at,
            host: f.host,
        })
        .collect();
    sweep(&fields, |at, shape| read(project(&[(at, shape)]).path()));
}

#[test]
fn every_string_of_the_fixture_is_swept_or_named_as_fixed() {
    let mut missed = Vec::new();
    for (file, xml) in FILES {
        let doc = Document::parse(xml).unwrap();
        for node in doc.descendants().filter(|n| n.is_element()) {
            let tag = node.tag_name().name();
            let attributes = node.attributes();
            let mut texts: Vec<(String, &str)> = attributes
                .map(|a| (format!("{tag}@{}", a.name()), a.value()))
                .collect();
            let text = node.text().filter(|t| !t.trim().is_empty());
            texts.extend(text.map(|t| (format!("{tag}#text"), t)));
            for (place, text) in texts {
                let swept = FIELDS
                    .iter()
                    .any(|(f, _)| text.contains(&format!("{{{}}}", f.at)));
                let fixed = FIXED.iter().any(|(name, _)| *name == place);
                if !swept && !fixed {
                    missed.push(format!("{file}: {place}"));
                }
            }
        }
    }
    assert!(missed.is_empty(), "{missed:?}");
}

#[test]
fn one_bad_connection_is_reported_and_all_else_imports() {
    let bad = [("pg.schema", "u:zq9marker7@h")];
    let dir = project(&bad);
    std::fs::write(dir.path().join("queries/more.sql"), "select 2;\n").unwrap();
    let set = read(dir.path());
    assert_eq!(skipped(&bad), ["may_hold_secret:settings"]);
    assert_eq!(set.skipped()[0].subject(), "Shop");
    let names: Vec<&str> = set.connections().iter().map(|c| c.name()).collect();
    assert_eq!(names, ["orders", "lite"]);
    // The query of the skipped connection still imports, bound to none.
    let queries = set
        .queries()
        .iter()
        .map(|q| (q.relative().to_str(), q.connection()));
    let queries: Vec<_> = queries.collect();
    let want = [(Some("more.sql"), None), (Some("top.sql"), None)];
    assert_eq!(queries, want);
    assert_eq!(leaks(&set), [""; 0]);
}

#[test]
fn a_path_is_judged_before_its_macros_and_its_working_folder() {
    let url = |path: &str| format!("jdbc:sqlite:{path}");
    for (path, dir, want) in [
        ("//u:pa$S3cr$@h", "data", vec!["may_hold_secret:path"]),
        ("u:x@h", "data", vec!["may_hold_secret:path"]),
        ("app.db", "u:x@h", vec!["may_hold_secret:path"]),
        ("//u:pa?ss@h", "data", vec!["may_hold_secret:path"]),
        ("u:pa?ss%40h", "data", vec!["may_hold_secret:path"]),
        ("C:\\u:pa?ss@h", "data", vec!["may_hold_secret:path"]),
        ("u:pa$S3cr$?ss@h", "data", vec!["may_hold_secret:path"]),
        ("app.db?cache=shared", "data", vec![]),
        ("pa$S3cr$@h", "data", vec!["unknown_macro:$"]),
        ("$MODULE$/a.db", "data", vec!["unknown_macro:$MODULE$"]),
        ("/srv/app.db", "u:x@h", vec![]),
        ("C:\\a@b.db", "data", vec![]),
    ] {
        let got = skipped(&[("lite.url", &url(path)), ("lite.dir", dir)]);
        assert_eq!(got, want, "{path} in {dir}");
    }
}

#[cfg(unix)] // Windows allows no `:` in a name
#[test]
fn an_existing_file_in_the_working_folder_imports_whatever_its_name() {
    let dir = project(&[("lite.url", "jdbc:sqlite:a:b@c.db")]);
    std::fs::create_dir(dir.path().join("data")).unwrap();
    let file = dir.path().join("data/a:b@c.db");
    std::fs::write(&file, "").unwrap();
    let set = read(dir.path());
    let paths: Vec<_> = set.connections().iter().map(|c| c.draft().path()).collect();
    assert!(paths.contains(&file.to_str()), "{paths:?}");
}

#[test]
fn a_dropped_postgres_parameter_is_named_only_when_it_is_no_piece_of_a_password() {
    for (query, want) in [
        ("loginTimeout=5", "loginTimeout"),
        ("password=ab&cd", "unnamed"),
        ("password=ab&cd=ef", "unnamed"),
        ("password=ab&loginTimeout=5", "loginTimeout"),
    ] {
        let url = format!("jdbc:postgresql://db.example/shop?{query}");
        let set = read(project(&[("pg.url", &url)]).path());
        let all = warnings(&set);
        let dropped: Vec<&str> = all
            .iter()
            .filter_map(|w| w.strip_prefix("dropped_parameter:"))
            .filter(|name| *name != "loggerLevel" && !name.starts_with("ssh."))
            .collect();
        assert_eq!(dropped, [want], "{query}");
    }
}

#[test]
fn a_postgres_url_cut_inside_a_password_is_refused() {
    for url in [
        "jdbc:postgresql://u:12?x@h/d",
        "jdbc:postgresql://u:12?x%40h/d",
    ] {
        assert_eq!(skipped(&[("pg.url", url)]), ["invalid_url"], "{url}");
    }
    let named = "jdbc:postgresql://db.example/shop?ApplicationName=me%40desk";
    assert_eq!(skipped(&[("pg.url", named)]), [""; 0]);
}

#[test]
fn an_ssh_setting_with_a_login_for_its_key_is_not_named() {
    let config = "{\"u:zq9marker7@h\":1}";
    let set = read(project(&[("ssh.config", config)]).path());
    assert_eq!(leaks(&set), [""; 0]);
    assert!(warnings(&set).contains(&"dropped_parameter:ssh.unnamed".to_owned()));
}

#[test]
fn a_name_or_folder_that_holds_a_login_is_left_out_and_the_connection_kept() {
    let set = read(project(&[("pg.name", "u:x@h"), ("pg.group", "u:x@h")]).path());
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

#[cfg(unix)] // Windows allows no `:` in a name
#[test]
fn a_query_console_or_folder_named_like_a_login_is_skipped_under_its_parent() {
    let dir = project(&[]);
    let queries = dir.path().join("queries");
    let config = TempDir::new().unwrap();
    let consoles = config.path().join("consoles/db/id-pg");
    std::fs::create_dir_all(&consoles).unwrap();
    std::fs::create_dir(queries.join("x;password=zq9marker7")).unwrap();
    for file in [
        queries.join("u:zq9marker7@h.sql"),
        queries.join("u:zq9marker7@h.txt"),
        queries.join("x;password=zq9marker7/a.sql"),
        consoles.join("u%3Azq9marker7%40h.sql"),
        consoles.join("console.sql"),
    ] {
        std::fs::write(file, "select 1;").unwrap();
    }
    let opts = DataGripOptions::new().config_dirs(vec![config.path().to_owned()]);
    let set = read_datagrip(dir.path(), &opts).unwrap();
    assert_eq!(leaks(&set), [""; 0]);
    let refused = set
        .skipped()
        .iter()
        .filter(|s| s.reason().code() == "may_hold_secret");
    let subjects: Vec<&str> = refused.map(|s| s.subject()).collect();
    let (queries, consoles) = (
        queries.display().to_string(),
        consoles.display().to_string(),
    );
    assert_eq!(subjects, [&queries, &queries, &consoles]);
    assert_eq!(set.queries().len(), 2, "top.sql and console.sql");
}
