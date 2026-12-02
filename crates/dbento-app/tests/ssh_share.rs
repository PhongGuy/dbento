//! The app's sessions of one connection ride one SSH connection, and Test connection never does.
use std::time::{Duration, Instant};

use crate::host_key_prompt::{run, runtime, tunnelled, tunnelled_spec};
use crate::support::{self, click_id, here, label_of, next_event, present, wait_real};
use dbento_app::catalog::{CatalogQuery, spawn_catalog};
use dbento_app::connection_dialog::Field;
use dbento_app::link::LinkState;
use dbento_app::runner::{Command, Event, spawn_on};
use dbento_testkit::SshNet;
use gpui_kit::{AppContext as _, TestAppContext};

/// Waits up to 10 s for sshd to hold exactly `want` SSH connections.
async fn settles_at(net: &SshNet, want: usize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let n = net.ssh_sessions().await;
        if n == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: sshd holds {n}, want {want}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tab_and_its_catalog_ride_one_ssh_connection_until_both_close() {
    let f = dbento_testkit::ssh_net().await;
    let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let spec = tunnelled_spec(&f, dir.path(), files.path());
    let runner = spawn_on(&here(), spec.clone());
    let events = runner.events();
    runner.send(Command::Connect);
    assert!(
        matches!(next_event(&events).await, Event::Connected { .. }),
        "the tab's session connected"
    );
    let catalog = spawn_catalog(&here(), spec);
    let replies = catalog.replies();
    catalog.load(1, CatalogQuery::Schemas);
    let reply = tokio::time::timeout(Duration::from_secs(20), replies.recv())
        .await
        .expect("a catalog reply within 20 s")
        .expect("the catalog runner is alive");
    assert!(
        reply.result.is_ok(),
        "the catalog loaded: {:?}",
        reply.result.err()
    );
    assert_eq!(
        f.ssh_sessions().await,
        1,
        "the tab and the catalog share one SSH connection"
    );
    runner.send(Command::Close);
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while events.recv().await.is_ok() {}
    })
    .await;
    assert!(ended.is_ok(), "the runner ended");
    catalog.close().wait().await;
    settles_at(&f, 0, "the shared link closed with the last session").await;
}

#[gpui_kit::test]
fn test_connection_checks_a_typed_ssh_password_while_the_connection_is_open(
    cx: &mut TestAppContext,
) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let f = rt.block_on(dbento_testkit::ssh_net());
    let seed = format!("[127.0.0.1]:{} {}\n", f.ssh_port(), f.host_key());
    let r = run(cx, &f, &tunnelled(&f, "tun", f.db_host()), &seed);
    r.open(cx, "tun");
    wait_real(cx, "the tab connected", |cx| {
        r.tabs(cx)
            .iter()
            .any(|(_, link, _)| *link == LinkState::Connected)
    });
    support::gear(cx, r.win, "tun");
    wait_real(cx, "the dialog", |cx| present(cx, r.win, "conn-name"));
    let form = r
        .shell
        .read_with(cx, |s, _| s.connection_form().cloned().unwrap());
    let input = form.read_with(cx, |f, _| f.input(Field::SshPassword).clone());
    cx.update_window(r.win, |_, w, cx| {
        input.update(cx, |s, cx| s.set_value("x".to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    click_id(cx, r.win, "conn-test");
    wait_real(cx, "the test result", |cx| {
        label_of(cx, r.win, "conn-test-result")
            .is_some_and(|l| l == "Connected" || l.starts_with("Failed: "))
    });
    let result = label_of(cx, r.win, "conn-test-result").unwrap_or_default();
    // Riding the tab's signed-in link would report Connected without checking the typed password.
    assert!(
        result.starts_with("Failed: "),
        "Test checked the typed login: {result}"
    );
}
