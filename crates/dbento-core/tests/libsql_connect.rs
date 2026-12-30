//! Connecting to sqld: the token's scope and the config set the level; bad tokens are refused.
#![cfg(feature = "libsql")]
use crate::support::lq;
use dbento_core::{ConnectError, Engine, ReadOnlyEnforcement, SessionOptions};
use serde_json::json;

#[tokio::test]
async fn the_token_scope_and_the_config_set_the_read_only_level() {
    let fx = lq("").await;
    let level = |name: &'static str, claims: serde_json::Value, force: bool| {
        let fx = &fx;
        async move {
            let mut o = SessionOptions::default();
            o.force_read_only = force;
            let s = fx.session(name, claims, o).await;
            assert_eq!(s.engine(), Engine::Libsql);
            let level = s.read_only_enforcement();
            s.close().await.unwrap();
            level
        }
    };
    assert_eq!(
        level("rw", json!({}), false).await,
        None,
        "a read-write token, a read-write config"
    );
    assert_eq!(
        level("ro", json!({}), false).await,
        Some(ReadOnlyEnforcement::BestEffort),
        "config"
    );
    assert_eq!(
        level("rw", json!({}), true).await,
        Some(ReadOnlyEnforcement::BestEffort),
        "forced"
    );
    assert_eq!(
        level("rw", json!({"a": "ro"}), false).await,
        Some(ReadOnlyEnforcement::Database),
        "token"
    );
    assert_eq!(
        level("ro", json!({"a": "ro"}), false).await,
        Some(ReadOnlyEnforcement::Database),
        "both"
    );
}

#[tokio::test]
async fn a_forged_or_expired_token_is_refused_without_echoing_it() {
    let fx = lq("").await;
    let good = fx.server.mint(&json!({}));
    let other = fx.server.mint(&json!({"a": "ro"}));
    let (g, o): (Vec<&str>, Vec<&str>) = (good.split('.').collect(), other.split('.').collect());
    let forged = format!("{}.{}.{}", g[0], g[1], o[2]);
    let expired = fx.server.mint(&json!({"exp": 1}));
    for (token, word) in [(forged, "invalid"), (expired, "expired")] {
        let conn = fx.ws.declared("rw").unwrap();
        let got = dbento_core::connect(
            &fx.ws,
            conn,
            Some(dbento_core::Secret::new(token.clone())),
            SessionOptions::default(),
        )
        .await;
        match got {
            Err(ConnectError::Open { message, .. }) => {
                assert!(
                    message.contains(word) && !message.contains(&token),
                    "{message}"
                );
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("a session opened with a {word} token"),
        }
    }
}
