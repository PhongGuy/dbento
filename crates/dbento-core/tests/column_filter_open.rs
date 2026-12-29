//! Browses behind a WHERE text that one session reads as whole and another as leaving a string open:
//! the first gives exactly the right rows, and in the second the server refuses the statement. A
//! typed or stored text never closes the string and runs.
use crate::support::column_filter::{HOSTILE, Raw, hex, my_modes, set};
use crate::support::paging::assert_pages_match;
use crate::support::{Cell, my_fixtures, pg_fixture};
use dbento_core::{
    Browse, BrowseError, ColumnFilter, EditTarget, Engine, Keyset, SessionOptions, Sort, SortValue,
    browse_count_sql, browse_sql,
};

/// What the column `v` of `h` and `k` holds beside each hostile text.
const NAMES: [&str; 5] = ["'", "\"", "it's", "x\\", "none"];

/// `h(id, v, t)` with every pair of a name and a hostile text, `k(t, id, v)` keyed by the text, and
/// a table that some of the texts would empty. `literal` writes a text from its hex.
fn tables(text_type: &str, literal: impl Fn(&str) -> String) -> String {
    let pairs = NAMES
        .iter()
        .flat_map(|v| HOSTILE.iter().map(move |t| (v, t)));
    let h = pairs
        .enumerate()
        .map(|(id, (v, t))| format!("({id}, {}, {})", literal(&hex(v)), literal(&hex(t))));
    let k = HOSTILE.iter().enumerate().map(|(id, t)| {
        let v = NAMES[id % NAMES.len()];
        format!("({}, {id}, {})", literal(&hex(t)), literal(&hex(v)))
    });
    format!(
        "CREATE TABLE h(id INT PRIMARY KEY, v VARCHAR(9), t {text_type} NOT NULL); \
         CREATE TABLE k(t {text_type} PRIMARY KEY, id INT, v VARCHAR(9)); \
         CREATE TABLE victim(a INT); INSERT INTO victim VALUES (1), (2); \
         INSERT INTO h VALUES {}; INSERT INTO k VALUES {}",
        h.collect::<Vec<_>>().join(", "),
        k.collect::<Vec<_>>().join(", ")
    )
}

/// A WHERE text and the same test written so that every session reads it alike.
struct Text {
    filter: &'static str,
    plain: String,
    /// Whether the session asked reads `filter` to its end with nothing left open.
    whole: bool,
}

/// The two targets, the session under test and one that reads only plain tests.
struct Asked<'a> {
    label: String,
    h: &'a EditTarget,
    k: &'a EditTarget,
    session: Raw,
    plain: Raw,
}

/// How many browses the server answered with their rows and how many `browse_sql` refused.
#[derive(Default)]
struct Tally {
    answered: usize,
    refused: usize,
}

impl Asked<'_> {
    /// Browses behind `text` by each hostile text: as a column condition, and as the sort value and
    /// the key of a cursor.
    async fn all(&mut self, text: &Text) -> Tally {
        let mut tally = Tally::default();
        let passing = format!("SELECT id FROM h WHERE ({}) ORDER BY id", text.plain);
        let passing = self.plain.send(&passing).await;
        assert_eq!(passing.error, None, "{}", text.plain);
        assert!(!passing.rows.is_empty(), "{}", text.plain);
        let held = |id: &String| HOSTILE[id.parse::<usize>().unwrap() % HOSTILE.len()];
        let filter = || Some(text.filter.to_owned());
        for (at, hostile) in HOSTILE.iter().enumerate() {
            for exact in [true, false] {
                let field = format!("{}\"{hostile}\"", if exact { "=" } else { "" });
                let browse = Browse::new(filter(), Some(Sort::new("id", false)))
                    .with_columns(vec![ColumnFilter::new("t", field)]);
                let hit = |id: &&String| {
                    if exact {
                        held(id) == *hostile
                    } else {
                        held(id).contains(hostile)
                    }
                };
                let want: Vec<String> = passing.rows.iter().filter(hit).cloned().collect();
                let count = vec![want.len().to_string()];
                self.one(text, browse_sql(self.h, &browse), want, &mut tally)
                    .await;
                self.one(text, browse_count_sql(self.h, &browse), count, &mut tally)
                    .await;
            }

            let id = at + HOSTILE.len() * 2;
            let after = Keyset::sorted(
                SortValue::Text((*hostile).to_owned()),
                vec![("id".into(), SortValue::Number(id.to_string()))],
            );
            let browse = Browse::new(filter(), Some(Sort::new("t", false))).with_after(after);
            let built = browse_sql(self.h, &browse);
            if self.h.engine() == Engine::Mysql && hostile.contains('\\') {
                let column = "t".to_owned();
                assert_eq!(built, Err(BrowseError::Unkeyable { column }), "{hostile}");
            } else {
                let past = format!(
                    "SELECT id FROM h WHERE ({}) AND (t, id) > (SELECT t, id FROM h WHERE id = {id}) \
                     ORDER BY t, id",
                    text.plain
                );
                let want = self.plain.send(&past).await.rows;
                self.one(text, built, want, &mut tally).await;
            }

            let key = vec![("t".into(), SortValue::Text((*hostile).to_owned()))];
            let browse = Browse::new(filter(), None).with_after(Keyset::new(key));
            let past = format!(
                "SELECT t FROM k WHERE ({}) AND t > (SELECT t FROM k WHERE id = {at}) ORDER BY t",
                text.plain
            );
            let want = self.plain.send(&past).await.rows;
            self.one(text, browse_sql(self.k, &browse), want, &mut tally)
                .await;
        }
        let victims = self.plain.send("SELECT count(*) FROM victim").await;
        assert_eq!(victims.rows, ["2"], "{} {}", self.label, text.filter);
        tally
    }

    async fn one(
        &mut self,
        text: &Text,
        built: Result<String, BrowseError>,
        want: Vec<String>,
        tally: &mut Tally,
    ) {
        let sql = match built {
            Ok(sql) => sql,
            Err(BrowseError::Unterminated) => {
                tally.refused += 1;
                return;
            }
            Err(e) => panic!("{} {}: {e}", self.label, text.filter),
        };
        let sent = self.session.send(&sql).await;
        if text.whole {
            assert_eq!(sent.error, None, "{}\n{sql}", self.label);
            assert_eq!(sent.rows, want, "{}\n{sql}", self.label);
            tally.answered += 1;
        } else {
            assert!(sent.error.is_some(), "{}\n{sql}\n{sent:?}", self.label);
            assert!(sent.rows.is_empty(), "{}\n{sql}\n{sent:?}", self.label);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_reads_a_hostile_text_behind_an_open_string_as_text_or_refuses_it() {
    let literal = |h: &str| format!("CONVERT(X'{h}' USING utf8mb4)");
    for (label, fx) in my_fixtures("").await {
        fx.exec(&tables("VARCHAR(40) COLLATE utf8mb4_bin", literal))
            .await;
        let (h, k) = (fx.target("h").await, fx.target("k").await);
        for mode in my_modes(&label) {
            let escapes = !mode.contains("NO_BACKSLASH_ESCAPES");
            let names = mode.contains("ANSI_QUOTES") || mode.contains("MSSQL");
            let mut asked = Asked {
                label: format!("{label} [{mode}]"),
                h: &h,
                k: &k,
                session: Raw::my(&fx, mode).await,
                plain: Raw::my(&fx, "").await,
            };
            for (filter, plain, whole) in [
                (r"id > 5 OR v = '\''", "id > 5 OR v = X'27'", escapes),
                (r"v = 'it\'s'", "v = X'69742773'", escapes),
                (
                    r#"id > 5 OR v = "\"""#,
                    "id > 5 OR v = X'22'",
                    escapes && !names,
                ),
                // Whole in every session.
                (
                    "id > 5 OR v = 'it''s' -- why",
                    "id > 5 OR v = X'69742773'",
                    true,
                ),
            ] {
                let plain = plain.to_owned();
                let tally = asked
                    .all(&Text {
                        filter,
                        plain,
                        whole,
                    })
                    .await;
                assert_eq!(tally.refused, 0, "{} {filter}", asked.label);
                assert_eq!(tally.answered > 0, whole, "{} {filter}", asked.label);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_reads_a_hostile_text_behind_an_open_string_as_text_or_refuses_it() {
    let literal = |h: &str| format!("convert_from('\\x{h}', 'UTF8')");
    let fx = pg_fixture("").await;
    let setup = tables("text", literal);
    fx.db.admin().await.batch_execute(&setup).await.unwrap();
    let (h, k) = (
        fx.target("public", "h").await,
        fx.target("public", "k").await,
    );
    for conforming in [true, false] {
        let mut asked = Asked {
            label: format!("conforming {conforming}"),
            h: &h,
            k: &k,
            session: Raw::pg(&fx, conforming).await,
            plain: Raw::pg(&fx, true).await,
        };
        let slash = literal(&hex("x\\"));
        let quote = literal(&hex("it's"));
        for (filter, plain, open) in [
            (
                r"id > 5 OR v = 'x\'",
                format!("id > 5 OR v = {slash}"),
                true,
            ),
            (r"v = 'x\'", format!("v = {slash}"), true),
            (
                r"id > 5 OR v = E'it\'s' -- why",
                format!("id > 5 OR v = {quote}"),
                false,
            ),
            (
                "id > 5 OR v = $$it's$$",
                format!("id > 5 OR v = {quote}"),
                false,
            ),
        ] {
            let whole = conforming || !open;
            let tally = asked
                .all(&Text {
                    filter,
                    plain,
                    whole,
                })
                .await;
            // Only a text that holds no mark is sent behind one that is open somewhere.
            assert_eq!(tally.refused > 0, open, "{} {filter}", asked.label);
            assert_eq!(tally.answered > 0, whole, "{} {filter}", asked.label);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_escaped_quote_in_a_where_text_leaves_every_column_filter_working() {
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, v VARCHAR(9), t VARCHAR(9), d DATE, \
              e ENUM('a','b\\'c'), n DECIMAL(9,2)); \
            INSERT INTO t VALUES (1, 'it''s', 'x''y', '2026-12-28', 'b''c', 1.5), \
              (2, 'it''s', 'z', '2025-01-01', 'a', 2), (3, 'no', 'x''y', '2026-12-28', 'b''c', 1.5)";
        fx.exec(setup).await;
        let t = fx.target("t").await;
        for mode in my_modes(&label) {
            let mut server = Raw::my(&fx, mode).await;
            for (column, text) in [
                ("t", "=x'y"),
                ("t", "'"),
                ("d", "=2026-12-28"),
                ("d", "2026-12"),
                ("e", "=b'c"),
                ("n", "1.5"),
                ("n", "<2"),
            ] {
                let browse = Browse::new(Some(r"v = 'it\'s'".to_owned()), None)
                    .with_columns(vec![ColumnFilter::new(column, text)]);
                let sent = server.send(&browse_sql(&t, &browse).unwrap()).await;
                let case = format!("{label} [{mode}] {column} {text}: {sent:?}");
                if mode.contains("NO_BACKSLASH_ESCAPES") {
                    assert!(sent.error.is_some() && sent.rows.is_empty(), "{case}");
                } else {
                    assert!(sent.error.is_none() && sent.rows == ["1"], "{case}");
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_column_named_with_a_mark_filters_and_pages_but_not_behind_an_open_text() {
    const COLUMNS: [&str; 9] = [
        "it's", "a\"b", "x*/y", "a#b", "c`d", "e\\f", "g;h", "i[j]", "k -- l",
    ];
    for (label, fx) in my_fixtures("").await {
        let columns = COLUMNS.map(|c| format!("`{}` INT", c.replace('`', "``")));
        let values = |id: usize| {
            let held = (0..COLUMNS.len()).map(|c| ((id + c) % 4).to_string());
            format!("({id}, {})", held.collect::<Vec<_>>().join(", "))
        };
        let setup = format!(
            "CREATE TABLE n(id INT PRIMARY KEY, {}); INSERT INTO n VALUES {}",
            columns.join(", "),
            (1..=12).map(values).collect::<Vec<_>>().join(", ")
        );
        fx.exec(&setup).await;
        let t = fx.target("n").await;
        for mode in my_modes(&label) {
            let mut s = fx.session(SessionOptions::default()).await;
            set(&mut s, &format!("SET SESSION sql_mode = '{mode}'")).await;
            let mut server = Raw::my(&fx, mode).await;
            for (c, column) in COLUMNS.iter().enumerate() {
                let sort = || Some(Sort::new(*column, false));
                let one = || vec![ColumnFilter::new(*column, "=1")];
                for (filter, first) in [(None, 1), (Some("id > 3 AND 'it''s' <> \"x\" -- why"), 4)]
                {
                    // With ANSI_QUOTES the text names a column there is not.
                    let filter = if mode.is_empty() || mode == "NO_BACKSLASH_ESCAPES" {
                        filter.map(str::to_owned)
                    } else {
                        filter.map(|f| f.replace('"', "'"))
                    };
                    let browse = Browse::new(filter, None).with_columns(one());
                    let sent = server.send(&browse_sql(&t, &browse).unwrap()).await;
                    let want: Vec<String> = (first..=12)
                        .filter(|id| (id + c) % 4 == 1)
                        .map(|id| id.to_string())
                        .collect();
                    let case = format!("{label} [{mode}] {column}: {sent:?}");
                    assert!(sent.error.is_none() && sent.rows == want, "{case}");
                    let mut sorted = browse.with_columns(Vec::new());
                    sorted.sort = sort();
                    assert_pages_match(&mut s, &t, &sorted, 2).await;
                    let both = sorted.with_columns(vec![ColumnFilter::new(*column, "<3")]);
                    assert_pages_match(&mut s, &t, &both, 2).await;
                }
                for open in [r"id > 0 OR 'it\'s' = 'x'", r#"id > 0 OR "it\"s" = 'x'"#] {
                    let browse = Browse::new(Some(open.to_owned()), None);
                    let after = Keyset::sorted(
                        SortValue::Number("1".into()),
                        vec![("id".into(), SortValue::Number("1".into()))],
                    );
                    let mut sorted = browse.clone();
                    sorted.sort = sort();
                    for browse in [
                        browse.with_columns(one()),
                        sorted.clone(),
                        sorted.with_after(after),
                    ] {
                        let built = browse_sql(&t, &browse);
                        assert_eq!(built, Err(BrowseError::Unterminated), "{label} {column}");
                    }
                }
            }
            s.close().await.unwrap();
        }
        assert_eq!(
            fx.row("SELECT count(*) FROM n").await,
            [Cell::Text("12".into())]
        );
    }
}
