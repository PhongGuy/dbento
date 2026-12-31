//! What each column's filter field may hold and the condition it becomes. A typed value reaches
//! the SQL only as a [`SqlLiteral`], so it is always a checked number or quoted text.

use std::iter;
use std::net::IpAddr;

use super::BrowseError;
use super::sorted::mysql_base;
use super::tail::Tail;
use crate::Engine;
use crate::column_filter::{
    CmpOp, ColumnFilter, ColumnTest, FilterTextError as Bad, parse_column_filter,
};
use crate::introspect::quote_ident;
use crate::rowedit::sql::{Affinity, sqlite_affinity};
use crate::rowedit::target::mysql_bytes;
use crate::rowedit::{EditColumn, EditTarget};

mod dates;
mod literal;
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "the wrapped query is the only caller")
)]
mod result;
#[cfg(test)]
mod tests;
use literal::{Number, SqlLiteral, address, bool_word, not_finite, uuid};
#[allow(unused_imports, reason = "the wrapped query is the only caller")]
pub(crate) use result::{ResultCondition, ResultRefusal, result_condition};

/// The most digits MySQL reads in a decimal; it takes a longer literal for another number.
const MYSQL_DIGITS: usize = 65;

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
    /// The MySQL types that hold other values than the Postgres ones named alike.
    MyDate,
    MyTime,
    MyDateTime,
    MyYear,
    /// A MySQL ENUM: a label matches in any case and none is before another.
    MyEnum(Vec<String>),
    MySet(Vec<String>),
    /// A MariaDB address, which has no prefix length.
    MyAddress {
        six: bool,
    },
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
            Engine::Mysql if mysql_bytes(column.meta()) => Kind::Bytes,
            Engine::Mysql => Kind::mysql(column.meta().type_name()),
            Engine::Mssql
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

    fn mysql(ty: &str) -> Kind {
        let int = |bits: u32| {
            let values = 1_i128 << bits;
            if ty.to_ascii_lowercase().contains(" unsigned") {
                Kind::integer(0, values - 1)
            } else {
                Kind::integer(-values / 2, values / 2 - 1)
            }
        };
        match mysql_base(ty).to_ascii_lowercase().as_str() {
            "tinyint" => int(8),
            "smallint" => int(16),
            "mediumint" => int(24),
            "int" | "integer" => int(32),
            "bigint" => int(64),
            "decimal" | "numeric" => Kind::Decimal,
            "float" => Kind::Float { single: true },
            "double" => Kind::Float { single: false },
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" => Kind::Text,
            "date" => Kind::MyDate,
            "time" => Kind::MyTime,
            "datetime" | "timestamp" => Kind::MyDateTime,
            "year" => Kind::MyYear,
            "uuid" => Kind::Uuid,
            "inet4" => Kind::MyAddress { six: false },
            "inet6" => Kind::MyAddress { six: true },
            "enum" => mysql_labels(ty).map_or(Kind::Other, Kind::MyEnum),
            "set" => mysql_labels(ty).map_or(Kind::Other, Kind::MySet),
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
    fn plain_equals(&self, engine: Engine) -> bool {
        // MySQL shows a FLOAT rounded, so the shown value may equal no row.
        if engine == Engine::Mysql && *self == (Kind::Float { single: true }) {
            return false;
        }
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
    fn literal(&self, tail: Tail, op: CmpOp, value: &str) -> Result<SqlLiteral, Bad> {
        let mysql = tail.engine() == Engine::Mysql;
        let quoted = |text: &str| SqlLiteral::quoted(tail, text);
        // MySQL compares a quoted number as a double; the others read it as the column's type.
        let numeric = |number: Number| {
            if mysql {
                SqlLiteral::bare(number)
            } else {
                quoted(number.as_str())
            }
        };
        let quoted_if = |ok: bool, reason: Bad| ok.then(|| quoted(value)).ok_or(reason);
        match self {
            Kind::Integer { min, max } => integer(value, *min, *max).map(numeric),
            Kind::Decimal | Kind::Float { .. } if !mysql && not_finite(value) => Ok(quoted(value)),
            Kind::Decimal => {
                let number = decimal(value)?;
                let digits = number.as_str().bytes().filter(u8::is_ascii_digit).count();
                if mysql && digits > MYSQL_DIGITS {
                    return Err(Bad::OutOfRange);
                }
                Ok(numeric(number))
            }
            // As a double, since a decimal is cut to what a decimal holds.
            Kind::Float { single: false } if mysql => {
                float(value, false).map(|number| SqlLiteral::bare(number.double()))
            }
            Kind::Float { single } => float(value, *single).map(numeric),
            Kind::Bool => bool_word(value).map(quoted).ok_or(Bad::NotABoolean),
            Kind::Date => quoted_if(dates::date(value), Bad::Date),
            Kind::Time => quoted_if(dates::time(value), Bad::Time),
            Kind::Timestamp { zone } => quoted_if(dates::timestamp(value, *zone), Bad::DateTime),
            Kind::Uuid => uuid(value).map(|u| quoted(&u)).ok_or(Bad::Uuid),
            Kind::Enum(labels) => quoted_if(labels.iter().any(|l| l == value), Bad::Label),
            Kind::Address { network } => quoted_if(address(value, *network), Bad::Address),
            Kind::MyDate => quoted_if(dates::my_date(value), Bad::Date),
            Kind::MyTime => quoted_if(dates::my_time(value), Bad::Time),
            Kind::MyDateTime => quoted_if(dates::my_datetime(value), Bad::DateTime),
            Kind::MyYear => quoted_if(dates::my_year(value), Bad::Year),
            Kind::MyEnum(_) | Kind::MySet(_) if op.orders() => Err(Bad::OnlyEquals),
            // The server shows a stored value that was invalid as ''.
            Kind::MyEnum(_) if value.is_empty() => Ok(quoted("")),
            Kind::MyEnum(labels) => {
                let at = label_at(labels, value).ok_or(Bad::Label)?;
                Ok(quoted(&labels[at]))
            }
            Kind::MySet(labels) => Ok(quoted(&set_value(labels, value)?)),
            Kind::MyAddress { six } => match value.parse() {
                // MariaDB 10.11 reads no plain IPv4 address as an INET6.
                Ok(IpAddr::V4(ip)) if *six => Ok(quoted(&format!("::ffff:{ip}"))),
                Ok(ip) => quoted_if(*six || ip.is_ipv4(), Bad::Address),
                Err(_) => Err(Bad::Address),
            },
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
        } else if matches!(self, Kind::MyDate | Kind::MyTime | Kind::MyDateTime) {
            (dates::my_searchable(text), Bad::DateSearch)
        } else if *self == Kind::MyYear {
            (text.chars().all(|c| c.is_ascii_digit()), Bad::Year)
        } else if *self == Kind::Uuid {
            let hex = |c: char| c.is_ascii_hexdigit() || c == '-';
            (text.chars().all(hex), Bad::Uuid)
        } else {
            return Ok(());
        };
        found.then_some(()).ok_or(reason)
    }
}

/// The labels of `enum(…)` and `set(…)`, read from the type name; None for another shape. The
/// server doubles a quote in a label and writes a backslash, a line break and a NUL as escapes.
fn mysql_labels(ty: &str) -> Option<Vec<String>> {
    let (_, list) = ty.split_once('(')?;
    let mut chars = list.strip_suffix(')')?.chars().peekable();
    let mut labels = Vec::new();
    loop {
        chars.next_if_eq(&'\'')?;
        let mut label = String::new();
        loop {
            label.push(match chars.next()? {
                '\'' if chars.next_if_eq(&'\'').is_none() => break,
                '\\' => match chars.next()? {
                    '\\' => '\\',
                    'n' => '\n',
                    'r' => '\r',
                    '0' => '\0',
                    _ => return None,
                },
                c => c,
            });
        }
        labels.push(label);
        match chars.next() {
            None => return Some(labels),
            Some(',') => {}
            Some(_) => return None,
        }
    }
}

/// Where in `labels` the one that `value` names stands: the exact label, or else one that differs
/// only in case.
fn label_at(labels: &[String], value: &str) -> Option<usize> {
    let lower = value.to_lowercase();
    let exact = labels.iter().position(|l| l == value);
    exact.or_else(|| labels.iter().position(|l| l.to_lowercase() == lower))
}

/// The labels `value` names between its commas, in declared order, the only one a SET is stored in.
fn set_value(labels: &[String], value: &str) -> Result<String, Bad> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut named = (value.split(','))
        .map(|part| label_at(labels, part.trim()).ok_or(Bad::Label))
        .collect::<Result<Vec<usize>, Bad>>()?;
    named.sort_unstable();
    named.dedup();
    let named: Vec<&str> = named.into_iter().map(|at| labels[at].as_str()).collect();
    Ok(named.join(","))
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
    tail: Tail,
) -> Result<Option<String>, BrowseError> {
    let name = || filter.column().to_owned();
    let column = target
        .column(filter.column())
        .ok_or_else(|| BrowseError::UnknownFilter { column: name() })?;
    parse_column_filter(filter.text())
        .and_then(|test| {
            let term = quote_ident(tail.engine(), column.name());
            test.map(|t| written(tail, column, &term, t)).transpose()
        })
        .map_err(|reason| BrowseError::ColumnFilter {
            column: name(),
            reason,
        })
}

/// The condition `test` asks of `term`, the SQL that names `column` in the statement.
fn written(tail: Tail, column: &EditColumn, term: &str, test: ColumnTest) -> Result<String, Bad> {
    let engine = tail.engine();
    let kind = Kind::of(engine, column);
    // Postgres calls a composite of NULL fields NULL and one with some of them not `NOT NULL`. Only
    // the DISTINCT form asks about the value itself, and it needs no operator of the type.
    let (null, not_null) = if engine == Engine::Postgres && kind == Kind::Other {
        ("IS NOT DISTINCT FROM NULL", "IS DISTINCT FROM NULL")
    } else {
        ("IS NULL", "IS NOT NULL")
    };
    match test {
        ColumnTest::IsNull => Ok(format!("{term} {null}")),
        ColumnTest::NotNull => Ok(format!("{term} {not_null}")),
        ColumnTest::Cmp(op, value) => compare(tail, &kind, column, term, op, &value),
        ColumnTest::Contains(value) if kind.plain_equals(engine) => {
            // A SQLite number column may hold `abc`, but only `=abc` asks for it.
            if kind == Kind::LiteNumber && Number::read(&value).is_none() {
                return Err(Bad::NotANumber);
            }
            compare(tail, &kind, column, term, CmpOp::Eq, &value)
        }
        ColumnTest::Contains(value) => {
            kind.searchable(&value)?;
            Ok(search(tail, &kind, term, &value))
        }
    }
}

fn compare(
    tail: Tail,
    kind: &Kind,
    column: &EditColumn,
    term: &str,
    op: CmpOp,
    value: &str,
) -> Result<String, Bad> {
    let literal = kind.literal(tail, op, value)?;
    // As a FLOAT, since the bare number is a decimal or a double that no FLOAT equals.
    if tail.engine() == Engine::Mysql && *kind == (Kind::Float { single: true }) {
        return Ok(format!("{term} {} CAST({literal} AS FLOAT)", op.sql()));
    }
    // Without an affinity a column may hold 5, '5' and '+5', and the text may be the one typed.
    if *kind == Kind::LiteLoose
        && !op.orders()
        && let Some(number) = Number::read(value)
    {
        let word = if op == CmpOp::Eq { "IN" } else { "NOT IN" };
        let mut texts = vec![number.as_str(), value];
        texts.dedup();
        let texts = texts.into_iter().map(|t| SqlLiteral::quoted(tail, t));
        let held: Vec<String> = iter::once(literal)
            .chain(texts)
            .map(|l| l.to_string())
            .collect();
        return Ok(format!("{term} {word} ({})", held.join(", ")));
    }
    // One time has many spellings, `09:30` and `09:30:00.0` among them, and all lie between the
    // shortest and the longest.
    if matches!(kind, Kind::LiteDate | Kind::LiteTime) && op.orders() {
        let (shortest, longest) = dates::lite_span(value);
        let bound = if matches!(op, CmpOp::Lt | CmpOp::Ge) {
            shortest
        } else {
            longest
        };
        let literal = SqlLiteral::quoted(tail, &bound);
        // A stored time follows a space or a `T`, which order apart, so both sides are read with a
        // space. A bound without a time, which a day has only for `<` and `>=`, orders rightly
        // against either and leaves the column to its index.
        let ordered = if bound.contains(' ') {
            // `replace` would turn a stored number into text, which orders among the dates.
            format!(
                "CASE typeof({term}) WHEN 'text' THEN replace({term}, 'T', ' ') ELSE {term} END"
            )
        } else {
            term.to_owned()
        };
        return Ok(format!("{ordered} {} {literal}", op.sql()));
    }
    // Postgres has no operator for a domain over an enum, so the column is read as the enum. The
    // cast type is a name the server quoted itself.
    let read = if matches!(kind, Kind::Enum(_)) {
        format!("{term}::{}", column.cast_type())
    } else {
        term.to_owned()
    };
    Ok(format!("{read} {} {literal}", op.sql()))
}

/// The case-insensitive search over the text the grid shows for the column.
fn search(tail: Tail, kind: &Kind, name: &str, value: &str) -> String {
    let mut pattern = String::from("%");
    for c in value.chars() {
        // `!` escapes, since a backslash would mean one thing in the literal and another in LIKE.
        if matches!(c, '!' | '%' | '_') {
            pattern.push('!');
        }
        pattern.push(c);
    }
    pattern.push('%');
    let pattern = SqlLiteral::quoted(tail, &pattern);
    let (term, like) = match (tail.engine(), kind) {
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
            .is_some_and(|c| Kind::of(self.engine(), c).plain_equals(self.engine()))
    }

    /// Why `filter` cannot filter this target, checked as `browse_sql` checks it.
    pub fn check_column_filter(&self, filter: &ColumnFilter) -> Result<(), BrowseError> {
        condition(self, filter, Tail::plain(self.engine())).map(drop)
    }
}
