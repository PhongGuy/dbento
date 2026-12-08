//! Server-wide grants and settings, each in its own container.
use std::path::{Path, PathBuf};

use crate::support::ai_my::{AiMy, ai_options, current_role};
use dbento_core::{AiAccessError as E, ConnectError, Secret, SessionOptions, Workspace, connect};
use dbento_testkit::{MyFlavor, my_throwaway};

#[tokio::test(flavor = "multi_thread")]
async fn a_mariadb_public_grant_fails() {
    let fx = AiMy::on(my_throwaway(MyFlavor::Mariadb).await).await;
    fx.admin("GRANT SELECT ON {db}.t TO PUBLIC").await;
    let err = fx.check(&["t.email"]).await.unwrap_err();
    assert!(
        matches!(&err, E::HandlerRead { role, .. } if *role == fx.current_user()),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_mandatory_role_fails() {
    let fx = AiMy::on(my_throwaway(MyFlavor::Mysql).await).await;
    let r = fx.db.role("must").await;
    fx.admin(&format!(
        "GRANT SELECT ON {{db}}.t TO {r}; SET GLOBAL mandatory_roles = '{r}'"
    ))
    .await;
    assert!(matches!(
        fx.check(&["t.email"]).await,
        Err(E::ColumnPrivilege { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn roles_activated_on_login_stay_active_after_the_check() {
    let fx = AiMy::on(my_throwaway(MyFlavor::Mysql).await).await;
    let (a, b) = (fx.db.role("ra").await, fx.db.role("rb").await);
    fx.admin(&format!("CREATE TABLE {{db}}.u(x INT); GRANT SELECT ON {{db}}.u TO {a}; GRANT SELECT ON {{db}}.u TO {b}; GRANT {a}, {b} TO {{ai}}; SET GLOBAL activate_all_roles_on_login = ON")).await;
    let ws = fx.workspace(fx.db.user(), &["t.email"]);
    let conn = ws.declared("my").unwrap();
    let plain = fx.workspace(&fx.login, &[]);
    let mut before = connect(
        &plain,
        plain.declared("my").unwrap(),
        Some(fx.secret()),
        SessionOptions::default(),
    )
    .await
    .unwrap();
    let want = current_role(&mut before).await;
    before.close().await.unwrap();
    assert!(want.as_deref().is_some_and(|r| r.contains(',')), "{want:?}");
    let mut s = connect(
        &ws,
        conn,
        Some(fx.main_secret()),
        ai_options(Some(fx.secret())),
    )
    .await
    .unwrap();
    assert_eq!(current_role(&mut s).await, want);
    s.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn partial_revoke_lines_classify_and_the_global_grant_still_fails() {
    let fx = AiMy::on(my_throwaway(MyFlavor::Mysql).await).await;
    fx.admin("SET GLOBAL partial_revokes = ON; GRANT SELECT ON *.* TO {ai}; REVOKE SELECT ON mysql.* FROM {ai}").await;
    let err = fx.check(&["t.email"]).await.unwrap_err();
    assert!(
        matches!(&err, E::ServerPrivilege { privilege, .. } if privilege == "SELECT"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_anonymous_account_match_is_refused() {
    let fx = AiMy::on(my_throwaway(MyFlavor::Mysql).await).await;
    fx.admin("CREATE USER ''@'%' IDENTIFIED BY 'anon'").await;
    // `ai.user` names an account that does not exist, so the server matches the anonymous one.
    let text = format!(
        "dbento = 1\n[connections.my]\nengine = \"mysql\"\nhost = \"{}\"\nport = {}\nuser = \"nobody_here\"\n[connections.my.ai]\nuser = \"nobody_here\"\nhidden = ['{}.t.email']\n",
        fx.db.host(),
        fx.db.port(),
        fx.db.database()
    );
    let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap();
    let conn = ws.declared("my").unwrap();
    let err = connect(
        &ws,
        conn,
        Some(Secret::new("x")),
        ai_options(Some(Secret::new("anon"))),
    )
    .await
    .err()
    .expect("refused");
    assert!(
        matches!(
            &err,
            ConnectError::AiAccess {
                error: E::CheckFailed { .. }
            }
        ),
        "{err}"
    );
}
