//! Sharing signed-in SSH links among the sessions of one connection.

use super::link::{SshLink, known_hosts_digest};
use super::{ResolvedSsh, SshEnv, SshPrompter};
use crate::pool::Pool;
use crate::secrets::SshSecrets;
use crate::session::ConnectError;
use crate::workspace::{ConnectionConfig, ProxyConfig};
use futures_util::FutureExt as _;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Signed-in SSH links shared by the sessions of one connection and its derived children.
/// Cheap to clone; clones share. The pool holds no secret and no link alive.
#[derive(Clone, Default)]
pub struct SshLinks(Arc<Pool<LinkKey, SshLink, ConnectError>>);

impl fmt::Debug for SshLinks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshLinks")
            .field("slots", &self.0.len())
            .finish()
    }
}

impl SshLinks {
    /// Whether `self` and `other` are clones of one pool.
    #[doc(hidden)]
    pub fn same(&self, other: &SshLinks) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The live link for this tunnel and secret owner, the sign-in already under way for it,
    /// or a new one. Without a key (an unreadable known_hosts) the link is the caller's alone.
    pub(crate) async fn link(
        &self,
        ws_dir: &Path,
        conn: &ConnectionConfig,
        resolved: &ResolvedSsh,
        env: &SshEnv,
        secrets: &SshSecrets,
        prompter: Option<&SshPrompter>,
    ) -> Result<Arc<SshLink>, ConnectError> {
        let Some(key) = link_key(ws_dir, conn, resolved, env, prompter.is_some()) else {
            return SshLink::open(conn, resolved, env, secrets, prompter)
                .await
                .map(Arc::new);
        };
        // The attempt owns its inputs, so the pool keeps no secret once it ends.
        let (conn, resolved, env) = (conn.clone(), resolved.clone(), env.clone());
        let (secrets, prompter) = (secrets.clone(), prompter.cloned());
        self.0
            .get_or_open(key, move || {
                async move {
                    SshLink::open(&conn, &resolved, &env, &secrets, prompter.as_ref())
                        .await
                        .map(Arc::new)
                }
                .boxed()
            })
            .await
    }
}

/// What two sessions must agree on to ride one link: the workspace, the connection whose
/// login it is, every resolved SSH setting, the proxy the first server is reached through,
/// where SSH reads from, which host keys are trusted, and whether a person can answer prompts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct LinkKey {
    workspace: PathBuf,
    owner: String,
    resolved: ResolvedSsh,
    proxy: Option<ProxyConfig>,
    env: SshEnv,
    known_hosts: [u8; 32],
    prompting: bool,
}

/// None when a known_hosts file cannot be read: the caller opens unshared and the handshake
/// reports it.
pub(super) fn link_key(
    ws_dir: &Path,
    conn: &ConnectionConfig,
    resolved: &ResolvedSsh,
    env: &SshEnv,
    prompting: bool,
) -> Option<LinkKey> {
    Some(LinkKey {
        workspace: ws_dir.to_path_buf(),
        owner: conn.secret_owner().to_owned(),
        resolved: resolved.clone(),
        proxy: conn.proxy().cloned(),
        env: env.clone(),
        known_hosts: known_hosts_digest(env).ok()?,
        prompting,
    })
}

#[cfg(test)]
mod tests {
    use super::{LinkKey, link_key};
    use crate::{SshEnv, SshHome, Workspace, resolve_ssh};
    use std::path::PathBuf;

    const TOML: &str = "dbento = 1\n\
        [connections.a]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"app\"\nuser = \"app\"\ndatabases = \"all\"\n\
        [connections.a.ssh]\nhost = \"bastion\"\nuser = \"ops\"\n\
        [connections.b]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"app\"\nuser = \"app\"\n\
        [connections.b.ssh]\nhost = \"bastion\"\nuser = \"ops\"\n";

    struct Fixture {
        _dir: tempfile::TempDir,
        ws: Workspace,
        env: SshEnv,
        user_known: PathBuf,
        dbento_known: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let ws_dir = dir.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(ws_dir.join("dbento.toml"), TOML).unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let dbento_known = dir.path().join("known_hosts");
        Fixture {
            ws: Workspace::open(&ws_dir).unwrap(),
            env: SshEnv::new(SshHome::new(&home, "tester"), &dbento_known),
            user_known: home.join(".ssh").join("known_hosts"),
            dbento_known,
            _dir: dir,
        }
    }

    /// The key `name` (declared or derived) shares under.
    fn key(f: &Fixture, name: &str, prompting: bool) -> Option<LinkKey> {
        let conn = f.ws.connection(name).unwrap();
        let resolved = resolve_ssh(&conn, f.ws.dir(), f.env.home()).unwrap();
        link_key(f.ws.dir(), &conn, &resolved, &f.env, prompting)
    }

    #[test]
    fn a_connection_and_its_derived_child_share_a_key_and_nothing_else_does() {
        let f = fixture();
        let a = key(&f, "a", true).unwrap();
        assert_eq!(
            key(&f, "a", true),
            Some(a.clone()),
            "the same connection again"
        );
        assert_eq!(
            key(&f, "a/other", true),
            Some(a.clone()),
            "its child rides its login"
        );
        assert_ne!(
            key(&f, "b", true),
            Some(a.clone()),
            "the same login on another connection"
        );
        assert_ne!(
            key(&f, "a", false),
            Some(a),
            "a session that cannot ask a person"
        );
    }

    #[test]
    fn a_trust_or_forget_in_either_known_hosts_file_changes_the_key() {
        let f = fixture();
        let before = key(&f, "a", true).unwrap();
        std::fs::write(&f.dbento_known, "bastion ssh-ed25519 AAAA\n").unwrap();
        let trusted = key(&f, "a", true).unwrap();
        assert_ne!(trusted, before, "Dbento's file changed");
        std::fs::write(&f.user_known, "other ssh-ed25519 AAAA\n").unwrap();
        assert_ne!(
            key(&f, "a", true).unwrap(),
            trusted,
            "the user's file changed"
        );
        std::fs::write(&f.dbento_known, "").unwrap();
        std::fs::remove_file(&f.user_known).unwrap();
        assert_eq!(
            key(&f, "a", true).unwrap(),
            before,
            "an empty file hashes as a missing one"
        );
    }

    #[test]
    fn which_file_holds_a_line_is_part_of_the_key() {
        let f = fixture();
        std::fs::write(&f.user_known, "h ssh-ed25519 AAAA\n").unwrap();
        let in_user = key(&f, "a", true).unwrap();
        std::fs::remove_file(&f.user_known).unwrap();
        std::fs::write(&f.dbento_known, "h ssh-ed25519 AAAA\n").unwrap();
        assert_ne!(
            key(&f, "a", true).unwrap(),
            in_user,
            "the line moved to Dbento's file"
        );
    }

    #[test]
    fn an_unreadable_known_hosts_file_skips_the_pool() {
        let f = fixture();
        std::fs::create_dir_all(&f.dbento_known).unwrap();
        assert_eq!(
            key(&f, "a", true),
            None,
            "a directory cannot be read as a file"
        );
    }

    #[test]
    fn the_proxy_in_front_is_part_of_the_key() {
        let f = fixture();
        let with = |table: &str| {
            std::fs::write(f.ws.dir().join("dbento.toml"), format!("{TOML}{table}")).unwrap();
            let ws = Workspace::open(f.ws.dir()).unwrap();
            let conn = ws.connection("a").unwrap();
            let resolved = resolve_ssh(&conn, ws.dir(), f.env.home()).unwrap();
            link_key(ws.dir(), &conn, &resolved, &f.env, true).unwrap()
        };
        let table = "[connections.a.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n";
        let none = with("");
        assert_eq!(
            Some(none.clone()),
            key(&f, "a", true),
            "no proxy keys as before"
        );
        let http = with(table);
        assert_ne!(http, none, "a proxy added");
        assert_eq!(with(table), http, "the same proxy again");
        for (from, to) in [
            ("\"http\"", "\"socks5\""),
            ("proxy.corp", "proxy2.corp"),
            ("3128", "3129"),
            ("\"alice\"", "\"bob\""),
        ] {
            assert_ne!(with(&table.replace(from, to)), http, "{to}");
        }
    }
}
