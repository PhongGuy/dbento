//! DuckDB text through the formatter, held against DuckDB's own tokens.

use super::{FormatOptions, format_sql, format_text};
use crate::Engine::{self, Duckdb, Postgres};
use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};

fn format(engine: Engine, sql: &str) -> String {
    format_sql(engine, sql, &FormatOptions::default())
}

/// DuckDB's tokens of `sql`, bare words in capitals and the rest as written.
fn code(sql: &str) -> Vec<String> {
    let text = strip_unicode_spaces(sql);
    let mut tokens = Tokens::new(&text);
    let mut out = Vec::new();
    while let Some(token) = tokens.next() {
        let written = String::from_utf8_lossy(tokens.written()).into_owned();
        out.push(match token {
            Token::Word(_) => written.to_ascii_uppercase(),
            Token::Quoted(_) | Token::Literal | Token::Symbol(_) => written,
        });
    }
    out
}

#[test]
fn a_name_in_backticks_is_kept_as_written() {
    let table = [
        ("select 1 as `select`", "SELECT 1 AS `select`"),
        ("select 1 as `a  ,  From b`", "SELECT 1 AS `a  ,  From b`"),
        (
            "select `a``  From  b`, 1+`or  c`",
            "SELECT `a``  From  b`,\n       1+`or  c`",
        ),
    ];
    for (sql, want) in table {
        assert_eq!(format(Duckdb, sql), want);
    }
}

#[test]
fn a_backtick_that_never_closes_leaves_the_text_alone() {
    let sql = "select  1 as `a  ,  From b";
    assert_eq!(format(Duckdb, sql), sql);
}

#[test]
fn a_backtick_is_no_quote_on_postgres() {
    assert_eq!(
        format(Postgres, "select 1 as `select`"),
        "SELECT 1 AS `SELECT`"
    );
}

#[test]
fn formatting_keeps_every_token_duckdb_reads() {
    let formatted = [
        "select 1 -- c\r, 'a  from b'",
        "select 1 -- c\r, 'a  from b'\n  , `x  from`   from t",
        "select /* a /* 'b  from */ c */ `d  ,  e`,1a from  t",
        "select 1a,1from,.5e1x,1_0  from t",
        "select $é$ a  from $é$, $a$ `from  $a$, $$ 'x  $$  from t",
        "select `from`,`select`.`where`,a.`or` from  `group` where `and`=1 and`or`=2",
        "select 'it''s  from', e'\\'  from', \"a\"\"  from\", x'00'   from t",
        "from  t select `a  b`; select 2 as `;  from`",
        "\u{feff}select `a  from`\u{a0},  1 from t",
        "with x as (select `a  from` from t) select l[1:2], {'a  b': 1} from x",
        "select 1 /* ` */,   2 as \"`  from\" -- ` from\n from t",
    ];
    for sql in formatted {
        let out = format(Duckdb, sql);
        assert_ne!(out, sql, "nothing was formatted");
        assert_eq!(code(&out), code(sql), "{sql:?}\n{out:?}");
        assert_eq!(format(Duckdb, &out), out, "not idempotent: {sql:?}");
    }
}

/// DuckDB ends the number before the `e`, so the escape string runs on to the last quote; the
/// Postgres rules end it at the second one and take what follows for code.
#[test]
fn text_the_two_lexers_read_apart_comes_back_unchanged() {
    let sql = "select  1e'\\' From  x, \\'  b'";
    let layout = format_text(Duckdb, sql, &FormatOptions::default());
    assert_ne!(layout, sql, "the layout would change it");
    assert_eq!(format(Duckdb, sql), sql);
}

/// DuckDB ends the number before the `e`, so the dashes open a comment that the Postgres rules
/// read as code.
#[test]
fn a_comment_only_duckdb_reads_comes_back_unchanged() {
    let sql = "select 1e--a  b\nfrom t";
    let layout = format_text(Duckdb, sql, &FormatOptions::default());
    assert_ne!(layout, sql, "the layout would change it");
    assert_eq!(format(Duckdb, sql), sql);
}

#[test]
fn a_comment_both_lexers_read_never_stops_the_layout() {
    let table = [
        (
            "select a, -- one  \r\n b -- two\t \r\nfrom t -- end  \r\n",
            "SELECT a, -- one  \r\n       b -- two\t \r\nFROM t -- end  \r\n",
        ),
        (
            "select a -- one  \n  , b /* x\r\n  y */ from t;  -- two  \nselect 2",
            "SELECT a -- one  \n       , b /* x\r\n  y */\nFROM t;\n\n-- two  \nSELECT 2",
        ),
        (
            "-- lead  \r\n\r\nselect /* a /* b  */ c */ 1 from t",
            "-- lead  \r\nSELECT /* a /* b  */ c */ 1\nFROM t",
        ),
    ];
    for (sql, want) in table {
        assert_eq!(format(Postgres, sql), want, "the layout itself");
        assert_eq!(format(Duckdb, sql), want);
    }
}
