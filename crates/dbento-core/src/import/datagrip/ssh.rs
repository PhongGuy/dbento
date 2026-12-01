//! Reading DataGrip's `sshConfigs.xml` files and mapping one entry to a tunnel draft.

use super::DataGripError;
use super::xml::{parse, read_text};
use crate::SshAuth;
use crate::import::model::{SkipReason, SshDraft, SshGap, WarningKind};
use crate::import::pg::parse_port;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One `<sshConfig>` entry, every attribute as written.
#[derive(Debug, Default, Clone)]
pub(crate) struct RawSshConfig {
    pub(crate) host: String,
    pub(crate) port: Option<String>,
    pub(crate) username: Option<String>,
    pub(crate) auth_type: Option<String>,
    pub(crate) key_path: Option<String>,
    pub(crate) connection_config: Option<String>,
}

/// By id: `<idea>/sshConfigs.xml`, then each `<dir>/options/sshConfigs.xml` in order; first id
/// wins; a missing file is empty; malformed XML is `DataGripError::Xml`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read_ssh_configs(
    idea: &Path,
    ssh_config_dirs: &[PathBuf],
) -> Result<HashMap<String, RawSshConfig>, DataGripError> {
    let files = std::iter::once(idea.join("sshConfigs.xml")).chain(
        ssh_config_dirs
            .iter()
            .map(|d| d.join("options").join("sshConfigs.xml")),
    );
    let mut found = HashMap::new();
    for path in files {
        let Some(text) = read_text(&path, false)? else {
            continue;
        };
        let doc = parse(&path, &text)?;
        for node in doc.descendants().filter(|n| n.has_tag_name("sshConfig")) {
            let Some(id) = node.attribute("id").filter(|id| !id.is_empty()) else {
                continue;
            };
            let attr = |name| node.attribute(name).map(str::to_owned);
            found.entry(id.to_owned()).or_insert_with(|| RawSshConfig {
                host: attr("host").unwrap_or_default(),
                port: attr("port"),
                username: attr("username").filter(|u| !u.is_empty()),
                auth_type: attr("authType"),
                key_path: attr("keyPath").filter(|k| !k.is_empty()),
                connection_config: attr("connectionConfig"),
            });
        }
    }
    Ok(found)
}

/// The tunnel `cfg` describes, unvalidated, with a warning per setting it drops. A proxy, or a
/// `connectionConfig` that cannot be read, is `Proxy`; a port of 0 is unset and any other
/// bad port is `SshTunnel(BadHost)`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn tunnel(cfg: &RawSshConfig) -> Result<(SshDraft, Vec<WarningKind>), SkipReason> {
    let mut warnings = Vec::new();
    let dropped = |key: &str| WarningKind::DroppedParameter(format!("ssh.{key}"));
    // A port of 0 is DataGrip's "unset", as a missing one is.
    let port = match cfg.port.as_deref() {
        None | Some("0") => None,
        Some(p) => parse_port(p).map_err(|_| SkipReason::SshTunnel(SshGap::BadHost))?,
    };

    // OPEN_SSH leaves sign-in to `~/.ssh/config`; no type with a key path means a key.
    let auth = match cfg.auth_type.as_deref() {
        Some("PASSWORD") => Some(SshAuth::Password),
        Some("KEY_PAIR") => Some(SshAuth::Key),
        None if cfg.key_path.is_some() => Some(SshAuth::Key),
        Some("OPEN_SSH") | None => None,
        Some(_) => {
            warnings.push(dropped("authType"));
            None
        }
    };
    // A key path counts only under key auth, and one through an IDE macro such as
    // `$USER_HOME$` cannot be written as given; either way it is dropped with a warning.
    let identity_file = match &cfg.key_path {
        Some(path) if auth == Some(SshAuth::Key) && !path.contains('$') => Some(path.clone()),
        Some(_) => {
            warnings.push(dropped("keyPath"));
            None
        }
        None => None,
    };

    if let Some(text) = &cfg.connection_config {
        let Ok(Value::Object(config)) = serde_json::from_str(text) else {
            return Err(SkipReason::Proxy);
        };
        // Fail safe: anything but an absent, null or empty proxy host may be a proxy.
        let no_proxy = match config.get("proxyParams") {
            None | Some(Value::Null) => true,
            Some(Value::Object(params)) => match params.get("proxyHost") {
                None | Some(Value::Null) => true,
                Some(Value::String(h)) => h.is_empty(),
                Some(_) => false,
            },
            Some(_) => false,
        };
        if !no_proxy {
            return Err(SkipReason::Proxy);
        }
        let mut keys: Vec<&String> = config.keys().filter(|k| *k != "proxyParams").collect();
        keys.sort();
        warnings.extend(keys.into_iter().map(|k| dropped(k)));
    }

    let draft = SshDraft {
        host: cfg.host.clone(),
        port,
        user: cfg.username.clone(),
        auth,
        identity_file,
        jump: None,
    };
    Ok((draft, warnings))
}

#[cfg(test)]
mod tests;
