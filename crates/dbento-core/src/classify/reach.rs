//! What a Postgres read reaches by name, for the volatility check.

#[cfg(test)]
use crate::parse_stack::NoTree;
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
/// resolve as a function call on the row (`t.f` as `f(t)`). `pg_reach` returns each list
/// sorted with each name once.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PgReach {
    pub(crate) funcs: Vec<(String, String)>,
    pub(crate) ops: Vec<(String, String)>,
    pub(crate) rels: Vec<(String, String)>,
    pub(crate) types: Vec<(String, String)>,
    pub(crate) attrs: Vec<String>,
}

impl PgReach {
    /// The same names with each list sorted and each name once; pairs stay whole.
    fn deduped(mut self) -> PgReach {
        for list in [
            &mut self.funcs,
            &mut self.ops,
            &mut self.rels,
            &mut self.types,
        ] {
            list.sort_unstable();
            list.dedup();
        }
        self.attrs.sort_unstable();
        self.attrs.dedup();
        self
    }
}

/// Collects every function, operator, relation, type and attribute name `sql` reaches, each
/// list sorted with each name once, or `None` when it does not parse or names one in a form
/// the check cannot look up.
#[cfg(not(test))]
pub(crate) fn pg_reach(sql: &str) -> Option<PgReach> {
    with_pg_tree(sql, pg_tree_reach)
        .ok()
        .flatten()
        .map(PgReach::deduped)
}

/// Under test, every read also runs the JSON walk and must reach exactly what the streaming
/// walk does, before dedup. An unread tree stays `None`, since tests inject that failure on
/// purpose.
#[cfg(test)]
pub(crate) fn pg_reach(sql: &str) -> Option<PgReach> {
    let (new, old) = with_pg_tree(sql, both_reaches).ok()?;
    assert_eq!(new, old, "{}", start_of(sql));
    new.map(PgReach::deduped)
}

/// `pg_reach` for the differential tests, except that a tree read that panicked fails the
/// test, so a panicking walk cannot pass as `None` matching `None`.
#[cfg(test)]
pub(super) fn assert_same_reach(sql: &str) -> Option<PgReach> {
    let start = start_of(sql);
    match with_pg_tree(sql, both_reaches) {
        Ok((new, old)) => {
            assert_eq!(new, old, "{start}");
            new
        }
        Err(NoTree::Unread) => panic!("the tree read panicked: {start}"),
        Err(NoTree::Unparsable) => None,
    }
}

/// The reach of one parsed tree under the streaming walk, then under the JSON walk.
#[cfg(test)]
fn both_reaches(parsed: &pg_query::ParseResult) -> (Option<PgReach>, Option<PgReach>) {
    (pg_tree_reach(parsed), oracle::json_tree_reach(parsed))
}

/// The first 80 characters of `sql`, to name a failing statement without splitting a char.
#[cfg(test)]
fn start_of(sql: &str) -> String {
    sql.chars().take(80).collect()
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

#[cfg(test)]
mod corpus;

#[cfg(test)]
mod props;
