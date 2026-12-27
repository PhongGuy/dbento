//! A file written at a chosen path never takes the place of a database or one of its working
//! files, whoever has it open, and a refused write costs the session none of its locks.
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::Path;

use super::{Db, LITE, LITE_WAL, all_ok};
use crate::holder::Holder;
use crate::support::sqlite_fixture;
use dbento_core::export::{ExportCancel, ExportFormat, ExportJob, ExportOptions, export_statement};
use dbento_core::{FileKind, SessionOptions, write_text_atomic};

/// The ways the core writes a chosen path without a server.
#[derive(Debug, Clone, Copy)]
enum Writer {
    /// A whole-result export.
    Whole,
    /// A saved script or query.
    Text,
}

impl Writer {
    const ALL: [Writer; 2] = [Writer::Whole, Writer::Text];

    async fn write(self, to: &Path) -> Result<(), String> {
        match self {
            Writer::Whole => {
                let fx = sqlite_fixture("CREATE TABLE x(a)", "");
                let mut s = fx.session(SessionOptions::default()).await;
                let options = ExportOptions::default().with_headers(true);
                let job = ExportJob::new("SELECT 1 AS a", ExportFormat::Csv, to, options);
                export_statement(&mut s, job, &ExportCancel::new(), &|_| {})
                    .await
                    .map(drop)
                    .map_err(|e| e.to_string())
            }
            Writer::Text => write_text_atomic(to, "select 1;\n").map_err(|e| e.to_string()),
        }
    }

    /// Writes to `to`, which must be refused with `why` and leave the folder as it was.
    async fn is_refused(self, to: &Path, why: &str) {
        let folder = || {
            let mut files: Vec<_> = std::fs::read_dir(to.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap())
                .map(|e| (e.file_name(), e.metadata().unwrap().ino()))
                .collect();
            files.sort();
            files
        };
        let before = folder();
        let said = self.write(to).await.expect_err("the write is refused");
        assert!(said.contains(why), "{self:?}: {said}");
        assert_eq!(folder(), before, "{self:?}");
    }
}

const COUNT: &str = "SELECT count(*) FROM t";

/// The rows another program finds, once the file proves whole.
fn found(db: &Db) -> String {
    if db.kind == FileKind::Duckdb {
        return db.child("duck?:SELECT count(*)::VARCHAR FROM t");
    }
    let whole = db.child("lite:PRAGMA integrity_check(1)");
    assert_eq!(whole, "ok", "the database is whole");
    db.child(&format!("lite:{COUNT}"))
}

#[tokio::test]
async fn no_writer_replaces_an_open_sqlite_database_or_its_working_files() {
    const TXN: &str = "BEGIN IMMEDIATE; INSERT INTO t VALUES (2)";
    const IDLE: &str = "INSERT INTO t VALUES (2)";
    for writer in Writer::ALL {
        for (setup, held, end, beside) in [
            (LITE, TXN, "COMMIT", ""),
            (LITE, TXN, "COMMIT", "-journal"),
            (LITE, IDLE, "", ""),
            (LITE_WAL, TXN, "COMMIT", ""),
            (LITE_WAL, IDLE, "", ""),
            (LITE_WAL, IDLE, "", "-wal"),
            (LITE_WAL, IDLE, "", "-shm"),
        ] {
            let db = Db::lite(setup);
            let mut s = db.session(false).await;
            all_ok(&mut s, held).await;
            let why = match beside {
                "" => "app.db is a database file",
                _ => "belongs to the database app.db",
            };
            writer.is_refused(&db.beside(beside), why).await;
            // The refusal must not have dropped the transaction's lock.
            if held == TXN {
                let other = Holder::insert(&db.file);
                assert_eq!(other, "database is locked", "{writer:?} {beside:?}");
                all_ok(&mut s, end).await;
            }
            all_ok(&mut s, "INSERT INTO t VALUES (3)").await;
            s.close().await.unwrap();
            assert_eq!(found(&db), "3", "{writer:?} {setup} {beside:?}");
        }
    }
}

#[tokio::test]
async fn no_writer_replaces_a_database_another_program_holds_idle() {
    for writer in Writer::ALL {
        let db = Db::lite(LITE);
        let holder = Holder::idle(&db.file);
        writer
            .is_refused(&db.file, "app.db is a database file")
            .await;
        holder.commit();
        assert_eq!(found(&db), "2", "{writer:?}");
    }
}

#[tokio::test]
async fn no_writer_replaces_a_database_through_another_name() {
    for writer in Writer::ALL {
        let db = Db::lite(LITE);
        let at = |n: &str| db.file.with_file_name(n);
        std::fs::hard_link(&db.file, at("hard.csv")).unwrap();
        symlink(&db.file, at("soft.csv")).unwrap();
        let mut s = db.session(false).await;
        all_ok(&mut s, COUNT).await;
        for name in ["hard.csv", "soft.csv"] {
            let why = format!("{name} is a database file");
            writer.is_refused(&at(name), &why).await;
        }
        all_ok(&mut s, "INSERT INTO t VALUES (2)").await;
        s.close().await.unwrap();
        assert_eq!(found(&db), "2", "{writer:?}");
    }
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn no_writer_replaces_an_open_duckdb_database_or_its_wal() {
    for writer in Writer::ALL {
        for (beside, why) in [
            ("", "app.duckdb is a database file"),
            (".wal", "belongs to the database app.duckdb"),
        ] {
            let db = Db::duck("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)");
            let mut s = db.session(false).await;
            all_ok(&mut s, "INSERT INTO t VALUES (2)").await;
            writer.is_refused(&db.beside(beside), why).await;
            let other = db.child("duck:INSERT INTO t VALUES (99)");
            assert!(other.starts_with("refused"), "{writer:?}: {other}");
            all_ok(&mut s, "INSERT INTO t VALUES (3)").await;
            s.close().await.unwrap();
            assert_eq!(found(&db), "3", "{writer:?} {beside:?}");
        }
    }
}
