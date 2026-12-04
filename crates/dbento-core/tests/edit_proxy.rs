//! Writing a connection's `[connections.<name>.proxy]` table through `plan_edit`.
use crate::edit::ws;
use dbento_core::{
    Color, ConnectionSpec, Edit, EditError, ProxyKind, ProxySpec, SshSpec, Workspace, plan_edit,
};
use std::path::{Path, PathBuf};

const BASE: &str = "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n\n[connections.b]\nengine = \"sqlite\"\npath = \"b.db\"\n";
const WITH_PROXY: &str = "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.a.proxy]\ntype = \"socks5\" # corp\nhost = \"proxy.corp\"\nport = 1080\nuser = \"alice\"\n\n[connections.b]\nengine = \"sqlite\"\npath = \"b.db\"\n";

fn put(
    w: &Workspace,
    previous: Option<&str>,
    name: &str,
    spec: ConnectionSpec,
) -> Result<String, EditError> {
    plan_edit(
        w,
        &Edit::PutConnection {
            previous: previous.map(Into::into),
            name: name.into(),
            spec,
        },
    )
    .map(|p| p.new_text().to_owned())
}

#[test]
fn connection_spec_reads_the_proxy_table() {
    let (_d, w) = ws(WITH_PROXY);
    let mut want = ProxySpec::new(ProxyKind::Socks5, "proxy.corp", 1080);
    want.user = Some("alice".into());
    assert_eq!(w.connection_spec("a").unwrap().proxy, Some(want));
    assert_eq!(w.connection_spec("b").unwrap().proxy, None);
}

#[test]
fn a_duplicate_writes_the_same_proxy_table_after_its_keys() {
    let (_d, w) = ws(WITH_PROXY);
    let s = w.connection_spec("a").unwrap();
    assert_eq!(
        put(&w, None, "a-copy", s).unwrap(),
        format!(
            "{WITH_PROXY}\n[connections.a-copy]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.a-copy.proxy]\ntype = \"socks5\"\nhost = \"proxy.corp\"\nport = 1080\nuser = \"alice\"\n"
        )
    );
}

#[test]
fn an_edit_of_another_key_keeps_the_proxy_table_byte_for_byte() {
    let (_d, w) = ws(WITH_PROXY);
    let mut s = w.connection_spec("a").unwrap();
    s.user = Some("v".into());
    assert_eq!(
        put(&w, Some("a"), "a", s).unwrap(),
        WITH_PROXY.replace("user = \"u\"", "user = \"v\"")
    );
}

#[test]
fn a_changed_proxy_value_keeps_its_comment() {
    let (_d, w) = ws(WITH_PROXY);
    let mut s = w.connection_spec("a").unwrap();
    s.proxy.as_mut().unwrap().kind = ProxyKind::HttpConnect;
    assert_eq!(
        put(&w, Some("a"), "a", s).unwrap(),
        WITH_PROXY.replace("type = \"socks5\" # corp", "type = \"http\" # corp")
    );
}

#[test]
fn adding_a_proxy_puts_its_table_right_under_the_entry() {
    let (_d, w) = ws(BASE);
    let mut s = w.connection_spec("a").unwrap();
    s.proxy = Some(ProxySpec::new(ProxyKind::HttpConnect, "proxy.corp", 3128));
    assert_eq!(
        put(&w, Some("a"), "a", s).unwrap(),
        BASE.replace(
            "user = \"u\"\n",
            "user = \"u\"\n[connections.a.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\n"
        )
    );
}

#[test]
fn clearing_the_proxy_removes_its_table() {
    let (_d, w) = ws(WITH_PROXY);
    let mut s = w.connection_spec("a").unwrap();
    s.proxy = None;
    assert_eq!(put(&w, Some("a"), "a", s).unwrap(), BASE);
}

#[test]
fn a_rename_carries_the_proxy_table() {
    let (_d, w) = ws(WITH_PROXY);
    let s = w.connection_spec("a").unwrap();
    assert_eq!(
        put(&w, Some("a"), "z", s).unwrap(),
        WITH_PROXY
            .replace("[connections.a]", "[connections.z]")
            .replace("[connections.a.proxy]", "[connections.z.proxy]")
    );
}

#[test]
fn adding_ssh_to_a_proxied_connection_keeps_both_tables() {
    let (_d, w) = ws(WITH_PROXY);
    let mut s = w.connection_spec("a").unwrap();
    s.ssh = Some(SshSpec::new("bastion"));
    let text = put(&w, Some("a"), "a", s).unwrap();
    assert!(
        text.contains("[connections.a.proxy]\ntype = \"socks5\" # corp\n"),
        "{text}"
    );
    assert!(
        text.contains("[connections.a.ssh]\nhost = \"bastion\"\n"),
        "{text}"
    );
    let back =
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap();
    let a = back.declared("a").unwrap();
    assert!(a.ssh().is_some() && a.proxy().is_some());
}

#[test]
fn an_inline_proxy_table_is_refused_only_when_the_edit_changes_it() {
    let text = BASE.replace(
        "user = \"u\"\n",
        "user = \"u\"\nproxy = { type = \"socks5\", host = \"p\", port = 1080 }\n",
    );
    let (_d, w) = ws(&text);
    let mut s = w.connection_spec("a").unwrap();
    s.read_only = Some(true);
    assert!(put(&w, Some("a"), "a", s.clone()).is_ok());
    s.proxy.as_mut().unwrap().port = 1081;
    assert_eq!(
        put(&w, Some("a"), "a", s),
        Err(EditError::Unmergeable {
            entry: "a.proxy".into()
        })
    );
}

#[test]
fn a_color_edit_keeps_the_proxy_table_byte_for_byte() {
    let (_d, w) = ws(WITH_PROXY);
    let mut s = w.connection_spec("a").unwrap();
    s.color = Some(Color::Red);
    let out = put(&w, Some("a"), "a", s).unwrap();
    let block = |t: &str| {
        let start = t.find("[connections.a.proxy]").unwrap();
        let end = t.find("[connections.b]").unwrap();
        t[start..end].to_owned()
    };
    assert_eq!(block(&out), block(WITH_PROXY));
    assert!(out.contains("color = \"red\""), "{out}");
}
