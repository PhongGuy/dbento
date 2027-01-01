use super::holder::Holder;
use super::support::{client, gated, get, head, key, names, stub};
use crate::aws::AwsCancel;
use crate::s3::download::{download, land};
use crate::{
    DownloadError, DownloadOptions, LandError, Landing, ObjectBrowseError, Over, TempRecords,
};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[tokio::test]
async fn writes_through_a_sibling_partial_then_renames() {
    let s = stub(vec![head(11), get(11, b"hello world", false)]).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let report = download(
        &client(s.port),
        &AwsCancel::new(),
        &key(),
        &dest,
        &DownloadOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        (report.bytes, std::fs::read(&dest).unwrap()),
        (11, b"hello world".to_vec())
    );
    assert_eq!(names(dir.path()), ["out.bin"]);
}

#[tokio::test]
async fn the_partial_is_a_hidden_sibling_while_bytes_arrive() {
    let s = stub(vec![head(100), get(100, &[7; 10], true)]).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let opts = DownloadOptions::default().with_idle_timeout(Duration::from_millis(600));
    let c = client(s.port);
    let cancel = AwsCancel::new();
    let k = key();
    let (result, during) = tokio::join!(download(&c, &cancel, &k, &dest, &opts), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        names(dir.path())
    });
    assert_eq!(during.len(), 1, "{during:?}");
    assert!(during[0].starts_with(".dbento-export-"), "{during:?}");
    assert!(matches!(result, Err(DownloadError::Timeout)), "{result:?}");
    assert!(names(dir.path()).is_empty());
}

#[tokio::test]
async fn the_partial_is_on_record_only_while_the_download_runs() {
    let s = stub(vec![head(100), get(100, &[7; 10], true)]).await;
    let (dir, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let records = state.path().join("temp-files");
    let opts = DownloadOptions::default().with_temp_records(TempRecords::new(&records));
    let (c, cancel, k) = (client(s.port), AwsCancel::new(), key());
    let dest = dir.path().join("out.bin");
    let on_record = || std::fs::read_dir(&records).map_or(0, Iterator::count);
    let run = download(&c, &cancel, &k, &dest, &opts);
    let partial = async {
        while names(dir.path()).is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        on_record()
    };
    // Once the file is seen the run is dropped, which ends the download as a cancel does.
    tokio::select! {
        r = run => panic!("the download ended before its partial file was seen: {r:?}"),
        seen = partial => assert_eq!(seen, 1),
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !names(dir.path()).is_empty() || on_record() > 0 {
        assert!(std::time::Instant::now() < deadline, "{}", on_record());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn an_existing_destination_is_refused_before_any_request_unless_forced() {
    let s = stub(vec![head(3), get(3, b"new", false)]).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    std::fs::write(&dest, b"old").unwrap();
    let c = client(s.port);
    let e = download(
        &c,
        &AwsCancel::new(),
        &key(),
        &dest,
        &DownloadOptions::default(),
    )
    .await;
    assert!(matches!(e, Err(DownloadError::Exists)), "{e:?}");
    assert_eq!(
        (
            s.seen.load(std::sync::atomic::Ordering::SeqCst),
            std::fs::read(&dest).unwrap()
        ),
        (0, b"old".to_vec())
    );
    download(
        &c,
        &AwsCancel::new(),
        &key(),
        &dest,
        &DownloadOptions::default().with_force(true),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"new");
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_destination_is_refused_and_its_target_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    std::fs::write(&target, b"keep").unwrap();
    let dest = dir.path().join("out.bin");
    std::os::unix::fs::symlink(&target, &dest).unwrap();
    let s = stub(vec![]).await;
    let e = download(
        &client(s.port),
        &AwsCancel::new(),
        &key(),
        &dest,
        &DownloadOptions::default(),
    )
    .await;
    assert!(matches!(e, Err(DownloadError::Exists)), "{e:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
}

#[tokio::test]
async fn a_head_above_max_size_is_refused_before_the_get() {
    let s = stub(vec![head(100)]).await;
    let dir = tempfile::tempdir().unwrap();
    let e = download(
        &client(s.port),
        &AwsCancel::new(),
        &key(),
        &dir.path().join("out.bin"),
        &DownloadOptions::default().with_max_size(10),
    )
    .await;
    assert!(
        matches!(
            e,
            Err(DownloadError::TooLarge {
                size: 100,
                limit: 10
            })
        ),
        "{e:?}"
    );
    assert_eq!(s.seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(names(dir.path()).is_empty());
}

#[tokio::test]
async fn a_short_body_is_truncated_and_leaves_nothing() {
    let mut short = get(100, &[1; 50], false);
    short.0 = short.0.replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n");
    let s = stub(vec![head(100), short]).await;
    let dir = tempfile::tempdir().unwrap();
    let e = download(
        &client(s.port),
        &AwsCancel::new(),
        &key(),
        &dir.path().join("out.bin"),
        &DownloadOptions::default(),
    )
    .await;
    assert!(matches!(e, Err(DownloadError::Truncated)), "{e:?}");
    assert!(names(dir.path()).is_empty());
}

#[tokio::test]
async fn cancel_mid_body_deletes_the_partial() {
    let s = stub(vec![head(100), get(100, &[7; 10], true)]).await;
    let dir = tempfile::tempdir().unwrap();
    let c = client(s.port);
    let cancel = AwsCancel::new();
    let dest = dir.path().join("out.bin");
    let (k, opts) = (key(), DownloadOptions::default());
    let (result, ()) = tokio::join!(download(&c, &cancel, &k, &dest, &opts), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    assert!(
        matches!(result, Err(DownloadError::Cancelled)),
        "{result:?}"
    );
    assert!(names(dir.path()).is_empty());
}

#[tokio::test]
async fn a_missing_directory_is_named_before_any_request() {
    let s = stub(vec![head(1), get(1, b"x", false)]).await;
    let dir = tempfile::tempdir().unwrap();
    let e = download(
        &client(s.port),
        &AwsCancel::new(),
        &key(),
        &dir.path().join("no/such/out.bin"),
        &DownloadOptions::default(),
    )
    .await;
    assert!(
        matches!(&e, Err(DownloadError::Refused(LandError::NoFolder { .. }))),
        "{e:?}"
    );
    assert_eq!(s.seen.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn without_a_content_length_the_head_size_is_the_expected_length() {
    let whole = (
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_owned(),
        b"hello world".to_vec(),
        false,
    );
    let short = (
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_owned(),
        b"hello".to_vec(),
        false,
    );
    let ok = stub(vec![head(11), whole]).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    download(
        &client(ok.port),
        &AwsCancel::new(),
        &key(),
        &dest,
        &DownloadOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"hello world");
    let cut = stub(vec![head(11), short]).await;
    let e = download(
        &client(cut.port),
        &AwsCancel::new(),
        &key(),
        &dir.path().join("two.bin"),
        &DownloadOptions::default(),
    )
    .await;
    assert!(matches!(e, Err(DownloadError::Truncated)), "{e:?}");
    assert_eq!(names(dir.path()), ["out.bin"]);
}

#[tokio::test]
async fn a_forbidden_head_is_remote_access_denied() {
    let forbidden = (
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_owned(),
        Vec::new(),
        false,
    );
    let s = stub(vec![forbidden]).await;
    let dir = tempfile::tempdir().unwrap();
    let e = download(
        &client(s.port),
        &AwsCancel::new(),
        &key(),
        &dir.path().join("out.bin"),
        &DownloadOptions::default(),
    )
    .await;
    assert!(
        matches!(
            e,
            Err(DownloadError::Remote(
                ObjectBrowseError::AccessDenied { .. }
            ))
        ),
        "{e:?}"
    );
    assert!(names(dir.path()).is_empty());
}

/// Downloads `body` over `dest`, whatever is there.
async fn forced(body: &[u8], dest: &Path) -> Result<(), DownloadError> {
    let s = stub(vec![head(body.len()), get(body.len(), body, false)]).await;
    let opts = DownloadOptions::default().with_force(true);
    download(&client(s.port), &AwsCancel::new(), &key(), dest, &opts)
        .await
        .map(drop)
}

/// Downloads over `dest` with force, which must be refused as `why` before any request.
async fn refused_unasked(dest: &Path, why: &str) {
    let s = stub(vec![]).await;
    let opts = DownloadOptions::default().with_force(true);
    let e = download(&client(s.port), &AwsCancel::new(), &key(), dest, &opts)
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), why);
    assert_eq!(s.seen.load(Ordering::SeqCst), 0, "no request");
}

fn database(file: &Path) -> rusqlite::Connection {
    let c = rusqlite::Connection::open(file).unwrap();
    c.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1)")
        .unwrap();
    c
}

fn rows(file: &Path) -> i64 {
    let c = rusqlite::Connection::open(file).unwrap();
    c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

const IS_DATABASE: &str = "app.db is a database file; choose another name";

#[tokio::test]
async fn a_database_another_program_holds_is_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.db");
    drop(database(&file));
    let holder = Holder::idle(&file);
    refused_unasked(&file, IS_DATABASE).await;
    holder.commit();
    assert_eq!(rows(&file), 2);
    assert_eq!(names(dir.path()), ["app.db"]);
}

#[tokio::test]
async fn a_refused_download_leaves_this_process_s_lock_on_the_database() {
    // A session holds this while it is open; the plain connection below cannot.
    let _hold = crate::file_look::EngineHold::new();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.db");
    let c = database(&file);
    c.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (2)")
        .unwrap();
    refused_unasked(&file, IS_DATABASE).await;
    assert_eq!(Holder::insert(&file), "database is locked");
    c.execute_batch("COMMIT").unwrap();
    drop(c);
    assert_eq!(rows(&file), 2);
}

#[tokio::test]
async fn a_target_that_becomes_a_database_meanwhile_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let s = gated(
        vec![head(3), get(3, b"new", false)],
        std::sync::Arc::clone(&gate),
    )
    .await;
    let (c, cancel, k) = (client(s.port), AwsCancel::new(), key());
    let opts = DownloadOptions::default().with_force(true);
    // The first check has passed once the server is asked.
    let (e, ()) = tokio::join!(download(&c, &cancel, &k, &dest, &opts), async {
        while s.seen.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        drop(database(&dest));
        gate.wait().await;
    });
    assert!(
        matches!(&e, Err(DownloadError::Refused(LandError::Database { .. }))),
        "{e:?}"
    );
    assert_eq!(rows(&dest), 1);
    assert_eq!(names(dir.path()), ["out.bin"]);
}

#[tokio::test]
async fn a_cancel_too_late_for_one_download_does_not_stop_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AwsCancel::new();
    let landing = Landing::begin(&dir.path().join("out.bin"), Over::Nothing, false).unwrap();
    cancel.cancel();
    land(&cancel, landing).await.unwrap();
    assert_eq!(names(dir.path()), ["out.bin"], "the file landed");
    let next = cancel.guard(std::future::ready(())).await;
    assert!(next.is_ok(), "{next:?}");
}

#[tokio::test]
async fn two_downloads_to_one_path_at_once_leave_one_whole_file() {
    for force in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        if force {
            std::fs::write(&dest, "old").unwrap();
        }
        // Neither server answers before both downloads have made their file and asked.
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let opts = DownloadOptions::default().with_force(force);
        let one = |byte: u8| {
            let (gate, dest, opts) = (std::sync::Arc::clone(&gate), &dest, &opts);
            async move {
                let s = gated(vec![head(9000), get(9000, &[byte; 9000], false)], gate).await;
                download(&client(s.port), &AwsCancel::new(), &key(), dest, opts).await
            }
        };
        let (a, b) = tokio::join!(one(b'a'), one(b'b'));
        let ended = [a, b];
        let won = ended.iter().filter(|r| r.is_ok()).count();
        // Windows may deny the rename while the other download has the file open.
        let denied = |e: &DownloadError| {
            cfg!(windows)
                && matches!(
                    e,
                    DownloadError::Destination(std::io::ErrorKind::PermissionDenied)
                )
        };
        assert!(won >= 1 && (force || won == 1), "{ended:?}");
        for lost in ended.iter().filter_map(|r| r.as_ref().err()) {
            let exists = !force && matches!(lost, DownloadError::Exists);
            assert!(exists || denied(lost), "{lost:?}");
        }
        let got = std::fs::read(&dest).unwrap();
        assert!(got == [b'a'; 9000] || got == [b'b'; 9000]);
        assert_eq!(names(dir.path()), ["out.bin"]);
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn a_forced_download_through_a_link_writes_the_file_behind_it() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        std::fs::write(at("real.bin"), "old").unwrap();
        symlink("real.bin", at("link.bin")).unwrap();
        forced(b"new", &at("link.bin")).await.unwrap();
        assert!(at("link.bin").is_symlink(), "the link survives");
        assert_eq!(std::fs::read(at("real.bin")).unwrap(), b"new");
    }

    #[tokio::test]
    async fn a_new_file_is_its_owner_s_alone_and_an_old_one_keeps_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        for old in [None, Some(0o640), Some(0o644)] {
            if let Some(old) = old {
                chmod(&dest, old);
            }
            forced(b"new", &dest).await.unwrap();
            assert_eq!(mode(&dest), old.unwrap_or(0o600), "{old:?}");
        }
    }

    #[tokio::test]
    async fn a_folder_that_takes_no_file_is_named_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let shut = dir.path().join("shut");
        let dest = shut.join("out.bin");
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(&dest, "old").unwrap();
        chmod(&shut, 0o555);
        let probe = std::fs::write(shut.join("probe"), "");
        let why = format!(
            "no file can be created in {}, so choose another folder: permission denied",
            shut.display()
        );
        // The mode is put back before a failed check can leave the folder undeletable.
        let run = tokio::spawn({
            let dest = dest.clone();
            async move { refused_unasked(&dest, &why).await }
        });
        let refused = run.await;
        chmod(&shut, 0o755);
        assert!(probe.is_err(), "run this as a user, not root");
        refused.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
        assert_eq!(names(&shut), ["out.bin"]);
    }

    // A file size limit stops the write halfway, as a full disk does. It holds for a whole
    // process, so the download runs in a child that ignores the signal sent with the error.
    #[tokio::test]
    async fn a_disk_that_fills_halfway_keeps_the_old_file_and_its_mode() {
        const DIR: &str = "DBENTO_TEST_FULL_DISK_DOWNLOAD";
        const NAME: &str =
            "s3::download::tests::unix::a_disk_that_fills_halfway_keeps_the_old_file_and_its_mode";
        if let Some(dir) = std::env::var_os(DIR) {
            let e = forced(&[7; 1024 * 1024], &Path::new(&dir).join("out.bin")).await;
            let full = std::io::ErrorKind::FileTooLarge;
            assert!(
                matches!(&e, Err(DownloadError::Destination(kind)) if *kind == full),
                "{e:?}"
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        std::fs::write(&dest, "old").unwrap();
        chmod(&dest, 0o640);
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg("trap '' XFSZ; ulimit -f 64 && exec \"$0\" --exact \"$1\"")
            .arg(std::env::current_exe().unwrap())
            .arg(NAME)
            .env(DIR, dir.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
        assert_eq!(mode(&dest), 0o640);
        assert_eq!(names(dir.path()), ["out.bin"]);
    }
}
