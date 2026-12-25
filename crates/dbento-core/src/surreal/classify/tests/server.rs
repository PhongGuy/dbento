//! Generated texts full of slashes, run on a real server and compared with the classification:
//! whatever the server ran of them, a write must have been worth a question.

use std::time::Duration;

use dbento_testkit::{SrDb, surreal_db};

use super::super::surreal_classification;
use crate::session::{Unguarded, Writes};
use crate::surreal::units::units;

/// How many texts a run compares, unless `DBENTO_SURREAL_TEXTS` says otherwise.
const TEXTS: usize = 1500;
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

/// Regexes whose bodies open or close what another reading takes for a string or a comment.
const REGEXES: [&str; 8] = ["/x/", "/\"/", "/'/", "/`/", "/;/", "/a b/", "/--/", "/[(]/"];

/// What may stand right before a regex, or, joined at random, before a division.
#[rustfmt::skip]
const MARKS: [&str; 30] = [
    "=", "==", "!=", "?=", "*=", "+", "-", "*", "**", "<", ">", "<=", ">=", "!", "!!", "~", "&&",
    "||", "??", "?:", "?", "|", ".", "..", "..=", ":", "@", "$", "<regex>", "|$x|",
];

/// Each saves or changes a record of `zz` and answers with it, so its result shows that it ran.
const WRITES: [&str; 7] = [
    "CREATE zz",
    "create/**/zz",
    "UPSERT zz:up SET n = 1",
    "INSERT INTO zz { n: 1 }",
    "RETURN (CREATE zz)",
    "RETURN fn::w()",
    "UPDATE zz SET n = 2",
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

    fn statement(&mut self) -> String {
        let slash = self.pick(&[" / ", "/", " /", "/ "]);
        let (a, b, re) = (
            self.pick(&OPERANDS),
            self.pick(&OPERANDS),
            self.pick(&REGEXES),
        );
        match self.below(13) {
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
            _ => format!("SELECT * FROM zz ORDER value{slash}2"),
        }
    }

    /// Two to five statements, one of them a write.
    fn text(&mut self) -> (String, &'static str) {
        let write = self.pick(&WRITES);
        let mut all: Vec<String> = (0..1 + self.below(4)).map(|_| self.statement()).collect();
        all.insert(self.below(all.len() + 1), write.to_owned());
        (all.join("; "), write)
    }
}

async fn seeded() -> SrDb {
    let db = surreal_db().await;
    db.admin("CREATE zz:seed; DEFINE FUNCTION fn::w() { RETURN CREATE zz; }")
        .await;
    db
}

#[tokio::test]
async fn whatever_the_server_wrote_was_worth_a_question() {
    let db = tokio::time::timeout(Duration::from_secs(120), seeded())
        .await
        .expect("a server within its bound");
    let texts = std::env::var("DBENTO_SURREAL_TEXTS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(TEXTS);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut accepted, mut wrote, mut more) = (0, 0, 0);
    let mut missed = Vec::new();
    for _ in 0..texts {
        let (text, write) = rng.text();
        let ran = tokio::time::timeout(BOUND, db.answers(&text))
            .await
            .unwrap_or_else(|_| panic!("no answer within {BOUND:?}: {text}"));
        let Ok(results) = ran else { continue };
        accepted += 1;
        let class = surreal_classification(&text);
        let counted: usize = units(&text).iter().map(|unit| unit.statements).sum();
        let uncounted = results.len() > counted;
        more += usize::from(uncounted);
        // Only a record of `zz` prints this; no generated text holds it.
        let ran_it = results
            .iter()
            .any(|result| result.to_string().contains("\"id\":\"zz:"));
        wrote += usize::from(ran_it);
        let unnamed = write.starts_with("UPDATE")
            && ran_it
            && !class.unguarded.contains(&Unguarded::UpdateWithoutWhere);
        if (class.writes == Writes::No && (ran_it || uncounted)) || unnamed {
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
