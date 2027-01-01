//! What a column's filter field means: its small text language, and whether a loaded cell
//! passes it.

use std::cmp::Ordering;

use crate::Engine;
use crate::value::{CellRef, ColumnInfo};
use crate::workspace::is_identifier;

mod stamp;
use stamp::Stamp;

/// The longest field text, in characters.
pub const MAX_FILTER_TEXT: usize = 8_192;

/// A comparison a field can ask for.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    /// `=`
    Eq,
    /// `!=` or `<>`
    Ne,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `<`
    Lt,
    /// `<=`
    Le,
}

impl CmpOp {
    /// The operator as SQL writes it.
    pub(crate) fn sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Lt => "<",
            Self::Le => "<=",
        }
    }

    /// Whether it asks which of two values comes first.
    pub(crate) fn orders(self) -> bool {
        !matches!(self, Self::Eq | Self::Ne)
    }

    /// Whether it holds for a value that sorts so against the one asked for.
    fn holds(self, order: Ordering) -> bool {
        match self {
            Self::Eq => order.is_eq(),
            Self::Ne => order.is_ne(),
            Self::Gt => order.is_gt(),
            Self::Ge => order.is_ge(),
            Self::Lt => order.is_lt(),
            Self::Le => order.is_le(),
        }
    }
}

/// What one field asks of its column.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnTest {
    /// Plain text; whether it asks for equality or a search is the column's to decide.
    Contains(String),
    /// The value compares so with this one.
    Cmp(CmpOp, String),
    /// The value is NULL.
    IsNull,
    /// The value is not NULL.
    NotNull,
}

/// Why a field's text filters nothing.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FilterTextError {
    /// An operator without a value, an open quote or an empty `""`: more is to be typed.
    #[error("type a value")]
    Unfinished,
    /// More than [`MAX_FILTER_TEXT`] characters.
    #[error("too long: a filter holds at most 8,192 characters")]
    TooLong,
    /// The text holds a NUL character.
    #[error("a filter cannot hold a NUL character")]
    Nul,
    /// The column holds numbers and the value is not one.
    #[error("this column holds numbers")]
    NotANumber,
    /// The column holds true or false and the value is neither.
    #[error("this column holds true or false")]
    NotABoolean,
    /// The column holds bytes, which only `null` and `!null` can test.
    #[error("this column holds bytes: use null or !null")]
    Bytes,
    /// The column holds whole numbers and the value has a fraction or an exponent.
    #[error("this column holds whole numbers")]
    WholeNumber,
    /// The column holds decimals and the value has an exponent.
    #[error("write the number without an exponent")]
    Exponent,
    /// A number the column's type cannot hold.
    #[error("this number is out of the column's range")]
    OutOfRange,
    /// The value is no date.
    #[error("write a date as 2026-12-28, or compare it in WHERE")]
    Date,
    /// The value is no time.
    #[error("write a time as 14:30 or 14:30:05, or compare it in WHERE")]
    Time,
    /// The value is no date and time.
    #[error("write a date as 2026-12-28 or 2026-12-28 14:30, or compare it in WHERE")]
    DateTime,
    /// The value is no year.
    #[error("write a year as 2026")]
    Year,
    /// A search text that no date or time contains.
    #[error("dates are searched as shown, for example 2026-12")]
    DateSearch,
    /// The value is no uuid.
    #[error("this column holds uuids")]
    Uuid,
    /// The value is no IP address.
    #[error("this column cannot hold that address")]
    Address,
    /// The value is none of the type's labels.
    #[error("not one of this type's values; reload the table if it was added just now")]
    Label,
    /// The column's values have no order a comparison could use.
    #[error("use = or != on this column")]
    OnlyEquals,
    /// The column's type has no comparison here.
    #[error("this column can only be searched; compare it in WHERE")]
    NoCompare,
}

/// Reads a field's text; None when it is blank. `null` and `!null` test for NULL in any case;
/// `=`, `!=`, `<>`, `>`, `>=`, `<` and `<=` compare with the rest; any other text is plain.
/// Spaces around a value are dropped, and one outer pair of double quotes keeps it as written.
pub fn parse_column_filter(text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    if text.contains('\0') {
        return Err(FilterTextError::Nul);
    }
    if text.chars().nth(MAX_FILTER_TEXT).is_some() {
        return Err(FilterTextError::TooLong);
    }
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.eq_ignore_ascii_case("null") {
        return Ok(Some(ColumnTest::IsNull));
    }
    if text.eq_ignore_ascii_case("!null") {
        return Ok(Some(ColumnTest::NotNull));
    }
    // Two-character operators first, so `>=5` is never `>` with the value `=5`.
    const OPS: [(&str, CmpOp); 7] = [
        ("!=", CmpOp::Ne),
        ("<>", CmpOp::Ne),
        (">=", CmpOp::Ge),
        ("<=", CmpOp::Le),
        ("=", CmpOp::Eq),
        (">", CmpOp::Gt),
        ("<", CmpOp::Lt),
    ];
    for (sign, op) in OPS {
        if let Some(rest) = text.strip_prefix(sign) {
            let rest = rest.trim_start();
            if rest.is_empty() {
                return Err(FilterTextError::Unfinished);
            }
            return Ok(Some(ColumnTest::Cmp(op, unquoted(rest)?.to_owned())));
        }
    }
    match unquoted(text)? {
        "" => Err(FilterTextError::Unfinished),
        value => Ok(Some(ColumnTest::Contains(value.to_owned()))),
    }
}

/// `text` without its outer pair of double quotes; an opening quote needs its closing one.
fn unquoted(text: &str) -> Result<&str, FilterTextError> {
    match text.strip_prefix('"') {
        None => Ok(text),
        Some(rest) => rest.strip_suffix('"').ok_or(FilterTextError::Unfinished),
    }
}

/// One column's filter on a browsed table: the column's name and the field's text as typed,
/// neither checked yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnFilter {
    column: String,
    text: String,
}

impl ColumnFilter {
    /// The filter `text` on `column`; a blank text filters nothing.
    pub fn new(column: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            text: text.into(),
        }
    }

    /// The column's name.
    pub fn column(&self) -> &str {
        &self.column
    }

    /// The text as typed.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Base names of number types on engines that give no oid.
const NUMBER_TYPES: [&str; 27] = [
    "tinyint",
    "smallint",
    "mediumint",
    "int",
    "integer",
    "bigint",
    "hugeint",
    "utinyint",
    "usmallint",
    "uinteger",
    "ubigint",
    "uhugeint",
    "int2",
    "int4",
    "int8",
    "decimal",
    "dec",
    "numeric",
    "number",
    "float",
    "float4",
    "float8",
    "double",
    "real",
    "money",
    "smallmoney",
    "year",
];
/// Base names of types whose cells arrive as bytes on every engine that is not SQLite.
const BYTES_TYPES: [&str; 9] = [
    "blob",
    "bytes",
    "tinyblob",
    "mediumblob",
    "longblob",
    "binary",
    "varbinary",
    "bytea",
    "image",
];
/// Base names of types whose values order, by their text or as the times it shows.
const ORDERED_TYPES: [&str; 23] = [
    "char",
    "varchar",
    "text",
    "bpchar",
    "character",
    "nchar",
    "nvarchar",
    "ntext",
    "tinytext",
    "mediumtext",
    "longtext",
    "string",
    "clob",
    "date",
    "datetime",
    "datetime2",
    "smalldatetime",
    "timestamp",
    "timestamptz",
    "timestamp_s",
    "timestamp_ms",
    "timestamp_ns",
    "uuid",
];
/// Base names of timestamp types.
const STAMP_TYPES: [&str; 9] = [
    "datetime",
    "datetime2",
    "smalldatetime",
    "datetimeoffset",
    "timestamp",
    "timestamptz",
    "timestamp_s",
    "timestamp_ms",
    "timestamp_ns",
];

/// How a column's cells compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// True or false, in any of the spellings Postgres reads.
    Bool,
    /// Bytes, which only the NULL tests read.
    Bytes,
    /// Numbers; a column that is not `strict` can hold text beside them.
    Number { strict: bool },
    /// No useful type: numbers when both sides read as one, else text.
    Loose,
    /// Any other text; `ordered` when it, or the time it shows, sorts like the values.
    Text { ordered: bool },
}

/// `name`, a lower-case type name, before its arguments and modifiers.
fn base_name(name: &str) -> &str {
    name.split(['(', ' ']).next().unwrap_or_default()
}

impl Kind {
    fn of(column: &ColumnInfo, engine: Option<Engine>) -> Kind {
        let name = column.type_name().to_ascii_lowercase();
        if name.ends_with(']') {
            return Kind::Text { ordered: false };
        }
        if engine == Some(Engine::Redis) {
            return Kind::Loose;
        }
        let base = base_name(&name);
        if samples_types(engine) {
            Kind::of_sampled(base)
        } else if let Some(oid) = column.pg_type_oid() {
            Kind::of_oid(oid)
        } else if matches!(engine, Some(Engine::Sqlite | Engine::Libsql)) {
            Kind::of_sqlite(base, column.is_numeric())
        } else {
            Kind::of_declared(base, engine)
        }
    }

    /// A type named after the first rows' values, so later rows may hold anything else.
    fn of_sampled(base: &str) -> Kind {
        match base {
            "int" | "long" | "float" | "double" | "decimal" | "n" | "any" | "mixed" | "null"
            | "" => Kind::Loose,
            // MongoDB's `binData` is not among them: its driver writes binary values as text.
            "bytes" | "b" => Kind::Bytes,
            "string" | "date" | "datetime" | "uuid" | "s" => Kind::Text { ordered: true },
            _ => Kind::Text { ordered: false },
        }
    }

    fn of_oid(oid: u32) -> Kind {
        match oid {
            16 => Kind::Bool,
            17 => Kind::Bytes,
            // int8, int2, int4, oid, float4, float8, numeric.
            20 | 21 | 23 | 26 | 700 | 701 | 1700 => Kind::Number { strict: true },
            // "char", name, text, bpchar, varchar, date, timestamp, timestamptz, uuid.
            18 | 19 | 25 | 1042 | 1043 | 1082 | 1114 | 1184 | 2950 => Kind::Text { ordered: true },
            _ => Kind::Text { ordered: false },
        }
    }

    /// A declared type is only a preference here, so none of them rules a value out.
    fn of_sqlite(base: &str, numeric: bool) -> Kind {
        if base.is_empty() || BYTES_TYPES.contains(&base) {
            Kind::Loose
        } else if numeric || NUMBER_TYPES.contains(&base) {
            Kind::Number { strict: false }
        } else {
            Kind::Text {
                ordered: ORDERED_TYPES.contains(&base),
            }
        }
    }

    fn of_declared(base: &str, engine: Option<Engine>) -> Kind {
        let mssql = engine == Some(Engine::Mssql);
        let bytes = BYTES_TYPES.contains(&base)
            || match base {
                "bit" | "vector" => engine == Some(Engine::Mysql),
                "geometry" => mssql || engine == Some(Engine::Mysql),
                "rowversion" | "geography" | "hierarchyid" => mssql,
                // A CLR type of the user's own is named with its schema.
                _ => mssql && base.contains('.'),
            };
        if base.is_empty() {
            Kind::Loose
        } else if bytes {
            Kind::Bytes
        } else if matches!(base, "bool" | "boolean") || mssql && base == "bit" {
            Kind::Bool
        } else if NUMBER_TYPES.contains(&base) {
            Kind::Number { strict: true }
        } else {
            let offset = mssql && base == "datetimeoffset";
            Kind::Text {
                ordered: offset || ORDERED_TYPES.contains(&base),
            }
        }
    }
}

/// Which part of a cell's text a comparison reads, and how; a search reads the whole text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// The text as it is.
    Plain,
    /// Text filled up with spaces, which do not count.
    Padded,
    /// A day, asked for without a time.
    Date,
    /// A point in time; text that shows none compares as text.
    Stamp(Zone),
    /// The same inside MongoDB's `ISODate('...')`; text without that wrapper as it is.
    IsoDate,
    /// SurrealDB's times among other values: text that ends in `Z` as one, other text as it is.
    AmongText,
    /// A uuid, in either letter case.
    Uuid,
}

/// What a timestamp column's cells say of their zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    /// Nothing, so a value may name none.
    None,
    /// The one they are shown in; a value without one asks for the clock shown.
    Shown,
    /// The one each was stored with; a value without one is in UTC, as SQL Server reads it.
    Stored,
}

impl Form {
    fn of(column: &ColumnInfo, engine: Option<Engine>, kind: Kind) -> Form {
        let name = column.type_name().to_ascii_lowercase();
        let base = base_name(&name);
        if engine == Some(Engine::Mongodb) {
            // A date can also turn up in a column its first rows gave no type.
            return if kind == Kind::Loose || base == "date" {
                Form::IsoDate
            } else {
                Form::Plain
            };
        }
        if engine == Some(Engine::Surrealdb) && kind == Kind::Loose {
            return Form::AmongText;
        }
        // SQLite keeps whatever text was stored and compares it as it is.
        let lite = matches!(engine, Some(Engine::Sqlite | Engine::Libsql));
        if lite || !matches!(kind, Kind::Text { .. }) {
            return Form::Plain;
        }
        match (column.pg_type_oid(), engine, base) {
            (Some(1042), _, _) => Form::Padded,
            (Some(2950), _, _) => Form::Uuid,
            (Some(1082), _, _) => Form::Date,
            (Some(1114), _, _) => Form::Stamp(Zone::None),
            (Some(1184), _, _) => Form::Stamp(Zone::Shown),
            (Some(_), _, _) => Form::Plain,
            (None, Some(Engine::Mssql), "char" | "nchar") => Form::Padded,
            (None, _, "date") => Form::Date,
            (None, Some(Engine::Mssql), "datetimeoffset") => Form::Stamp(Zone::Stored),
            (None, Some(Engine::Surrealdb | Engine::S3), "datetime" | "timestamp") => {
                Form::Stamp(Zone::Shown)
            }
            (None, _, base) if STAMP_TYPES.contains(&base) => {
                let zoned = base == "timestamptz" || name.ends_with("with time zone");
                Form::Stamp(if zoned { Zone::Shown } else { Zone::None })
            }
            (None, _, "uuid" | "uniqueidentifier") => Form::Uuid,
            (None, _, _) => Form::Plain,
        }
    }

    /// The time `value` asks for; None where the cells or the value are text. An error says that
    /// no cell of the column can be it.
    fn time(self, value: &str, engine: Option<Engine>) -> Result<Option<Stamp>, FilterTextError> {
        let wrong = match self {
            Form::Plain | Form::Padded | Form::Uuid => return Ok(None),
            Form::Date => FilterTextError::Date,
            Form::Stamp(_) | Form::IsoDate | Form::AmongText => FilterTextError::DateTime,
        };
        // MySQL stores days that no calendar has, and only these two hold the ends of time.
        let wide = !matches!(engine, Some(Engine::Mysql | Engine::Mssql | Engine::S3));
        let time = Stamp::parse(iso_date(value).unwrap_or(value))
            .filter(|time| time.is_real() || engine == Some(Engine::Mysql) && time.has_zero())
            .filter(|time| wide || !time.is_early_or_endless());
        match (self, time) {
            (Form::Date, Some(time)) if time.is_date() => Ok(Some(time)),
            (Form::Stamp(Zone::None), Some(time)) if time.has_offset() => Err(wrong),
            (Form::Stamp(Zone::Stored), Some(time)) => Ok(Some(time.or_utc())),
            (Form::Stamp(_) | Form::IsoDate | Form::AmongText, Some(time)) => Ok(Some(time)),
            (Form::IsoDate | Form::AmongText, None) => Ok(None),
            (Form::Stamp(_), None) if samples_types(engine) => Ok(None),
            _ => Err(wrong),
        }
    }

    /// Where `cell` sorts against `value`, which asks for `time`.
    fn order(self, cell: &str, value: &str, time: Option<&Stamp>) -> Ordering {
        let by_time = |cell: &str| time.and_then(|time| Some(Stamp::parse(cell)?.cmp(time)));
        match self {
            Form::Plain => cell.cmp(value),
            Form::Padded => cell.trim_end_matches(' ').cmp(value.trim_end_matches(' ')),
            Form::Date | Form::Stamp(_) => {
                by_time(cell).unwrap_or_else(|| unzoned(cell).cmp(unzoned(value)))
            }
            // The cell says whether it is a date; the value may be typed with or without.
            Form::IsoDate => match iso_date(cell) {
                Some(date) => by_time(date).unwrap_or_else(|| {
                    unzoned(date).cmp(unzoned(iso_date(value).unwrap_or(value)))
                }),
                None => cell.cmp(value),
            },
            Form::AmongText => (cell.ends_with('Z').then(|| by_time(cell)).flatten())
                .unwrap_or_else(|| cell.cmp(value)),
            Form::Uuid => {
                let value = value.bytes().map(|b| b.to_ascii_lowercase());
                cell.bytes().map(|b| b.to_ascii_lowercase()).cmp(value)
            }
        }
    }
}

/// The text inside MongoDB's `ISODate('...')`.
fn iso_date(text: &str) -> Option<&str> {
    text.strip_prefix("ISODate('")?.strip_suffix("')")
}

/// How a driver's text starts and ends for values that no order reaches.
type Wrappers = &'static [(&'static str, &'static str)];

/// The wrappers of `engine` in a column without one type: MongoDB's identifiers, binary values,
/// arrays and documents, DynamoDB's lists, maps and sets, and SurrealDB's arrays, objects, sets,
/// geometries and files.
fn wrappers(engine: Option<Engine>) -> Wrappers {
    match engine {
        Some(Engine::Mongodb) => &[
            ("ObjectId('", "')"),
            ("UUID('", "')"),
            ("Binary.createFromBase64('", ")"),
            ("Timestamp({ ", " })"),
            ("[ ", " ]"),
            ("[]", ""),
            ("{ ", " }"),
            ("{}", ""),
        ],
        Some(Engine::Dynamodb) => &[("[", "]"), ("{", "}"), ("<<", ">>")],
        Some(Engine::Surrealdb) => &[
            ("[", "]"),
            ("{", "}"),
            ("<set>[", "]"),
            ("(", ")"),
            ("f'", "'"),
        ],
        _ => &[],
    }
}

/// Whether `text` shows a value that no order reaches in a column of `engine` without one type.
fn is_wrapped(text: &str, engine: Option<Engine>) -> bool {
    let within = |&(start, end): &(&str, &str)| match end {
        "" => text == start,
        end => text.starts_with(start) && text.ends_with(end),
    };
    wrappers(engine).iter().any(within) || engine == Some(Engine::Surrealdb) && is_record(text)
}

/// Whether `text` reads as a SurrealDB record such as `person:ann` or `⟨my table⟩:⟨a b⟩`. A
/// string of that shape reads the same, since cells carry no type.
fn is_record(text: &str) -> bool {
    let quoted = |mark, end| {
        text.starts_with(mark)
            .then(|| text.split_once(end))
            .flatten()
    };
    let key = if let Some((_, key)) = quoted('⟨', "⟩:").or_else(|| quoted('`', "`:")) {
        key
    } else {
        match text.split_once(':') {
            Some((table, key)) if is_identifier(table) => key,
            _ => return false,
        }
    };
    is_identifier(key) || key.parse::<i64>().is_ok() || {
        let opens = ["⟨", "`", "[", "{", "u'"];
        opens.iter().any(|open| key.starts_with(open))
    }
}

/// A timestamp's text without the `Z` that marks it as UTC.
fn unzoned(text: &str) -> &str {
    text.strip_suffix('Z').unwrap_or(text)
}

/// `text` as a search compares it: lower case, with the sigma that ends a word as any other.
fn folded(text: &str) -> String {
    let lower = text.to_lowercase();
    if lower.contains('\u{3c2}') {
        lower.replace('\u{3c2}', "\u{3c3}")
    } else {
        lower
    }
}

/// Whether the engine names a column's type after the values in its first rows.
fn samples_types(engine: Option<Engine>) -> bool {
    matches!(
        engine,
        Some(Engine::Mongodb | Engine::Surrealdb | Engine::Dynamodb)
    )
}

/// `text` as Postgres reads a boolean, in any case.
fn boolean(text: &str) -> Option<bool> {
    let is = |spellings: [&str; 6]| spellings.iter().any(|s| text.eq_ignore_ascii_case(s));
    if is(["t", "true", "yes", "y", "on", "1"]) {
        Some(true)
    } else if is(["f", "false", "no", "n", "off", "0"]) {
        Some(false)
    } else {
        None
    }
}

/// How a column of loaded cells reads the dates and times a comparison asks for.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterTimes {
    /// It holds none, or not only them.
    None,
    /// As days; a value has no time.
    Date,
    /// As times; a date alone is its midnight.
    Stamp,
    /// The same, and a value without an offset is in UTC.
    Utc,
    /// As the text that is stored.
    Text,
}

/// What the filter field of a loaded column takes, for telling it beside the field.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterAccepts {
    /// Whether it takes any value, not only `null` and `!null`.
    pub values: bool,
    /// Whether it takes `>`, `>=`, `<` and `<=`.
    pub orders: bool,
    /// Whether `=` tells upper from lower case.
    pub minds_case: bool,
    /// How it reads dates and times.
    pub times: FilterTimes,
}

/// What a cell is asked, its value read once for every row.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ask {
    Null,
    NotNull,
    /// The `folded` text to find.
    Contains(String),
    Bool {
        op: CmpOp,
        value: bool,
    },
    Cmp {
        op: CmpOp,
        value: String,
        number: Option<OwnedNumber>,
        time: Option<Stamp>,
    },
}

/// A `ColumnTest` made ready for the cells of one loaded column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellTest {
    kind: Kind,
    form: Form,
    ask: Ask,
    /// The engine whose wrapped values an order passes over; None in a column of one type.
    mixed: Option<Engine>,
}

impl CellTest {
    /// Whether plain text asks any value of `column` for equality rather than a search.
    pub fn plain_equals(column: &ColumnInfo, engine: Option<Engine>) -> bool {
        matches!(Kind::of(column, engine), Kind::Number { .. } | Kind::Bool)
    }

    /// Whether plain text that reads as a number asks `column` for equality, also where other
    /// text is searched.
    pub fn plain_number_equals(column: &ColumnInfo, engine: Option<Engine>) -> bool {
        match Kind::of(column, engine) {
            Kind::Number { .. } => true,
            Kind::Loose => samples_types(engine),
            Kind::Bool | Kind::Bytes | Kind::Text { .. } => false,
        }
    }

    /// What a field over `column`'s loaded cells takes, as `new` then does.
    pub fn accepts(column: &ColumnInfo, engine: Option<Engine>) -> FilterAccepts {
        let kind = Kind::of(column, engine);
        let form = Form::of(column, engine, kind);
        let name = column.type_name().to_ascii_lowercase();
        let base = base_name(&name);
        let lite = matches!(engine, Some(Engine::Sqlite | Engine::Libsql));
        let times = match form {
            Form::Date => FilterTimes::Date,
            Form::Stamp(Zone::Stored) => FilterTimes::Utc,
            Form::Stamp(_) => FilterTimes::Stamp,
            Form::IsoDate if kind != Kind::Loose => FilterTimes::Stamp,
            _ if lite && (base == "date" || STAMP_TYPES.contains(&base)) => FilterTimes::Text,
            Form::Plain | Form::Padded | Form::IsoDate | Form::AmongText | Form::Uuid => {
                FilterTimes::None
            }
        };
        let text = matches!(kind, Kind::Text { .. } | Kind::Loose);
        FilterAccepts {
            values: kind != Kind::Bytes,
            orders: !matches!(
                kind,
                Kind::Bytes | Kind::Bool | Kind::Text { ordered: false }
            ),
            minds_case: text && form != Form::Uuid && times == FilterTimes::None,
            times,
        }
    }

    /// Refuses a value the column's type can never hold, and an order its text does not have.
    pub fn new(
        test: &ColumnTest,
        column: &ColumnInfo,
        engine: Option<Engine>,
    ) -> Result<CellTest, FilterTextError> {
        let kind = Kind::of(column, engine);
        let form = Form::of(column, engine, kind);
        let mixed = engine.filter(|_| kind == Kind::Loose);
        let ready = |ask| {
            Ok(CellTest {
                kind,
                form,
                ask,
                mixed,
            })
        };
        let (op, value) = match test {
            ColumnTest::IsNull => return ready(Ask::Null),
            ColumnTest::NotNull => return ready(Ask::NotNull),
            ColumnTest::Contains(value) => (None, value.as_str()),
            ColumnTest::Cmp(op, value) => (Some(*op), value.as_str()),
        };
        let number = Number::parse(value).map(|n| n.owned());
        let equals = match kind {
            Kind::Bytes => return Err(FilterTextError::Bytes),
            Kind::Bool => {
                let value = boolean(value).ok_or(FilterTextError::NotABoolean)?;
                let op = op.unwrap_or(CmpOp::Eq);
                if op.orders() {
                    return Err(FilterTextError::OnlyEquals);
                }
                return ready(Ask::Bool { op, value });
            }
            // Text in a column that is not strict has to be asked for with an operator.
            Kind::Number { strict } if number.is_none() && (strict || op.is_none()) => {
                return Err(FilterTextError::NotANumber);
            }
            Kind::Number { .. } => true,
            Kind::Loose => number.is_some() && Self::plain_number_equals(column, engine),
            Kind::Text { .. } => false,
        };
        let Some(op) = op.or(equals.then_some(CmpOp::Eq)) else {
            return ready(Ask::Contains(folded(value)));
        };
        if op.orders() && kind == (Kind::Text { ordered: false }) {
            return Err(FilterTextError::OnlyEquals);
        }
        ready(Ask::Cmp {
            op,
            time: form.time(value, engine)?,
            value: value.to_owned(),
            number,
        })
    }

    /// Whether a cell passes; `stored_number` as `ResultBatch::is_number` says. NULL and bytes
    /// pass only the NULL tests.
    pub fn passes(&self, cell: CellRef<'_>, stored_number: bool) -> bool {
        let text = match (&self.ask, cell) {
            (Ask::Null, cell) => return cell == CellRef::Null,
            (Ask::NotNull, cell) => return cell != CellRef::Null,
            (_, CellRef::Null | CellRef::Bytes(_)) => return false,
            (_, CellRef::Text(text)) => text,
        };
        match &self.ask {
            Ask::Null | Ask::NotNull => false,
            Ask::Contains(needle) => folded(text).contains(needle.as_str()),
            Ask::Bool { op, value } => boolean(text).is_some_and(|cell| op.holds(cell.cmp(value))),
            // These engines order values of one type only, and the one asked for is none of these.
            Ask::Cmp { op, .. } if op.orders() && is_wrapped(text, self.mixed) => false,
            Ask::Cmp {
                op,
                value,
                number,
                time,
            } => {
                let as_text = || self.form.order(text, value, time.as_ref());
                op.holds(self.order(text, stored_number, number.as_ref(), as_text))
            }
        }
    }

    /// Where `cell` sorts against a value that reads as `number`, or `as_text` when the two do
    /// not compare as numbers.
    fn order(
        &self,
        cell: &str,
        stored_number: bool,
        number: Option<&OwnedNumber>,
        as_text: impl FnOnce() -> Ordering,
    ) -> Ordering {
        let numeric = stored_number || matches!(self.kind, Kind::Number { .. });
        if !numeric && self.kind != Kind::Loose {
            return as_text();
        }
        match (Number::parse(cell), number) {
            (Some(cell), Some(number)) => cell.cmp(&number.borrowed()),
            // Among numbers a text comes last, as SQLite sorts them.
            (Some(_), None) if numeric => Ordering::Less,
            (None, Some(_)) if numeric => Ordering::Greater,
            _ => as_text(),
        }
    }
}

/// A number read from text, compared digit by digit so no precision is lost and a huge exponent
/// costs nothing. Ordered -Infinity, finite, Infinity, NaN, as Postgres orders them.
#[derive(Debug, Clone, Copy)]
struct Number<'a> {
    /// -1 for -Infinity, 0 for a finite number, 1 for Infinity, 2 for NaN.
    class: i8,
    negative: bool,
    /// The digits around the point, from the first that is not zero; both empty for zero.
    digits: [&'a [u8]; 2],
    /// The power of ten of the first digit, plus one.
    scale: i64,
}

/// A [`Number`] that owns its digits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnedNumber {
    class: i8,
    negative: bool,
    digits: Vec<u8>,
    scale: i64,
}

impl<'a> Number<'a> {
    fn parse(text: &'a str) -> Option<Number<'a>> {
        let (negative, body) = match text.as_bytes().first()? {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        let special = |class| Number {
            class,
            negative,
            digits: [&[], &[]],
            scale: 0,
        };
        if !body.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            let is = |word: &str| body.eq_ignore_ascii_case(word);
            return if is("inf") || is("infinity") {
                Some(special(if negative { -1 } else { 1 }))
            } else {
                is("nan").then(|| special(2))
            };
        }
        let (mantissa, exponent) = match body.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, power(exponent)?),
            None => (body, 0),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits_only = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if whole.len() + fraction.len() == 0 || !digits_only(whole) || !digits_only(fraction) {
            return None;
        }
        let zeros = |s: &str| s.bytes().take_while(|b| *b == b'0').count();
        let (skipped, first) = (zeros(whole), whole.len());
        let (whole, fraction, lead) = if skipped < first {
            (&whole[skipped..], fraction, (first - skipped) as i64)
        } else {
            let skipped = zeros(fraction);
            ("", &fraction[skipped..], -(skipped as i64))
        };
        // Zero has no first digit, so its sign and exponent mean nothing.
        let zero = whole.is_empty() && fraction.is_empty();
        Some(Number {
            class: 0,
            negative: negative && !zero,
            digits: [whole.as_bytes(), fraction.as_bytes()],
            scale: if zero {
                0
            } else {
                exponent.saturating_add(lead)
            },
        })
    }

    fn owned(&self) -> OwnedNumber {
        OwnedNumber {
            class: self.class,
            negative: self.negative,
            digits: self.digits.concat(),
            scale: self.scale,
        }
    }

    fn is_zero(&self) -> bool {
        self.digits.iter().all(|d| d.is_empty())
    }

    fn cmp(&self, other: &Number<'_>) -> Ordering {
        if (self.class, other.class) != (0, 0) {
            return self.class.cmp(&other.class);
        }
        let sign = |n: &Number<'_>| match (n.is_zero(), n.negative) {
            (true, _) => 0,
            (false, true) => -1,
            (false, false) => 1,
        };
        let (a, b) = (sign(self), sign(other));
        if a != b || a == 0 {
            return a.cmp(&b);
        }
        let size = self.scale.cmp(&other.scale).then_with(|| {
            let (mut x, mut y) = (self.significant(), other.significant());
            // The shorter number goes on with zeros, so 1.50 equals 1.5.
            loop {
                let (a, b) = (x.next(), y.next());
                if a.is_none() && b.is_none() {
                    return Ordering::Equal;
                }
                let digit = a.unwrap_or(b'0').cmp(&b.unwrap_or(b'0'));
                if digit.is_ne() {
                    return digit;
                }
            }
        });
        if self.negative { size.reverse() } else { size }
    }

    fn significant(&self) -> impl Iterator<Item = u8> + '_ {
        self.digits.iter().flat_map(|d| d.iter().copied())
    }
}

impl OwnedNumber {
    fn borrowed(&self) -> Number<'_> {
        Number {
            class: self.class,
            negative: self.negative,
            digits: [&self.digits, &[]],
            scale: self.scale,
        }
    }
}

/// Whether a filter reads `text` as an infinity or NaN, in any spelling.
pub(crate) fn reads_not_finite(text: &str) -> bool {
    Number::parse(text).is_some_and(|n| n.class != 0)
}

/// A signed exponent; one too large to hold is pinned to the largest that is.
fn power(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let size = digits.parse::<i64>().unwrap_or(i64::MAX / 2);
    let size = size.min(i64::MAX / 2);
    Some(if text.starts_with('-') { -size } else { size })
}

#[cfg(test)]
mod tests;
