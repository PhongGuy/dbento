//! The edit target of a relation: its columns with their cast types and writability, and
//! the columns that identify one row.

use crate::introspect::{ColumnMeta, IntrospectError, RelationRef, quote_ident};
use crate::mysql::MysqlDriver;
use crate::mysql::catalog::{self as my_catalog, rel_filter};
use crate::postgres::{PgDriver, cell};
use crate::rowedit::{PrintSettings, Sort};
use crate::session::Driver;
use crate::sqlite::{SqliteDriver, known_schema};
use crate::workspace::Engine;
use tokio_postgres::Client;

/// One column of an edit target.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditColumn {
    meta: ColumnMeta,
    cast_type: String,
    editable: bool,
    insertable: bool,
    key_binary: bool,
    key_desc: bool,
    collation: Option<String>,
    labels: Vec<String>,
}

impl EditColumn {
    pub(crate) fn new(meta: ColumnMeta, cast_type: String, editable: bool) -> Self {
        Self {
            meta,
            cast_type,
            editable,
            insertable: editable,
            key_binary: false,
            key_desc: false,
            collation: None,
            labels: Vec::new(),
        }
    }

    /// The column with its declared collation set; BINARY in any case is stored as None.
    pub(crate) fn with_collation(mut self, collation: Option<String>) -> Self {
        self.collation = collation.filter(|n| !n.eq_ignore_ascii_case("BINARY"));
        self
    }

    /// The column's declared collation as SQLite reports it, None for BINARY or when the column
    /// is not a table column. Always None off SQLite.
    pub fn collation(&self) -> Option<&str> {
        self.collation.as_deref()
    }

    /// The column with the labels of its Postgres enum type.
    pub(crate) fn with_labels(mut self, labels: Vec<String>) -> Self {
        self.labels = labels;
        self
    }

    /// The labels of a Postgres enum column in their declared order; empty for any other.
    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    /// The column with [`Self::key_binary`] set to `on`.
    pub(crate) fn with_key_binary(mut self, on: bool) -> Self {
        self.key_binary = on;
        self
    }

    /// The column as `Session::columns` describes it.
    pub fn meta(&self) -> &ColumnMeta {
        &self.meta
    }

    /// The column name.
    pub fn name(&self) -> &str {
        self.meta.name()
    }

    /// The type a value is cast to: on Postgres the quoted, schema-qualified catalog type
    /// without size modifiers or domains; on SQLite the declared type.
    pub fn cast_type(&self) -> &str {
        &self.cast_type
    }

    /// False for generated columns and `GENERATED ALWAYS` identity columns.
    pub fn editable(&self) -> bool {
        self.editable
    }

    /// False only for generated and `GENERATED ALWAYS` identity columns. Unlike `editable`, a
    /// MySQL relation refused for editing keeps its columns insertable.
    pub fn insertable(&self) -> bool {
        self.insertable
    }

    /// Whether the column's collation may equate values its primary key keeps apart, so a key
    /// comparison must name `COLLATE BINARY`. Only ever true on SQLite.
    pub(crate) fn key_binary(&self) -> bool {
        self.key_binary
    }

    /// The column with its key part declared DESC in the primary key index set to `on`.
    pub(crate) fn with_key_desc(mut self, on: bool) -> Self {
        self.key_desc = on;
        self
    }

    /// Whether the column's part of the primary key index is declared DESC.
    pub(crate) fn key_desc(&self) -> bool {
        self.key_desc
    }
}

/// Why a relation cannot be edited. `Display` reads as the tail of "Read-only: ...".
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotEditable {
    /// No primary key or usable unique key identifies a row.
    NoKey,
    /// The relation is a view.
    View,
    /// The relation is a sequence.
    Sequence,
    /// The storage engine cannot roll a change back.
    NonTransactional {
        /// The engine's name, as the server reports it.
        engine: String,
    },
    /// A MariaDB system-versioned table.
    SystemVersioned,
}

impl std::fmt::Display for NotEditable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoKey => f.write_str(
                "the table has no primary key or NOT NULL unique key that can identify a row",
            ),
            Self::View => f.write_str("views are not edited"),
            Self::Sequence => f.write_str("sequences are not edited"),
            Self::NonTransactional { engine } => {
                write!(f, "{engine} tables cannot roll back a change")
            }
            Self::SystemVersioned => f.write_str("system-versioned tables are not edited"),
        }
    }
}

/// A relation described for editing: its columns and how one row is identified.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditTarget {
    relation: RelationRef,
    engine: Engine,
    columns: Vec<EditColumn>,
    identity: Vec<String>,
    locators: Vec<String>,
    only: bool,
    returning: bool,
    pins: Vec<(String, String)>,
    pub(super) not_editable: Option<NotEditable>,
}

impl EditTarget {
    pub(crate) fn new(
        relation: RelationRef,
        engine: Engine,
        columns: Vec<EditColumn>,
        identity: Vec<String>,
        locators: Vec<String>,
        only: bool,
    ) -> Self {
        Self {
            relation,
            engine,
            columns,
            identity,
            locators,
            only,
            returning: true,
            pins: Vec::new(),
            not_editable: None,
        }
    }

    /// Why a MySQL relation cannot be edited; None on Postgres and SQLite, and on an
    /// editable MySQL table.
    pub fn not_editable(&self) -> Option<&NotEditable> {
        self.not_editable.as_ref()
    }

    /// Whether an UPDATE may return the identity; false for a Postgres table whose INSTEAD
    /// UPDATE rule refuses `RETURNING`.
    pub(crate) fn returning(&self) -> bool {
        self.returning
    }

    /// The output settings of the session that described the target, which an apply session
    /// takes on so key text parses and returns as that session's browse reads it.
    pub(crate) fn pins(&self) -> &[(String, String)] {
        &self.pins
    }

    /// The settings the session that described the target printed keys under, for
    /// `Session::check_print`; empty on an engine that has no such check.
    pub fn print_settings(&self) -> PrintSettings {
        if self.engine == Engine::Postgres {
            PrintSettings {
                values: self.pins.clone(),
            }
        } else {
            PrintSettings::default()
        }
    }

    /// The target as a session with these output settings would describe it.
    #[cfg(test)]
    pub(crate) fn with_pins(mut self, pins: &[(&str, &str)]) -> Self {
        self.pins = pins
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self
    }

    /// The relation edited.
    pub fn relation(&self) -> &RelationRef {
        &self.relation
    }

    /// The engine the relation lives in.
    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// The columns in table order, matching `SELECT *`.
    pub fn columns(&self) -> &[EditColumn] {
        &self.columns
    }

    /// The column named `name`, if any.
    pub fn column(&self, name: &str) -> Option<&EditColumn> {
        self.columns.iter().find(|c| c.name() == name)
    }

    /// The columns identifying a row, in key order; empty when rows cannot be edited.
    pub fn identity(&self) -> &[String] {
        &self.identity
    }

    /// Key column `name` as key comparisons and the key order write it: quoted, and compared by
    /// its bytes when its own collation could merge two keys.
    pub(crate) fn key_term(&self, name: &str) -> String {
        let quoted = quote_ident(self.engine, name);
        if self.column(name).is_some_and(EditColumn::key_binary) {
            format!("{quoted} COLLATE BINARY")
        } else {
            quoted
        }
    }

    /// A cursor `literal` for key column `name`, collated by its bytes when [`Self::key_term`]
    /// would be. The collation goes on the literal so a row value of bare columns can still
    /// search the key index.
    pub(crate) fn key_value(&self, name: &str, literal: String) -> String {
        if self.column(name).is_some_and(EditColumn::key_binary) {
            format!("{literal} COLLATE BINARY")
        } else {
            literal
        }
    }

    /// Key column `name` as a tiebreak of the browse order, in `dir` (`ASC` or `DESC`). SQLite
    /// sorts NULL smallest, so a descending tiebreak on a key that may hold NULL puts NULLs first,
    /// as ascending does, and the continuation past a non-NULL key cannot skip them. A `native`
    /// order keeps the plain term: its wrapped continuation reaches the NULLs on its own.
    pub(crate) fn key_order(&self, name: &str, dir: &str, native: bool) -> String {
        let nullable = self.column(name).is_some_and(|c| c.meta().nullable());
        if self.engine == Engine::Sqlite && dir == "DESC" && nullable && !native {
            format!("{} {dir} NULLS FIRST", self.key_term(name))
        } else {
            format!("{} {dir}", self.key_term(name))
        }
    }

    /// Whether key column `key` still separates rows tied on `sort`: every other column does,
    /// and the sort column itself only when its collation could merge two keys.
    pub(crate) fn breaks_ties(&self, key: &str, sort: &str) -> bool {
        key != sort || self.column(key).is_some_and(EditColumn::key_binary)
    }

    /// The rowid alias that breaks ties between NULL keys: Some on a SQLite target with a stable key
    /// where some key column is nullable, no key column has `key_binary`, and one of `rowid`,
    /// `_rowid_`, `oid` (first wins) matches no column name, compared without regard to case.
    pub(crate) fn row_tiebreak(&self) -> Option<&'static str> {
        // A keyless table's identity is the rowid itself, not a column, so it never gates in.
        let keys = || self.identity.iter().filter_map(|k| self.column(k));
        let gated = self.engine == Engine::Sqlite
            && self.stable_key()
            && keys().any(|c| c.meta().nullable())
            && !keys().any(EditColumn::key_binary);
        if !gated {
            return None;
        }
        ["rowid", "_rowid_", "oid"].into_iter().find(|a| {
            !self
                .columns
                .iter()
                .any(|c| c.name().eq_ignore_ascii_case(a))
        })
    }

    /// Whether a browse sorted by `sort` takes the native key order and the wrapped continuation:
    /// `row_tiebreak()` is Some, `sort.descending`, and `sort.column` is the first identity column.
    pub(crate) fn native_desc(&self, sort: &Sort) -> bool {
        self.row_tiebreak().is_some()
            && sort.descending
            && self.identity.first().is_some_and(|k| *k == sort.column)
    }

    /// The rowid term's direction in a browse running `descending`: "ASC" when `descending`
    /// equals the leading key column's `key_desc`, else "DESC", so the key index walks it in order.
    pub(crate) fn row_dir(&self, descending: bool) -> &'static str {
        let leading_desc = self
            .identity
            .first()
            .and_then(|k| self.column(k))
            .is_some_and(EditColumn::key_desc);
        if descending == leading_desc {
            "ASC"
        } else {
            "DESC"
        }
    }

    /// Whether rows can be identified, and so edited.
    pub fn has_identity(&self) -> bool {
        !self.identity.is_empty()
    }

    /// Rows are identified by a primary key or a SQLite rowid alias, which an UPDATE keeps.
    pub fn stable_key(&self) -> bool {
        self.has_identity() && !(self.engine == Engine::Postgres && !self.locators.is_empty())
    }

    /// Extra columns a browse selects before `*` to locate rows (`ctid, xmin` or a rowid alias).
    pub fn locators(&self) -> &[String] {
        &self.locators
    }

    /// Whether a browse can be ordered by `name`: any column, or a locator other than
    /// Postgres `xmin`, whose `xid` type has no ordering operator.
    pub fn sortable(&self, name: &str) -> bool {
        self.column(name).is_some()
            || (self.locators.iter().any(|l| l == name)
                && !(self.engine == Engine::Postgres && name == "xmin"))
    }

    /// Whether browse and edit statements name the relation with `ONLY`.
    pub fn only(&self) -> bool {
        self.only
    }
}

/// `$1` is the schema, `$2` the relation.
const PG_RELATION_SQL: &str = "SELECT c.relkind::text, c.relhassubclass, \
EXISTS (SELECT 1 FROM pg_catalog.pg_rewrite r \
        WHERE r.ev_class = c.oid AND r.ev_type = '2' AND r.is_instead) \
FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
WHERE n.nspname = $1::text AND c.relname = $2::text";

/// `$1` is the schema, `$2` the relation. The cast type resolves an array's element and a
/// domain chain to the ultimate base type, then takes the array type again, so a cast
/// neither truncates through a size modifier nor checks a domain.
const PG_EDIT_COLUMNS_SQL: &str = "\
SELECT a.attname::text,
       pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(ct.typname),
       a.attgenerated <> '' OR a.attidentity = 'a',
       ARRAY(SELECT l.enumlabel::text FROM pg_catalog.pg_enum l
             WHERE l.enumtypid = ct.oid ORDER BY l.enumsortorder)
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
LEFT JOIN pg_catalog.pg_type e ON e.typarray = t.oid
CROSS JOIN LATERAL (
    WITH RECURSIVE chain(oid, typtype, typbasetype) AS (
        SELECT x.oid, x.typtype, x.typbasetype FROM pg_catalog.pg_type x WHERE x.oid = coalesce(e.oid, t.oid)
        UNION ALL
        SELECT b.oid, b.typtype, b.typbasetype FROM chain ch JOIN pg_catalog.pg_type b ON b.oid = ch.typbasetype
        WHERE ch.typtype = 'd')
    SELECT chain.oid FROM chain WHERE chain.typtype <> 'd') base
JOIN pg_catalog.pg_type bt ON bt.oid = base.oid
JOIN pg_catalog.pg_type ct ON ct.oid = CASE WHEN e.oid IS NULL THEN bt.oid ELSE bt.typarray END
JOIN pg_catalog.pg_namespace cn ON cn.oid = ct.typnamespace
WHERE n.nspname = $1::text AND c.relname = $2::text AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum";

/// Describes a Postgres relation for editing; a missing relation is `Unexpected`.
pub(crate) async fn pg_edit_target(
    d: &mut PgDriver,
    rel: &RelationRef,
) -> Result<EditTarget, IntrospectError> {
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&rel.schema(), &rel.name()];
    let rows = d.catalog(PG_RELATION_SQL, &params).await?;
    let Some(row) = rows.first() else {
        return Err(missing(rel));
    };
    let (relkind, has_children) = (cell::<String>(row, 0)?, cell::<bool>(row, 1)?);
    let instead_update = cell::<bool>(row, 2)?;

    let metas = Driver::columns(d, rel).await?;
    let rows = d.catalog(PG_EDIT_COLUMNS_SQL, &params).await?;
    let labels = rows
        .iter()
        .map(|r| cell::<Vec<String>>(r, 3))
        .collect::<Result<Vec<_>, _>>()?;
    let extra = rows
        .iter()
        .map(|r| {
            Ok((
                cell::<String>(r, 0)?,
                cell::<String>(r, 1)?,
                !cell::<bool>(r, 2)?,
            ))
        })
        .collect::<Result<Vec<_>, IntrospectError>>()?;
    let columns: Vec<EditColumn> = zip_columns(metas, extra)?
        .into_iter()
        .zip(labels)
        .map(|(c, labels)| c.with_labels(labels))
        .collect();

    // Only plain and partitioned tables are edited; a keyless plain table falls back to its
    // physical row address, checked against xmin so a moved or rewritten row reads as gone.
    let table = matches!(relkind.as_str(), "r" | "p");
    let mut identity = if table {
        key_columns(&columns)
    } else {
        Vec::new()
    };
    let mut locators = Vec::new();
    if identity.is_empty() && relkind == "r" {
        identity = vec!["ctid".to_owned(), "xmin".to_owned()];
        locators.clone_from(&identity);
    }
    let only = relkind == "r" && has_children;
    let settings = d.catalog(PG_PINNED_SQL, &[]).await?;
    let pins = pg_settings(&settings)?.values;
    let mut target = EditTarget::new(
        rel.clone(),
        Engine::Postgres,
        columns,
        identity,
        locators,
        only,
    );
    // Any INSTEAD UPDATE rule, even one with its own RETURNING, gets the plain UPDATE.
    target.returning = !instead_update;
    target.pins = pins;
    Ok(target)
}

/// The browse session's settings that shape a type's output and input text.
const PG_PINNED: [&str; 6] = [
    "DateStyle",
    "IntervalStyle",
    "TimeZone",
    "extra_float_digits",
    "lc_monetary",
    "bytea_output",
];
const PG_PINNED_SQL: &str = "SELECT pg_catalog.current_setting('DateStyle'), \
pg_catalog.current_setting('IntervalStyle'), pg_catalog.current_setting('TimeZone'), \
pg_catalog.current_setting('extra_float_digits'), pg_catalog.current_setting('lc_monetary'), \
pg_catalog.current_setting('bytea_output')";

fn pg_settings(rows: &[tokio_postgres::Row]) -> Result<PrintSettings, IntrospectError> {
    let Some(row) = rows.first() else {
        return Ok(PrintSettings::default());
    };
    let values = PG_PINNED
        .iter()
        .enumerate()
        .map(|(i, name)| Ok(((*name).to_owned(), cell::<String>(row, i)?)));
    let values = values.collect::<Result<_, IntrospectError>>()?;
    Ok(PrintSettings { values })
}

/// The settings `pg_edit_target` notes, read in one request that is sent on the first poll; None
/// when the server does not answer them.
pub(crate) async fn pg_print_settings(client: &Client) -> Option<PrintSettings> {
    let rows = client.query_typed(PG_PINNED_SQL, &[]).await.ok()?;
    pg_settings(&rows).ok()
}

/// Describes a SQLite table or view for editing; an unknown schema or relation is `Unexpected`.
pub(crate) async fn sqlite_edit_target(
    d: &mut SqliteDriver,
    rel: &RelationRef,
) -> Result<EditTarget, IntrospectError> {
    let (schema, name) = (rel.schema().to_owned(), rel.name().to_owned());
    let found = d
        .introspect(move |c| {
            // The schema cannot be bound, so an unknown one is answered before it is quoted in.
            if !known_schema(c, &schema)? {
                return Ok(None);
            }
            // SQLite matches names without regard to case, so `FROM album` reaches `Album`;
            // the target takes the name as stored.
            let sql = format!(
                "SELECT type, name FROM {}.sqlite_schema \
                 WHERE name = ?1 COLLATE NOCASE AND type IN ('table', 'view')",
                quote_ident(Engine::Sqlite, &schema)
            );
            let found: Option<(String, String)> = rusqlite::OptionalExtension::optional(
                c.query_row(&sql, [&name], |r| Ok((r.get(0)?, r.get(1)?))),
            )?;
            let Some((kind, name)) = found else {
                return Ok(None);
            };
            // Hidden 2 and 3 are virtual and stored generated columns.
            let writable = c
                .prepare(
                    "SELECT name, hidden FROM pragma_table_xinfo(?1, ?2) \
                     WHERE hidden <> 1 ORDER BY cid",
                )?
                .query_map([&name, &schema], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        !matches!(r.get::<_, i64>(1)?, 2 | 3),
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let (loose, desc) = if kind == "table" {
                key_parts(c, &schema, &name)?
            } else {
                (Vec::new(), Vec::new())
            };
            // A column SQLite cannot describe (one of a virtual table) has no collation to
            // honour, so its error leaves it None instead of failing the target.
            let collations: Vec<Option<String>> = writable
                .iter()
                .map(|(column, _)| {
                    (kind == "table")
                        .then(|| {
                            c.column_metadata(Some(schema.as_str()), name.as_str(), column.as_str())
                                .ok()
                        })
                        .flatten()
                        .and_then(|(_, coll, ..)| coll)
                        .map(|coll| coll.to_string_lossy().into_owned())
                })
                .collect();
            Ok(Some((kind, name, writable, loose, desc, collations)))
        })
        .await?;
    let Some((kind, name, writable, loose, desc, collations)) = found else {
        return Err(missing(rel));
    };
    let rel = &RelationRef::new(rel.schema(), name);

    let metas = Driver::columns(d, rel).await?;
    // SQLite casts nothing, so the cast type is the declared one.
    let extra = writable
        .into_iter()
        .enumerate()
        .map(|(i, (n, w))| {
            let declared = metas.get(i).map_or("", |m| m.type_name());
            (n, declared.to_owned(), w)
        })
        .collect();
    let columns: Vec<EditColumn> = zip_columns(metas, extra)?
        .into_iter()
        .zip(collations)
        .map(|(c, coll)| {
            let on = loose.iter().any(|n| n == c.name());
            let down = desc.iter().any(|n| n == c.name());
            c.with_key_binary(on)
                .with_key_desc(down)
                .with_collation(coll)
        })
        .collect();

    // A keyless table is addressed by the first rowid alias no column shadows.
    let mut identity = Vec::new();
    let mut locators = Vec::new();
    if kind == "table" {
        identity = key_columns(&columns);
        if identity.is_empty() {
            let alias = ["rowid", "_rowid_", "oid"]
                .into_iter()
                .find(|a| !columns.iter().any(|c| c.name().eq_ignore_ascii_case(a)));
            if let Some(alias) = alias {
                identity = vec![alias.to_owned()];
                locators.clone_from(&identity);
            }
        }
    }
    Ok(EditTarget::new(
        rel.clone(),
        Engine::Sqlite,
        columns,
        identity,
        locators,
        false,
    ))
}

/// Two lists of a SQLite table's primary key columns, read from its key index: first those whose
/// own collation may equate values the key keeps apart (not BINARY, and some key part on the
/// column has another collation), then those whose key part is declared DESC. A rowid alias has
/// no key index, so it is never listed.
fn key_parts(
    c: &rusqlite::Connection,
    schema: &str,
    table: &str,
) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
    let parts = c
        .prepare(
            "SELECT part.name, part.coll, part.desc FROM pragma_index_list(?1, ?2) AS list \
             JOIN pragma_index_xinfo(list.name, ?2) AS part \
             WHERE list.origin = 'pk' AND part.key = 1",
        )?
        .query_map([table, schema], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut loose = Vec::new();
    let mut desc = Vec::new();
    for (column, key_collation, down) in parts {
        if down {
            desc.push(column.clone());
        }
        let (_, collation, ..) = c.column_metadata(Some(schema), table, &column)?;
        let collation = collation.as_deref().unwrap_or(c"BINARY").to_bytes();
        if !collation.eq_ignore_ascii_case(b"BINARY")
            && !collation.eq_ignore_ascii_case(key_collation.as_bytes())
        {
            loose.push(column);
        }
    }
    Ok((loose, desc))
}

/// Joins `Driver::columns` with the per-column `(name, cast type, editable)` read alongside
/// it; the two must name the same columns in the same order.
fn zip_columns(
    metas: Vec<ColumnMeta>,
    extra: Vec<(String, String, bool)>,
) -> Result<Vec<EditColumn>, IntrospectError> {
    if metas.len() != extra.len() {
        return Err(IntrospectError::Unexpected {
            message: format!("{} columns but {} cast types", metas.len(), extra.len()),
        });
    }
    metas
        .into_iter()
        .zip(extra)
        .map(|(meta, (name, cast, editable))| {
            if meta.name() == name {
                Ok(EditColumn::new(meta, cast, editable))
            } else {
                Err(IntrospectError::Unexpected {
                    message: format!("column {} read back as {name}", meta.name()),
                })
            }
        })
        .collect()
}

/// The primary key columns ordered by their position in the key.
fn key_columns(columns: &[EditColumn]) -> Vec<String> {
    let mut keyed: Vec<(u16, &str)> = columns
        .iter()
        .filter_map(|c| c.meta().primary_key().map(|p| (p, c.name())))
        .collect();
    keyed.sort_unstable();
    keyed.into_iter().map(|(_, n)| n.to_owned()).collect()
}

fn missing(rel: &RelationRef) -> IntrospectError {
    IntrospectError::Missing {
        relation: format!("{}.{}", rel.schema(), rel.name()),
    }
}

/// Describes a MySQL or MariaDB table for editing; a missing relation is `Missing`. A
/// relation that cannot be edited carries its reason, no identity and only read-only columns.
pub(crate) async fn mysql_edit_target(
    d: &mut MysqlDriver,
    rel: &RelationRef,
) -> Result<EditTarget, IntrospectError> {
    let fold = d.fold_names();
    let filter = rel_filter(rel, "TABLE_SCHEMA", "TABLE_NAME", fold);
    let tables = d
        .catalog(&format!(
            "SELECT t.TABLE_TYPE, t.ENGINE, e.TRANSACTIONS FROM information_schema.TABLES t \
             LEFT JOIN information_schema.ENGINES e ON e.ENGINE = t.ENGINE WHERE {}",
            rel_filter(rel, "t.TABLE_SCHEMA", "t.TABLE_NAME", fold)
        ))
        .await?;
    let Some(row) = tables.first() else {
        return Err(missing(rel));
    };
    let kind = my_catalog::text(row, 0)?;
    let engine = my_catalog::cell(row, 1)?.unwrap_or_default();
    let transactional = my_catalog::cell(row, 2)?.as_deref() == Some("YES");

    // Invisible columns stay out of `SELECT *`, so only the visible ones are grid columns;
    // all of them still count when picking the identity.
    let metas = Driver::columns(d, rel).await?;
    let extras = d
        .catalog(&format!(
            "SELECT COLUMN_NAME, EXTRA FROM information_schema.COLUMNS WHERE {filter} \
             ORDER BY ORDINAL_POSITION"
        ))
        .await?
        .iter()
        .map(|r| {
            Ok((
                my_catalog::text(r, 0)?,
                my_catalog::cell(r, 1)?.unwrap_or_default(),
            ))
        })
        .collect::<Result<Vec<_>, IntrospectError>>()?;
    let invisible = |name: &str| {
        extras
            .iter()
            .any(|(n, extra)| n == name && extra.contains("INVISIBLE"))
    };
    let visible: Vec<ColumnMeta> = metas
        .iter()
        .filter(|m| !invisible(m.name()))
        .cloned()
        .collect();
    let writable = extras
        .iter()
        .filter(|(n, _)| !invisible(n))
        .map(|(n, extra)| {
            let cast = visible
                .iter()
                .find(|m| m.name() == n)
                .map_or("", |m| m.type_name());
            let generated =
                extra.contains("STORED GENERATED") || extra.contains("VIRTUAL GENERATED");
            (n.clone(), cast.to_owned(), !generated)
        })
        .collect();
    let mut columns = zip_columns(visible, writable)?;

    let stats = d
        .catalog(&format!(
            "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME FROM information_schema.STATISTICS \
             WHERE {filter} ORDER BY CAST(INDEX_NAME AS BINARY), SEQ_IN_INDEX"
        ))
        .await?;
    let mut indexes: Vec<(String, bool, Vec<Option<String>>)> = Vec::new();
    for r in &stats {
        let name = my_catalog::text(r, 0)?;
        let part = my_catalog::cell(r, 2)?;
        match indexes.last_mut() {
            Some((n, _, parts)) if *n == name => parts.push(part),
            _ => indexes.push((name, my_catalog::text(r, 1)? == "0", vec![part])),
        }
    }

    let reason = match kind.as_str() {
        "VIEW" | "SYSTEM VIEW" => Some(NotEditable::View),
        "SEQUENCE" => Some(NotEditable::Sequence),
        "SYSTEM VERSIONED" => Some(NotEditable::SystemVersioned),
        _ if !transactional => Some(NotEditable::NonTransactional { engine }),
        _ => None,
    };
    let identity = match reason {
        Some(_) => Vec::new(),
        None => mysql_identity(&metas, &indexes),
    };
    let reason = reason.or_else(|| identity.is_empty().then_some(NotEditable::NoKey));
    if reason.is_some() {
        for c in &mut columns {
            c.editable = false;
        }
    }
    let locators = identity.iter().filter(|n| invisible(n)).cloned().collect();

    let settings = d
        .catalog("SELECT @@SESSION.time_zone, @@SESSION.sql_mode")
        .await?;
    let pins = match settings.first() {
        Some(row) => vec![
            ("time_zone".to_owned(), my_catalog::text(row, 0)?),
            ("sql_mode".to_owned(), my_catalog::text(row, 1)?),
        ],
        None => Vec::new(),
    };
    let mut target = EditTarget::new(
        rel.clone(),
        Engine::Mysql,
        columns,
        identity,
        locators,
        false,
    );
    target.returning = false;
    target.pins = pins;
    target.not_editable = reason;
    Ok(target)
}

/// Whether a MySQL column is FLOAT or BIT, whose values never match reliably as a literal.
pub(crate) fn mysql_inexact(meta: &ColumnMeta) -> bool {
    let base = meta
        .type_name()
        .split(['(', ' '])
        .next()
        .unwrap_or_default();
    base.eq_ignore_ascii_case("float") || base.eq_ignore_ascii_case("bit")
}

/// Whether a MySQL column's values always come back as bytes, the rule the driver's decoder
/// applies: BIT, VECTOR, the geometry types and the binary string types.
pub(crate) fn mysql_bytes(meta: &ColumnMeta) -> bool {
    const BYTES: [&str; 17] = [
        "bit",
        "vector",
        "binary",
        "varbinary",
        "tinyblob",
        "blob",
        "mediumblob",
        "longblob",
        "geometry",
        "point",
        "linestring",
        "polygon",
        "multipoint",
        "multilinestring",
        "multipolygon",
        "geometrycollection",
        "geomcollection",
    ];
    let base = meta
        .type_name()
        .split(['(', ' '])
        .next()
        .unwrap_or_default();
    BYTES.iter().any(|b| base.eq_ignore_ascii_case(b))
}

/// The identity columns: PRIMARY wherever it sits, else the first given unique index whose
/// parts are all named (None is a functional part), NOT NULL, and neither FLOAT nor BIT;
/// empty when none qualifies. A FLOAT or BIT key never matches as a literal.
pub(super) fn mysql_identity(
    columns: &[ColumnMeta],
    indexes: &[(String, bool, Vec<Option<String>>)],
) -> Vec<String> {
    let usable = |parts: &[Option<String>]| -> Option<Vec<String>> {
        if parts.is_empty() {
            return None;
        }
        parts
            .iter()
            .map(|part| {
                let meta = columns.iter().find(|c| Some(c.name()) == part.as_deref())?;
                (!meta.nullable() && !mysql_inexact(meta)).then(|| meta.name().to_owned())
            })
            .collect()
    };
    let primary = indexes.iter().filter(|(name, ..)| name == "PRIMARY");
    let others = indexes
        .iter()
        .filter(|(name, unique, _)| *unique && name != "PRIMARY");
    primary
        .chain(others)
        .find_map(|(_, _, parts)| usable(parts))
        .unwrap_or_default()
}
