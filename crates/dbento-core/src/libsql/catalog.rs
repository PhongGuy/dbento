//! The libsql catalog: SQLite's own catalog queries, each sent as one pipeline on a throwaway
//! stream that ends in `close`, so it never touches the session's baton or an owed cursor.

use serde_json::{Value, json};

use super::client::{Client, HttpError, StreamResult};
use super::value::{Cell, HValue, cell};
use crate::introspect::{
    ColumnMeta, IntrospectError, RELATION_CAP, Relation, RelationKind, RelationList, RelationRef,
    SchemaInfo, capped,
};
use crate::session::ExecuteError;
use crate::sqlite::{COLUMNS_SQL, KNOWN_SCHEMA_SQL, SCHEMAS_SQL, relations_sql};

pub(crate) async fn schemas(client: &Client) -> Result<Vec<SchemaInfo>, IntrospectError> {
    let results = throwaway(client, vec![execute(SCHEMAS_SQL, &[])]).await?;
    rows(results.first())?
        .into_iter()
        .map(|row| Ok(SchemaInfo::new(text(row.first())?)))
        .collect()
}

/// The tables and views of `schema`, capped at `RELATION_CAP`; an unknown schema has none.
pub(crate) async fn relations(
    client: &Client,
    schema: &str,
) -> Result<RelationList, IntrospectError> {
    let limit = json!({"type": "integer", "value": (RELATION_CAP + 1).to_string()});
    let requests = vec![
        execute(KNOWN_SCHEMA_SQL, &[text_arg(schema)]),
        execute(&relations_sql(schema), &[limit]),
    ];
    let results = throwaway(client, requests).await?;
    if !known(results.first())? {
        return Ok(RelationList::new(Vec::new(), false));
    }
    let items = rows(results.get(1))?
        .into_iter()
        .map(|row| {
            let kind = match row.get(1) {
                Some(Cell::Text(t)) if t == "view" => RelationKind::View,
                Some(Cell::Null | Cell::Number(_) | Cell::Text(_) | Cell::Bytes(_)) | None => {
                    RelationKind::Table
                }
            };
            Ok(Relation::new(text(row.first())?, kind))
        })
        .collect::<Result<Vec<_>, IntrospectError>>()?;
    Ok(capped(items))
}

/// `rel`'s columns as `sqlite.rs` reads them; an unknown schema or relation has none.
pub(crate) async fn columns(
    client: &Client,
    rel: &RelationRef,
) -> Result<Vec<ColumnMeta>, IntrospectError> {
    let requests = vec![
        execute(KNOWN_SCHEMA_SQL, &[text_arg(rel.schema())]),
        execute(COLUMNS_SQL, &[text_arg(rel.name()), text_arg(rel.schema())]),
    ];
    let results = throwaway(client, requests).await?;
    if !known(results.first())? {
        return Ok(Vec::new());
    }
    rows(results.get(1))?
        .into_iter()
        .map(|row| {
            // Never out of range: SQLite caps a table at 32767 columns.
            let pk = u16::try_from(integer(row.get(4))?).ok().filter(|&p| p > 0);
            let default = match row.get(3) {
                Some(Cell::Null) => None,
                other => Some(text(other)?),
            };
            Ok(ColumnMeta::new(
                text(row.first())?,
                text(row.get(1))?,
                integer(row.get(2))? == 0,
                pk,
                default,
            ))
        })
        .collect()
}

/// An `execute` request for `sql` with positional `args`, asking for its rows.
pub(crate) fn execute(sql: &str, args: &[Value]) -> Value {
    json!({"type": "execute", "stmt": {"sql": sql, "args": args, "want_rows": true}})
}

fn text_arg(value: &str) -> Value {
    json!({"type": "text", "value": value})
}

/// Sends `requests` and a `close` with no baton; an HTTP failure is an unexpected answer.
async fn throwaway(
    client: &Client,
    mut requests: Vec<Value>,
) -> Result<Vec<StreamResult>, IntrospectError> {
    requests.push(json!({"type": "close"}));
    match client.pipeline(None, &requests).await {
        Ok(pipeline) => Ok(pipeline.results),
        Err(e) => Err(IntrospectError::Unexpected {
            message: unanswered(e),
        }),
    }
}

/// An HTTP failure as text; the client already redacted the token from anything it quotes.
fn unanswered(e: HttpError) -> String {
    match e {
        HttpError::Status {
            status,
            excerpt,
            error,
            ..
        } => format!("HTTP {status}: {}", error.unwrap_or(excerpt)),
        HttpError::Io { message, .. } | HttpError::Tls(message) | HttpError::Protocol(message) => {
            message
        }
    }
}

/// The rows of one `execute` result: its error is the statement's, a missing or misshapen
/// answer is unexpected.
pub(crate) fn rows(result: Option<&StreamResult>) -> Result<Vec<Vec<Cell>>, IntrospectError> {
    let response = match result {
        Some(StreamResult::Ok(response)) => response,
        Some(StreamResult::Error { code, message }) => {
            return Err(ExecuteError::database(code.clone(), message.clone()).into());
        }
        None => {
            return Err(unexpected(
                "the server answered fewer results than it was sent",
            ));
        }
    };
    let raw = response
        .pointer("/result/rows")
        .ok_or_else(|| unexpected("an execute result has no rows"))?;
    // `HValue` keeps numbers as raw JSON text, which only a text deserializer can hand it.
    let wire: Vec<Vec<HValue>> = serde_json::from_str(&raw.to_string())
        .map_err(|e| unexpected(&format!("the rows are not Hrana values: {e}")))?;
    wire.iter()
        .map(|row| {
            row.iter()
                .map(|v| cell(v).map_err(|e| unexpected(&ExecuteError::from(e).to_string())))
                .collect()
        })
        .collect()
}

/// The answer of `KNOWN_SCHEMA_SQL`.
fn known(result: Option<&StreamResult>) -> Result<bool, IntrospectError> {
    let rows = rows(result)?;
    Ok(integer(rows.first().and_then(|r| r.first()))? != 0)
}

pub(crate) fn text(c: Option<&Cell>) -> Result<String, IntrospectError> {
    match c {
        Some(Cell::Text(t)) => Ok(t.clone()),
        Some(Cell::Null | Cell::Number(_) | Cell::Bytes(_)) | None => {
            Err(unexpected("a catalog column is not text"))
        }
    }
}

pub(crate) fn integer(c: Option<&Cell>) -> Result<i64, IntrospectError> {
    match c {
        Some(Cell::Number(n)) => n
            .parse()
            .map_err(|_| unexpected("a catalog column is not an integer")),
        Some(Cell::Null | Cell::Text(_) | Cell::Bytes(_)) | None => {
            Err(unexpected("a catalog column is not an integer"))
        }
    }
}

fn unexpected(message: &str) -> IntrospectError {
    IntrospectError::Unexpected {
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests;
