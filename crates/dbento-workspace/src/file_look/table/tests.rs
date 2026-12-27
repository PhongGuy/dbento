use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use super::super::{EngineHold, Look as PublicLook, too_many_files};
use super::Kind::{Any, Regular};
use super::{CAP, Hold, Look, Source, Sys, Table, head_of, may_be_database, open_file};

const DB: &[u8] = b"SQLite format 3\0 and the rest of page one";
const TEXT: &[u8] = b"select 1";

/// A table of its own per test, so no other test's holds or files reach it.
fn table() -> &'static Table {
    Box::leak(Box::new(Table::new()))
}

fn kept(t: &Table) -> usize {
    let state = t.state();
    assert_eq!(state.reserved, 0, "no slot is left reserved");
    state.kept.len()
}

fn read(mut look: Look) -> Vec<u8> {
    let mut all = Vec::new();
    look.read_to_end(&mut all).unwrap();
    all
}

/// Ends `look` with `read` in place of the read of its head, which runs outside the mutex.
fn end_through(mut look: Look, read: impl FnOnce(&File) -> io::Result<Vec<u8>>) {
    let table = look.table;
    let Source::Kept { file, .. } = std::mem::replace(&mut look.from, Source::Empty) else {
        panic!("a look at a regular file");
    };
    table.end(file, read);
}

struct Dir(tempfile::TempDir);

impl Dir {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.at(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn fifo(&self) -> PathBuf {
        let path = self.at("pipe");
        let made = Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success(), "mkfifo");
        path
    }
}

/// A table with one hold and a file of `bytes` that one look has read.
fn looked_at(bytes: &[u8]) -> (Dir, PathBuf, &'static Table, Hold) {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a", bytes);
    let hold = t.hold();
    assert_eq!(read(t.look(&path, Regular).unwrap()), bytes);
    (d, path, t, hold)
}

#[test]
fn a_look_reads_the_whole_file_at_its_own_offset() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a.db", DB);
    let _hold = t.hold();
    let (mut a, b) = (t.look(&path, Regular).unwrap(), t.look(&path, Any).unwrap());
    let mut start = [0; 6];
    a.read_exact(&mut start).unwrap();
    assert_eq!(read(b), DB, "the other look starts at the front");
    assert_eq!(read(a), DB[6..]);
}

#[test]
fn without_a_hold_nothing_is_kept() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a.db", DB);
    let look = t.look(&path, Regular).unwrap();
    assert_eq!(kept(t), 1, "in use");
    drop(look);
    assert_eq!(kept(t), 0);
}

#[test]
fn a_session_opened_during_a_look_keeps_the_descriptor() {
    let (d, t) = (Dir::new(), table());
    let look = t.look(&d.file("a.db", DB), Regular).unwrap();
    let hold = t.hold();
    drop(look);
    assert_eq!(kept(t), 1);
    drop(hold);
    assert_eq!(kept(t), 0, "the last hold drains");
}

#[test]
fn a_hold_taken_while_a_look_closes_keeps_the_descriptor() {
    let (d, t) = (Dir::new(), table());
    let look = t.look(&d.file("a.db", DB), Regular).unwrap();
    let first = t.hold();
    let mut second = None;
    end_through(look, |f| {
        // The first session goes and another comes, both while the head is read.
        second = Some(t.hold());
        drop(first);
        head_of(f)
    });
    assert_eq!(kept(t), 1);
    drop(second);
    assert_eq!(kept(t), 0);
}

#[test]
fn the_last_hold_dropped_during_a_look_leaves_the_close_to_it() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a.db", DB);
    let hold = t.hold();
    let look = t.look(&path, Regular).unwrap();
    drop(hold);
    assert_eq!(kept(t), 1, "the look still reads it");
    assert_eq!(read(look), DB);
    assert_eq!(kept(t), 0);

    let (look, hold) = (t.look(&path, Regular).unwrap(), t.hold());
    end_through(look, |f| {
        drop(hold);
        head_of(f)
    });
    assert_eq!(kept(t), 0, "dropped while the head is read");
}

#[test]
fn only_the_last_of_several_holds_drains() {
    let (_d, _path, t, first) = looked_at(DB);
    let second = t.hold();
    drop(first);
    assert_eq!(kept(t), 1);
    drop(second);
    assert_eq!(kept(t), 0);
}

#[test]
fn two_looks_at_one_file_share_its_descriptor() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a", TEXT);
    let _hold = t.hold();
    let a = t.look(&path, Regular).unwrap();
    let b = t.look(&path, Regular).unwrap();
    assert_eq!(kept(t), 1);
    drop(a);
    assert_eq!(kept(t), 1, "the other look still reads it");
    assert_eq!(read(b), TEXT);
    assert_eq!(kept(t), 0, "plain text closes with its last look");
}

/// The look that ends last read the file before it became a database.
#[test]
fn a_look_that_saw_a_database_outweighs_one_that_did_not() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a", TEXT);
    let _hold = t.hold();
    let a = t.look(&path, Regular).unwrap();
    let b = t.look(&path, Regular).unwrap();
    end_through(a, |f| {
        let before = head_of(f);
        fs::write(&path, DB).unwrap();
        drop(b);
        before
    });
    assert_eq!(kept(t), 1);
}

#[test]
fn a_thousand_looks_leave_one_entry_whatever_the_name() {
    let (d, path, t, _hold) = looked_at(DB);
    let (link, hard, moved) = (d.at("link"), d.at("hard"), d.at("moved"));
    symlink(&path, &link).unwrap();
    fs::hard_link(&path, &hard).unwrap();
    for p in [&path, &link, &hard] {
        for _ in 0..1000 {
            assert_eq!(read(t.look(p, Regular).unwrap()), DB);
        }
        assert_eq!(kept(t), 1, "{}", p.display());
    }
    fs::rename(&path, &moved).unwrap();
    assert_eq!(read(t.look(&moved, Any).unwrap()), DB);
    assert_eq!(kept(t), 1, "renamed");
}

#[test]
fn a_thousand_plain_files_leave_nothing_kept() {
    let (d, t) = (Dir::new(), table());
    let _hold = t.hold();
    for i in 0..1000 {
        let path = d.file(&i.to_string(), format!("select {i}").as_bytes());
        read(t.look(&path, Regular).unwrap());
    }
    assert_eq!(kept(t), 0);
}

#[test]
fn a_short_file_that_is_no_database_closes() {
    for bytes in [b"x".as_slice(), b"SQLit;", b"\0\0\0x", b"a,b\n1,2\n"] {
        let (_d, _path, t, _hold) = looked_at(bytes);
        assert_eq!(kept(t), 0, "{bytes:?}");
    }
}

#[test]
fn a_deleted_file_is_released_by_the_next_look_once_unused() {
    let (d, path, t, _hold) = looked_at(DB);
    let reading = t.look(&path, Regular).unwrap();
    fs::remove_file(&path).unwrap();
    let other = d.file("other", TEXT);
    read(t.look(&other, Regular).unwrap());
    assert_eq!(kept(t), 1, "in use, so not closed");
    drop(reading);
    assert_eq!(kept(t), 1, "it may still be a session's file");
    read(t.look(&other, Regular).unwrap());
    assert_eq!(kept(t), 0);
}

/// Some filesystems say so of every file, live ones included.
#[test]
fn a_file_that_never_had_a_link_count_is_not_taken_for_deleted() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a.db", DB);
    let hold = t.hold();
    let open = |p: &Path, wait| {
        let file = open_file(p, wait);
        fs::remove_file(p).unwrap();
        file
    };
    let sys = Sys {
        open: &open,
        identify: &File::metadata,
    };
    assert_eq!(read(t.look_through(&path, Regular, &sys).unwrap()), DB);
    read(t.look(&d.file("other", TEXT), Regular).unwrap());
    assert_eq!(kept(t), 1);
    drop(hold);
    assert_eq!(kept(t), 0);
}

#[test]
fn only_a_regular_look_skips_the_open_of_an_empty_file() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("new.db", b"");
    let _hold = t.hold();
    let look = t.look(&path, Regular).unwrap();
    assert_eq!(kept(t), 0);
    assert_eq!(read(look), b"");
    assert_eq!(read(t.look(&path, Any).unwrap()), b"");
    assert_eq!(
        kept(t),
        1,
        "opened, and an empty file may become a database"
    );
}

/// The kernel says such a file holds 0 bytes.
#[cfg(target_os = "linux")]
#[test]
fn any_reads_a_proc_file() {
    let t = table();
    let status = read(t.look(Path::new("/proc/self/status"), Any).unwrap());
    assert!(status.starts_with(b"Name:"), "{status:?}");
}

#[test]
fn a_file_emptied_after_the_open_is_kept() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a", TEXT);
    let _hold = t.hold();
    let look = t.look(&path, Regular).unwrap();
    File::options()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    drop(look);
    assert_eq!(kept(t), 1);
}

#[test]
fn a_head_that_cannot_be_read_keeps_the_descriptor() {
    let (d, t) = (Dir::new(), table());
    let look = t.look(&d.file("a", TEXT), Regular).unwrap();
    let _hold = t.hold();
    end_through(look, |_| Err(io::Error::other("no")));
    assert_eq!(kept(t), 1);
}

#[test]
fn the_cap_refuses_a_new_file_and_still_serves_a_kept_one() {
    let (d, t) = (Dir::new(), table());
    let hold = t.hold();
    let db = |i: usize| d.file(&format!("{i}.db"), DB);
    for i in 0..CAP {
        read(t.look(&db(i), Regular).unwrap());
    }
    assert_eq!(kept(t), 64);
    for kind in [Regular, Any] {
        let e = t.look(&db(CAP), kind).map(drop).unwrap_err();
        assert!(too_many_files(&e), "{e:?}");
        assert_eq!(
            e.to_string(),
            "too many database files are in use; close all file connections, then try again"
        );
    }
    symlink(d.at("5.db"), d.at("link")).unwrap();
    assert_eq!(read(t.look(&d.at("link"), Regular).unwrap()), DB);
    assert_eq!(read(t.look(&d.file("empty", b""), Regular).unwrap()), b"");
    fs::remove_file(d.at("7.db")).unwrap();
    assert_eq!(
        read(t.look(&db(CAP), Regular).unwrap()),
        DB,
        "one was freed"
    );
    assert_eq!(kept(t), 64);
    drop(hold);
    assert_eq!(kept(t), 0);
    assert!(!too_many_files(&io::Error::other("else")));
}

#[test]
fn the_slot_is_taken_before_the_open_and_given_back_when_it_fails() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a", TEXT);
    let seen = Cell::new(0);
    let open = |_: &Path, _| {
        seen.set(t.state().reserved);
        Err(io::ErrorKind::PermissionDenied.into())
    };
    let sys = Sys {
        open: &open,
        identify: &File::metadata,
    };
    let e = t.look_through(&path, Regular, &sys).map(drop).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(seen.get(), 1);
    assert_eq!(kept(t), 0);
}

#[test]
fn two_looks_that_raced_to_open_one_file_keep_both_descriptors() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a.db", DB);
    let hold = t.hold();
    let open = |p: &Path, wait| {
        read(t.look(p, Regular).unwrap());
        open_file(p, wait)
    };
    let sys = Sys {
        open: &open,
        identify: &File::metadata,
    };
    assert_eq!(read(t.look_through(&path, Regular, &sys).unwrap()), DB);
    assert_eq!(kept(t), 2);
    assert_eq!(read(t.look(&path, Regular).unwrap()), DB);
    assert_eq!(kept(t), 2, "a later look reuses one");
    drop(hold);
    assert_eq!(kept(t), 0);
}

/// The look that ends last read its descriptor before the file became a database.
#[test]
fn what_one_look_saw_counts_for_every_descriptor_of_the_file() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a", TEXT);
    let _hold = t.hold();
    let second = Cell::new(None);
    let open = |p: &Path, wait| {
        second.set(Some(t.look(p, Regular).unwrap()));
        open_file(p, wait)
    };
    let sys = Sys {
        open: &open,
        identify: &File::metadata,
    };
    let first = t.look_through(&path, Regular, &sys).unwrap();
    assert_eq!(kept(t), 2);
    end_through(first, |f| {
        let before = head_of(f);
        fs::write(&path, DB).unwrap();
        drop(second.take());
        before
    });
    assert_eq!(kept(t), 2, "closing either would drop the locks");
    fs::write(&path, TEXT).unwrap();
    read(t.look(&path, Regular).unwrap());
    assert_eq!(kept(t), 0, "a later look that saw plain text frees both");
}

#[test]
fn a_path_replaced_before_the_open_is_kept_as_the_file_it_opened() {
    let (d, path, t, _hold) = looked_at(DB);
    let late = d.file("late.db", DB);
    let open = |p: &Path, wait| {
        fs::rename(&path, p).unwrap();
        open_file(p, wait)
    };
    let sys = Sys {
        open: &open,
        identify: &File::metadata,
    };
    let opened = fs::metadata(&path).unwrap().ino();
    assert_eq!(read(t.look_through(&late, Regular, &sys).unwrap()), DB);
    let inodes: Vec<_> = (t.state().kept.iter())
        .map(|k| k.id.map(|id| id.ino))
        .collect();
    assert_eq!(
        inodes,
        [Some(opened); 2],
        "a second entry, under its own identity"
    );
}

#[test]
fn a_descriptor_that_cannot_be_identified_is_kept_until_the_last_hold_drops() {
    let (d, t) = (Dir::new(), table());
    let path = d.file("a", TEXT);
    let sys = Sys {
        open: &open_file,
        identify: &|_| Err(io::Error::other("no fstat")),
    };
    let fails = || {
        let e = t.look_through(&path, Regular, &sys).map(drop).unwrap_err();
        assert_eq!(e.to_string(), "no fstat");
    };
    let hold = t.hold();
    fails();
    assert_eq!(kept(t), 1);
    read(t.look(&path, Regular).unwrap());
    assert_eq!(kept(t), 1, "a look neither reuses nor closes it");
    drop(hold);
    assert_eq!(kept(t), 0);
    fails();
    assert_eq!(kept(t), 0, "without a hold it closes at once");
}

#[test]
fn a_directory_answers_with_the_error_of_reading_one() {
    let (d, t) = (Dir::new(), table());
    let today = File::open(d.0.path()).unwrap().read(&mut [0]).unwrap_err();
    let e = t.look(d.0.path(), Regular).map(drop).unwrap_err();
    assert_eq!(e.to_string(), today.to_string());
    let e = t.look(&d.at("gone"), Regular).map(drop).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
}

/// Runs `f` on a thread, so a look that blocks fails the test instead of hanging it.
fn in_time<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(30)).expect("it ended")
}

#[test]
fn regular_refuses_a_fifo_at_once_even_when_it_replaced_a_file() {
    let (d, t) = (Dir::new(), table());
    let (pipe, path) = (d.fifo(), d.file("a", TEXT));
    let _hold = t.hold();
    let at = pipe.clone();
    let e = in_time(move || t.look(&at, Regular).map(drop)).unwrap_err();
    assert_eq!(e.to_string(), "not a regular file");
    let e = in_time(move || {
        let open = |p: &Path, wait| {
            fs::rename(&pipe, p).unwrap();
            open_file(p, wait)
        };
        let sys = Sys {
            open: &open,
            identify: &File::metadata,
        };
        t.look_through(&path, Regular, &sys).map(drop)
    });
    assert_eq!(e.unwrap_err().to_string(), "not a regular file");
    assert_eq!(kept(t), 0);
}

#[test]
fn any_streams_a_fifo_even_when_it_replaced_a_file() {
    let t = table();
    let _hold = t.hold();
    for replaced in [false, true] {
        let d = Dir::new();
        let (pipe, path) = (d.fifo(), d.file("a", TEXT));
        let target = if replaced { path } else { pipe.clone() };
        let looked = target.clone();
        let (waits, waiting) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            // The writer comes once the look waits for it, so the pipe is at the path by then,
            // and writes in two parts, which a non-blocking look loses.
            waiting.recv().unwrap();
            let mut w = File::options().write(true).open(target).unwrap();
            w.write_all(b"one ").unwrap();
            std::thread::sleep(Duration::from_millis(100));
            w.write_all(b"two").unwrap();
        });
        let got = in_time(move || {
            let open = |p: &Path, wait| {
                if replaced && !wait {
                    fs::rename(&pipe, p).unwrap();
                }
                if wait {
                    waits.send(()).unwrap();
                }
                open_file(p, wait)
            };
            let sys = Sys {
                open: &open,
                identify: &File::metadata,
            };
            read(t.look_through(&looked, Any, &sys).unwrap())
        });
        assert_eq!(got, b"one two", "replaced: {replaced}");
        writer.join().unwrap();
        assert_eq!(kept(t), 0, "a pipe never enters the table");
    }
}

/// A regular file put where the pipe was is kept like any other.
#[test]
fn any_keeps_a_file_that_replaced_a_fifo() {
    let (d, t) = (Dir::new(), table());
    let (pipe, db) = (d.fifo(), d.file("a.db", DB));
    let _hold = t.hold();
    let open = |p: &Path, wait| {
        fs::rename(&db, p).unwrap();
        open_file(p, wait)
    };
    let sys = Sys {
        open: &open,
        identify: &File::metadata,
    };
    assert_eq!(read(t.look_through(&pipe, Any, &sys).unwrap()), DB);
    assert_eq!(kept(t), 1);
}

#[test]
fn every_head_a_database_may_have_is_kept() {
    let shm = 3_007_000_u32.to_ne_bytes();
    #[cfg(target_endian = "little")]
    assert_eq!(shm[..3], [0x18, 0xE2, 0x2D]);
    let mut spilled_byte = [0; 16];
    spilled_byte[0] = b'S';
    let mut shm_page = [7; 16];
    shm_page[..4].copy_from_slice(&shm);
    let heads: [&[u8]; 14] = [
        b"",
        b"\0",
        &[0; 16],
        b"S",
        b"S\0\0",
        &spilled_byte,
        b"SQ",
        b"SQLite format 3",
        b"SQLite format 3\0",
        b"checksumDUCK",
        b"\0\0\0\0\0\0\0\0DUCK\x40\0\0\0",
        &shm[..1],
        &shm[..3],
        &shm_page,
    ];
    for head in heads {
        assert!(may_be_database(head), "{head:?}");
    }
    assert!(may_be_database(&shm), "a whole -shm magic");
}

#[test]
fn a_head_no_database_has_is_not_kept() {
    let heads: [&[u8]; 11] = [
        b"select 1",
        b"SELECT 1",
        b"S;",
        b"S\0\0x",
        b"SQLite format 4\0",
        b"id,name\n1,Ada\n",
        b"\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0x",
        b"checksumDUC",
        b"DUCK",
        b"\x18\xE2\x2Dx",
        b"{}",
    ];
    for head in heads {
        assert!(!may_be_database(head), "{head:?}");
    }
}

/// The app reads a look on background threads.
#[test]
fn a_look_and_a_hold_cross_threads() {
    fn crosses<T: Send>() {}
    crosses::<PublicLook>();
    crosses::<EngineHold>();
}
