//! Builds and checks the DDL the app's dialogs write.
//!
//! The text is shown to the user and run from a query tab, never from here. Problems name the
//! form field they belong to, so a form can put each message beside its input.

use crate::classify::leading_keyword;
use crate::ranges::statement_ranges;
use crate::{Engine, RelationRef, quote_ident};

mod fragment;
mod table;

pub use table::{
    CheckDraft, ColumnDraft, ColumnFill, FkAction, ForeignKeyDraft, KeyDraft, TableDraft,
    create_table,
};

/// Postgres cuts a longer name without failing, so the object would get another name than asked.
const PG_NAME_BYTES: usize = 63;

/// What the DDL dialogs may offer on an engine.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdlSupport {
    /// The index methods to choose from; empty when the engine has only one kind of index.
    pub index_methods: &'static [IndexMethod],
    /// Whether an index can be built without blocking writes.
    pub concurrently: bool,
    /// Whether a column can number its rows by itself.
    pub identity: bool,
}

/// What `engine` offers, or `None` when it has no DDL dialogs.
pub fn support(engine: Engine) -> Option<DdlSupport> {
    match engine {
        Engine::Postgres => Some(DdlSupport {
            index_methods: &[
                IndexMethod::Btree,
                IndexMethod::Hash,
                IndexMethod::Gin,
                IndexMethod::Gist,
                IndexMethod::Spgist,
                IndexMethod::Brin,
            ],
            concurrently: true,
            identity: true,
        }),
        Engine::Sqlite => Some(DdlSupport {
            index_methods: &[],
            concurrently: false,
            identity: false,
        }),
        Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => None,
    }
}

/// Whether `sql`, by its leading keyword, may change what the catalog lists on `engine`.
pub fn may_change_schema(engine: Engine, sql: &str) -> bool {
    let keywords: &[&str] = match engine {
        Engine::Postgres | Engine::Sqlite | Engine::Libsql | Engine::Mssql | Engine::Duckdb => {
            &["CREATE", "ALTER", "DROP"]
        }
        Engine::Mysql => &["CREATE", "ALTER", "DROP", "RENAME"],
        // SurrealDB's CREATE inserts records, and the others have no DDL text.
        Engine::Surrealdb | Engine::Mongodb | Engine::Redis | Engine::Dynamodb | Engine::S3 => &[],
    };
    let first = leading_keyword(engine, sql);
    keywords.iter().any(|k| k.eq_ignore_ascii_case(first))
}

/// A Postgres index access method.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexMethod {
    /// Sorted; the default.
    Btree,
    /// Equality only.
    Hash,
    /// Values with many parts, such as arrays and JSON.
    Gin,
    /// Ranges, geometry and nearest neighbours.
    Gist,
    /// Unbalanced trees, such as prefixes and points.
    Spgist,
    /// Block ranges of large tables stored in order.
    Brin,
}

impl IndexMethod {
    /// The method as SQL names it.
    pub fn name(self) -> &'static str {
        match self {
            IndexMethod::Btree => "btree",
            IndexMethod::Hash => "hash",
            IndexMethod::Gin => "gin",
            IndexMethod::Gist => "gist",
            IndexMethod::Spgist => "spgist",
            IndexMethod::Brin => "brin",
        }
    }

    /// Whether the method keeps an order, which `UNIQUE`, `ASC` and `DESC` all need.
    pub fn orders(self) -> bool {
        self == IndexMethod::Btree
    }

    /// Whether the method indexes a single column only.
    pub fn one_column(self) -> bool {
        matches!(self, IndexMethod::Hash | IndexMethod::Spgist)
    }
}

/// One column of an index, in key order.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumn {
    /// The column's name, unquoted; empty while none is picked.
    pub name: String,
    /// Whether the column sorts descending.
    pub descending: bool,
}

impl IndexColumn {
    /// The column `name`, sorted descending or not.
    pub fn new(name: impl Into<String>, descending: bool) -> Self {
        IndexColumn {
            name: name.into(),
            descending,
        }
    }
}

/// An index as a form describes it, complete or not.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDraft {
    /// The table to index.
    pub table: RelationRef,
    /// The index's name, unquoted.
    pub name: String,
    /// The indexed columns, in key order.
    pub columns: Vec<IndexColumn>,
    /// Whether the index refuses duplicates.
    pub unique: bool,
    /// The access method to write; `None` leaves it to the engine.
    pub method: Option<IndexMethod>,
    /// Whether to build without blocking writes.
    pub concurrently: bool,
}

impl IndexDraft {
    /// A plain index `name` on `table`: not unique, the engine's own method, built the usual way.
    pub fn new(table: RelationRef, name: impl Into<String>, columns: Vec<IndexColumn>) -> Self {
        IndexDraft {
            table,
            name: name.into(),
            columns,
            unique: false,
            method: None,
            concurrently: false,
        }
    }
}

/// A statement ready to be shown and run, without a final semicolon.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdlText {
    /// The statement.
    pub sql: String,
    /// What looks like a mistake but does not stop the statement.
    pub warnings: Vec<DdlProblem>,
}

/// One thing wrong with a draft, and where.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdlProblem {
    /// The field to show the message at.
    pub at: DdlField,
    /// What is wrong.
    pub kind: DdlProblemKind,
}

impl DdlProblem {
    fn new(at: DdlField, kind: DdlProblemKind) -> Self {
        DdlProblem { at, kind }
    }
}

/// A field of a DDL form.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DdlField {
    /// The object's name.
    Name,
    /// The column list as a whole.
    Columns,
    /// The column at this position, counted from zero.
    Column(usize),
    /// The unique switch.
    Unique,
    /// The index method.
    Method,
    /// The concurrently switch.
    Concurrently,
    /// The statement as a whole.
    Statement,
    /// The name of the new column at this position, counted from zero.
    ColumnName(usize),
    /// The type of the new column at this position.
    ColumnType(usize),
    /// The default or identity of the new column at this position.
    ColumnFill(usize),
    /// A part of one of the table's constraints.
    Constraint {
        /// The constraint.
        row: ConstraintRow,
        /// The part of it.
        part: ConstraintPart,
    },
}

/// A constraint of a new table, counted from zero within its kind.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintRow {
    /// The primary key.
    PrimaryKey,
    /// The unique constraint at this position.
    Unique(usize),
    /// The check at this position.
    Check(usize),
    /// The foreign key at this position.
    ForeignKey(usize),
}

/// A field of a constraint.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintPart {
    /// The constraint's name.
    Name,
    /// The table's own columns in it.
    Columns,
    /// The condition of a check.
    Expression,
    /// The table a foreign key points to.
    Target,
    /// The columns a foreign key points to.
    TargetColumns,
}

/// What is wrong with a draft; its text is the message to show.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DdlProblemKind {
    /// The index's name is empty.
    #[error("Give the index a name")]
    NoName,
    /// The text holds a NUL character.
    #[error("This cannot hold a NUL character")]
    Nul,
    /// The name is longer than Postgres keeps.
    #[error("This name is {bytes} bytes; Postgres cuts names after 63")]
    TooLong {
        /// The name's length in bytes.
        bytes: usize,
    },
    /// The name starts with SQLite's own prefix.
    #[error("SQLite keeps names that start with sqlite_ for itself")]
    Reserved,
    /// The name starts or ends with a space. Only ever a warning.
    #[error("This name starts or ends with a space")]
    OuterSpace,
    /// The index has no columns.
    #[error("Pick at least one column")]
    NoColumns,
    /// A column row has no column picked.
    #[error("Pick a column")]
    Unpicked,
    /// An earlier row already holds this column.
    #[error("This column is already in the index")]
    Repeated,
    /// Unique with a method that keeps no order.
    #[error("Only a btree index can be unique")]
    OnlyBtreeUnique,
    /// A sort direction with a method that keeps no order.
    #[error("Only a btree index takes ASC or DESC")]
    OnlyBtreeOrders,
    /// Several columns with a method that takes one.
    #[error("This index method takes one column")]
    OneColumn,
    /// The engine has no such option.
    #[error("This engine does not offer that")]
    NotOffered,
    /// The finished text does not read as exactly one statement.
    #[error("The names here do not make one statement")]
    NotOneStatement,
    /// The text is blank.
    #[error("Fill this in")]
    Empty,
    /// The text is longer than a field takes.
    #[error("This is longer than 16 KiB")]
    TooLarge,
    /// The text has no end to a quote or comment, or a character outside the language.
    #[error("This leaves a quote or comment open, or holds a character SQL does not know")]
    Unlexable,
    /// The text holds a comment.
    #[error("Leave comments out here")]
    Comment,
    /// The text holds a semicolon outside quotes.
    #[error("A semicolon would end the statement")]
    Semicolon,
    /// The text closes a bracket it did not open, or leaves one open.
    #[error("The brackets do not match")]
    Brackets,
    /// The text holds a comma outside quotes and brackets.
    #[error("A comma outside brackets starts another item")]
    Comma,
    /// The text holds a query parameter.
    #[error("A parameter cannot be used here")]
    Parameter,
    /// Some Postgres sessions would end a string of the text at another quote.
    #[error("Write this text as E'...' with each backslash doubled")]
    BackslashQuote,
    /// The type text goes on past the type, or does not start as one.
    #[error("This is more than a type. Use the other fields, or add it in the tab")]
    NotAType,
    /// A check ends an expression with NOT NULL, which tests the whole of it.
    #[error("NOT NULL here tests the whole expression. Write it apart: a > 0 AND a IS NOT NULL")]
    CheckNotNull,
    /// A default holds NOT NULL, which belongs to the column.
    #[error("Use the nullable box for NOT NULL")]
    DefaultNotNull,
    /// A default is one word or a date without quotes, which SQL reads as a column or a sum.
    #[error("Text needs single quotes: 'abc'")]
    BareWord,
    /// The table's name is empty.
    #[error("Give the table a name")]
    NoTableName,
    /// A new column's name is empty.
    #[error("Give the column a name")]
    NoColumnName,
    /// The table has no columns.
    #[error("Add at least one column")]
    NoTableColumns,
    /// An earlier column already has this name.
    #[error("Another column has this name")]
    SameColumnName,
    /// An earlier place in the key already holds this column.
    #[error("This key already has that column")]
    RepeatedInKey,
    /// A foreign key has no table picked.
    #[error("Pick the table this key points to")]
    NoTarget,
    /// A foreign key names another number of target columns than it has columns.
    #[error("Pick as many target columns as columns, or none for its primary key")]
    TargetCount,
    /// A SQLite foreign key names a table outside the new table's schema.
    #[error("SQLite cannot point to a table in another schema")]
    OtherSchema,
    /// A column of a SQLite primary key may hold NULL. Only ever a warning.
    #[error("SQLite lets this key column hold NULL. Clear Nullable to refuse it")]
    NullableKey,
    /// A SQLite check has a double-quoted word that is no column. Only ever a warning.
    #[error("No column has the name in double quotes, so SQLite reads it as text")]
    UnknownQuoted,
    /// The parser cannot read the text. Only ever a warning.
    #[error("Dbento can't read this, so the server will decide")]
    Unreadable,
}

/// The `CREATE INDEX` statement for `draft` on `engine`, or every problem with it at once in
/// form order: name, method, unique, concurrently, then columns.
pub fn create_index(engine: Engine, draft: &IndexDraft) -> Result<DdlText, Vec<DdlProblem>> {
    let Some(offered) = support(engine) else {
        return Err(vec![DdlProblem::new(
            DdlField::Statement,
            DdlProblemKind::NotOffered,
        )]);
    };
    let mut problems = name_problems(engine, DdlField::Name, &draft.name, DdlProblemKind::NoName);
    // A method the engine lacks is one problem; its limits on the other fields say nothing more.
    let method = draft.method.filter(|m| offered.index_methods.contains(m));
    if method != draft.method {
        problems.push(DdlProblem::new(
            DdlField::Method,
            DdlProblemKind::NotOffered,
        ));
    }
    if draft.unique && method.is_some_and(|m| !m.orders()) {
        problems.push(DdlProblem::new(
            DdlField::Unique,
            DdlProblemKind::OnlyBtreeUnique,
        ));
    }
    if draft.concurrently && !offered.concurrently {
        problems.push(DdlProblem::new(
            DdlField::Concurrently,
            DdlProblemKind::NotOffered,
        ));
    }
    problems.extend(column_problems(engine, method, &draft.columns));
    if !problems.is_empty() {
        return Err(problems);
    }

    let sql = index_sql(engine, draft);
    if !is_one_statement(engine, &sql) {
        return Err(vec![DdlProblem::new(
            DdlField::Statement,
            DdlProblemKind::NotOneStatement,
        )]);
    }
    let mut warnings = Vec::new();
    if has_outer_space(&draft.name) {
        warnings.push(DdlProblem::new(DdlField::Name, DdlProblemKind::OuterSpace));
    }
    Ok(DdlText { sql, warnings })
}

/// What is wrong with a new `name` in the field `at`, where a missing one is `empty`.
fn name_problems(
    engine: Engine,
    at: DdlField,
    name: &str,
    empty: DdlProblemKind,
) -> Vec<DdlProblem> {
    let mut kinds = Vec::new();
    if name.is_empty() {
        kinds.push(empty);
    }
    if name.contains('\0') {
        kinds.push(DdlProblemKind::Nul);
    }
    if engine == Engine::Postgres && name.len() > PG_NAME_BYTES {
        kinds.push(DdlProblemKind::TooLong { bytes: name.len() });
    }
    // SQLite keeps its prefix from tables and indexes only, not from columns or constraints.
    let sqlite_prefix = name
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("sqlite_"));
    if engine == Engine::Sqlite && at == DdlField::Name && sqlite_prefix {
        kinds.push(DdlProblemKind::Reserved);
    }
    kinds
        .into_iter()
        .map(|kind| DdlProblem::new(at, kind))
        .collect()
}

fn has_outer_space(name: &str) -> bool {
    name.starts_with(' ') || name.ends_with(' ')
}

// SQLite ignores ASCII case in names; Postgres tells quoted A from a.
fn same_name(engine: Engine, a: &str, b: &str) -> bool {
    if engine == Engine::Sqlite {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn column_problems(
    engine: Engine,
    method: Option<IndexMethod>,
    columns: &[IndexColumn],
) -> Vec<DdlProblem> {
    let mut problems = Vec::new();
    if columns.is_empty() {
        problems.push(DdlProblem::new(
            DdlField::Columns,
            DdlProblemKind::NoColumns,
        ));
    }
    if columns.len() > 1 && method.is_some_and(IndexMethod::one_column) {
        problems.push(DdlProblem::new(
            DdlField::Columns,
            DdlProblemKind::OneColumn,
        ));
    }
    for (i, column) in columns.iter().enumerate() {
        let at = DdlField::Column(i);
        if column.name.contains('\0') {
            problems.push(DdlProblem::new(at, DdlProblemKind::Nul));
        }
        if column.name.is_empty() {
            problems.push(DdlProblem::new(at, DdlProblemKind::Unpicked));
        } else if columns[..i]
            .iter()
            .any(|c| same_name(engine, &c.name, &column.name))
        {
            problems.push(DdlProblem::new(at, DdlProblemKind::Repeated));
        }
        if column.descending && method.is_some_and(|m| !m.orders()) {
            problems.push(DdlProblem::new(at, DdlProblemKind::OnlyBtreeOrders));
        }
    }
    problems
}

// SQLite puts the schema on the index and refuses one on the table; Postgres is the other way
// round, since an index always lives in its table's schema.
fn index_sql(engine: Engine, draft: &IndexDraft) -> String {
    let quote = |name: &str| quote_ident(engine, name);
    let (schema, table) = (quote(draft.table.schema()), quote(draft.table.name()));
    let name = quote(&draft.name);
    let (index, on) = if engine == Engine::Sqlite {
        (format!("{schema}.{name}"), table)
    } else {
        (name, format!("{schema}.{table}"))
    };
    let unique = if draft.unique { "UNIQUE " } else { "" };
    let concurrently = if draft.concurrently {
        "CONCURRENTLY "
    } else {
        ""
    };
    let using = draft
        .method
        .map(|m| format!(" USING {}", m.name()))
        .unwrap_or_default();
    let columns: Vec<String> = draft
        .columns
        .iter()
        .map(|c| index_column(engine, &c.name) + if c.descending { " DESC" } else { "" })
        .collect();
    let columns = columns.join(", ");
    format!("CREATE {unique}INDEX {concurrently}{index} ON {on}{using} ({columns})")
}

// SQLite takes an unknown name in double quotes for text and would index that constant. In
// backticks a column that has gone since is an error, as it should be.
fn index_column(engine: Engine, name: &str) -> String {
    let quoted = quote_ident(engine, name);
    if engine == Engine::Sqlite && quoted.starts_with('"') {
        format!("`{}`", name.replace('`', "``"))
    } else {
        quoted
    }
}

// A name that left a quote or comment open would swallow what follows it, so a statement put
// after the text must still split off on its own.
fn is_one_statement(engine: Engine, sql: &str) -> bool {
    statement_ranges(engine, sql).len() == 1
        && statement_ranges(engine, &format!("{sql};\nSELECT 1")).len() == 2
}
