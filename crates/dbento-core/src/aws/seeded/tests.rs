use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};

use super::*;
use crate::aws::fake::{Fake, Outcome};

fn seeded(
    seed: Credentials,
    outcome: Outcome,
) -> (Seeded, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let (fake, calls) = Fake::new(outcome);
    let s = Seeded::new(
        seed,
        SharedCredentialsProvider::new(fake),
        "profile `dev`".into(),
        Some("dev".into()),
    );
    (s, calls)
}

#[tokio::test]
async fn the_seed_is_handed_out_once_then_the_provider_is_asked() {
    let (s, calls) = seeded(
        Credentials::new("AKIDSEED", "s", None, None, "test"),
        Outcome::Ok("AKIDNEXT"),
    );
    assert_eq!(
        s.provide_credentials().await.unwrap().access_key_id(),
        "AKIDSEED"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the seed needs no second load"
    );
    assert_eq!(
        s.provide_credentials().await.unwrap().access_key_id(),
        "AKIDNEXT"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_expired_seed_is_never_handed_out() {
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let (s, calls) = seeded(
        Credentials::new("AKIDOLD", "s", None, Some(old), "test"),
        Outcome::Ok("AKIDNEXT"),
    );
    assert_eq!(
        s.provide_credentials().await.unwrap().access_key_id(),
        "AKIDNEXT"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_failed_refresh_names_the_provider_and_hints_sso_login() {
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let (s, _) = seeded(
        Credentials::new("AKIDOLD", "s", None, Some(old), "test"),
        Outcome::Fail("the SSO token has expired and cannot be refreshed"),
    );
    let e = s.provide_credentials().await.unwrap_err();
    let found = refresh_failure(&e).unwrap();
    assert_eq!(found.provider, "profile `dev`");
    assert!(
        found.reason.contains("SSO token has expired"),
        "{}",
        found.reason
    );
    assert_eq!(
        found.hint().as_deref(),
        Some("run `aws sso login --profile dev`")
    );
}

#[test]
fn a_refresh_failure_hints_only_for_sso_on_a_profile() {
    let failed = |profile: Option<&str>, reason: &str| RefreshFailed {
        provider: "p".into(),
        profile: profile.map(str::to_owned),
        reason: reason.into(),
    };
    assert_eq!(
        failed(None, "the SSO token has expired").hint(),
        None,
        "no profile"
    );
    assert_eq!(
        failed(Some("dev"), "process exited 1").hint(),
        None,
        "no SSO"
    );
}
