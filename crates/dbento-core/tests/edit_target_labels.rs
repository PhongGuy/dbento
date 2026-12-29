//! The edit target names the labels of an enum column, through a domain too.
use crate::support::pg_fixture;

#[tokio::test]
async fn an_enum_column_is_described_with_its_labels_in_order() {
    let fx = pg_fixture("").await;
    let setup = "CREATE TYPE mood AS ENUM ('sad', 'ok'); ALTER TYPE mood ADD VALUE 'it''s' BEFORE 'ok'; \
                 CREATE DOMAIN temper AS mood; \
                 CREATE TABLE t(id int PRIMARY KEY, m mood, d temper, ms mood[], s text);";
    fx.db.admin().await.batch_execute(setup).await.unwrap();
    let target = fx.target("public", "t").await;
    let labels = |c: &str| target.column(c).unwrap().labels();
    assert_eq!(labels("m"), ["sad", "it's", "ok"]);
    assert_eq!(labels("d"), ["sad", "it's", "ok"]);
    for column in ["id", "ms", "s"] {
        assert!(labels(column).is_empty(), "{column}");
    }
}
