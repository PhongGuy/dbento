//! What each column's filter field may hold and the condition it becomes. A typed value reaches
//! the SQL only as a [`SqlLiteral`], so it is always a checked number or quoted text.

use std::iter;

use super::BrowseError;
use crate::Engine;
use crate::column_filter::{
    CmpOp, ColumnFilter, ColumnTest, FilterTextError as Bad, parse_column_filter,
};
use crate::introspect::quote_ident;
use crate::rowedit::sql::{Affinity, sqlite_affinity};
use crate::rowedit::{EditColumn, EditTarget};

mod dates;
mod literal;
#[cfg(test)]
mod tests;
use literal::{Number, SqlLiteral, address, bool_word, not_finite, uuid};

/// What a column holds, as far as a filter needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Integer {
        min: i128,
        max: i128,
    },
    Decimal,
    Float {
        single: bool,
    },
    Bool,
    Date,
    Time,
    Timestamp {
        zone: bool,
    },
    Uuid,
    Enum(Vec<String>),
    Address {
        network: bool,
    },
    Text,
    Bytes,
    /// Any type not listed: searched as text, never compared.
    Other,
    /// A SQLite column declared to hold numbers. Like every SQLite column it may hold anything.
    LiteNumber,
    /// A SQLite column declared to hold dates.
    LiteDate,
    /// A SQLite column declared `TIME`.
    LiteTime,
    /// A SQLite column whose declared type says nothing of its values.
    LiteAny,
    /// A SQLite column without an affinity, where 5 and '5' differ.
    LiteLoose,
}

impl Kind {
    fn of(engine: Engine, column: &EditColumn) -> Kind {
        match engine {
            Engine::Postgres if !column.labels().is_empty() => Kind::Enum(column.labels().to_vec()),
            Engine::Postgres => Kind::postgres(column.cast_type()),
            Engine::Sqlite => Kind::sqlite(column.meta().type_name()),
            Engine::Mysql
            | Engine::Mssql
            | Engine::Duckdb
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => Kind::Other,
        }
    }

    fn postgres(cast_type: &str) -> Kind {
        // Only the system's own types: a user's `public.int4` may be anything.
        let Some(name) = cast_type.strip_prefix("pg_catalog.") else {
            return Kind::Other;
        };
        match name.trim_matches('"') {
            "int2" => Kind::integer(i16::MIN, i16::MAX),
            "int4" => Kind::integer(i32::MIN, i32::MAX),
            "int8" => Kind::integer(i64::MIN, i64::MAX),
            "oid" => Kind::integer(u32::MIN, u32::MAX),
            "numeric" => Kind::Decimal,
            "float4" => Kind::Float { single: true },
            "float8" => Kind::Float { single: false },
            "bool" => Kind::Bool,
            "date" => Kind::Date,
            "time" => Kind::Time,
            "timestamp" => Kind::Timestamp { zone: false },
            "timestamptz" => Kind::Timestamp { zone: true },
            "uuid" => Kind::Uuid,
            "inet" => Kind::Address { network: false },
            "cidr" => Kind::Address { network: true },
            "text" | "varchar" | "bpchar" | "name" => Kind::Text,
            "bytea" => Kind::Bytes,
            _ => Kind::Other,
        }
    }

    fn integer(min: impl Into<i128>, max: impl Into<i128>) -> Kind {
        Kind::Integer {
            min: min.into(),
            max: max.into(),
        }
    }

    fn sqlite(declared: &str) -> Kind {
        let upper = declared.trim().to_ascii_uppercase();
        let says = |words: [&str; 2]| words.iter().any(|w| upper.contains(w));
        match sqlite_affinity(declared) {
            Affinity::Text => Kind::Text,
            Affinity::None => Kind::LiteLoose,
            Affinity::Integer | Affinity::Real => Kind::LiteNumber,
            // SQLite calls DATE and BOOLEAN numeric too, though neither says it holds numbers.
            Affinity::Numeric if says(["NUM", "DEC"]) => Kind::LiteNumber,
            Affinity::Numeric if upper == "TIME" => Kind::LiteTime,
            Affinity::Numeric if says(["DATE", "TIME"]) => Kind::LiteDate,
            Affinity::Numeric => Kind::LiteAny,
        }
    }

    /// Whether plain text asks for equality rather than a search.
    fn plain_equals(&self) -> bool {
        matches!(
            self,
            Kind::Integer { .. }
                | Kind::Decimal
                | Kind::Float { .. }
                | Kind::Bool
                | Kind::LiteNumber
        )
    }

    /// Refuses a value the column's type cannot hold or, on SQLite, cannot order.
    fn literal(&self, engine: Engine, op: CmpOp, value: &str) -> Result<SqlLiteral, Bad> {
        let quoted = |text: &str| SqlLiteral::quoted(engine, text);
        let quoted_if = |ok: bool, reason: Bad| ok.then(|| quoted(value)).ok_or(reason);
        match self {
            Kind::Integer { min, max } => Ok(quoted(integer(value, *min, *max)?.as_str())),
            Kind::Decimal | Kind::Float { .. } if not_finite(value) => Ok(quoted(value)),
            Kind::Decimal => Ok(quoted(decimal(value)?.as_str())),
            Kind::Float { single } => Ok(quoted(float(value, *single)?.as_str())),
            Kind::Bool => bool_word(value).map(quoted).ok_or(Bad::NotABoolean),
            Kind::Date => quoted_if(dates::date(value), Bad::Date),
            Kind::Time => quoted_if(dates::time(value), Bad::Time),
            Kind::Timestamp { zone } => quoted_if(dates::timestamp(value, *zone), Bad::DateTime),
            Kind::Uuid => uuid(value).map(|u| quoted(&u)).ok_or(Bad::Uuid),
            Kind::Enum(labels) => quoted_if(labels.iter().any(|l| l == value), Bad::Label),
            Kind::Address { network } => quoted_if(address(value, *network), Bad::Address),
            Kind::Text | Kind::LiteAny => Ok(quoted(value)),
            Kind::Bytes => Err(Bad::Bytes),
            Kind::Other => Err(Bad::NoCompare),
            // SQLite orders every number before every text, so an order comparison takes only a
            // value of the declared kind. Rows stored as the other kind still all fall on one side.
            Kind::LiteNumber => match Number::read(value) {
                Some(number) => Ok(quoted(number.as_str())),
                None => quoted_if(!op.orders(), Bad::NotANumber),
            },
            Kind::LiteDate => quoted_if(!op.orders() || dates::lite_date(value), Bad::DateTime),
            Kind::LiteTime => quoted_if(!op.orders() || dates::lite_time(value), Bad::Time),
            Kind::LiteLoose => {
                Ok(Number::read(value).map_or_else(|| quoted(value), SqlLiteral::bare))
            }
        }
    }

    /// Refuses a search text that no value of the column can contain.
    fn searchable(&self, text: &str) -> Result<(), Bad> {
        let (found, reason) = if *self == Kind::Bytes {
            (false, Bad::Bytes)
        } else if matches!(self, Kind::Date | Kind::Time | Kind::Timestamp { .. }) {
            (dates::searchable(text), Bad::DateSearch)
        } else if *self == Kind::Uuid {
            let hex = |c: char| c.is_ascii_hexdigit() || c == '-';
            (text.chars().all(hex), Bad::Uuid)
        } else {
            return Ok(());
        };
        found.then_some(()).ok_or(reason)
    }
}

fn integer(value: &str, min: i128, max: i128) -> Result<Number, Bad> {
    let number = Number::read(value).ok_or(Bad::NotANumber)?;
    if !number.whole() {
        return Err(Bad::WholeNumber);
    }
    // Digits too many for an i128 are out of every column's range as well.
    let held = (number.as_str().parse()).is_ok_and(|n: i128| (min..=max).contains(&n));
    held.then_some(number).ok_or(Bad::OutOfRange)
}

fn decimal(value: &str) -> Result<Number, Bad> {
    let number = Number::read(value).ok_or(Bad::NotANumber)?;
    let plain = !number.as_str().contains(['e', 'E']);
    plain.then_some(number).ok_or(Bad::Exponent)
}

fn float(value: &str, single: bool) -> Result<Number, Bad> {
    let number = Number::read(value).ok_or(Bad::NotANumber)?;
    let text = number.as_str();
    let parsed = if single {
        text.parse::<f32>().map(f64::from)
    } else {
        text.parse::<f64>()
    };
    // A value too large reads as infinity and one too small as zero; the server refuses both.
    let held = parsed.is_ok_and(|f| f.is_finite() && (f != 0.0 || number.zero()));
    held.then_some(number).ok_or(Bad::OutOfRange)
}

/// The condition `filter` adds to a browse of `target`; None for a blank text.
pub(super) fn condition(
    target: &EditTarget,
    filter: &ColumnFilter,
) -> Result<Option<String>, BrowseError> {
    let name = || filter.column().to_owned();
    let column = target
        .column(filter.column())
        .ok_or_else(|| BrowseError::UnknownFilter { column: name() })?;
    parse_column_filter(filter.text())
        .and_then(|test| {
            test.map(|t| written(target.engine(), column, t))
                .transpose()
        })
        .map_err(|reason| BrowseError::ColumnFilter {
            column: name(),
            reason,
        })
}

fn written(engine: Engine, column: &EditColumn, test: ColumnTest) -> Result<String, Bad> {
    let kind = Kind::of(engine, column);
    let name = quote_ident(engine, column.name());
    // Postgres calls a composite of NULL fields NULL and one with some of them not `NOT NULL`. Only
    // the DISTINCT form asks about the value itself, and it needs no operator of the type.
    let (null, not_null) = if engine == Engine::Postgres && kind == Kind::Other {
        ("IS NOT DISTINCT FROM NULL", "IS DISTINCT FROM NULL")
    } else {
        ("IS NULL", "IS NOT NULL")
    };
    match test {
        ColumnTest::IsNull => Ok(format!("{name} {null}")),
        ColumnTest::NotNull => Ok(format!("{name} {not_null}")),
        ColumnTest::Cmp(op, value) => compare(engine, &kind, column, op, &value),
        ColumnTest::Contains(value) if kind.plain_equals() => {
            // A SQLite number column may hold `abc`, but only `=abc` asks for it.
            if kind == Kind::LiteNumber && Number::read(&value).is_none() {
                return Err(Bad::NotANumber);
            }
            compare(engine, &kind, column, CmpOp::Eq, &value)
        }
        ColumnTest::Contains(value) => {
            kind.searchable(&value)?;
            Ok(search(engine, &kind, &name, &value))
        }
    }
}

fn compare(
    engine: Engine,
    kind: &Kind,
    column: &EditColumn,
    op: CmpOp,
    value: &str,
) -> Result<String, Bad> {
    let name = quote_ident(engine, column.name());
    let literal = kind.literal(engine, op, value)?;
    // Without an affinity a column may hold 5, '5' and '+5', and the text may be the one typed.
    if *kind == Kind::LiteLoose
        && !op.orders()
        && let Some(number) = Number::read(value)
    {
        let word = if op == CmpOp::Eq { "IN" } else { "NOT IN" };
        let mut texts = vec![number.as_str(), value];
        texts.dedup();
        let texts = texts.into_iter().map(|t| SqlLiteral::quoted(engine, t));
        let held: Vec<String> = iter::once(literal)
            .chain(texts)
            .map(|l| l.to_string())
            .collect();
        return Ok(format!("{name} {word} ({})", held.join(", ")));
    }
    // A stored time follows a space or a `T`, which order apart, so both sides are read with a
    // space. A day alone orders rightly against either and leaves the column to its index.
    if *kind == Kind::LiteDate && op.orders() && value.contains([' ', 'T']) {
        let literal = SqlLiteral::quoted(engine, &value.replace('T', " "));
        // `replace` would turn a stored number into text, which orders among the dates.
        let spaced = format!(
            "CASE typeof({name}) WHEN 'text' THEN replace({name}, 'T', ' ') ELSE {name} END"
        );
        return Ok(format!("{spaced} {} {literal}", op.sql()));
    }
    // Postgres has no operator for a domain over an enum, so the column is read as the enum. The
    // cast type is a name the server quoted itself.
    let term = if matches!(kind, Kind::Enum(_)) {
        format!("{name}::{}", column.cast_type())
    } else {
        name
    };
    Ok(format!("{term} {} {literal}", op.sql()))
}

/// The case-insensitive search over the text the grid shows for the column.
fn search(engine: Engine, kind: &Kind, name: &str, value: &str) -> String {
    let mut pattern = String::from("%");
    for c in value.chars() {
        // `!` escapes, since a backslash would mean one thing in the literal and another in LIKE.
        if matches!(c, '!' | '%' | '_') {
            pattern.push('!');
        }
        pattern.push(c);
    }
    pattern.push('%');
    let pattern = SqlLiteral::quoted(engine, &pattern);
    let (term, like) = match (engine, kind) {
        (Engine::Postgres, Kind::Text) => (name.to_owned(), "ILIKE"),
        // As text an inet always names its prefix length, which the grid leaves out for a host.
        (Engine::Postgres, Kind::Address { network: false }) => {
            (format!("abbrev({name})"), "ILIKE")
        }
        (Engine::Postgres, _) => (format!("{name}::text"), "ILIKE"),
        _ => (name.to_owned(), "LIKE"),
    };
    format!("{term} {like} {pattern} ESCAPE '!'")
}

impl EditTarget {
    /// Whether plain text in `column`'s filter field asks for equality rather than a search.
    pub fn filter_equals(&self, column: &str) -> bool {
        self.column(column)
            .is_some_and(|c| Kind::of(self.engine(), c).plain_equals())
    }

    /// Why `filter` cannot filter this target, checked as `browse_sql` checks it.
    pub fn check_column_filter(&self, filter: &ColumnFilter) -> Result<(), BrowseError> {
        condition(self, filter).map(drop)
    }
}
