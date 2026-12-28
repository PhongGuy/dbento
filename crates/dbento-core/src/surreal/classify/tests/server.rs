//! Generated texts full of slashes, run on a real server and compared with the classification:
//! whatever the server ran of them, a write must have been worth a question.

use std::time::Duration;

use dbento_testkit::{SURREAL_BETA_TAG, SrDb, surreal_db, surreal_server};

use super::super::surreal_classification;
use crate::session::{Unguarded, Writes};
use crate::surreal::units::{UnitKind, units};

/// How many texts a run compares, unless `DBENTO_SURREAL_TEXTS` says otherwise.
const TEXTS: usize = 1500;
/// The same for the commented texts, each of which takes three calls on every server.
const COMMENTED_TEXTS: usize = 120;
/// Fewer accepted texts than one in this many and the comparison proves little.
const ACCEPTED_ONE_IN: usize = 6;
/// The longest one request may take.
const BOUND: Duration = Duration::from_secs(20);

/// Operands a `/` may follow, most of them doubtful.
#[rustfmt::skip]
const OPERANDS: [&str; 62] = [
    "1", "1.5", "1d", "$a", "$a.?", "$a?", "$a..", "a", "`a`", "a.b", "a.*", "a.?", "a.@", "a?",
    "a[0]", "a[*]", "a[$]", "a.{b}", "value", "(1)", "(1)?", "(1)..", "1?", "[1]", "->?", "<-?",
    "<->?", "a->?", "a->b", "a<-b", "a<->b", "->x", "->x.?", "->x.*", "|p:3|", "|p:1..3|", "..",
    "1..", "1..2", "1..=2", "1>..2", "a:1", "a:⟨1⟩", "a:[1]", "a:[1]..", "a:1..", "a:..", "a:1>..",
    "'s'", "a ?? 1", "a ?: 1", "<int>'1'", "{ a: 1 }", "{ 1 }", "/x/", "|$x| $x", "|$x| { 1 }",
    "IF true { 1 }", "IF true THEN 1 END", "!1", "-1", "function() { return 1; }",
];

/// Operands around the flatten mark, which a word may follow without a space.
#[rustfmt::skip]
const FLATTENED: [&str; 12] = [
    "a...", "$a...", "a.b...", "a.*...", "a[*]...", "[1]...", "(1)...", "a....b", "a... .b",
    "a.. .b", "a...*", "a:1...",
];

/// Regexes whose bodies open or close what another reading takes for a string or a comment.
const REGEXES: [&str; 8] = ["/x/", "/\"/", "/'/", "/`/", "/;/", "/a b/", "/--/", "/[(]/"];

/// What may stand right before a regex, or, joined at random, before a division.
#[rustfmt::skip]
const MARKS: [&str; 30] = [
    "=", "==", "!=", "?=", "*=", "+", "-", "*", "**", "<", ">", "<=", ">=", "!", "!!", "~", "&&",
    "||", "??", "?:", "?", "|", ".", "..", "..=", ":", "@", "$", "<regex>", "|$x|",
];

/// Words and marks that stand between two values, or right after one.
#[rustfmt::skip]
const JOINERS: [&str; 22] = [
    "AND", "OR", "or", "IN", "IS", "IS NOT", "NOT", "NOT IN", "CONTAINS", "CONTAINSNOT", "INSIDE",
    "THEN", "ELSE", "AS", "FROM", "WHERE", "VALUE", "*", "**", "||", "", "...",
];

/// Each saves or changes a record of `zz` and answers with it, so its result shows that it ran.
/// The last moves what follows it to another database, and tells its name.
const WRITES: [&str; 12] = [
    "CREATE zz",
    "create/**/zz",
    "UPSERT zz:up SET n = 1",
    "INSERT INTO zz { n: 1 }",
    "RETURN (CREATE zz)",
    "RETURN fn::w()",
    "UPDATE zz SET n = 2",
    "UPDATE zz SET n = 2 WHERE n != /\"/",
    "DELETE zz RETURN BEFORE",
    "delete/**/zz RETURN BEFORE",
    "DELETE zz WHERE n != /\"/ RETURN BEFORE",
    "USE DB other; RETURN session::db()",
];

/// Writes that take no part in what a comment opens or closes.
const COMMENTED_WRITES: [&str; 5] = [
    "CREATE zz",
    "RETURN fn::w()",
    "UPDATE zz SET n = 2",
    "DELETE zz RETURN BEFORE",
    "INSERT INTO zz { n: 1 }",
];

/// What may stand between two statements: cuts, comments and marks that one reading of a comment
/// takes for its text and another for code.
#[rustfmt::skip]
const GAPS: [&str; 20] = [
    ";", "; ", ";\n", "\n", " -- c\r", " // c\u{85}", " # c\u{2028}", " -- c\u{2029};\n", " -- c\r;",
    " -- c\r/*\n", " # c\r/*\n;", " */ ", " -- */", " -- */\n;", " -- c\r;'\n;", " -- '\n", ";--'\n",
    " WHERE n = 1", " /* c */ ", "\r\n",
];

/// A small multiplicative generator, so every run compares the same texts.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.0 >> 33) as usize) % bound
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }

    fn operand(&mut self) -> &'static str {
        match self.below(4) {
            0 => self.pick(&FLATTENED),
            _ => self.pick(&OPERANDS),
        }
    }

    fn statement(&mut self) -> String {
        let slash = self.pick(&[" / ", "/", " /", "/ "]);
        let (a, b, re) = (self.operand(), self.operand(), self.pick(&REGEXES));
        let (space, gap) = (self.pick(&["", " "]), self.pick(&["", " "]));
        let join = format!("{space}{}{gap}", self.pick(&JOINERS));
        match self.below(20) {
            0 | 1 => format!("RETURN {a}{slash}2"),
            2 => format!("RETURN {a}{slash}{b}"),
            3 => format!("RETURN {re}"),
            4 => format!("RETURN {re} && {a}"),
            5 => format!("RETURN {a} || {re}"),
            6 => format!("RETURN {a}{slash}2 = {re}"),
            7 => format!("SELECT {a}{slash}2 FROM zz"),
            8 => format!("RETURN [{re}, {re}]"),
            9 => format!("RETURN {{ a: {re} }}"),
            10 => format!("RETURN {a} {} {re}", self.pick(&MARKS)),
            11 => {
                let marks: String = (0..1 + self.below(2)).map(|_| self.pick(&MARKS)).collect();
                format!("RETURN {a}{marks}{slash}2")
            }
            12 => format!("SELECT * FROM zz ORDER value{slash}2"),
            13 | 14 => format!("RETURN {a}{join}{re}"),
            15 => format!("RETURN true || {a}{join}{re} = 'a'"),
            16 => format!("RETURN {a}{join}{b}{slash}2"),
            17 => format!("SELECT VALUE 1 FROM zz WHERE {a}{join}{re}"),
            18 => format!("SELECT {a}{join}{re} FROM zz"),
            _ => format!("IF {a}{join}{re} {{ {re} }} ELSE {{ {a}{slash}2 }}"),
        }
    }

    /// Statements and marks around one write, with comments that not all versions end alike.
    fn commented(&mut self) -> String {
        let write = self.below(COMMENTED_WRITES.len());
        let mut text = String::new();
        for part in 0..3 {
            if part == 1 {
                text += COMMENTED_WRITES[write];
            } else if self.below(3) > 0 {
                text += self.pick(&["RETURN 1", "SELECT * FROM zz", "RETURN 'a'"]);
            }
            for _ in 0..1 + self.below(3) {
                text += self.pick(&GAPS);
            }
        }
        text
    }

    /// Two to five statements, one of them a write.
    fn text(&mut self) -> (String, &'static str) {
        let write = self.pick(&WRITES);
        let mut all: Vec<String> = (0..1 + self.below(4)).map(|_| self.statement()).collect();
        all.insert(self.below(all.len() + 1), write.to_owned());
        (all.join("; "), write)
    }
}

fn asked_texts() -> Option<usize> {
    std::env::var("DBENTO_SURREAL_TEXTS").ok()?.parse().ok()
}

async fn seeded() -> SrDb {
    seed(surreal_db().await).await
}

async fn seed(db: SrDb) -> SrDb {
    db.admin(
        "CREATE zz:seed; DEFINE FUNCTION fn::w() { RETURN CREATE zz; }; DEFINE DATABASE other",
    )
    .await;
    db
}

#[tokio::test]
async fn whatever_the_server_wrote_was_worth_a_question() {
    let db = tokio::time::timeout(Duration::from_secs(120), seeded())
        .await
        .expect("a server within its bound");
    let texts = asked_texts().unwrap_or(TEXTS);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut accepted, mut wrote, mut more) = (0, 0, 0);
    let mut missed = Vec::new();
    for _ in 0..texts {
        let (text, write) = rng.text();
        let named = write.to_ascii_uppercase();
        if named.starts_with("DELETE") || named.starts_with("UPDATE") {
            db.admin("UPSERT zz:seed SET n = 1").await;
        }
        let ran = tokio::time::timeout(BOUND, db.answers(&text))
            .await
            .unwrap_or_else(|_| panic!("no answer within {BOUND:?}: {text}"));
        let Ok(results) = ran else { continue };
        accepted += 1;
        let class = surreal_classification(&text);
        let counted: usize = units(&text).iter().map(|unit| unit.statements).sum();
        let uncounted = results.len() > counted;
        more += usize::from(uncounted);
        // Only a record of `zz` prints this, and only a run `USE` the other; no text holds them.
        let moves = named.starts_with("USE");
        let mark = if moves { "\"other\"" } else { "\"id\":\"zz:" };
        let ran_it = results
            .iter()
            .any(|result| result.to_string().contains(mark));
        wrote += usize::from(ran_it);
        // A `USE` Dbento sees is its own call or refused, so it needs no question.
        let seen = moves
            && units(&text)
                .iter()
                .any(|unit| unit.refused_use || matches!(unit.kind, UnitKind::Use(_)));
        let kind = match named.split([' ', '/']).next() {
            _ if named.contains("WHERE") => None,
            Some("UPDATE") => Some(Unguarded::UpdateWithoutWhere),
            Some("DELETE") => Some(Unguarded::DeleteWithoutWhere),
            _ => None,
        };
        let unnamed = ran_it && kind.is_some_and(|kind| !class.unguarded.contains(&kind));
        if (class.writes == Writes::No && !seen && (ran_it || uncounted)) || unnamed {
            missed.push(text);
        }
    }
    println!(
        "texts {texts}, accepted {accepted}, wrote {wrote}, more results than counted {more}, \
         missed {}",
        missed.len()
    );
    assert!(missed.is_empty(), "{:#?}", &missed[..missed.len().min(20)]);
    assert!(accepted >= texts / ACCEPTED_ONE_IN, "{accepted} accepted");
    assert!(wrote >= accepted / 2, "{wrote} wrote");
}

/// Runs commented texts whole on `db` and gives the ones whose write no unit would ask about, or
/// asks about without the kind that changes the whole table.
async fn unasked(db: &SrDb) -> Vec<String> {
    let texts = asked_texts().unwrap_or(COMMENTED_TEXTS);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut accepted, mut wrote) = (0, 0);
    let mut missed = Vec::new();
    for _ in 0..texts {
        let text = rng.commented();
        db.admin("UPSERT zz:seed SET n = 1; UPSERT zz:other SET n = 3")
            .await;
        let ran = tokio::time::timeout(BOUND, db.answers(&text))
            .await
            .unwrap_or_else(|_| panic!("no answer within {BOUND:?}: {text:?}"));
        let Ok(results) = ran else { continue };
        accepted += 1;
        let answered = |mark: &str| results.iter().any(|r| r.to_string().contains(mark));
        let left = db.admin("SELECT VALUE n FROM [zz:seed, zz:other]").await;
        let whole_table = left.iter().any(|r| *r == serde_json::json!([2, 2]));
        let gone = left.iter().any(|r| *r == serde_json::json!([]));
        let read = text.contains("SELECT");
        let ran_it = whole_table || gone || (!read && answered("\"id\":\"zz:"));
        wrote += usize::from(ran_it);
        let classes: Vec<_> = units(&text)
            .iter()
            .map(|unit| surreal_classification(&text[unit.range.clone()]))
            .collect();
        let named = |kind| classes.iter().any(|class| class.unguarded.contains(&kind));
        if (ran_it && classes.iter().all(|class| class.writes == Writes::No))
            || (whole_table && !named(Unguarded::UpdateWithoutWhere))
            || (gone && !named(Unguarded::DeleteWithoutWhere))
        {
            missed.push(text);
        }
    }
    println!(
        "texts {texts}, accepted {accepted}, wrote {wrote}, missed {}",
        missed.len()
    );
    assert!(accepted >= texts / ACCEPTED_ONE_IN, "{accepted} accepted");
    assert!(wrote >= accepted / 4, "{wrote} wrote");
    missed
}

#[tokio::test]
async fn a_write_past_a_comment_is_worth_a_question_on_each_version() {
    for beta in [false, true] {
        let db = match beta {
            true => seed(surreal_server(SURREAL_BETA_TAG, &[]).await).await,
            false => seeded().await,
        };
        let missed = unasked(&db).await;
        let few = &missed[..missed.len().min(20)];
        assert!(missed.is_empty(), "beta {beta}: {few:#?}");
    }
}
