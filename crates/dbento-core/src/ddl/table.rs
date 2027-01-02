//! The `CREATE TABLE` statement: what a form describes, the rules between its fields and the text.

use super::fragment::{self, Place};
use super::{
    ConstraintPart, ConstraintRow, DdlField, DdlProblem, DdlProblemKind, DdlText, has_outer_space,
    is_one_statement, name_problems, same_name, support,
};
use crate::{Engine, RelationRef, quote_ident};

/// A table as a form describes it, complete or not.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDraft {
    /// The schema to create the table in, unquoted.
    pub schema: String,
    /// The table's name, unquoted.
    pub name: String,
    /// The columns, in order.
    pub columns: Vec<ColumnDraft>,
    /// The primary key, if the table has one.
    pub primary_key: Option<KeyDraft>,
    /// The unique constraints.
    pub uniques: Vec<KeyDraft>,
    /// The check constraints.
    pub checks: Vec<CheckDraft>,
    /// The foreign keys.
    pub foreign_keys: Vec<ForeignKeyDraft>,
}

impl TableDraft {
    /// The table `name` in `schema` with these columns and no constraints.
    pub fn new(
        schema: impl Into<String>,
        name: impl Into<String>,
        columns: Vec<ColumnDraft>,
    ) -> Self {
        TableDraft {
            schema: schema.into(),
            name: name.into(),
            columns,
            primary_key: None,
            uniques: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
        }
    }
}

/// One column of a new table.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDraft {
    /// The column's name, unquoted.
    pub name: String,
    /// The type as SQL; only SQLite takes a blank one.
    pub type_text: String,
    /// Whether the column may hold NULL.
    pub nullable: bool,
    /// What a row that leaves the column out gets.
    pub fill: ColumnFill,
}

impl ColumnDraft {
    /// The column `name` of this type, nullable and without a default.
    pub fn new(name: impl Into<String>, type_text: impl Into<String>) -> Self {
        ColumnDraft {
            name: name.into(),
            type_text: type_text.into(),
            nullable: true,
            fill: ColumnFill::None,
        }
    }
}

/// What a column holds when a row leaves it out.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ColumnFill {
    /// Nothing is written, so NULL.
    #[default]
    None,
    /// The value of this SQL expression.
    Default(String),
    /// The next number of the column's own sequence, unless the row brings one.
    Identity,
}

/// A primary key or a unique constraint.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDraft {
    /// The constraint's name, unquoted; `None` leaves it to the engine.
    pub name: Option<String>,
    /// The key's columns in order, as positions in [`TableDraft::columns`].
    pub columns: Vec<usize>,
}

impl KeyDraft {
    /// A key without a name on the columns at these positions.
    pub fn new(columns: Vec<usize>) -> Self {
        KeyDraft {
            name: None,
            columns,
        }
    }
}

/// A check constraint.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckDraft {
    /// The constraint's name, unquoted; `None` leaves it to the engine.
    pub name: Option<String>,
    /// The condition as SQL, without the brackets around it.
    pub expression: String,
}

impl CheckDraft {
    /// A check of `expression` without a name.
    pub fn new(expression: impl Into<String>) -> Self {
        CheckDraft {
            name: None,
            expression: expression.into(),
        }
    }
}

/// A foreign key.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyDraft {
    /// The constraint's name, unquoted; `None` leaves it to the engine.
    pub name: Option<String>,
    /// The columns that point, as positions in [`TableDraft::columns`].
    pub columns: Vec<usize>,
    /// The table pointed to.
    pub target: RelationRef,
    /// The columns pointed to, unquoted; empty for the target's primary key.
    pub target_columns: Vec<String>,
    /// What happens here when the target row is deleted.
    pub on_delete: FkAction,
    /// What happens here when the target's key changes.
    pub on_update: FkAction,
}

impl ForeignKeyDraft {
    /// A foreign key without a name to the primary key of `target`, with no actions.
    pub fn new(columns: Vec<usize>, target: RelationRef) -> Self {
        ForeignKeyDraft {
            name: None,
            columns,
            target,
            target_columns: Vec::new(),
            on_delete: FkAction::NoAction,
            on_update: FkAction::NoAction,
        }
    }
}

/// What a foreign key does when the row it points to goes or changes.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FkAction {
    /// Refuse, once the statement or transaction is checked; the default.
    #[default]
    NoAction,
    /// Refuse at once.
    Restrict,
    /// Delete or change the pointing rows too.
    Cascade,
    /// Set the pointing columns to NULL.
    SetNull,
    /// Set the pointing columns to their defaults.
    SetDefault,
}

impl FkAction {
    /// Every action, the default first.
    pub const ALL: [FkAction; 5] = [
        FkAction::NoAction,
        FkAction::Restrict,
        FkAction::Cascade,
        FkAction::SetNull,
        FkAction::SetDefault,
    ];

    /// The action as SQL names it.
    pub fn name(self) -> &'static str {
        match self {
            FkAction::NoAction => "NO ACTION",
            FkAction::Restrict => "RESTRICT",
            FkAction::Cascade => "CASCADE",
            FkAction::SetNull => "SET NULL",
            FkAction::SetDefault => "SET DEFAULT",
        }
    }
}

/// The `CREATE TABLE` statement for `draft` on `engine`, or every problem with it at once in
/// form order: the table's name, each column's name, type and fill, then the primary key, uniques,
/// checks and foreign keys.
pub fn create_table(engine: Engine, draft: &TableDraft) -> Result<DdlText, Vec<DdlProblem>> {
    let Some(offered) = support(engine) else {
        return Err(vec![DdlProblem::new(
            DdlField::Statement,
            DdlProblemKind::NotOffered,
        )]);
    };
    let mut writer = Writer {
        engine,
        problems: Vec::new(),
        warnings: Vec::new(),
    };
    let name = writer.name(DdlField::Name, &draft.name, DdlProblemKind::NoTableName);
    if draft.columns.is_empty() {
        writer.problem(DdlField::Columns, DdlProblemKind::NoTableColumns);
    }
    let mut items = Vec::new();
    for (i, column) in draft.columns.iter().enumerate() {
        let (at, missing) = (DdlField::ColumnName(i), DdlProblemKind::NoColumnName);
        let mut item = writer.name(at, &column.name, missing);
        let mut earlier = draft.columns.iter().take(i);
        if !column.name.is_empty() && earlier.any(|c| same_name(engine, &c.name, &column.name)) {
            writer.problem(at, DdlProblemKind::SameColumnName);
        }
        let type_text = writer.text(DdlField::ColumnType(i), Place::Type, &column.type_text);
        if !type_text.is_empty() {
            item.push(' ');
            item.push_str(&type_text);
        }
        if !column.nullable {
            item.push_str(" NOT NULL");
        } else if engine == Engine::Sqlite && is_nullable_key(draft, i) {
            writer.warning(DdlField::Column(i), DdlProblemKind::NullableKey);
        }
        let at = DdlField::ColumnFill(i);
        match &column.fill {
            ColumnFill::None => {}
            ColumnFill::Default(value) => {
                item.push_str(" DEFAULT ");
                item.push_str(&writer.text(at, Place::Default, value));
            }
            // By default and not always, since an import may bring its own ids.
            ColumnFill::Identity if offered.identity => {
                item.push_str(" GENERATED BY DEFAULT AS IDENTITY");
            }
            ColumnFill::Identity => writer.problem(at, DdlProblemKind::NotOffered),
        }
        items.push(item);
    }
    if let Some(key) = &draft.primary_key {
        items.push(writer.key(
            ConstraintRow::PrimaryKey,
            "PRIMARY KEY",
            key,
            &draft.columns,
        ));
    }
    for (i, key) in draft.uniques.iter().enumerate() {
        items.push(writer.key(ConstraintRow::Unique(i), "UNIQUE", key, &draft.columns));
    }
    for (i, check) in draft.checks.iter().enumerate() {
        items.push(writer.check(ConstraintRow::Check(i), check, &draft.columns));
    }
    for (i, key) in draft.foreign_keys.iter().enumerate() {
        items.push(writer.foreign_key(ConstraintRow::ForeignKey(i), key, draft));
    }

    let schema = quote_ident(engine, &draft.schema);
    let sql = format!(
        "CREATE TABLE {schema}.{name} (\n    {}\n)",
        items.join(",\n    ")
    );
    writer.finish(sql)
}

/// Whether the column at `position` is in the primary key and SQLite would take NULL there. A lone
/// INTEGER is the row id, which SQLite numbers instead.
fn is_nullable_key(draft: &TableDraft, position: usize) -> bool {
    let Some(key) = &draft.primary_key else {
        return false;
    };
    let is_row_id = key.columns.len() == 1
        && draft
            .columns
            .get(position)
            .is_some_and(|c| c.type_text.trim_ascii().eq_ignore_ascii_case("INTEGER"));
    key.columns.contains(&position) && !is_row_id
}

/// Turns each field into its text and keeps what is wrong with it, so that no text gets into the
/// statement unchecked.
struct Writer {
    engine: Engine,
    problems: Vec<DdlProblem>,
    warnings: Vec<DdlProblem>,
}

impl Writer {
    fn problem(&mut self, at: DdlField, kind: DdlProblemKind) {
        self.problems.push(DdlProblem::new(at, kind));
    }

    fn warning(&mut self, at: DdlField, kind: DdlProblemKind) {
        self.warnings.push(DdlProblem::new(at, kind));
    }

    /// The quoted `name` of the field `at`, where a missing one is `empty`.
    fn name(&mut self, at: DdlField, name: &str, empty: DdlProblemKind) -> String {
        self.problems
            .extend(name_problems(self.engine, at, name, empty));
        if has_outer_space(name) {
            self.warning(at, DdlProblemKind::OuterSpace);
        }
        quote_ident(self.engine, name)
    }

    /// The typed `text` of the field `at` as its `place` takes it, in brackets where those hold
    /// it; empty when it is refused.
    fn text(&mut self, at: DdlField, place: Place, text: &str) -> String {
        let accepted = match fragment::check(self.engine, place, text) {
            Ok(accepted) => accepted,
            Err(kind) => {
                self.problem(at, kind);
                return String::new();
            }
        };
        if accepted.unreadable {
            self.warning(at, DdlProblemKind::Unreadable);
        }
        // Only ASCII blanks: a server reads a wider one as part of a word.
        let text = text.trim_ascii();
        if place == Place::Type || accepted.bare {
            text.to_owned()
        } else {
            format!("({text})")
        }
    }

    /// A primary key or unique constraint, where `keyword` says which.
    fn key(
        &mut self,
        row: ConstraintRow,
        keyword: &str,
        key: &KeyDraft,
        columns: &[ColumnDraft],
    ) -> String {
        let name = self.constraint_name(row, key.name.as_deref());
        let own = self.key_columns(row, &key.columns, columns);
        format!("{name}{keyword} ({own})")
    }

    fn check(&mut self, row: ConstraintRow, check: &CheckDraft, columns: &[ColumnDraft]) -> String {
        let name = self.constraint_name(row, check.name.as_deref());
        let at = part(row, ConstraintPart::Expression);
        let text = self.text(at, Place::Check, &check.expression);
        if self.engine == Engine::Sqlite && !text.is_empty() {
            let is_column = |word: &String| {
                columns
                    .iter()
                    .any(|c| same_name(Engine::Sqlite, &c.name, word))
            };
            if !fragment::quoted_words(&text).iter().all(is_column) {
                self.warning(at, DdlProblemKind::UnknownQuoted);
            }
        }
        format!("{name}CHECK {text}")
    }

    fn foreign_key(
        &mut self,
        row: ConstraintRow,
        key: &ForeignKeyDraft,
        draft: &TableDraft,
    ) -> String {
        let name = self.constraint_name(row, key.name.as_deref());
        let own = self.key_columns(row, &key.columns, &draft.columns);
        let target = self.target(row, &key.target, &draft.schema);
        let mut text = format!("{name}FOREIGN KEY ({own}) REFERENCES {target}");

        let at = part(row, ConstraintPart::TargetColumns);
        if key.target_columns.iter().any(|c| c.contains('\0')) {
            self.problem(at, DdlProblemKind::Nul);
        }
        if key.target_columns.iter().any(String::is_empty) {
            self.problem(at, DdlProblemKind::Unpicked);
        } else if !key.target_columns.is_empty() {
            if key.target_columns.len() != key.columns.len() {
                self.problem(at, DdlProblemKind::TargetCount);
            }
            let names = self.list(key.target_columns.iter().map(String::as_str));
            text.push_str(&format!(" ({names})"));
        }
        for (event, action) in [("DELETE", key.on_delete), ("UPDATE", key.on_update)] {
            if action != FkAction::NoAction {
                text.push_str(&format!(" ON {event} {}", action.name()));
            }
        }
        text
    }

    /// The table a foreign key points to. SQLite looks only in the new table's own schema and
    /// takes no other there. The name exists already, so no rule for new names holds.
    fn target(&mut self, row: ConstraintRow, target: &RelationRef, schema: &str) -> String {
        let at = part(row, ConstraintPart::Target);
        let sqlite = self.engine == Engine::Sqlite;
        if target.name().is_empty() {
            self.problem(at, DdlProblemKind::NoTarget);
        } else if target.name().contains('\0') || target.schema().contains('\0') {
            self.problem(at, DdlProblemKind::Nul);
        } else if sqlite && !same_name(self.engine, target.schema(), schema) {
            self.problem(at, DdlProblemKind::OtherSchema);
        }
        let name = quote_ident(self.engine, target.name());
        if sqlite {
            name
        } else {
            format!("{}.{name}", quote_ident(self.engine, target.schema()))
        }
    }

    /// `CONSTRAINT name` with the space after it, or nothing when the engine picks the name.
    fn constraint_name(&mut self, row: ConstraintRow, name: Option<&str>) -> String {
        let at = part(row, ConstraintPart::Name);
        name.map(|name| {
            let name = self.name(at, name, DdlProblemKind::Empty);
            format!("CONSTRAINT {name} ")
        })
        .unwrap_or_default()
    }

    /// The names of the key columns at `positions`, each of which must be one of `columns`.
    fn key_columns(
        &mut self,
        row: ConstraintRow,
        positions: &[usize],
        columns: &[ColumnDraft],
    ) -> String {
        let at = part(row, ConstraintPart::Columns);
        let picked: Option<Vec<&str>> = positions
            .iter()
            .map(|p| columns.get(*p).map(|c| c.name.as_str()))
            .collect();
        let Some(names) = picked.filter(|names| !names.is_empty()) else {
            self.problem(at, DdlProblemKind::Unpicked);
            return String::new();
        };
        let mut places = positions.iter().enumerate();
        if places.any(|(i, p)| positions.iter().take(i).any(|q| q == p)) {
            self.problem(at, DdlProblemKind::RepeatedInKey);
        }
        self.list(names.into_iter())
    }

    fn list<'a>(&self, names: impl Iterator<Item = &'a str>) -> String {
        let quoted: Vec<String> = names.map(|n| quote_ident(self.engine, n)).collect();
        quoted.join(", ")
    }

    fn finish(mut self, sql: String) -> Result<DdlText, Vec<DdlProblem>> {
        if self.problems.is_empty() && !is_one_statement(self.engine, &sql) {
            self.problem(DdlField::Statement, DdlProblemKind::NotOneStatement);
        }
        if self.problems.is_empty() {
            Ok(DdlText {
                sql,
                warnings: self.warnings,
            })
        } else {
            Err(self.problems)
        }
    }
}

fn part(row: ConstraintRow, part: ConstraintPart) -> DdlField {
    DdlField::Constraint { row, part }
}
