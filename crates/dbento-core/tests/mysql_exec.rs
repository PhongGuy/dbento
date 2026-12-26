//! The MySQL driver on both flavors: connect, refusals, errors and a streamed result.

use crate::support::{my_fixtures, run, text};
use dbento_core::{
    ConnectError, Engine, ExecuteError, Flavor, IntrospectError, Limits, RelationRef, Secret,
    SessionOptions, connect,
};
use dbento_testkit::MyFlavor;

#[tokio::test]
async fn a_session_reports_its_flavor_and_a_wrong_password_its_number() {
    for (label, fx) in my_fixtures("").await {
        let s = fx.session(SessionOptions::default()).await;
        assert_eq!(s.engine(), Engine::Mysql, "{label}");
        let server = s.server().unwrap();
        let want = match fx.db.flavor() {
            MyFlavor::Mysql => Flavor::Mysql,
            MyFlavor::Mariadb => Flavor::Mariadb,
        };
        assert_eq!(server.flavor, want, "{label}");
        assert!(server.version.0 >= 8, "{label}: {:?}", server.version);
        assert!(
            s.capabilities().schemas && !s.capabilities().file,
            "{label}"
        );
        s.close().await.unwrap();
        let wrong = connect(
            &fx.ws,
            fx.conn(),
            Some(Secret::new("not-the-password")),
            SessionOptions::default(),
        );
        match wrong.await {
            Err(ConnectError::Open { message, .. }) => assert!(
                message.contains("1045") && message.contains(&fx.conn().display_target()),
                "{label}: {message}"
            ),
            Err(other) => panic!("{label}: {other:?}"),
            Ok(_) => panic!("{label}: connected"),
        }
    }
}

#[tokio::test]
async fn a_server_error_carries_the_error_number_and_sqlstate() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        match run(&mut s, "SELECT * FROM missing_t", Limits::default())
            .await
            .remove(0)
        {
            Err(ExecuteError::Database {
                code,
                sqlstate,
                message,
                ..
            }) => {
                assert_eq!(
                    (code.as_str(), sqlstate.as_deref()),
                    ("1146", Some("42S02")),
                    "{label}"
                );
                assert!(message.contains("missing_t"), "{label}: {message}");
            }
            other => panic!("{label}: {:?}", other.err()),
        }
        let ran = run(&mut s, "SELECT 7", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert_eq!(ran.rows, vec![vec![text("7")]], "{label}");
    }
}

#[tokio::test]
async fn a_missing_edit_target_leaves_the_mysql_session_usable() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let rel = RelationRef::new(fx.db.database(), "t");
        assert!(
            matches!(
                s.edit_target(&rel).await,
                Err(IntrospectError::Missing { .. })
            ),
            "{label}"
        );
        assert_eq!(
            run(&mut s, "SELECT 1", Limits::default())
                .await
                .remove(0)
                .unwrap()
                .rows,
            vec![vec![text("1")]]
        );
    }
}

/// A table without transactions keeps the rows before the error, so the error must say so,
/// whether the statement met it itself or its trigger did.
#[tokio::test]
async fn a_failed_write_that_kept_a_row_says_it_may_have() {
    for (label, fx) in my_fixtures("").await {
        for setup in [
            "CREATE TABLE m (id INT PRIMARY KEY) ENGINE=MyISAM",
            "CREATE TABLE f (id INT PRIMARY KEY) ENGINE=MyISAM",
            "CREATE TABLE audit (id INT)",
            "CREATE TRIGGER f_ai AFTER INSERT ON f FOR EACH ROW INSERT INTO audit VALUES (NEW.id)",
            "DROP TABLE audit",
        ] {
            fx.db.scalar(setup).await;
        }
        let mut s = fx.session(SessionOptions::default()).await;
        for (sql, number, count) in [
            (
                "INSERT INTO m VALUES (1), (1), (2)",
                "1062",
                "SELECT COUNT(*) FROM m",
            ),
            (
                "INSERT INTO f VALUES (1), (2)",
                "1146",
                "SELECT COUNT(*) FROM f",
            ),
        ] {
            let ran = run(&mut s, sql, Limits::default()).await.remove(0);
            let Err(e) = ran else {
                panic!("{label}: {sql} ran");
            };
            let ExecuteError::Database { code, message, .. } = &e else {
                panic!("{label}: {sql}: {e:?}");
            };
            assert_eq!(code, number, "{label}: {sql}");
            assert_eq!(
                fx.db.scalar(count).await.as_deref(),
                Some("1"),
                "{label}: {sql}"
            );
            let want = format!(
                "{message}; the server may have kept part of it, for example in a table without \
                 transactions, so check before running it again"
            );
            assert_eq!(
                e.unsure_write(Engine::Mysql, sql),
                Some(want),
                "{label}: {sql}"
            );
        }
        let typo = run(&mut s, "INSERT INTO m VALUS (3)", Limits::default()).await;
        let e = typo.into_iter().next().unwrap().err().unwrap();
        assert!(
            matches!(&e, ExecuteError::Database { code, .. } if code == "1064"),
            "{label}: {e:?}"
        );
        assert_eq!(
            e.unsure_write(Engine::Mysql, "INSERT INTO m VALUS (3)"),
            None,
            "{label}"
        );
    }
}

/// A procedure keeps its row and then prepares a text that does not parse. The server finds the
/// CALL where one plain reading of the text does not, so the syntax error must still be doubted.
#[tokio::test]
async fn a_syntax_error_from_a_hidden_call_that_kept_a_row_is_doubted() {
    for (label, fx) in my_fixtures("").await {
        for setup in [
            "CREATE TABLE m (a INT) ENGINE=MyISAM",
            "CREATE PROCEDURE p() BEGIN INSERT INTO m VALUES (1); PREPARE s FROM 'SELEC'; END",
        ] {
            fx.db.scalar(setup).await;
        }
        let mut cases = vec![("", "/*!999999 SELECT */ /*!50003 CALL p() */")];
        if fx.db.flavor() == MyFlavor::Mariadb {
            cases.push((
                "NO_BACKSLASH_ESCAPES",
                "SET STATEMENT default_master_connection='\\' FOR CALL p() -- '",
            ));
        }
        for (rows, (mode, sql)) in (1..).zip(cases) {
            let mut s = fx.session(SessionOptions::default()).await;
            let set = format!("SET sql_mode = '{mode}'");
            run(&mut s, &set, Limits::default())
                .await
                .remove(0)
                .unwrap();
            let ran = run(&mut s, sql, Limits::default()).await.remove(0);
            let e = ran.err().unwrap_or_else(|| panic!("{label}: {sql} ran"));
            assert!(
                matches!(&e, ExecuteError::Database { code, .. } if code == "1064"),
                "{label}: {sql}: {e:?}"
            );
            let kept = fx.db.scalar("SELECT COUNT(*) FROM m").await;
            assert_eq!(kept, Some(rows.to_string()), "{label}: {sql}");
            let said = e.unsure_write(Engine::Mysql, sql).unwrap_or_default();
            assert!(said.contains("may have kept part"), "{label}: {sql}: {e}");
        }
    }
}
