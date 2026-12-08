//! verify_ai_access on MySQL and MariaDB: the login, the rules and the role states.
use crate::support::ai_my::{AiMy, cell, current_role, refused};
use dbento_core::{SessionOptions, connect};
use dbento_testkit::MyFlavor;

const BOTH: [MyFlavor; 2] = [MyFlavor::Mysql, MyFlavor::Mariadb];

#[tokio::test(flavor = "multi_thread")]
async fn the_fixture_login_reads_only_what_its_flavor_grants() {
    for flavor in BOTH {
        let fx = AiMy::new(flavor).await;
        let ws = fx.workspace(&fx.login, &[]);
        let mut s = connect(
            &ws,
            ws.declared("my").unwrap(),
            Some(fx.secret()),
            SessionOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            cell(&mut s, "SELECT CURRENT_USER()").await,
            Some(fx.current_user()),
            "{flavor:?}"
        );
        assert!(
            refused(&mut s, "SELECT email FROM t")
                .await
                .contains("denied"),
            "{flavor:?}"
        );
        if flavor == MyFlavor::Mysql {
            assert_eq!(
                cell(&mut s, "SELECT name FROM t").await.as_deref(),
                Some("n1")
            );
        }
        assert_eq!(
            current_role(&mut s).await,
            if flavor == MyFlavor::Mysql {
                Some("NONE".to_owned())
            } else {
                None
            }
        );
        s.close().await.unwrap();
    }
}
