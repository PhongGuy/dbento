//! The request gate a Redis export forces on a writable session.
use crate::session::ReadOnlyMode;
use crate::{ExecuteError, Limits, ParamValues, Secret, SessionOptions, Workspace, connect};
use dbento_testkit::{RdUser, redis_db};

#[tokio::test]
async fn a_gated_redis_script_on_a_writable_session_refuses_before_sending() {
    let db = redis_db().await;
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n{}",
        db.connection_toml("w", RdUser::Writer, "")
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let secret = db.password(RdUser::Writer).map(Secret::new);
    let mut s = connect(
        &ws,
        ws.declared("w").unwrap(),
        secret,
        SessionOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(s.read_only_enforcement(), None);
    let mode = s.begin_read_only().await.unwrap();
    assert!(matches!(mode, ReadOnlyMode::Gated), "{mode:?}");
    // A write, a command Dbento cannot classify, and reads that change the session's state.
    for line in [
        "SET gated:k v",
        "NOSUCHCOMMAND gated:k",
        "SELECT 1",
        "WATCH gated:k",
        "CLIENT SETNAME gated",
    ] {
        let mut script = s.read_only_script(line, &mode, &ParamValues::default());
        let pending = script.next().await.unwrap().unwrap();
        match pending.execute(Limits::default()).await {
            Err(ExecuteError::ReadOnlyViolation { .. }) => {}
            Err(other) => panic!("{line}: {other}"),
            Ok(_) => panic!("{line} ran"),
        }
    }
    assert_eq!(db.cmd(&["EXISTS", "gated:k"]).await, ::redis::Value::Int(0));
    s.end_read_only(mode).await.unwrap();
    let mut script = s.script("SET gated:k v");
    let pending = script.next().await.unwrap().unwrap();
    let mut stream = pending.execute(Limits::default()).await.unwrap();
    while stream.next_batch().await.unwrap().is_some() {}
    drop(script);
    assert_eq!(db.cmd(&["EXISTS", "gated:k"]).await, ::redis::Value::Int(1));
}
