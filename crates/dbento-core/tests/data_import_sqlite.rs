//! CSV import into SQLite: mapping, one transaction across the commit prompt, batches,
//! cancel, read-only and refusals.
use crate::support::sqlite_fixture;

const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER DEFAULT 7,
  g INT GENERATED ALWAYS AS (n * 2) VIRTUAL, pic BLOB);";

#[tokio::test]
async fn generated_columns_are_not_insertable() {
    let target = sqlite_fixture(SETUP, "").target("t").await;
    let got: Vec<(&str, bool)> = target
        .columns()
        .iter()
        .map(|c| (c.name(), c.insertable()))
        .collect();
    assert_eq!(
        got,
        [
            ("id", true),
            ("name", true),
            ("n", true),
            ("g", false),
            ("pic", true)
        ]
    );
}
