//! The direct AWS client ignores HTTPS_PROXY and friends, so a connection without a proxy
//! table never goes through one by accident. Its own binary: it sets process environment.
use dbento_core::{Secret, SessionOptions, Workspace, connect};
use dbento_testkit::ConnectProxy;

#[test]
fn the_proxy_environment_variables_are_not_followed() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let proxy = ConnectProxy::start(None, &[]).await;
        let url = format!("http://127.0.0.1:{}", proxy.port());
        for var in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            // SAFETY: this binary runs one test, and nothing else reads the environment yet.
            unsafe { std::env::set_var(var, &url) };
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.dy]\nengine = \"dynamodb\"\nregion = \"eu-west-1\"\nendpoint = \"https://dynamodb-probe.invalid\"\naccess_key_id = \"AKIDDBENTOTEST\"\n",
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let conn = ws.declared("dy").unwrap();
        let r = connect(&ws, conn, Some(Secret::new("x")), SessionOptions::default()).await;
        assert!(r.is_err(), "the .invalid endpoint cannot answer");
        assert!(
            proxy.targets().is_empty(),
            "the client followed the env proxy: {:?}",
            proxy.targets()
        );
    });
}
