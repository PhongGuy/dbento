//! The `transaction_mode` connection key: parsing, inheritance, validation and the capability.
use dbento_workspace::{Engine, OpenError, TransactionMode, Workspace};
use std::path::{Path, PathBuf};

fn open(text: &str) -> Result<Workspace, OpenError> {
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text)
}

const PG: &str = "engine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n";
const LITE: &str = "engine = \"sqlite\"\npath = \"a.db\"\n";
const MANUAL: &str = "transaction_mode = \"manual\"\n";

fn conn(body: &str) -> String {
    format!("dbento = 1\n[connections.p]\n{body}")
}

#[test]
fn absent_means_auto_and_both_words_parse() {
    for base in [PG, LITE] {
        for (extra, want) in [
            ("", TransactionMode::Auto),
            ("transaction_mode = \"auto\"\n", TransactionMode::Auto),
            (MANUAL, TransactionMode::Manual),
        ] {
            let ws = open(&conn(&format!("{base}{extra}"))).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(
                ws.declared("p").unwrap().transaction_mode(),
                want,
                "{base}{extra}"
            );
        }
    }
}

#[test]
fn an_unknown_word_or_type_is_a_parse_error() {
    for bad in ["\"always\"", "\"Manual\"", "true"] {
        let err = open(&conn(&format!("{PG}transaction_mode = {bad}\n"))).unwrap_err();
        assert_eq!(err.code(), "parse", "{bad}: {err}");
    }
}

#[test]
fn manual_is_invalid_on_every_engine_without_the_capability() {
    for body in [
        "engine = \"mongodb\"\nuri = \"mongodb://app@localhost:27017/app?authSource=admin\"\n",
        "engine = \"surrealdb\"\nhost = \"h\"\nnamespace = \"n\"\ndatabase = \"d\"\n",
        "engine = \"redis\"\nsecret = \"none\"\n",
        "engine = \"dynamodb\"\nregion = \"eu-north-1\"\nendpoint = \"http://127.0.0.1:8000\"\n",
        "engine = \"s3\"\nregion = \"eu-west-1\"\nprofile = \"dev\"\n",
        "engine = \"libsql\"\nurl = \"libsql://app-acme.turso.io\"\n",
    ] {
        open(&conn(body)).unwrap_or_else(|e| panic!("base must open: {body}: {e}"));
        let err = open(&conn(&format!("{body}{MANUAL}"))).unwrap_err();
        let OpenError::Invalid {
            connection,
            message,
        } = &err
        else {
            panic!("{body}: {err:?}")
        };
        assert_eq!(connection, "p", "{body}");
        assert!(message.contains("transaction_mode"), "{body}: {message}");
    }
}

#[test]
fn manual_with_read_only_is_invalid() {
    for base in [PG, LITE] {
        let err = open(&conn(&format!("{base}read_only = true\n{MANUAL}"))).unwrap_err();
        let OpenError::Invalid { message, .. } = &err else {
            panic!("{err:?}")
        };
        assert!(message.contains("transaction_mode"), "{message}");
        open(&conn(&format!("{base}read_only = false\n{MANUAL}"))).unwrap();
    }
}

#[test]
fn database_children_inherit_the_mode() {
    let ws = open(&conn(&format!("{PG}databases = [\"app\"]\n{MANUAL}"))).unwrap();
    for name in ["p", "p/app"] {
        assert_eq!(
            ws.connection(name).unwrap().transaction_mode(),
            TransactionMode::Manual,
            "{name}"
        );
    }
}

#[test]
fn manual_transactions_follow_the_capability() {
    for e in [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Duckdb,
        Engine::Mssql,
    ] {
        assert!(e.capabilities().manual_transactions, "{e:?}");
    }
    for e in [
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
        Engine::Libsql,
    ] {
        assert!(!e.capabilities().manual_transactions, "{e:?}");
    }
}

#[test]
fn manual_opens_on_duckdb_unless_read_only() {
    let duck = "engine = \"duckdb\"\npath = \"a.duckdb\"\n";
    let ws = open(&conn(&format!("{duck}{MANUAL}"))).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        ws.declared("p").unwrap().transaction_mode(),
        TransactionMode::Manual
    );
    let err = open(&conn(&format!("{duck}read_only = true\n{MANUAL}"))).unwrap_err();
    assert!(matches!(err, OpenError::Invalid { .. }), "{err:?}");
}

#[test]
fn manual_opens_on_sql_server_unless_read_only() {
    let ms = "engine = \"mssql\"\nhost = \"h\"\nuser = \"u\"\n";
    let ws = open(&conn(&format!("{ms}{MANUAL}"))).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        ws.declared("p").unwrap().transaction_mode(),
        TransactionMode::Manual
    );
    let err = open(&conn(&format!("{ms}read_only = true\n{MANUAL}"))).unwrap_err();
    assert!(matches!(err, OpenError::Invalid { .. }), "{err:?}");
}

#[test]
fn manual_is_valid_on_mysql_and_mariadb() {
    for body in [
        "engine = \"mysql\"\nhost = \"h\"\nuser = \"u\"\n",
        "engine = \"mariadb\"\nhost = \"h\"\nuser = \"u\"\n",
    ] {
        let ws = open(&conn(&format!("{body}{MANUAL}"))).unwrap_or_else(|e| panic!("{body}: {e}"));
        assert_eq!(
            ws.connection("p").unwrap().transaction_mode(),
            TransactionMode::Manual,
            "{body}"
        );
    }
}
