//! The S3 engine as the workspace and dialect layers see it, before any server.
use dbento_core::{
    ConnectionSpec, Edit, Engine, ExplainError, ExplainMode, FormatOptions, OpenError,
    QueryLanguage, ReadOnlyEnforcement, SecretSource, Workspace, default_schema, explain_request,
    explain_text, format_sql, line_comment_starts, plan_edit, quote_ident, quote_literal,
    read_only_residual, single_source, statement_count, statement_ranges,
};

fn ws_with(toml: &str) -> (tempfile::TempDir, Result<Workspace, OpenError>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path());
    (dir, ws)
}

fn open(toml: &str) -> (tempfile::TempDir, Workspace) {
    let (d, ws) = ws_with(toml);
    (d, ws.unwrap())
}

fn invalid(toml: &str) -> String {
    match ws_with(toml).1 {
        Err(OpenError::Invalid { message, .. }) => message,
        other => panic!("{:?}", other.err()),
    }
}

const HEAD: &str = "dbento = 1\n[connections.assets]\nengine = \"s3\"\n";
const S3: &str = "dbento = 1\n[connections.assets]\nengine = \"s3\"\nregion = \"auto\"\n\
                  endpoint = \"http://127.0.0.1:5000\"\naccess_key_id = \"AKIDTEST\"\n\
                  secret = \"keychain\"\nread_only = true\n";

#[test]
fn an_s3_entry_opens_with_its_keys() {
    let (_d, ws) = open(S3);
    let c = ws.declared("assets").unwrap();
    assert_eq!((c.engine(), c.engine().name()), (Engine::S3, "s3"));
    assert_eq!(
        (c.region(), c.endpoint(), c.access_key_id()),
        (
            Some("auto"),
            Some("http://127.0.0.1:5000"),
            Some("AKIDTEST")
        )
    );
    assert!(c.read_only() && !c.consistent_read());
    assert_eq!(c.secret_source(), &SecretSource::Keychain);
    assert_eq!(
        (c.host(), c.port(), c.database(), c.user(), c.tls()),
        (None, None, None, None, None)
    );
    assert_eq!(c.display_target(), "auto at http://127.0.0.1:5000");
    assert_eq!(default_schema(Engine::S3, c), None);
    assert_eq!(c.read_only_enforcement(), ReadOnlyEnforcement::BestEffort);
}

#[test]
fn a_bare_entry_takes_everything_from_the_environment() {
    let (_d, ws) = open(HEAD);
    let c = ws.declared("assets").unwrap();
    assert_eq!(
        (c.region(), c.endpoint(), c.access_key_id()),
        (None, None, None)
    );
    assert_eq!(c.secret_source(), &SecretSource::None);
    assert_eq!(c.display_target(), "(region from environment)");
}

#[test]
fn an_access_key_takes_its_secret_from_the_keychain_or_a_variable_but_never_none() {
    let key = format!("{HEAD}access_key_id = \"AKIDTEST\"\n");
    let (_d, ws) = open(&format!(
        "{key}secret = {{ env = \"DBENTO_SECRET_ASSETS_SECRET\" }}\n"
    ));
    assert_eq!(
        ws.declared("assets").unwrap().secret_source(),
        &SecretSource::Env("DBENTO_SECRET_ASSETS_SECRET".into())
    );
    let m = invalid(&format!("{key}secret = \"none\"\n"));
    assert!(
        m.contains("not valid for s3") && m.contains("unsigned"),
        "{m}"
    );
    let m = invalid(&format!("{HEAD}secret = \"keychain\"\n"));
    assert!(m.contains("`secret` needs `access_key_id`"), "{m}");
}

#[test]
fn keys_of_other_engines_are_refused_with_a_reason() {
    for (line, want) in [
        ("host = \"h\"", "`host` is not valid for s3; use `endpoint`"),
        ("port = 9000", "`port` is not valid for s3; use `endpoint`"),
        ("database = \"d\"", "`database` is not valid for s3"),
        (
            "user = \"u\"",
            "`user` is not valid for s3; use `access_key_id`",
        ),
        ("path = \"x\"", "`path` is not valid for s3"),
        ("settings = { a = \"b\" }", "`settings` is not valid for s3"),
        ("tls = \"verify\"", "`tls` is not valid for s3"),
        ("tls_ca = \"ca.pem\"", "`tls_ca` is not valid for s3"),
        ("tls_cert = \"c.pem\"", "`tls_cert` is not valid for s3"),
        ("tls_key = \"k.pem\"", "`tls_key` is not valid for s3"),
        (
            "consistent_read = true",
            "`consistent_read` is a dynamodb key, not valid for s3",
        ),
        (
            "databases = \"all\"",
            "`databases` is a postgres and mssql key, not valid for s3",
        ),
        ("uri = \"x\"", "`uri` is a mongodb key, not valid for s3"),
        (
            "namespace = \"a\"",
            "`namespace` is a surrealdb key, not valid for s3",
        ),
        (
            "read_only_user = \"r\"",
            "`read_only_user` is a mssql key, not valid for s3",
        ),
    ] {
        let m = invalid(&format!("{HEAD}{line}\n"));
        assert!(m.contains(want), "{line}: {m}");
    }
    let m = invalid("dbento = 1\n[connections.x]\nengine = \"oracle\"\n");
    assert_eq!(
        m,
        "unknown engine `oracle`; use postgres, mysql, mssql, sqlite, duckdb, mongodb, surrealdb, redis, dynamodb, s3 or libsql"
    );
}

#[test]
fn an_ssh_tunnel_is_refused() {
    // An unknown field before the SSH work merges, its per-engine refusal after.
    let text = format!("{HEAD}\n[connections.assets.ssh]\nhost = \"bastion\"\n");
    match ws_with(&text).1 {
        Err(e) => assert!(e.to_string().contains("ssh"), "{e}"),
        Ok(_) => panic!("an s3 connection took an ssh tunnel"),
    }
}

#[test]
fn the_shared_aws_keys_are_refused_on_engines_without_them() {
    for base in [
        "engine = \"sqlite\"\npath = \"a.db\"\n",
        "engine = \"redis\"\n",
        "engine = \"mongodb\"\nuri = \"mongodb://localhost/x\"\n",
        "engine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n",
    ] {
        for line in [
            "region = \"auto\"",
            "endpoint = \"https://h\"",
            "access_key_id = \"A\"",
        ] {
            let m = invalid(&format!("dbento = 1\n[connections.c]\n{base}{line}\n"));
            assert!(
                m.contains("is a dynamodb and s3 key, not valid for"),
                "{base}{line}: {m}"
            );
        }
    }
}

#[test]
fn a_changed_region_endpoint_or_key_is_a_different_session() {
    let (_a, a) = open(S3);
    let a = a.declared("assets").unwrap();
    for (from, to) in [
        ("\"auto\"", "\"eu-west-1\""),
        ("127.0.0.1:5000", "127.0.0.1:5001"),
        ("AKIDTEST", "AKIDOTHER"),
        ("engine = \"s3\"", "engine = \"dynamodb\""),
    ] {
        let (_b, b) = open(&S3.replace(from, to));
        assert!(!a.same_session(b.declared("assets").unwrap()), "{from}");
    }
}

#[test]
fn a_region_or_access_key_must_not_be_blank_and_an_endpoint_follows_the_aws_rule() {
    for blank in ["", "  "] {
        let m = invalid(&format!("{HEAD}region = \"{blank}\"\n"));
        assert!(m.contains("`region` must not be empty"), "{m}");
        let m = invalid(&format!("{HEAD}access_key_id = \"{blank}\"\n"));
        assert!(m.contains("`access_key_id` must not be empty"), "{m}");
    }
    for ok in [
        "https://acct.r2.cloudflarestorage.com",
        "http://127.0.0.1:9000",
    ] {
        let (_d, ws) = open(&format!("{HEAD}endpoint = \"{ok}\"\n"));
        assert_eq!(ws.declared("assets").unwrap().endpoint(), Some(ok));
    }
    let m = invalid(&format!(
        "{HEAD}endpoint = \"http://minio.internal:9000\"\n"
    ));
    assert!(m.contains("use https"), "{m}");
    match ws_with(&format!("{HEAD}endpoint = \"https://u:hunter2@h\"\n")).1 {
        Err(OpenError::Secret { key, message, .. }) => {
            assert_eq!(key, "endpoint");
            assert!(!message.contains("hunter2"), "{message}");
        }
        other => panic!("{:?}", other.err()),
    }
}

#[test]
fn statement_ranges_are_the_s3_commands() {
    let text = "# list\nls 's3://b/a;b'\ncat 's3://b/k'";
    assert_eq!(statement_ranges(Engine::S3, text), [7..22, 23..text.len()]);
    assert_eq!(statement_count(Engine::S3, text), 2);
}

#[test]
fn capabilities_and_the_sql_helpers_fit_s3_commands() {
    let s = Engine::S3.capabilities();
    assert!(s.password, "{s:?}");
    assert!(s.object_browser, "{s:?}");
    assert!(
        !s.schemas
            && !s.tls
            && !s.server_cancel
            && !s.file
            && !s.edit_rows
            && !s.explain
            && !s.table_definition
            && !s.key_browser,
        "{s:?}"
    );
    assert_eq!(s.language, QueryLanguage::S3Cmd);
    let key = "s3://b/it's";
    assert_eq!(quote_ident(Engine::S3, key), "'s3://b/it''s'");
    assert_eq!(quote_literal(Engine::S3, key), "'s3://b/it''s'");
    let q = "ls  's3://b/'  # c";
    assert_eq!(format_sql(Engine::S3, q, &FormatOptions::default()), q);
    assert_eq!(line_comment_starts(Engine::S3, q), None);
    assert_eq!(single_source(Engine::S3, q, None), None);
    let unsupported = Some(ExplainError::UnsupportedEngine);
    assert_eq!(
        explain_request(Engine::S3, q, ExplainMode::Plan).err(),
        unsupported
    );
    assert_eq!(explain_text(Engine::S3, q).err(), unsupported);
}

#[test]
fn the_residual_names_the_reader_iam_actions() {
    let r = read_only_residual(Engine::S3).unwrap();
    for want in [
        "IAM",
        "s3:ListAllMyBuckets",
        "s3:ListBucket",
        "s3:GetObject",
    ] {
        assert!(r.contains(want), "{want}: {r}");
    }
}

#[cfg(not(feature = "s3"))]
#[tokio::test]
async fn connect_refuses_s3_in_a_build_without_it() {
    use dbento_core::{ConnectError, SessionOptions, connect};
    let (_d, ws) = open(S3);
    match connect(
        &ws,
        ws.declared("assets").unwrap(),
        Some(dbento_core::Secret::new("s")),
        SessionOptions::default(),
    )
    .await
    {
        Err(ConnectError::Unsupported { reason }) => assert!(reason.contains("S3"), "{reason}"),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("an S3 session opened"),
    }
}

#[test]
fn an_s3_entry_round_trips_through_a_save() {
    let (_dir, ws) = open("dbento = 1\n");
    let mut spec = ConnectionSpec::new(Engine::S3);
    spec.region = Some("auto".into());
    spec.endpoint = Some("https://acct.r2.cloudflarestorage.com".into());
    spec.access_key_id = Some("AKIDTEST".into());
    spec.secret = Some(SecretSource::Env("DBENTO_SECRET_ASSETS_SECRET".into()));
    spec.read_only = Some(true);
    let edit = Edit::PutConnection {
        previous: None,
        name: "assets".into(),
        spec: spec.clone(),
    };
    let text = plan_edit(&ws, &edit).unwrap().new_text().to_owned();
    assert!(text.contains("engine = \"s3\""), "{text}");
    assert_eq!(open(&text).1.connection_spec("assets"), Some(spec));
}

#[test]
fn virtual_hosted_needs_an_endpoint_and_defaults_to_path_style() {
    let (_d, ws) = open(S3);
    assert!(!ws.declared("assets").unwrap().virtual_hosted());
    let (_d, ws) = open(&format!("{S3}virtual_hosted = true\n"));
    assert!(ws.declared("assets").unwrap().virtual_hosted());
    for value in ["true", "false"] {
        let m = invalid(&format!("{HEAD}virtual_hosted = {value}\n"));
        assert!(
            m.contains("`virtual_hosted` needs `endpoint`"),
            "{value}: {m}"
        );
    }
}

#[test]
fn buckets_are_a_non_empty_list_of_plain_distinct_names() {
    let (_d, ws) = open(&format!("{HEAD}buckets = [\"logs\", \"media.v2\"]\n"));
    let listed = ws
        .declared("assets")
        .unwrap()
        .buckets()
        .map(<[String]>::to_vec);
    assert_eq!(listed, Some(vec!["logs".to_owned(), "media.v2".to_owned()]));
    let (_d, ws) = open(HEAD);
    assert_eq!(ws.declared("assets").unwrap().buckets(), None);
    let m = invalid(&format!("{HEAD}buckets = []\n"));
    assert!(m.contains("must list at least one bucket"), "{m}");
    for bad in ["", "a b", "a,b", "a/b", "tab\tx"] {
        let m = invalid(&format!("{HEAD}buckets = [\"{bad}\"]\n").replace('\t', "\\t"));
        assert!(m.contains("must not be empty or hold"), "{bad:?}: {m}");
    }
    let m = invalid(&format!("{HEAD}buckets = [\"logs\", \"logs\"]\n"));
    assert!(m.contains("lists `logs` twice"), "{m}");
}

#[test]
fn the_s3_keys_are_refused_on_every_other_engine() {
    for base in [
        "engine = \"sqlite\"\npath = \"a.db\"\n",
        "engine = \"redis\"\n",
        "engine = \"dynamodb\"\nendpoint = \"http://127.0.0.1:5000\"\n",
        "engine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n",
    ] {
        for (line, key) in [
            ("virtual_hosted = true", "virtual_hosted"),
            ("buckets = [\"logs\"]", "buckets"),
        ] {
            let m = invalid(&format!("dbento = 1\n[connections.c]\n{base}{line}\n"));
            assert!(
                m.contains(&format!("`{key}` is an s3 key, not valid for")),
                "{base}{line}: {m}"
            );
        }
    }
}

#[test]
fn every_s3_key_round_trips_through_a_save_and_an_unticked_box_drops_the_key() {
    let (_dir, ws) = open("dbento = 1\n");
    let mut spec = ConnectionSpec::new(Engine::S3);
    spec.endpoint = Some("http://127.0.0.1:9000".into());
    spec.virtual_hosted = Some(true);
    spec.buckets = Some(vec!["logs".into(), "media".into()]);
    let put = |spec: &ConnectionSpec, previous: Option<&str>| Edit::PutConnection {
        previous: previous.map(str::to_owned),
        name: "assets".into(),
        spec: spec.clone(),
    };
    let text = plan_edit(&ws, &put(&spec, None))
        .unwrap()
        .new_text()
        .to_owned();
    assert!(text.contains("virtual_hosted = true"), "{text}");
    assert!(text.contains("buckets = [\"logs\", \"media\"]"), "{text}");
    let (_d2, saved) = open(&text);
    assert_eq!(saved.connection_spec("assets"), Some(spec.clone()));
    spec.virtual_hosted = None;
    spec.buckets = None;
    let cleared = plan_edit(&saved, &put(&spec, Some("assets")))
        .unwrap()
        .new_text()
        .to_owned();
    assert!(
        !cleared.contains("virtual_hosted") && !cleared.contains("buckets"),
        "{cleared}"
    );
}

#[test]
fn an_s3_entry_takes_a_profile_but_not_beside_an_access_key() {
    let (_d, ws) = open(&format!("{HEAD}region = \"auto\"\nprofile = \"r2\"\n"));
    let c = ws.declared("assets").unwrap();
    assert_eq!(
        (c.profile(), c.display_target().as_str()),
        (Some("r2"), "auto via profile r2")
    );
    let m = invalid(&format!(
        "{HEAD}profile = \"r2\"\naccess_key_id = \"AKIDTEST\"\n"
    ));
    assert!(m.contains("are exclusive"), "{m}");
}
