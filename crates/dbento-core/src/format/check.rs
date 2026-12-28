//! Whether the engine reads the same code before and after a layout. The layout trusts our lexer,
//! so each check here asks a second reader, or the same one under other session settings.

use pg_query::scan_tokens;
use sqlite3_parser::dialect::TokenType;
use sqlite3_parser::lexer::{Scanner, sql::Tokenizer};

use super::lex::{Kind, Tok, lex, lex_escaped};
use super::recasable;
use crate::Engine;
use crate::ranges::statement_ranges;

/// Whether every server and session mode of `engine` finds the tokens of `sql` where `toks` has
/// them, as far as that shows in the text. Only SQLite and MySQL have texts where it is false.
pub(super) fn reads_one_way(engine: Engine, sql: &str, toks: &[Tok]) -> bool {
    let text = |t: &Tok| &sql[t.range.clone()];
    if matches!(engine, Engine::Sqlite | Engine::Libsql) {
        // `$name(suffix)` and `$name::part` are one parameter, whose case counts.
        let long_name = toks.windows(2).any(|w| {
            w[0].kind == Kind::Param
                && !text(&w[0]).starts_with('?')
                && text(&w[1]).starts_with(['(', ':'])
        });
        // SQLite stops reading at a NUL.
        return !long_name && !sql.contains('\0');
    }
    if engine == Engine::Mysql {
        // A bracket is no code but in a MariaDB mode, where it quotes a name.
        return !sql.contains('\0')
            && toks.iter().all(|t| match t.kind {
                Kind::BlockComment => ends_at_first_close(text(t)),
                Kind::Punct => !matches!(text(t), "[" | "]"),
                // `$tag$` opens a quoted routine body on new servers and is a name on old ones.
                Kind::Word => !text(t).strip_prefix('$').is_some_and(|w| w.contains('$')),
                Kind::Space
                | Kind::LineComment
                | Kind::QuotedIdent
                | Kind::String
                | Kind::Number
                | Kind::Param
                | Kind::Op => true,
            });
    }
    true
}

/// Whether a MySQL comment ends at its first `*/` on every server. One that opens with `!` or `+`
/// is code to some, where a quote or a comment inside it can hide that end, and is skipped by
/// others, which count the comments nested in it.
fn ends_at_first_close(comment: &str) -> bool {
    let inside = &comment[2..comment.len() - 2];
    let Some(code) = ["!", "M!", "m!", "+"]
        .iter()
        .find_map(|mark| inside.strip_prefix(mark))
    else {
        return true;
    };
    // A last `/` would open a comment together with the `*` of the end.
    !code.contains("/*")
        && !code.ends_with('/')
        && lex(Engine::Mysql, code).is_some_and(|toks| {
            !toks
                .iter()
                .any(|t| matches!(t.kind, Kind::LineComment | Kind::BlockComment))
        })
}

/// Whether every word that differs between `before`, whose tokens are `toks`, and `after` is one
/// that `keywords` calls a sure keyword. Nothing else may have changed. `keywords` comes from the
/// same pass as the layout's, so a name which that pass takes for a keyword is not caught.
pub(super) fn same_names(
    engine: Engine,
    before: &str,
    toks: &[Tok],
    keywords: &[bool],
    after: &str,
) -> bool {
    let Some(new) = lex(engine, after) else {
        return false;
    };
    let mut new = new.iter().filter(|t| t.kind != Kind::Space);
    let kept = toks
        .iter()
        .zip(keywords)
        .filter(|(t, _)| t.kind != Kind::Space)
        .all(|(t, keyword)| {
            new.next().is_some_and(|n| {
                let (old, new) = (&before[t.range.clone()], &after[n.range.clone()]);
                t.kind == n.kind && (old == new || (*keyword && old.eq_ignore_ascii_case(new)))
            })
        });
    kept && new.next().is_none()
}

/// Whether both lists hold the same tokens, where only a word the layout recases may differ, and
/// only in its case.
fn same<K: PartialEq>(old: &[(K, &str)], new: &[(K, &str)]) -> bool {
    old.len() == new.len()
        && old.iter().zip(new).all(|(a, b)| {
            a.0 == b.0 && (a.1 == b.1 || (a.1.eq_ignore_ascii_case(b.1) && recasable(a.1)))
        })
}

/// Whether Postgres reads the same tokens and comments in both texts, by its own scanner and with
/// `standard_conforming_strings` off. False when it cannot scan one of them.
pub(super) fn same_postgres_code(before: &str, after: &str) -> bool {
    match (postgres_code(before), postgres_code(after)) {
        (Some(old), Some(new)) => same(&old, &new) && same_escaped_code(before, after),
        (None, _) | (_, None) => false,
    }
}

/// The tokens and comments of `sql` as Postgres scans them; None on an error, or when anything
/// but whitespace lies between two of them.
fn postgres_code(sql: &str) -> Option<Vec<(i32, &str)>> {
    let blank = |from: usize, to: usize| {
        sql.get(from..to)
            .is_some_and(|gap| gap.bytes().all(|c| c.is_ascii_whitespace() || c == b'\x0b'))
    };
    let mut code = Vec::new();
    let mut end = 0;
    for t in scan_tokens(sql).ok()? {
        let start = usize::try_from(t.start).ok()?;
        if !blank(end, start) {
            return None;
        }
        end = usize::try_from(t.end).ok()?;
        code.push((t.token, sql.get(start..end)?));
    }
    blank(end, sql.len()).then_some(code)
}

/// Whether each statement keeps its tokens in a session where a backslash escapes in plain strings
/// too. Statements are sent one by one, so each is read alone, and one that never ends its string
/// before or after is refused by the server both times.
fn same_escaped_code(before: &str, after: &str) -> bool {
    if !before.contains('\\') {
        return true;
    }
    let old = statement_ranges(Engine::Postgres, before);
    let new = statement_ranges(Engine::Postgres, after);
    old.len() == new.len()
        && old.into_iter().zip(new).all(|(a, b)| {
            let (a, b) = (&before[a], &after[b]);
            if !a.contains('\\') {
                return true;
            }
            match (lex_escaped(a, a.len()), lex_escaped(b, b.len())) {
                (Some(x), Some(y)) => same(&code(a, &x), &code(b, &y)),
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            }
        })
}

/// The tokens and comments of `sql` among `toks`.
fn code<'a>(sql: &'a str, toks: &[Tok]) -> Vec<(Kind, &'a str)> {
    toks.iter()
        .filter(|t| t.kind != Kind::Space)
        .map(|t| (t.kind, &sql[t.range.clone()]))
        .collect()
}

/// Whether SQLite reads the same in both texts: its tokens by a port of its own tokenizer, which
/// drops comments, and the comments by our lexer. False when either cannot read one of them.
pub(super) fn same_sqlite_code(before: &str, after: &str) -> bool {
    let ours = |sql| lex(Engine::Sqlite, sql).map(|toks| code(sql, &toks));
    let (Some(old), Some(new)) = (ours(before), ours(after)) else {
        return false;
    };
    let (Some(old_tokens), Some(new_tokens)) = (sqlite_tokens(before), sqlite_tokens(after)) else {
        return false;
    };
    same(&old, &new) && same(&old_tokens, &new_tokens)
}

fn sqlite_tokens(sql: &str) -> Option<Vec<(TokenType, &str)>> {
    let mut scanner = Scanner::new(Tokenizer::new());
    let mut tokens = Vec::new();
    while let (_, Some((text, kind)), _) = scanner.scan(sql.as_bytes()).ok()? {
        tokens.push((kind, std::str::from_utf8(text).ok()?));
    }
    Some(tokens)
}

/// Whether our lexer reads the same tokens and comments in both texts, with blanks between the
/// same ones. No second reader of MySQL is at hand, so this catches a wrong layout and not a text
/// that our lexer misreads; `reads_one_way` refuses the ones known to be read in two ways.
pub(super) fn same_mysql_code(before: &str, after: &str) -> bool {
    let (Some(old), Some(new)) = (lex(Engine::Mysql, before), lex(Engine::Mysql, after)) else {
        return false;
    };
    same(&code(before, &old), &code(after, &new)) && gaps(before, &old) == gaps(after, &new)
}

/// For each token of `toks`, whether blanks part it from the one before; None beside a comma, a
/// semicolon or the inside of a paren, where they mean nothing. `count (` is no call on MySQL.
fn gaps(sql: &str, toks: &[Tok]) -> Vec<Option<bool>> {
    let mut out = Vec::new();
    let (mut free, mut spaced) = (true, false);
    for t in toks {
        if t.kind == Kind::Space {
            spaced = true;
            continue;
        }
        let text = &sql[t.range.clone()];
        out.push((!free && !matches!(text, "," | ";" | ")")).then_some(spaced));
        (free, spaced) = (matches!(text, "," | ";" | "("), false);
    }
    out
}

/// Whether an end of `range` falls inside a token of a Postgres statement in a session where a
/// backslash escapes in plain strings too.
pub(super) fn splits_escaped_token(sql: &str, range: &std::ops::Range<usize>) -> bool {
    sql.contains('\\')
        && statement_ranges(Engine::Postgres, sql)
            .into_iter()
            .filter(|s| s.start < range.end && range.start < s.end)
            .any(|s| {
                let within = |at: usize| at.clamp(s.start, s.end) - s.start;
                let (start, end) = (within(range.start), within(range.end));
                lex_escaped(&sql[s.clone()], end)
                    .is_some_and(|toks| super::cuts(&toks, start) || super::cuts(&toks, end))
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_code_is_the_same_only_with_every_token_and_comment_kept() {
        for (before, after) in [
            ("select a , 'x' -- c", "SELECT a,\n  'x' -- c"),
            ("select 'a'\n'b'", "SELECT 'a'\n'b'"),
            ("select a -- c\r, b", "select a -- c\n, b"),
            (r"select 'a' escape '\'", "SELECT 'a'\nESCAPE '\\'"),
        ] {
            assert!(same_postgres_code(before, after), "{before:?} {after:?}");
        }
        for (before, after) in [
            ("select a", "select b"),
            ("select a", "select A"),
            ("select a b", "select ab"),
            ("select 'x  y'", "select 'x y'"),
            ("select 'From'", "select 'FROM'"),
            ("select \"from\"", "select \"FROM\""),
            ("select $$from$$", "select $$FROM$$"),
            ("select $a$x$a$", "select $A$x$A$"),
            ("select 1 -- from", "select 1 -- FROM"),
            ("select 1 /* a  b */", "select 1 /* a b */"),
            ("select 1 -- c\n, 2", "select 1 -- c , 2"),
            ("select 1 -- c\r, 2", "select 1 , 2 -- c\r"),
            ("select 'a'\n'b'", "select 'a' 'b'"),
            ("select 1; select 2", "select 1 select 2"),
            ("select a @- 1", "select a @ -1"),
            ("select 1e--a", "select 1e--a"),
            ("select 'open", "select 'open"),
            (r"select 'a\'b  c', 'd\'e'", r"select 'a\'b c', 'd\'e'"),
            (
                r"select 1; select 'a\'b  c', 'd\'e'",
                r"select 1; select 'a\'b c', 'd\'e'",
            ),
        ] {
            assert!(!same_postgres_code(before, after), "{before:?} {after:?}");
        }
    }

    #[test]
    fn sqlite_code_is_the_same_only_with_every_token_and_comment_kept() {
        assert!(same_sqlite_code(
            "select [a  b], x'ab' , ?1 -- c\r d\nfrom t",
            "SELECT [a  b],\n  x'ab', ?1 -- c\r d\nFROM t"
        ));
        for (before, after) in [
            ("select a", "select A"),
            ("select 'x  y'", "select 'x y'"),
            ("select [from]", "select [FROM]"),
            ("select $from", "select $FROM"),
            ("select x'ab'", "select x 'ab'"),
            ("select x'ab'", "select x'AB'"),
            ("select ?1", "select ? 1"),
            ("select 1 -- from", "select 1 -- FROM"),
            ("select 1 -- c\n, 2", "select 1, 2 -- c\n"),
            ("select 1 -- c\r, 2", "select 1 -- c\r\n, 2"),
            ("select 1e--a", "select 1e--a"),
        ] {
            assert!(!same_sqlite_code(before, after), "{before:?} {after:?}");
        }
    }

    #[test]
    fn mysql_code_is_the_same_only_with_every_token_comment_and_meaningful_gap_kept() {
        assert!(same_mysql_code(
            "select count(*) ,( a ) # c\nfrom t;select 1",
            "SELECT count(*), (a) # c\nFROM t;\n\nSELECT 1"
        ));
        for (before, after) in [
            ("select a", "select A"),
            ("select `from`", "select `FROM`"),
            ("select \"a  b\"", "select \"a b\""),
            ("select count(*)", "select count (*)"),
            ("select count (*)", "select count(*)"),
            ("select _utf8'a'", "select _utf8 'a'"),
            ("select 5--1", "select 5-- 1"),
            ("select 5 - -1", "select 5 --1"),
            ("select 1 # c\n, 2", "select 1 # c , 2"),
            ("select 1 /*! from */", "select 1 /*! FROM */"),
            ("select 'a\\'", "select 'a\\'"),
        ] {
            assert!(!same_mysql_code(before, after), "{before:?} {after:?}");
        }
    }

    #[test]
    fn a_mysql_comment_that_runs_as_code_must_end_where_it_seems_to() {
        for comment in [
            "/* 'a */",
            "/*!*/",
            "/*!40101 set names `a` */",
            "/*M!100100 a */",
            "/*+ BKA(t) */",
            "/*! 5--1 **/",
        ] {
            assert!(ends_at_first_close(comment), "{comment}");
        }
        for comment in [
            "/*! 'a*/",
            "/*!40101 \"a*/",
            "/*M! `a*/",
            "/*+ `a*/",
            "/*! 1 # */",
            "/*! 1 -- */",
            "/*! 1 --*/",
            "/*! /* a */",
            "/*! 1 /*/",
            "/*! 'a\\'*/",
        ] {
            assert!(!ends_at_first_close(comment), "{comment}");
        }
    }
}
