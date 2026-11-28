//! Its own test binary: a child copy of it holds testkit containers, one of them already removed
//! behind the testkit's back, and the parent checks that a SIGTERM still kills the child by that
//! signal and leaves no container labelled with the child's pid.
#![cfg(unix)]
#![warn(clippy::wildcard_enum_match_arm)]
// Test helpers may panic on a broken fixture too; clippy's in-tests exemption covers only
// #[test] functions, not the helpers they call.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use dbento_testkit::pg_container;
use testcontainers_modules::testcontainers::bollard::query_parameters::{
    ListContainersOptions, RemoveContainerOptions,
};
use testcontainers_modules::testcontainers::bollard::{API_DEFAULT_VERSION, Docker};

/// Set in the child's environment; the same test then plays the child instead of the parent.
const CHILD: &str = "DBENTO_TESTKIT_INTERRUPT_CHILD";
const TEST: &str = "a_sigterm_removes_the_containers_and_then_kills_the_process";

/// How long the child gets to start its two containers, image pull included.
const ARM_TIMEOUT: Duration = Duration::from_secs(300);

/// How long the child may take to die once signalled.
const DEATH_TIMEOUT: Duration = Duration::from_secs(20);

fn engine() -> Docker {
    let host = std::env::var("DOCKER_HOST").expect("the interrupt test needs DOCKER_HOST");
    Docker::connect_with_unix(&host, 120, API_DEFAULT_VERSION).expect("container engine")
}

/// Ids of every container, running or not, labelled with `pid`.
async fn containers_of(docker: &Docker, pid: u32) -> Vec<String> {
    let options = ListContainersOptions {
        all: true,
        filters: Some(HashMap::from([(
            "label".to_owned(),
            vec![format!("dbento.pid={pid}")],
        )])),
        ..Default::default()
    };
    docker
        .list_containers(Some(options))
        .await
        .expect("list containers")
        .into_iter()
        .filter_map(|c| c.id)
        .collect()
}

async fn force_remove(docker: &Docker, id: &str) {
    let options = RemoveContainerOptions {
        force: true,
        v: true,
        ..Default::default()
    };
    docker
        .remove_container(id, Some(options))
        .await
        .expect("remove container");
}

/// The child: a container the testkit still believes it owns is gone, so a cleanup that insists
/// on each removal fails on it; a second live container must still go.
async fn child() {
    let pid = std::process::id();
    let docker = engine();
    let first = pg_container().await;
    let ids = containers_of(&docker, pid).await;
    let [id] = ids.as_slice() else {
        panic!("expected one container of pid {pid}, found {ids:?}")
    };
    println!("READY {pid} {id}");
    force_remove(&docker, id).await;
    let second = pg_container().await;
    println!("ARMED");
    tokio::time::sleep(Duration::from_secs(120)).await;
    drop((first, second));
}

#[tokio::test]
async fn a_sigterm_removes_the_containers_and_then_kills_the_process() {
    if std::env::var_os(CHILD).is_some() {
        child().await;
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(CHILD, "1")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the child");
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let (lines, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            println!("child: {line}");
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + ARM_TIMEOUT;
    let armed = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) if line == "ARMED" => break true,
            Ok(_) => {}
            Err(_) => break false,
        }
    };

    // Only ever the pid this test spawned is signalled.
    let sent = armed
        && Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success());
    let deadline = Instant::now() + DEATH_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if status.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }

    // Whatever the child left is removed before asserting, so a failure leaks nothing.
    let docker = engine();
    let left = containers_of(&docker, pid).await;
    for id in &left {
        force_remove(&docker, id).await;
    }
    assert!(armed, "the child never reported ARMED");
    assert!(sent, "kill -TERM {pid} failed");
    let status =
        status.unwrap_or_else(|| panic!("the child outlived SIGTERM by {DEATH_TIMEOUT:?}"));
    assert_eq!(
        status.signal(),
        Some(15),
        "the child did not die by SIGTERM: {status}"
    );
    assert!(left.is_empty(), "containers of pid {pid} remain: {left:?}");
}
