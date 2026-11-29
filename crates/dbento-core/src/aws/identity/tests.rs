use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use aws_credential_types::provider::ProvideCredentials;

use super::*;
use crate::aws::https_client;
use crate::secrets::Secret;
use crate::workspace::Workspace;

fn ws(keys: &str) -> Workspace {
    let text = format!("dbento = 1\n[connections.d]\nengine = \"dynamodb\"\n{keys}");
    Workspace::from_text(PathBuf::from("/ws"), Path::new("/ws/dbento.toml"), &text).unwrap()
}

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

/// A profile config in a tempdir; the handle reads only this file, never ~/.aws.
fn config(text: &str) -> (tempfile::TempDir, AwsFiles) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    std::fs::write(&path, text).unwrap();
    (dir, AwsFiles::Only(path))
}

#[test]
fn a_key_plans_static_keys_a_profile_plans_it_and_neither_plans_the_chain() {
    let keyed = ws("access_key_id = \"AKIDFILE\"\n");
    match auth_plan(keyed.declared("d").unwrap(), Some(&Secret::new("s3cret"))) {
        Ok(AwsAuth::Static(c)) => assert_eq!(
            (
                c.access_key_id.as_str(),
                c.secret_access_key.expose(),
                c.session_token.is_none()
            ),
            ("AKIDFILE", "s3cret", true)
        ),
        other => panic!("{other:?}"),
    }
    let missing = auth_plan(keyed.declared("d").unwrap(), None);
    assert!(
        matches!(missing, Err(CredentialError::MissingSecret)),
        "{missing:?}"
    );
    let named = ws("profile = \"dev\"\n");
    let plan = auth_plan(named.declared("d").unwrap(), None);
    assert!(
        matches!(&plan, Ok(AwsAuth::Profile(p)) if p == "dev"),
        "{plan:?}"
    );
    let bare = ws("");
    let plan = auth_plan(bare.declared("d").unwrap(), None);
    assert!(matches!(plan, Ok(AwsAuth::DefaultChain)), "{plan:?}");
}

#[tokio::test]
async fn the_region_key_wins_then_the_explicit_profile_then_the_variables() {
    let (_d, files) = config("[profile dev]\nregion = eu-central-1\n");
    let (_e, empty) = config("[profile dev]\noutput = json\n");
    let vars = env(&[
        ("AWS_REGION", "us-east-1"),
        ("AWS_DEFAULT_REGION", "ap-southeast-2"),
    ]);
    let plan = AwsAuth::Profile("dev".into());
    let keyed = ws("region = \"eu-west-1\"\nprofile = \"dev\"\n");
    let got = region_for(keyed.declared("d").unwrap(), &plan, &vars, &files).await;
    assert_eq!(got.unwrap(), "eu-west-1");
    let named = ws("profile = \"dev\"\n");
    let c = named.declared("d").unwrap();
    assert_eq!(
        region_for(c, &plan, &vars, &files).await.unwrap(),
        "eu-central-1"
    );
    assert_eq!(
        region_for(c, &plan, &vars, &empty).await.unwrap(),
        "us-east-1"
    );
    let default_only = env(&[("AWS_REGION", ""), ("AWS_DEFAULT_REGION", "ap-southeast-2")]);
    assert_eq!(
        region_for(c, &plan, &default_only, &empty).await.unwrap(),
        "ap-southeast-2"
    );
}

#[tokio::test]
async fn the_chain_reads_the_aws_profile_or_default_region_last() {
    let (_d, files) = config("[default]\nregion = eu-north-1\n[profile ci]\nregion = sa-east-1\n");
    let bare = ws("");
    let c = bare.declared("d").unwrap();
    let chain = AwsAuth::DefaultChain;
    assert_eq!(
        region_for(c, &chain, &env(&[]), &files).await.unwrap(),
        "eu-north-1"
    );
    let ci = env(&[("AWS_PROFILE", "ci")]);
    assert_eq!(
        region_for(c, &chain, &ci, &files).await.unwrap(),
        "sa-east-1"
    );
    let both = env(&[("AWS_PROFILE", "ci"), ("AWS_REGION", "us-east-1")]);
    assert_eq!(
        region_for(c, &chain, &both, &files).await.unwrap(),
        "us-east-1"
    );
}

#[tokio::test]
async fn static_keys_never_read_a_profile_region() {
    let (_d, files) = config("[default]\nregion = eu-north-1\n");
    let keyed = ws("access_key_id = \"AKIDFILE\"\n");
    let c = keyed.declared("d").unwrap();
    let plan = auth_plan(c, Some(&Secret::new("s"))).unwrap();
    let e = region_for(c, &plan, &env(&[]), &files).await.unwrap_err();
    assert!(matches!(e, CredentialError::NoRegion), "{e:?}");
    let m = e.to_string();
    for word in ["`region`", "profile", "AWS_REGION", "AWS_DEFAULT_REGION"] {
        assert!(m.contains(word), "{word}: {m}");
    }
}

#[test]
fn messages_name_the_step_and_an_sso_profile_gets_the_login_hint() {
    let sso = CredentialError::Profile {
        profile: "dev".into(),
        reason: "the SSO token has expired and cannot be refreshed".into(),
    };
    assert_eq!(
        sso.to_string(),
        "profile `dev`: the SSO token has expired and cannot be refreshed; run `aws sso login --profile dev`"
    );
    let plain = CredentialError::Profile {
        profile: "dev".into(),
        reason: "supplied no credentials: profile `dev` was not defined".into(),
    };
    assert!(!plain.to_string().contains("aws sso login"), "{plain}");
    let tried = vec![
        (
            "environment".to_owned(),
            "AWS_ACCESS_KEY_ID is not set".to_owned(),
        ),
        ("instance metadata".to_owned(), "disabled".to_owned()),
    ];
    assert_eq!(
        CredentialError::NotFound { tried }.to_string(),
        "no AWS credentials found; tried environment (AWS_ACCESS_KEY_ID is not set); instance metadata (disabled)"
    );
    let slow = CredentialError::TimedOut {
        provider: "profile `slow`".into(),
        secs: 15,
    };
    assert_eq!(
        slow.to_string(),
        "profile `slow` gave no credentials within 15 s"
    );
}

#[derive(Debug)]
struct Inner;
impl fmt::Display for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("inner cause")
    }
}
impl Error for Inner {}
#[derive(Debug)]
struct Outer(Inner);
impl fmt::Display for Outer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("outer")
    }
}
impl Error for Outer {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

#[test]
fn a_reason_carries_its_source_chain_and_is_cut_near_512_characters() {
    assert_eq!(reason_of(&Outer(Inner)), "outer: inner cause");
    let long = reason_of(&std::io::Error::other("x".repeat(2000)));
    assert!(
        long.chars().count() <= 513 && long.ends_with('…'),
        "{}",
        long.len()
    );
}

#[test]
fn the_default_files_keep_the_sdks_own() {
    assert!(
        AwsFiles::Default.profile_files().is_none(),
        "Default overrides the SDK's files"
    );
}

#[test]
fn a_provider_message_names_the_provider() {
    let e = CredentialError::Provider {
        provider: "environment".into(),
        reason: "no key".into(),
    };
    assert_eq!(e.to_string(), "environment: no key");
}

#[tokio::test]
async fn an_identity_carries_the_region_the_winning_provider_and_its_name() {
    let wait = std::time::Duration::from_secs(5);
    let (_d, files) = config(
        "[profile dev]\nregion = eu-central-1\naws_access_key_id = AKIDDEV\naws_secret_access_key = devsecret\n",
    );
    let named = ws("profile = \"dev\"\n");
    let c = named.declared("d").unwrap();
    let id = resolve_identity(
        auth_plan(c, None).unwrap(),
        c,
        &env(&[]),
        https_client(),
        &files,
        wait,
    )
    .await
    .unwrap();
    assert_eq!(
        (id.region.as_str(), id.source.as_str()),
        ("eu-central-1", "profile `dev`")
    );
    assert_eq!(
        id.credentials
            .provide_credentials()
            .await
            .unwrap()
            .access_key_id(),
        "AKIDDEV"
    );
    let vars = env(&[
        ("AWS_REGION", "us-east-1"),
        ("AWS_ACCESS_KEY_ID", "AKIDENV"),
        ("AWS_SECRET_ACCESS_KEY", "envsecret"),
        ("AWS_SESSION_TOKEN", "tok"),
    ]);
    let bare = ws("");
    let c = bare.declared("d").unwrap();
    let id = resolve_identity(
        AwsAuth::DefaultChain,
        c,
        &vars,
        https_client(),
        &files,
        wait,
    )
    .await
    .unwrap();
    assert_eq!(id.source, "environment");
    let creds = id.credentials.provide_credentials().await.unwrap();
    assert_eq!(
        (creds.access_key_id(), creds.session_token()),
        ("AKIDENV", Some("tok"))
    );
    let keyed = ws("region = \"eu-west-1\"\naccess_key_id = \"AKIDFILE\"\n");
    let c = keyed.declared("d").unwrap();
    let plan = auth_plan(c, Some(&Secret::new("s"))).unwrap();
    let id = resolve_identity(plan, c, &vars, https_client(), &files, wait)
        .await
        .unwrap();
    assert_eq!(
        (id.region.as_str(), id.source.as_str()),
        ("eu-west-1", STATIC_SOURCE)
    );
    let creds = id.credentials.provide_credentials().await.unwrap();
    assert_eq!(
        (creds.access_key_id(), creds.session_token()),
        ("AKIDFILE", None),
        "a file key never takes the environment's token"
    );
}

/// An explicit profile is the only source: environment keys never stand in when it loads nothing.
#[tokio::test]
async fn a_named_profile_that_supplies_nothing_ignores_the_environment_keys() {
    let (_d, files) = config("[profile x]\nregion = eu-west-1\n");
    let named = ws("profile = \"x\"\n");
    let c = named.declared("d").unwrap();
    let vars = env(&[
        ("AWS_ACCESS_KEY_ID", "AKIDENV"),
        ("AWS_SECRET_ACCESS_KEY", "envsecret"),
    ]);
    let wait = std::time::Duration::from_secs(5);
    let result = resolve_identity(
        auth_plan(c, None).unwrap(),
        c,
        &vars,
        https_client(),
        &files,
        wait,
    )
    .await;
    let Err(e @ CredentialError::Profile { .. }) = result else {
        panic!(
            "expected a profile failure, got {:?}",
            result.map(|id| id.source)
        );
    };
    let message = e.to_string();
    assert!(
        message.contains("profile `x`") && message.contains("supplied no credentials"),
        "{message}"
    );
}

#[test]
fn the_auth_hint_names_the_key_or_the_source() {
    assert_eq!(
        auth_hint(STATIC_SOURCE),
        "check `access_key_id` and its secret"
    );
    assert_eq!(
        auth_hint("profile `dev`"),
        "check the credentials from profile `dev`"
    );
}
