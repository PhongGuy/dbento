//! What a Postgres read reaches by name, for the volatility check.

use crate::parse_stack::with_pg_tree;

mod walker;

#[cfg(test)]
mod oracle;

#[cfg(test)]
#[cfg(target_os = "linux")]
mod memory;

/// The catalog objects a read can reach by name, for the volatility check; see
/// `postgres::READ_CHECK_SQL`. Each name is a (schema, name) pair, the schema empty when
/// unqualified. `attrs` are qualified column names past the first part, which Postgres may
/// resolve as a function call on the row (`t.f` as `f(t)`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PgReach {
    pub(crate) funcs: Vec<(String, String)>,
    pub(crate) ops: Vec<(String, String)>,
    pub(crate) rels: Vec<(String, String)>,
    pub(crate) types: Vec<(String, String)>,
    pub(crate) attrs: Vec<String>,
}

/// Collects every function, operator, relation, type and attribute name `sql` reaches, or
/// `None` when it does not parse or names one in a form the check cannot look up.
pub(crate) fn pg_reach(sql: &str) -> Option<PgReach> {
    with_pg_tree(sql, pg_tree_reach).ok().flatten()
}

/// `pg_reach` of a parsed script.
fn pg_tree_reach(parsed: &pg_query::ParseResult) -> Option<PgReach> {
    // pg_query's own walker skips some expression nodes, such as ARRAY[...], so the whole
    // tree is walked in its serialized form instead.
    let (reach, ctes) = walker::reach_of(&parsed.protobuf)?;
    Some(drop_ctes(reach, &ctes))
}

/// Drops the unqualified relations that name one of `ctes`: a CTE's name in FROM is no
/// catalog relation.
fn drop_ctes(mut reach: PgReach, ctes: &[String]) -> PgReach {
    reach
        .rels
        .retain(|(schema, name)| !(schema.is_empty() && ctes.contains(name)));
    reach
}

#[cfg(test)]
mod tests;
