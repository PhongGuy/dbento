use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aws_credential_types::provider::SharedCredentialsProvider;

use super::*;
use crate::aws::fake::{Fake, Outcome};
use crate::aws::https_client;

const BOUND: Duration = Duration::from_secs(15);

fn step(label: &str, kind: StepKind, outcome: Outcome) -> (Step, Arc<AtomicUsize>) {
    let (fake, calls) = Fake::new(outcome);
    let provider = SharedCredentialsProvider::new(fake);
    (
        Step {
            label: label.to_owned(),
            kind,
            provider,
        },
        calls,
    )
}

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

#[tokio::test]
async fn unloaded_steps_fall_through_and_the_first_credentials_win() {
    let (a, _) = step("environment", StepKind::Plain, Outcome::NotLoaded("unset"));
    let (b, _) = step(
        "profile `default`",
        StepKind::ImplicitProfile("default".into()),
        Outcome::NotLoaded("absent"),
    );
    let (c, _) = step("web identity", StepKind::Plain, Outcome::Ok("AKIDWEB"));
    let (d, late) = step("container", StepKind::Plain, Outcome::Ok("AKIDLATE"));
    let won = walk(vec![a, b, c, d], BOUND).await.unwrap();
    assert_eq!(
        (won.step.label.as_str(), won.credentials.access_key_id()),
        ("web identity", "AKIDWEB")
    );
    assert_eq!(
        late.load(Ordering::SeqCst),
        0,
        "a step after the winner is never asked"
    );
}

#[tokio::test]
async fn an_error_stops_the_walk_and_names_its_step() {
    let (a, _) = step("container", StepKind::Plain, Outcome::Fail("refused"));
    let (b, later) = step(
        "instance metadata",
        StepKind::Plain,
        Outcome::Ok("AKIDIMDS"),
    );
    match walk(vec![a, b], BOUND).await {
        Err(CredentialError::Provider { provider, reason }) => {
            assert_eq!(provider, "container");
            assert!(reason.contains("refused"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(later.load(Ordering::SeqCst), 0, "the walk stopped");
    let (a, _) = step(
        "profile `default`",
        StepKind::ImplicitProfile("default".into()),
        Outcome::Fail("bad file"),
    );
    let e = walk(vec![a], BOUND).await.unwrap_err();
    assert!(
        matches!(&e, CredentialError::Profile { profile, .. } if profile == "default"),
        "{e:?}"
    );
}

#[tokio::test]
async fn a_named_profile_that_loads_nothing_stops_the_walk() {
    let named = StepKind::NamedProfile("ci".into());
    let (a, _) = step(
        "profile `ci`",
        named,
        Outcome::NotLoaded("profile `ci` was not defined"),
    );
    let (b, later) = step(
        "instance metadata",
        StepKind::Plain,
        Outcome::Ok("AKIDIMDS"),
    );
    match walk(vec![a, b], BOUND).await {
        Err(CredentialError::Profile { profile, reason }) => {
            assert_eq!(profile, "ci");
            assert!(
                reason.contains("supplied no credentials") && reason.contains("was not defined"),
                "{reason}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        later.load(Ordering::SeqCst),
        0,
        "no quiet fall through to an instance role"
    );
}

#[tokio::test]
async fn nothing_loaded_lists_every_step_tried() {
    let (a, _) = step("environment", StepKind::Plain, Outcome::NotLoaded("unset"));
    let (b, _) = step(
        "instance metadata",
        StepKind::Plain,
        Outcome::NotLoaded("disabled"),
    );
    match walk(vec![a, b], BOUND).await {
        Err(CredentialError::NotFound { tried }) => {
            let labels: Vec<&str> = tried.iter().map(|(l, _)| l.as_str()).collect();
            assert_eq!(labels, ["environment", "instance metadata"]);
            assert!(tried[1].1.contains("disabled"), "{tried:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_hanging_step_times_out_under_the_one_bound_and_is_named() {
    let (a, _) = step("environment", StepKind::Plain, Outcome::NotLoaded("unset"));
    let (b, _) = step(
        "profile `slow`",
        StepKind::NamedProfile("slow".into()),
        Outcome::Hang,
    );
    match walk(vec![a, b], BOUND).await {
        Err(CredentialError::TimedOut { provider, secs }) => {
            assert_eq!((provider.as_str(), secs), ("profile `slow`", 15))
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_environment_step_takes_both_keys_or_stops_on_a_lone_key_id() {
    let both = env(&[
        ("AWS_ACCESS_KEY_ID", "AKIDENV"),
        ("AWS_SECRET_ACCESS_KEY", "envsecret"),
        ("AWS_SESSION_TOKEN", "tok"),
    ]);
    let won = walk(vec![env_step(&both)], BOUND).await.unwrap();
    assert_eq!(
        (
            won.credentials.access_key_id(),
            won.credentials.session_token()
        ),
        ("AKIDENV", Some("tok"))
    );
    let lone = env(&[
        ("AWS_ACCESS_KEY_ID", "AKIDENV"),
        ("AWS_SECRET_ACCESS_KEY", ""),
    ]);
    match walk(vec![env_step(&lone)], BOUND).await {
        Err(CredentialError::Provider { provider, reason }) => {
            assert_eq!(provider, "environment");
            assert!(reason.contains("AWS_SECRET_ACCESS_KEY"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    let none = walk(vec![env_step(&env(&[]))], BOUND).await.unwrap_err();
    assert!(matches!(none, CredentialError::NotFound { .. }), "{none:?}");
}

#[tokio::test]
async fn the_default_chain_runs_in_the_documented_order() {
    let pc = provider_config("us-east-1", https_client());
    let labels = |e: &dyn Fn(&str) -> Option<String>| -> Vec<(String, StepKind)> {
        default_steps(&e, &pc, &AwsFiles::Default)
            .into_iter()
            .map(|s| (s.label, s.kind))
            .collect()
    };
    let plain = labels(&env(&[]));
    let names: Vec<&str> = plain.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(
        names,
        [
            "environment",
            "profile `default`",
            "web identity",
            "container",
            "instance metadata"
        ]
    );
    assert_eq!(plain[1].1, StepKind::ImplicitProfile("default".into()));
    let ci = labels(&env(&[("AWS_PROFILE", "ci")]));
    assert_eq!(
        (ci[1].0.as_str(), &ci[1].1),
        ("profile `ci`", &StepKind::NamedProfile("ci".into()))
    );
}

#[tokio::test]
async fn an_explicit_profile_loads_from_the_given_file_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    std::fs::write(
        &path,
        "[profile dev]\naws_access_key_id = AKIDDEV\naws_secret_access_key = devsecret\n",
    )
    .unwrap();
    let files = AwsFiles::Only(path);
    let pc = provider_config("us-east-1", https_client());
    let won = walk(vec![profile_step("dev", true, &pc, &files)], BOUND)
        .await
        .unwrap();
    assert_eq!(
        (won.step.label.as_str(), won.credentials.access_key_id()),
        ("profile `dev`", "AKIDDEV")
    );
    match walk(vec![profile_step("nope", true, &pc, &files)], BOUND).await {
        Err(CredentialError::Profile { profile, reason }) => {
            assert_eq!(profile, "nope");
            assert!(reason.contains("supplied no credentials"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_environment_step_never_prints_its_secret_or_token() {
    let keys = env(&[
        ("AWS_ACCESS_KEY_ID", "AKIDENV"),
        ("AWS_SECRET_ACCESS_KEY", "redactme-secret"),
        ("AWS_SESSION_TOKEN", "redactme-token"),
    ]);
    let won = walk(vec![env_step(&keys)], BOUND).await.unwrap();
    let seeded = crate::aws::seeded::Seeded::new(
        won.credentials.clone(),
        won.step.provider.clone(),
        won.step.label.clone(),
        None,
    );
    for shown in [format!("{won:?}"), format!("{seeded:?}")] {
        assert!(
            shown.contains("AKIDENV") && !shown.contains("redactme"),
            "{shown}"
        );
    }
}
