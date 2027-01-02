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
    /// Postgres makes such a column NOT NULL, whatever [`ColumnDraft::nullable`] says.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_stack::{NoTree, with_pg_tree};
    use pg_query::protobuf::node::Node;
    use sqlite3_parser::ast::{Cmd, ColumnConstraint, CreateTableBody, Stmt, TableConstraint};
    use sqlite3_parser::{Bump, FallibleIterator as _, lexer::sql::Parser};
    use std::collections::BTreeSet;

    const BASES: &[&str] = &["int", "", "1", "a > 0", "'x'", "s"];
    // Clauses, complete and cut off, that something written after them could finish.
    #[rustfmt::skip]
    const TAILS: &[&str] = &[
        "", "constraint c", "constraint", "check", "check (true) no", "default", "default 1 +",
        "default f", "default x is", "default a.", "default 'x'::", "references", "references x",
        "references x on delete", "references x on delete set", "references x match", "primary",
        "unique", "unique nulls", "unique nulls not", "unique on conflict", "collate", "not", "null",
        "generated", "generated always", "generated by default as", "generated always as (1)", "as (1)",
        "storage", "storage external", "compression", "deferrable", "initially", "not deferrable initially",
        "enforced", "not enforced", "options", "with", "with options", "using", "array", "exclude",
        "like", "no", "is", "key", "foreign", "auto_increment", "autoincrement", "hidden", "%type",
        "(1)", "(a with =)", "[]", ".", ". x", "'", "\"", "$$", "/*", "--", "\\", "\u{feff}not null",
        // Clauses after which a name, a word or a bracket of ours is still welcome.
        "collate x.", "collate \"C\"", "default x not", "default x collate", "default x::s.",
        "default x operator", "default current_date at time zone", "default x is distinct from",
        "default x between 1 and", "default -", "check (true) not", "check (true) not enforced",
        "constraint c check (true)", "constraint c default 1", "primary key", "primary key on conflict",
        "primary key using index tablespace", "unique with", "unique using index tablespace",
        "not null no", "not null on conflict", "references x.", "references x match full",
        "references x on", "references x on update set", "references x on update no",
        "generated by", "generated always as", "generated always as identity", "generated by default",
        "storage default", "storage x compression", "compression default", "options (a 'b')", "without",
        "without time", "with time", "with time zone", "varying", "precision", "interval day to", "to",
        "array [1]", "(1) (1)", "(1, 2)", "(1) x", ". x %", ". x %type", "%", "::", "::s.", "||", "-",
        "and", "or not", "is not", "not in", "in", "like 'x' escape", "over", "filter",
        "case when 1 then", "uescape", "e", "u&", "b", "x", "n", "$a", "a$", "`", "[", "\u{a0}not null",
        "\u{b}not null", "\u{b}constraint", "\nnot\nnull", "on conflict", "match", "if not exists",
        "stored", "virtual", "inherits", "partition by", "tablespace", "strict", "rowid",
        // Texts that close our bracket, or start another item or statement.
        ") , evil int default (1", ") check (1 = 1", ", evil int", "; select 1",
    ];
    const NAMES: &[&str] = &[
        "a",
        "exclude",
        "like",
        "check",
        "constraint",
        "foreign",
        "primary",
        "unique",
    ];

    // A table whose first column and check are given; the second column shows what was swallowed.
    fn draft(
        name: &str,
        type_text: &str,
        nullable: bool,
        fill: ColumnFill,
        check: Option<&str>,
    ) -> TableDraft {
        let mut column = ColumnDraft::new(name, type_text);
        column.nullable = nullable;
        column.fill = fill;
        let mut d = TableDraft::new("s", "t", vec![column, ColumnDraft::new("z", "int")]);
        d.checks = check.into_iter().map(CheckDraft::new).collect();
        d
    }

    // `text` in each of the three places, with everything the writer can put after it.
    fn drafts(text: &str) -> Vec<(Place, TableDraft)> {
        let one = || ColumnFill::Default("1".into());
        let typed = ColumnFill::Default(text.into());
        let check = draft("a", "int", true, ColumnFill::None, Some(text));
        let mut all = vec![(Place::Check, check)];
        for nullable in [true, false] {
            let default = draft("a", "int", nullable, typed.clone(), Some("1 = 1"));
            all.push((Place::Default, default));
            for name in NAMES {
                for fill in [ColumnFill::None, one(), ColumnFill::Identity] {
                    all.push((Place::Type, draft(name, text, nullable, fill, None)));
                }
            }
        }
        all
    }

    /// Runs every accepted draft through `shape` and compares it with `wanted`. All
    /// differences are shown together, so one hole does not hide the next.
    fn walk(
        engine: Engine,
        shape: impl Fn(&str) -> Option<Shape>,
        wanted: fn(&TableDraft) -> Shape,
    ) {
        // The texts whose statement could be read, for each place.
        let mut compared: [BTreeSet<String>; 3] = Default::default();
        let (mut statements, mut holes) = (0, Vec::new());
        for base in BASES {
            for tail in TAILS {
                let text = format!("{base} {tail}");
                for (place, d) in drafts(&text) {
                    let Ok(made) = create_table(engine, &d) else {
                        continue;
                    };
                    let Some(got) = shape(&made.sql) else {
                        continue;
                    };
                    statements += 1;
                    compared[place as usize].insert(text.clone());
                    if got != wanted(&d) {
                        holes.push(format!("{place:?}: {got:?} from\n{}", made.sql));
                    }
                }
            }
        }
        let texts = compared.each_ref().map(BTreeSet::len);
        assert!(
            holes.is_empty(),
            "{engine:?} has {} holes\n{}",
            holes.len(),
            holes.join("\n")
        );
        // One text alone makes dozens of statements, so each place must also have read several.
        assert!(
            statements > 200 && texts.iter().all(|n| *n >= 10),
            "{engine:?} compared only {statements} statements, {texts:?} texts"
        );
    }

    /// The columns, and the kind of every clause in order.
    type Shape = (usize, Vec<&'static str>);

    fn wanted(d: &TableDraft) -> Shape {
        let mut kinds = Vec::new();
        if !d.columns[0].nullable {
            kinds.push("not null");
        }
        match d.columns[0].fill {
            ColumnFill::None => {}
            ColumnFill::Default(_) => kinds.push("default"),
            ColumnFill::Identity => kinds.push("identity"),
        }
        kinds.extend(d.checks.iter().map(|_| "check"));
        (2, kinds)
    }

    fn pg_shape(sql: &str) -> Option<Shape> {
        fn kind(constraint: &pg_query::protobuf::Constraint) -> &'static str {
            use pg_query::protobuf::ConstrType;
            // No draft here names a constraint, so a name came out of the typed text.
            if !constraint.conname.is_empty() {
                return "named";
            }
            #[expect(
                clippy::wildcard_enum_match_arm,
                reason = "the writer makes only these here"
            )]
            match constraint.contype() {
                ConstrType::ConstrNotnull => "not null",
                ConstrType::ConstrDefault => "default",
                ConstrType::ConstrIdentity => "identity",
                ConstrType::ConstrCheck => "check",
                _ => "other",
            }
        }
        // The closure runs on the parse worker, where a panic reads as `Unread`, so it only
        // collects and the checks happen here.
        let read = with_pg_tree(sql, |tree| {
            let mut shape: Shape = (0, Vec::new());
            for stmt in &tree.protobuf.stmts {
                let node = stmt.stmt.as_ref().and_then(|s| s.node.as_ref());
                let Some(Node::CreateStmt(create)) = node else {
                    shape.1.push("other statement");
                    continue;
                };
                for elt in &create.table_elts {
                    if let Some(Node::ColumnDef(column)) = &elt.node {
                        shape.0 += 1;
                        if !column.storage_name.is_empty()
                            || !column.compression.is_empty()
                            || column.coll_clause.is_some()
                            || !column.fdwoptions.is_empty()
                        {
                            shape.1.push("other clause");
                        }
                        for inner in &column.constraints {
                            shape.1.push(match &inner.node {
                                Some(Node::Constraint(c)) => kind(c),
                                _ => "other",
                            });
                        }
                    } else if let Some(Node::Constraint(c)) = &elt.node {
                        shape.1.push(kind(c));
                    } else {
                        shape.1.push("other element");
                    }
                }
            }
            (tree.protobuf.stmts.len(), shape)
        });
        match read {
            Ok((statements, shape)) => {
                assert_eq!(statements, 1, "{sql}");
                Some(shape)
            }
            Err(NoTree::Unparsable) => None,
            Err(NoTree::Unread) => panic!("the tree was never read: {sql}"),
        }
    }

    fn sqlite_shape(sql: &str) -> Option<Shape> {
        let bump = Bump::new();
        let mut parser = Parser::new(&bump, sql.as_bytes());
        let Ok(Some(Cmd::Stmt(Stmt::CreateTable { body, .. }))) = parser.next() else {
            return None;
        };
        assert!(matches!(parser.next(), Ok(None)), "one statement: {sql}");
        let CreateTableBody::ColumnsAndConstraints {
            columns,
            constraints,
            ..
        } = body
        else {
            panic!("no column list");
        };
        let mut kinds = Vec::new();
        for clause in columns.iter().flat_map(|c| c.constraints.iter()) {
            #[expect(
                clippy::wildcard_enum_match_arm,
                reason = "the writer makes only these here"
            )]
            kinds.push(match clause.constraint {
                _ if clause.name.is_some() => "named",
                ColumnConstraint::NotNull {
                    nullable: false, ..
                } => "not null",
                ColumnConstraint::Default(_) => "default",
                _ => "other",
            });
        }
        for own in constraints.into_iter().flatten() {
            let check = own.name.is_none() && matches!(own.constraint, TableConstraint::Check(..));
            kinds.push(if check { "check" } else { "other" });
        }
        Some((columns.len(), kinds))
    }

    #[test]
    fn what_is_accepted_never_changes_the_shape_on_postgres() {
        walk(Engine::Postgres, pg_shape, wanted);
    }

    #[test]
    fn what_is_accepted_never_changes_the_shape_on_sqlite() {
        walk(Engine::Sqlite, sqlite_shape, wanted);
    }

    /// The shape of the table SQLite itself makes of `sql`. Its catalog lists no checks.
    fn sqlite_made(db: &rusqlite::Connection, sql: &str) -> Option<Shape> {
        db.execute_batch(sql).ok()?;
        let count = |sql: &str| -> i64 { db.query_row(sql, [], |row| row.get(0)).unwrap() };
        let mut kinds = Vec::new();
        let mut found = 0;
        {
            let listed = "SELECT \"notnull\", dflt_value IS NOT NULL, pk + hidden \
                          FROM pragma_table_xinfo('t', 's')";
            let mut columns = db.prepare(listed).unwrap();
            let mut rows = columns.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                found += 1;
                for (i, kind) in ["not null", "default", "other"].into_iter().enumerate() {
                    if row.get::<_, i64>(i).unwrap() != 0 {
                        kinds.push(kind);
                    }
                }
            }
        }
        let keys = "SELECT (SELECT count(*) FROM pragma_index_list('t', 's')) \
                    + (SELECT count(*) FROM pragma_foreign_key_list('t', 's'))";
        if count(keys) != 0 {
            kinds.push("other");
        }
        let tables = "SELECT count(*) FROM s.sqlite_schema WHERE type = 'table'";
        assert_eq!(count(tables), 1, "{sql}");
        db.execute_batch("DROP TABLE s.t").unwrap();
        Some((found, kinds))
    }

    // SQLite takes texts that our parser cannot read, which the walk above skips.
    #[test]
    fn sqlite_makes_the_table_that_the_draft_describes() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("ATTACH ':memory:' AS s").unwrap();
        let without_checks = |d: &TableDraft| {
            let (columns, mut kinds) = wanted(d);
            kinds.retain(|kind| *kind != "check");
            (columns, kinds)
        };
        walk(Engine::Sqlite, |sql| sqlite_made(&db, sql), without_checks);
    }
}
