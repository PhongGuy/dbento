//! The winning credential provider, seeded with the credentials the walk already loaded.

use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use aws_credential_types::Credentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider, future};

use super::identity::reason_of;

/// Hands out the walk's credentials once, then asks the provider that supplied them, so
/// expiring SSO and role credentials refresh through the SDK's identity cache.
#[derive(Debug)]
pub(crate) struct Seeded {
    seed: Mutex<Option<Credentials>>,
    inner: SharedCredentialsProvider,
    provider: String,
    profile: Option<String>,
}

impl Seeded {
    /// `provider` labels the source in a refresh failure; `profile` is its profile, if any.
    pub(crate) fn new(
        seed: Credentials,
        inner: SharedCredentialsProvider,
        provider: String,
        profile: Option<String>,
    ) -> Self {
        Self {
            seed: Mutex::new(Some(seed)),
            inner,
            provider,
            profile,
        }
    }
}

impl ProvideCredentials for Seeded {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        // The walk already loaded these; hand them over once so the SDK's empty cache does not
        // run the provider (an STS call, an SSO call, a credential_process prompt) a second time.
        let seed = self
            .seed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(seed) = seed.filter(|c| c.expiry().is_none_or(|at| at > SystemTime::now())) {
            return future::ProvideCredentials::ready(Ok(seed));
        }
        future::ProvideCredentials::new(async move {
            self.inner.provide_credentials().await.map_err(|e| {
                CredentialsError::provider_error(RefreshFailed {
                    provider: self.provider.clone(),
                    profile: self.profile.clone(),
                    reason: reason_of(&e),
                })
            })
        })
    }
}

/// A provider that supplied the first credentials failed to supply fresh ones.
#[derive(Debug, thiserror::Error)]
#[error("{provider} could not refresh the credentials: {reason}")]
pub(crate) struct RefreshFailed {
    pub(crate) provider: String,
    pub(crate) profile: Option<String>,
    pub(crate) reason: String,
}

impl RefreshFailed {
    /// An expired SSO session on a profile is fixed by logging in again.
    pub(crate) fn hint(&self) -> Option<String> {
        let profile = self.profile.as_deref()?;
        self.reason
            .contains("SSO")
            .then(|| format!("run `aws sso login --profile {profile}`"))
    }
}

/// The refresh failure carried by `error` or anywhere along its `source()` chain.
pub(crate) fn refresh_failure<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a RefreshFailed> {
    let mut current = Some(error);
    while let Some(e) = current {
        if let Some(found) = e.downcast_ref::<RefreshFailed>() {
            return Some(found);
        }
        current = e.source();
    }
    None
}

#[cfg(test)]
mod tests;
