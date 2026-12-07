//! AWS profiles and the default chain through `dbento query`, in a child with a cleared
//! environment and a temporary HOME. Moto accepts any signature, so these prove which provider
//! ran and that its keys reached the client, never that AWS would accept them.
#![cfg(feature = "dynamodb")]
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_smithy_types::DateTime;
use aws_smithy_types::date_time::Format;
use dbento_testkit::{DynamoDb, dynamo_db};
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::write_tree;

/// sha1("dbento-sso"): where aws-config keeps the session's token under HOME.
const SESSION_CACHE: &str = "be5915bfedbfaacf8bef7ac1560bf3e279134648.json";

fn home(config: &str) -> tempfile::TempDir {
    write_tree(&[(".aws/config", config), (".aws/credentials", "")])
}

fn workspace(db: &DynamoDb, keys: &str) -> tempfile::TempDir {
    let toml = format!(
        "dbento = 1\n[connections.p]\nengine = \"dynamodb\"\nendpoint = \"{}\"\n{keys}\n",
        db.endpoint()
    );
    write_tree(&[("dbento.toml", toml.as_str())])
}

/// `dbento <args>` in a cleared environment plus HOME, PATH, the AWS files, IMDS off and `extra`.
fn run(ws: &Path, home: &Path, extra: &[(String, String)], args: &[&str]) -> (i32, String, String) {
    let out = Command::new(assert_cmd::cargo::cargo_bin("dbento"))
        .env_clear()
        .env(
            "DBENTO_STATE_DIR",
            dbento_testkit::fresh_state_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("AWS_CONFIG_FILE", home.join(".aws/config"))
        .env("AWS_SHARED_CREDENTIALS_FILE", home.join(".aws/credentials"))
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .envs(extra.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(ws)
        .args(args)
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (
        out.status.code().unwrap_or(-1),
        text(&out.stdout),
        text(&out.stderr),
    )
}

fn query(ws: &Path, home: &Path, extra: &[(String, String)]) -> (i32, String, String) {
    run(
        ws,
        home,
        extra,
        &["query", "p", "SELECT * FROM \"types\"", "--format", "json"],
    )
}

fn rfc3339(at: SystemTime) -> String {
    DateTime::from(at).fmt(Format::DateTime).unwrap()
}

fn sso_home(region: &str, token: &str) -> tempfile::TempDir {
    let config = format!(
        "[profile sso]\nregion = {region}\nsso_session = dbento-sso\nsso_account_id = 123456789012\n\
         sso_role_name = reader\n[sso-session dbento-sso]\nsso_start_url = https://dbento.awsapps.com/start\n\
         sso_region = us-east-1\n"
    );
    let cache = format!(".aws/sso/cache/{SESSION_CACHE}");
    write_tree(&[
        (".aws/config", config.as_str()),
        (".aws/credentials", ""),
        (cache.as_str(), token),
    ])
}

/// An SSO portal that trades `bearer` for role keys exactly once.
async fn portal(bearer: &str) -> MockServer {
    let s = MockServer::start().await;
    let expires = SystemTime::now() + Duration::from_secs(3600);
    let millis = u64::try_from(expires.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();
    Mock::given(method("GET"))
        .and(path("/federation/credentials"))
        .and(query_param("account_id", "123456789012"))
        .and(query_param("role_name", "reader"))
        .and(header("x-amz-sso_bearer_token", bearer))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "roleCredentials": {
            "accessKeyId": "ASIASSO", "secretAccessKey": "x",
            "sessionToken": "ssotoken", "expiration": millis } })),
        )
        .expect(1)
        .mount(&s)
        .await;
    s
}

#[tokio::test]
async fn a_profile_with_static_keys_supplies_the_keys_and_the_region() {
    let db = dynamo_db().await;
    let home = home(&format!(
        "[profile base]\nregion = {}\naws_access_key_id = AKIDBASE\naws_secret_access_key = x\n",
        db.region()
    ));
    let (code, out, err) = query(
        workspace(&db, "profile = \"base\"").path(),
        home.path(),
        &[],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"t1\""), "{out}");
}

#[tokio::test]
async fn a_role_profile_assumes_its_role_through_sts() {
    let db = dynamo_db().await;
    let home = home(&format!(
        "[profile base]\naws_access_key_id = AKIDBASE\naws_secret_access_key = x\n\
         [profile role]\nregion = {r}\nrole_arn = arn:aws:iam::123456789012:role/dbento\n\
         source_profile = base\nrole_session_name = dbento-test\n",
        r = db.region()
    ));
    let sts = [("AWS_ENDPOINT_URL_STS".to_owned(), db.endpoint().to_owned())];
    let (code, out, err) = query(
        workspace(&db, "profile = \"role\"").path(),
        home.path(),
        &sts,
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"t1\""), "{out}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_credential_process_runs_once_and_beats_the_environment_keys() {
    let db = dynamo_db().await;
    let dir = tempfile::tempdir().unwrap();
    let (mark, script) = (dir.path().join("ran"), dir.path().join("creds.sh"));
    std::fs::write(&script, format!(
        "echo run >> '{}'\nprintf '%s' '{{\"Version\":1,\"AccessKeyId\":\"AKIDPROC\",\"SecretAccessKey\":\"procsecret\"}}'\n",
        mark.display()
    )).unwrap();
    let home = home(&format!(
        "[profile proc]\nregion = {r}\ncredential_process = sh {s}\n[profile fails]\nregion = {r}\ncredential_process = sh -c 'echo nope >&2; exit 1'\n",
        r = db.region(),
        s = script.display()
    ));
    let env_keys = [
        ("AWS_ACCESS_KEY_ID".to_owned(), "AKIDENV".to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), "x".to_owned()),
    ];
    let (code, out, err) = query(
        workspace(&db, "profile = \"proc\"").path(),
        home.path(),
        &env_keys,
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"t1\""), "{out}");
    assert_eq!(
        std::fs::read_to_string(&mark).unwrap(),
        "run\n",
        "the seed served the first request"
    );
    let (code, _, err) = query(
        workspace(&db, "profile = \"fails\"").path(),
        home.path(),
        &[],
    );
    assert_ne!(code, 0, "{err}");
    assert!(err.contains("profile `fails`"), "{err}");
}

#[test]
fn a_named_profile_never_falls_back_to_the_environment_keys() {
    let home = home("[profile x]\nregion = eu-west-1\n");
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.p]\nengine = \"dynamodb\"\n\
        endpoint = \"http://127.0.0.1:9\"\nprofile = \"x\"\n",
    )]);
    let env_keys = [
        ("AWS_ACCESS_KEY_ID".to_owned(), "AKIDENV".to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), "x".to_owned()),
    ];
    let (code, _, err) = query(ws.path(), home.path(), &env_keys);
    assert_ne!(code, 0, "{err}");
    assert!(
        err.contains("profile `x`") && err.contains("supplied no credentials"),
        "{err}"
    );
}

#[tokio::test]
async fn a_token_near_expiry_is_refreshed_into_the_temporary_home() {
    let db = dynamo_db().await;
    let now = SystemTime::now();
    let token =
        json!({ "accessToken": "old-token", "expiresAt": rfc3339(now + Duration::from_secs(60)),
        "refreshToken": "refresh-1", "clientId": "client-1", "clientSecret": "secret-1",
        "registrationExpiresAt": rfc3339(now + Duration::from_secs(86_400)),
        "region": "us-east-1", "startUrl": "https://dbento.awsapps.com/start" })
        .to_string();
    let home = sso_home(db.region(), &token);
    let portal = portal("new-token").await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "accessToken": "new-token", "tokenType": "Bearer", "expiresIn": 3600, "refreshToken": "refresh-2" })))
        .expect(1)
        .mount(&portal)
        .await;
    let ws = workspace(&db, "profile = \"sso\"");
    let extra = vec![
        ("AWS_ENDPOINT_URL_SSO".to_owned(), portal.uri()),
        ("AWS_ENDPOINT_URL_SSO_OIDC".to_owned(), portal.uri()),
    ];
    let (w, h) = (ws.path().to_owned(), home.path().to_owned());
    let (code, _, err) = tokio::task::spawn_blocking(move || query(&w, &h, &extra))
        .await
        .unwrap();
    assert_eq!(code, 0, "{err}");
    let cache =
        std::fs::read_to_string(home.path().join(".aws/sso/cache").join(SESSION_CACHE)).unwrap();
    assert!(
        cache.contains("new-token") && cache.contains("refresh-2"),
        "the SDK's one write lands in this HOME: {cache}"
    );
    portal.verify().await;
}

#[test]
fn an_expired_sso_token_asks_for_aws_sso_login() {
    let token = json!({ "accessToken": "stale",
        "expiresAt": rfc3339(SystemTime::now() - Duration::from_secs(60)) })
    .to_string();
    let home = sso_home("eu-west-1", &token);
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.p]\nengine = \"dynamodb\"\n\
        endpoint = \"http://127.0.0.1:9\"\nprofile = \"sso\"\n",
    )]);
    let (code, _, err) = query(ws.path(), home.path(), &[]);
    assert_ne!(code, 0, "{err}");
    assert!(
        err.contains("profile `sso`") && err.contains("aws sso login --profile sso"),
        "{err}"
    );
}

#[test]
fn with_nothing_configured_the_walk_names_every_step_it_tried() {
    let home = home("");
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.p]\nengine = \"dynamodb\"\n\
        region = \"eu-west-1\"\nendpoint = \"http://127.0.0.1:9\"\n",
    )]);
    let (code, _, err) = query(ws.path(), home.path(), &[]);
    assert_ne!(code, 0, "{err}");
    for step in [
        "no AWS credentials found",
        "environment",
        "profile `default`",
        "web identity",
        "container",
        "instance metadata",
    ] {
        assert!(err.contains(step), "{step}: {err}");
    }
    assert!(
        !err.contains("did not answer"),
        "a credential failure, not an endpoint one: {err}"
    );
}

#[cfg(feature = "s3")]
#[tokio::test]
async fn an_s3_connection_takes_a_profile_too() {
    let s3 = dbento_testkit::s3_moto().await;
    let home = home(&format!(
        "[profile base]\nregion = {}\naws_access_key_id = AKIDBASE\naws_secret_access_key = x\n",
        dbento_testkit::S3_REGION
    ));
    let toml = format!(
        "dbento = 1\n[connections.p]\nengine = \"s3\"\nendpoint = \"{}\"\nprofile = \"base\"\nbuckets = [\"{}\"]\n",
        s3.endpoint(),
        s3.bucket()
    );
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    let listing = format!("ls 's3://{}/text/'", s3.bucket());
    let (code, out, err) = run(
        ws.path(),
        home.path(),
        &[],
        &["query", "p", &listing, "--format", "json"],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("text/hello.txt"),
        "the seeded key is listed: {out}"
    );
}
