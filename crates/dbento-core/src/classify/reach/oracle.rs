//! The reach walk over a `serde_json::Value` copy of the tree: the test oracle the streaming
//! walk is checked against.

use pg_query::protobuf::SubLinkType;
use serde_json::Value;

use super::{PgReach, drop_ctes};

/// The JSON walk's `pg_tree_reach`: copies the tree to a `Value`, then walks it.
#[expect(
    dead_code,
    reason = "the shadow checks against pg_tree_reach come next"
)]
pub(super) fn json_tree_reach(parsed: &pg_query::ParseResult) -> Option<PgReach> {
    let tree = serde_json::to_value(&parsed.protobuf).ok()?;
    let (reach, ctes) = json_reach_of(&tree)?;
    Some(drop_ctes(reach, &ctes))
}

/// The reach of a serialized tree and the CTE names it defines, before CTE filtering.
pub(super) fn json_reach_of(tree: &Value) -> Option<(PgReach, Vec<String>)> {
    let mut reach = PgReach::default();
    let mut ctes = Vec::new();
    reach_walk(tree, &mut reach, &mut ctes)?;
    Some((reach, ctes))
}

/// Adds what one serialized node names to `reach`, then walks every child.
pub(super) fn reach_walk(value: &Value, reach: &mut PgReach, ctes: &mut Vec<String>) -> Option<()> {
    let map = match value {
        Value::Array(items) => {
            return items.iter().try_for_each(|v| reach_walk(v, reach, ctes));
        }
        Value::Object(map) => map,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => return Some(()),
    };
    let eq = || (String::new(), "=".to_owned());
    for (key, node) in map {
        match key.as_str() {
            "FuncCall" => reach.funcs.push(json_qualified(&node["funcname"])?),
            "AExpr" => {
                let (schema, name) = json_qualified(&node["name"])?;
                // BETWEEN is named by its keyword and compares with >= and <=.
                if name.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    reach.ops.push((schema.clone(), ">=".to_owned()));
                    reach.ops.push((schema, "<=".to_owned()));
                } else {
                    reach.ops.push((schema, name));
                }
            }
            // `x IN (SELECT ...)` carries no operator name but compares with =.
            "SubLink" if json_strings(&node["oper_name"]).is_empty() => {
                if node["sub_link_type"] == SubLinkType::AnySublink as i32 {
                    reach.ops.push(eq());
                }
            }
            "SubLink" => reach.ops.push(json_qualified(&node["oper_name"])?),
            "SortBy" if !json_strings(&node["use_op"]).is_empty() => {
                reach.ops.push(json_qualified(&node["use_op"])?);
            }
            // USING, NATURAL and `CASE x WHEN` compare with an = they do not name.
            "JoinExpr"
                if node["is_natural"] == true
                    || node["using_clause"]
                        .as_array()
                        .is_some_and(|u| !u.is_empty()) =>
            {
                reach.ops.push(eq());
            }
            "CaseExpr" if !node["arg"].is_null() => reach.ops.push(eq()),
            "RangeVar" => reach.rels.push((
                node["schemaname"].as_str()?.to_owned(),
                node["relname"].as_str()?.to_owned(),
            )),
            "TypeName" | "type_name" if node.is_object() => {
                reach.types.push(json_qualified(&node["names"])?);
            }
            "ColumnRef" => {
                let fields = json_strings(&node["fields"]);
                reach.attrs.extend(fields.into_iter().skip(1));
            }
            "AIndirection" => reach.attrs.extend(json_strings(&node["indirection"])),
            "CommonTableExpr" => ctes.push(node["ctename"].as_str()?.to_owned()),
            _ => {}
        }
        reach_walk(node, reach, ctes)?;
    }
    Some(())
}

/// The String nodes of a serialized node list, skipping any other kind.
pub(super) fn json_strings(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["node"]["String"]["sval"].as_str().map(str::to_owned))
        .collect()
}

/// A serialized dotted name as (schema, name); a catalog prefix is dropped. `None` past
/// three parts or for a part that is not a plain name.
pub(super) fn json_qualified(list: &Value) -> Option<(String, String)> {
    let items = list.as_array()?;
    let parts = json_strings(list);
    if parts.len() != items.len() {
        return None;
    }
    match parts.as_slice() {
        [name] => Some((String::new(), name.clone())),
        [schema, name] | [_, schema, name] => Some((schema.clone(), name.clone())),
        _ => None,
    }
}
