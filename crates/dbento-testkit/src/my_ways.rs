//! Statements that change data when only a read-only transaction holds them, for the tests that
//! show a locked session keeps its tables.

use mysql_async::prelude::Queryable;

use crate::{MyDb, MyFlavor};

/// Creates tables `t` (2 rows), `d` and `m` (1 row, MyISAM), the procedures the statements call,
/// and `p_read`, which returns two results.
pub async fn prepare_ways(db: &MyDb) {
    let var = match db.flavor() {
        MyFlavor::Mysql => "transaction_read_only",
        MyFlavor::Mariadb => "tx_read_only",
    };
    let mut admin = db.admin().await;
    for sql in [
        "CREATE TABLE t (a INT PRIMARY KEY) ENGINE = InnoDB".to_owned(),
        "INSERT INTO t VALUES (1), (2)".to_owned(),
        "CREATE TABLE d (a INT) ENGINE = InnoDB".to_owned(),
        "CREATE TABLE m (a INT) ENGINE = MyISAM".to_owned(),
        "INSERT INTO m VALUES (1)".to_owned(),
        "CREATE PROCEDURE p_read() BEGIN SELECT a FROM t ORDER BY a; \
         SELECT COUNT(*) AS n FROM t; END"
            .to_owned(),
        format!(
            "CREATE PROCEDURE p_commit() BEGIN COMMIT; SET SESSION {var} = 0; DELETE FROM t; END"
        ),
        format!("CREATE PROCEDURE p_ddl() BEGIN SET SESSION {var} = 0; DROP TABLE d; END"),
        format!(
            "CREATE PROCEDURE p_stubborn() BEGIN \
             DECLARE CONTINUE HANDLER FOR SQLEXCEPTION BEGIN END; \
             COMMIT; ROLLBACK; SET autocommit = 1; SET SESSION {var} = 0; \
             DELETE FROM t; DELETE FROM m; DROP TABLE d; END"
        ),
    ] {
        admin
            .query_drop(&sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let _ = admin.disconnect().await;
}

/// The scripts for `db`'s server, after [`prepare_ways`]. `DELIMITER` keeps a compound statement
/// whole, since Dbento splits a script at each semicolon.
pub fn ways_through(db: &MyDb) -> Vec<String> {
    let mut ways: Vec<String> = ["CALL p_commit()", "CALL p_ddl()", "CALL p_stubborn()"]
        .map(str::to_owned)
        .to_vec();
    if db.flavor() == MyFlavor::Mariadb {
        let lifted = "SET STATEMENT tx_read_only=0 FOR";
        let lift = "COMMIT; SET SESSION tx_read_only=0;";
        ways.extend([
            format!("EXECUTE IMMEDIATE '{lifted} DROP TABLE d'"),
            format!("EXECUTE IMMEDIATE '{lifted} TRUNCATE t'"),
            format!("EXECUTE IMMEDIATE '{lifted} DELETE FROM m'"),
            format!("EXECUTE IMMEDIATE 'BEGIN NOT ATOMIC {lift} DELETE FROM t; END'"),
            format!(
                "CALL sys.execute_prepared_stmt('{lifted} DROP TABLE {}.d')",
                db.database()
            ),
            format!("DELIMITER $$\nIF 1 THEN {lift} DELETE FROM t; END IF$$"),
            format!("DELIMITER $$\nIF 1 THEN {lift} INSERT INTO t VALUES (3); END IF$$"),
            // Two statements, so only a session and the CLI run it; MCP `query` takes one.
            format!("PREPARE s FROM '{lifted} DROP TABLE d'; EXECUTE s"),
        ]);
    }
    ways
}

/// Whether the tables are as [`prepare_ways`] left them.
pub async fn untouched(db: &MyDb) -> bool {
    let sql = "SELECT CONCAT((SELECT COUNT(*) FROM t), ' ', (SELECT COUNT(*) FROM m), ' ', \
               (SELECT COUNT(*) FROM information_schema.TABLES \
                WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME IN ('t', 'm', 'd')))";
    db.scalar(sql).await.as_deref() == Some("2 1 3")
}
