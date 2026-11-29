//! The identity an AWS connection signs with: written keys, a named profile or the default chain.

#[cfg(test)]
use std::path::PathBuf;

use aws_config::meta::region::ProvideRegion;
use aws_config::profile::ProfileFileRegionProvider;
#[cfg(test)]
use aws_runtime::env_config::file::EnvConfigFileKind;
use aws_runtime::env_config::file::EnvConfigFiles;

use super::creds::{AwsCredentials, var};
use crate::secrets::Secret;
use crate::workspace::ConnectionConfig;

/// Where a connection's credentials come from, decided from dbento.toml alone.
#[derive(Debug)]
pub(crate) enum AwsAuth {
    Static(AwsCredentials),
    Profile(String),
    DefaultChain,
}

/// A written `access_key_id` pairs with its stored secret; else a named `profile`; else the
/// AWS default chain.
pub(crate) fn auth_plan(
    conn: &ConnectionConfig,
    secret: Option<&Secret>,
) -> Result<AwsAuth, CredentialError> {
    if let Some(key) = conn.access_key_id() {
        let secret = secret.ok_or(CredentialError::MissingSecret)?;
        return Ok(AwsAuth::Static(AwsCredentials {
            access_key_id: key.to_owned(),
            secret_access_key: secret.clone(),
            session_token: None,
        }));
    }
    Ok(match conn.profile() {
        Some(profile) => AwsAuth::Profile(profile.to_owned()),
        None => AwsAuth::DefaultChain,
    })
}

/// The shared AWS config files a profile is read from: the SDK's usual ones, or in tests a
/// single file so nothing reads the real ~/.aws.
pub(crate) enum AwsFiles {
    Default,
    #[cfg(test)]
    Only(PathBuf),
}

impl AwsFiles {
    /// The override for aws-config's profile providers; `None` keeps the SDK's own files.
    pub(crate) fn profile_files(&self) -> Option<EnvConfigFiles> {
        match self {
            Self::Default => None,
            #[cfg(test)]
            Self::Only(path) => Some(
                EnvConfigFiles::builder()
                    .include_default_config_file(false)
                    .include_default_credentials_file(false)
                    .with_file(EnvConfigFileKind::Config, path)
                    .build(),
            ),
        }
    }
}

/// The `region` key, then a named profile's region, then AWS_REGION and AWS_DEFAULT_REGION, and
/// for the default chain last the region of AWS_PROFILE (else `default`). Written keys never
/// read a profile file.
pub(crate) async fn region_for(
    conn: &ConnectionConfig,
    plan: &AwsAuth,
    env: &impl Fn(&str) -> Option<String>,
    files: &AwsFiles,
) -> Result<String, CredentialError> {
    if let Some(region) = conn.region() {
        return Ok(region.to_owned());
    }
    if let AwsAuth::Profile(profile) = plan
        && let Some(region) = profile_region(profile, files).await
    {
        return Ok(region);
    }
    if let Some(region) = var(env, "AWS_REGION").or_else(|| var(env, "AWS_DEFAULT_REGION")) {
        return Ok(region);
    }
    if matches!(plan, AwsAuth::DefaultChain) {
        let profile = var(env, "AWS_PROFILE").unwrap_or_else(|| "default".to_owned());
        if let Some(region) = profile_region(&profile, files).await {
            return Ok(region);
        }
    }
    Err(CredentialError::NoRegion)
}

/// The region a profile names, following `source_profile` as aws-config does.
async fn profile_region(profile: &str, files: &AwsFiles) -> Option<String> {
    let mut builder = ProfileFileRegionProvider::builder().profile_name(profile);
    if let Some(files) = files.profile_files() {
        builder = builder.profile_files(files);
    }
    let provider = builder.build();
    ProvideRegion::region(&provider)
        .await
        .map(|region| region.as_ref().to_owned())
}

/// Why a connection has no region or no credentials, naming the step that failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CredentialError {
    #[error(
        "no secret access key for `access_key_id`; store it with `dbento secret set <connection>`"
    )]
    MissingSecret,
    #[error(
        "no region: set `region` in dbento.toml or in the AWS profile, or AWS_REGION or AWS_DEFAULT_REGION"
    )]
    NoRegion,
    #[error("profile `{profile}`: {reason}{hint}", hint = sso_hint(.profile, .reason))]
    Profile { profile: String, reason: String },
    #[error("{provider}: {reason}")]
    Provider { provider: String, reason: String },
    #[error("no AWS credentials found; tried {}", tried_steps(.tried))]
    NotFound { tried: Vec<(String, String)> },
    #[error("{provider} gave no credentials within {secs} s")]
    TimedOut { provider: String, secs: u64 },
}

/// An expired or missing SSO session is fixed by logging in again, so its message says how.
fn sso_hint(profile: &str, reason: &str) -> String {
    if reason.contains("SSO") {
        format!("; run `aws sso login --profile {profile}`")
    } else {
        String::new()
    }
}

fn tried_steps(tried: &[(String, String)]) -> String {
    tried
        .iter()
        .map(|(label, reason)| format!("{label} ({reason})"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Longest reason kept in a message; a provider can quote a whole HTTP body.
const REASON_CHARS: usize = 512;

/// An error and its `source()` chain joined with ": ", cut to 512 characters ending in "…".
pub(crate) fn reason_of(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    if text.chars().count() <= REASON_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(REASON_CHARS).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests;
