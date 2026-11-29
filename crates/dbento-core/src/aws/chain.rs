//! The AWS credential chain: an ordered list of providers walked under one time bound.

use std::time::Duration;

use aws_config::Region;
use aws_config::ecs::EcsCredentialsProvider;
use aws_config::imds;
use aws_config::imds::credentials::ImdsCredentialsProvider;
use aws_config::profile::ProfileFileCredentialsProvider;
use aws_config::provider_config::ProviderConfig;
use aws_config::web_identity_token::WebIdentityTokenCredentialsProvider;
use aws_credential_types::Credentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider, future};
use aws_smithy_runtime_api::client::http::SharedHttpClient;

use super::creds::var;
use super::identity::{AwsFiles, CredentialError, reason_of};

/// How long the whole walk may take before the step it is on is reported as timed out.
pub(crate) const CREDENTIAL_BOUND: Duration = Duration::from_secs(15);

/// What a step's "not loaded" means: a plain source or an implicit profile is skipped, while
/// a profile the user named stops the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StepKind {
    Plain,
    ImplicitProfile(String),
    NamedProfile(String),
}

/// One credential source, labelled for the messages that name it.
#[derive(Debug)]
pub(crate) struct Step {
    pub(crate) label: String,
    pub(crate) kind: StepKind,
    pub(crate) provider: SharedCredentialsProvider,
}

/// The step that supplied credentials, and those first credentials.
#[derive(Debug)]
pub(crate) struct Won {
    pub(crate) step: Step,
    pub(crate) credentials: Credentials,
}

/// Ask each step in order under one deadline. The first credentials win; a step that loads
/// nothing is skipped unless it is a named profile; any other error stops the walk.
pub(crate) async fn walk(steps: Vec<Step>, bound: Duration) -> Result<Won, CredentialError> {
    let deadline = tokio::time::Instant::now() + bound;
    let mut tried = Vec::new();
    for step in steps {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let asked = tokio::time::timeout(remaining, step.provider.provide_credentials()).await;
        let Ok(outcome) = asked else {
            return Err(CredentialError::TimedOut {
                provider: step.label,
                secs: bound.as_secs(),
            });
        };
        match outcome {
            Ok(credentials) => return Ok(Won { step, credentials }),
            Err(error @ CredentialsError::CredentialsNotLoaded(_)) => {
                if let StepKind::NamedProfile(profile) = step.kind {
                    return Err(CredentialError::Profile {
                        profile,
                        reason: format!("supplied no credentials: {}", reason_of(&error)),
                    });
                }
                tried.push((step.label, reason_of(&error)));
            }
            Err(error) => return Err(failed(step, &error)),
        }
    }
    Err(CredentialError::NotFound { tried })
}

/// A step's error, reported against its profile when it reads one.
fn failed(step: Step, error: &CredentialsError) -> CredentialError {
    let reason = reason_of(error);
    match step.kind {
        StepKind::ImplicitProfile(profile) | StepKind::NamedProfile(profile) => {
            CredentialError::Profile { profile, reason }
        }
        StepKind::Plain => CredentialError::Provider {
            provider: step.label,
            reason,
        },
    }
}

/// The configuration every aws-config provider is built from; the HTTP client must be given
/// because aws-config has no default one in this build.
pub(crate) fn provider_config(region: &str, http: SharedHttpClient) -> ProviderConfig {
    ProviderConfig::without_region()
        .with_http_client(http)
        .with_region(Some(Region::new(region.to_owned())))
}

/// Credentials from AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, read through Dbento's env.
pub(crate) fn env_step(env: &impl Fn(&str) -> Option<String>) -> Step {
    let provider = EnvKeys {
        key_id: var(env, "AWS_ACCESS_KEY_ID"),
        secret: var(env, "AWS_SECRET_ACCESS_KEY"),
        token: var(env, "AWS_SESSION_TOKEN"),
    };
    Step {
        label: "environment".to_owned(),
        kind: StepKind::Plain,
        provider: SharedCredentialsProvider::new(provider),
    }
}

/// The variables as read when the step was built; a key id without its secret is an error,
/// not a reason to look further. `Debug` shows the key id and redacts the secret and token.
struct EnvKeys {
    key_id: Option<String>,
    secret: Option<String>,
    token: Option<String>,
}

impl std::fmt::Debug for EnvKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |v: &Option<String>| v.as_ref().map(|_| "** redacted **");
        f.debug_struct("EnvKeys")
            .field("key_id", &self.key_id)
            .field("secret", &redact(&self.secret))
            .field("token", &redact(&self.token))
            .finish()
    }
}

impl ProvideCredentials for EnvKeys {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        let result = match (&self.key_id, &self.secret) {
            (Some(key_id), Some(secret)) => Ok(Credentials::new(
                key_id,
                secret,
                self.token.clone(),
                None,
                "environment",
            )),
            (Some(_), None) => Err(CredentialsError::provider_error(
                "AWS_ACCESS_KEY_ID is set but AWS_SECRET_ACCESS_KEY is not",
            )),
            (None, _) => Err(CredentialsError::not_loaded("AWS_ACCESS_KEY_ID is not set")),
        };
        future::ProvideCredentials::ready(result)
    }
}

/// A profile's credentials; `named` says the user chose it, so loading nothing is an error.
pub(crate) fn profile_step(name: &str, named: bool, pc: &ProviderConfig, files: &AwsFiles) -> Step {
    let mut builder = ProfileFileCredentialsProvider::builder()
        .configure(pc)
        .profile_name(name);
    if let Some(files) = files.profile_files() {
        builder = builder.profile_files(files);
    }
    let kind = if named {
        StepKind::NamedProfile(name.to_owned())
    } else {
        StepKind::ImplicitProfile(name.to_owned())
    };
    Step {
        label: format!("profile `{name}`"),
        kind,
        provider: SharedCredentialsProvider::new(builder.build()),
    }
}

/// The AWS default chain in its documented order: environment, the AWS_PROFILE (else
/// `default`) profile, web identity, container, then instance metadata with a single attempt.
pub(crate) fn default_steps(
    env: &impl Fn(&str) -> Option<String>,
    pc: &ProviderConfig,
    files: &AwsFiles,
) -> Vec<Step> {
    let profile = var(env, "AWS_PROFILE");
    let named = profile.is_some();
    let profile = profile.unwrap_or_else(|| "default".to_owned());
    let imds_client = imds::Client::builder()
        .max_attempts(1)
        .configure(pc)
        .build();
    let plain = |label: &str, provider: SharedCredentialsProvider| Step {
        label: label.to_owned(),
        kind: StepKind::Plain,
        provider,
    };
    vec![
        env_step(env),
        profile_step(&profile, named, pc, files),
        plain(
            "web identity",
            SharedCredentialsProvider::new(
                WebIdentityTokenCredentialsProvider::builder()
                    .configure(pc)
                    .build(),
            ),
        ),
        plain(
            "container",
            SharedCredentialsProvider::new(EcsCredentialsProvider::builder().configure(pc).build()),
        ),
        plain(
            "instance metadata",
            SharedCredentialsProvider::new(
                ImdsCredentialsProvider::builder()
                    .configure(pc)
                    .imds_client(imds_client)
                    .build(),
            ),
        ),
    ]
}

#[cfg(test)]
mod tests;
