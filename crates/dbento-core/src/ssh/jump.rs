//! The jump chain in front of an SSH server, built with `ssh -J`'s rules from whichever
//! resolver reads each hop: the first entry's own jumps come before it, later entries are
//! taken as they are, and a loop, an over-long route or a repeated endpoint refuses.

use super::resolve::{MAX_JUMPS, SshHop, SshResolveError};
use crate::workspace::JumpSpec;

/// Resolves one jump entry to a hop. `honour_own` says whether the hop's own ProxyJump is read
/// (only for the first entry at each level); the second value is that ProxyJump's entries,
/// empty when not honoured, absent or `none`.
pub(super) type ResolveHop<'a> =
    dyn FnMut(&JumpSpec, bool) -> Result<(SshHop, Vec<JumpSpec>), SshResolveError> + 'a;

/// The hops, outermost first, for a target reached through `entries`.
/// `target_alias` is `ssh.host` (the bottom of the loop stack); `target_end` is the resolved
/// `(host_name, port)` for the duplicate check. Empty `entries` returns an empty chain.
pub(super) fn build_chain(
    target_alias: &str,
    target_end: (&str, u16),
    entries: &[JumpSpec],
    resolve_hop: &mut ResolveHop<'_>,
) -> Result<Vec<SshHop>, SshResolveError> {
    let refuse = |message: String| SshResolveError::Jump {
        alias: target_alias.to_owned(),
        message,
    };
    let mut stack = vec![target_alias.to_owned()];
    let mut chain = Vec::new();
    expand(&mut stack, entries, resolve_hop, &mut chain).map_err(|e| e.into_error(&refuse))?;

    // Two hops (or a hop and the target) on one endpoint mean the route doubles back.
    let mut seen = vec![(target_end.0.to_ascii_lowercase(), target_end.1)];
    for hop in &chain {
        let end = (hop.host_name.to_ascii_lowercase(), hop.port);
        if seen.contains(&end) {
            let host = if hop.host_name.contains(':') {
                format!("[{}]", hop.host_name)
            } else {
                hop.host_name.clone()
            };
            return Err(refuse(format!(
                "`{host}:{}` appears twice in the route",
                hop.port
            )));
        }
        seen.push(end);
    }
    Ok(chain)
}

/// Raw ProxyJump words (ssh2-config's split list, or `ssh -G`'s line split on `,`) as entries:
/// a single `none` (any case) is empty; otherwise each goes through `JumpSpec::parse`, and the
/// first bad one is the error text "ProxyJump entry `<e>`: <why>".
pub(super) fn parse_entries(raw: &[&str]) -> Result<Vec<JumpSpec>, String> {
    if let [only] = raw
        && only.eq_ignore_ascii_case("none")
    {
        return Ok(Vec::new());
    }
    raw.iter()
        .map(|e| JumpSpec::parse(e).map_err(|why| format!("ProxyJump entry `{e}`: {why}")))
        .collect()
}

/// Why expansion stopped: a chain-shape refusal the caller words, or a hop's own error.
enum Stop {
    Shape(String),
    Hop(SshResolveError),
}

impl Stop {
    fn into_error(self, refuse: &impl Fn(String) -> SshResolveError) -> SshResolveError {
        match self {
            Stop::Shape(message) => refuse(message),
            Stop::Hop(e) => e,
        }
    }
}

fn too_long() -> Stop {
    Stop::Shape(format!("more than {MAX_JUMPS} jump hosts"))
}

/// Appends the route through `entries` to `chain`: the first entry's own route, the first
/// entry, then the rest without their own routes. `stack` holds the aliases being expanded.
fn expand(
    stack: &mut Vec<String>,
    entries: &[JumpSpec],
    resolve_hop: &mut ResolveHop<'_>,
    chain: &mut Vec<SshHop>,
) -> Result<(), Stop> {
    let Some((first, rest)) = entries.split_first() else {
        return Ok(());
    };
    for entry in entries {
        if stack.iter().any(|a| a.eq_ignore_ascii_case(entry.host())) {
            return Err(Stop::Shape(format!("loop through `{}`", entry.host())));
        }
    }
    // The target sits at the bottom of the stack, so it may hold MAX_JUMPS hops at most.
    if stack.len() > MAX_JUMPS {
        return Err(too_long());
    }
    let (hop, own) = resolve_hop(first, true).map_err(Stop::Hop)?;
    stack.push(first.host().to_owned());
    expand(stack, &own, resolve_hop, chain)?;
    stack.pop();
    chain.push(hop);
    for entry in rest {
        if chain.len() >= MAX_JUMPS {
            return Err(too_long());
        }
        let (hop, _) = resolve_hop(entry, false).map_err(Stop::Hop)?;
        chain.push(hop);
    }
    if chain.len() > MAX_JUMPS {
        return Err(too_long());
    }
    Ok(())
}
