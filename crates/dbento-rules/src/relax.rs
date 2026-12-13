//! The safety-relaxation rules: a push that weakens a production safeguard of a connection that
//! exists on both sides of `dbento.toml`.

use std::collections::BTreeMap;

use dbento_workspace::{ConnectionConfig, TlsMode, Workspace};
use potluck_kind::{Code, Finding};

use crate::detail::{MAX_DETAIL, cap, segment};

// A production safeguard: the rule that reports weakening it, its key, and whether a
// connection's change from `old` to `new` weakens it.
struct Safeguard {
    rule: &'static str,
    key: &'static str,
    relaxed: fn(&ConnectionConfig, &ConnectionConfig) -> bool,
}

// Report order: read_only, the production colour, TLS, the TLS CA, then the write prompt.
const SAFEGUARDS: [Safeguard; 5] = [
    Safeguard {
        rule: "relax_read_only",
        key: "read_only",
        relaxed: read_only_dropped,
    },
    Safeguard {
        rule: "relax_color",
        key: "color",
        relaxed: production_dropped,
    },
    Safeguard {
        rule: "relax_tls",
        key: "tls",
        relaxed: tls_turned_off,
    },
    Safeguard {
        rule: "change_tls_ca",
        key: "tls_ca",
        relaxed: tls_ca_added_or_changed,
    },
    Safeguard {
        rule: "relax_confirm_writes",
        key: "confirm_writes",
        relaxed: write_prompt_dropped,
    },
];

fn read_only_dropped(old: &ConnectionConfig, new: &ConnectionConfig) -> bool {
    old.read_only() && !new.read_only()
}

fn production_dropped(old: &ConnectionConfig, new: &ConnectionConfig) -> bool {
    old.is_production() && !new.is_production()
}

// The effective mode decides, so a host moved onto loopback with `tls` unwritten counts too.
fn tls_turned_off(old: &ConnectionConfig, new: &ConnectionConfig) -> bool {
    old.tls() == Some(TlsMode::Verify) && new.tls() == Some(TlsMode::Off)
}

// A new or different CA path changes who the connection trusts; removing the path is not
// flagged.
fn tls_ca_added_or_changed(old: &ConnectionConfig, new: &ConnectionConfig) -> bool {
    new.tls_ca().is_some() && old.tls_ca() != new.tls_ca()
}

// The effective setting decides, so leaving red with the prompt unwritten drops it too.
fn write_prompt_dropped(old: &ConnectionConfig, new: &ConnectionConfig) -> bool {
    old.confirms_writes() && !new.confirms_writes()
}

/// One finding per relaxed safeguard, in the order `relax_read_only`, `relax_color`, `relax_tls`,
/// `change_tls_ca`, `relax_confirm_writes`, each listing the relaxed connections' keys in name
/// order.
pub(crate) fn relaxations(old: &Workspace, new: &Workspace) -> Vec<Finding> {
    let new_by_name: BTreeMap<&str, &ConnectionConfig> =
        new.connections().iter().map(|c| (c.name(), c)).collect();
    let shared: BTreeMap<&str, (&ConnectionConfig, &ConnectionConfig)> = old
        .connections()
        .iter()
        .filter_map(|o| Some((o.name(), (o, *new_by_name.get(o.name())?))))
        .collect();

    SAFEGUARDS
        .iter()
        .filter_map(|guard| {
            let entries: Vec<String> = shared
                .iter()
                .filter(|(_, (o, n))| (guard.relaxed)(o, n))
                .map(|(name, _)| format!("connections.{}.{}", segment(name), guard.key))
                .collect();
            (!entries.is_empty()).then(|| {
                Finding::new(Code::SafetyRelaxation, guard.rule, "dbento.toml")
                    .with_detail(&join_within_cap(&entries))
            })
        })
        .collect()
}

// Whole entries only, so a reader never sees half a key; a lone oversize entry is cut instead.
fn join_within_cap(entries: &[String]) -> String {
    let mut out = String::new();
    for entry in entries {
        let added = if out.is_empty() {
            entry.len()
        } else {
            entry.len() + 1
        };
        if out.len() + added > MAX_DETAIL {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(entry);
    }
    if out.is_empty() {
        return entries.first().map_or_else(String::new, |e| cap(e.clone()));
    }
    out
}
