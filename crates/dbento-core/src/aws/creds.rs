//! Static AWS credentials and the environment reading the resolver shares.

use crate::secrets::Secret;

/// Static AWS credentials; `Debug` shows the key id and redacts the secret and token.
#[derive(Debug)]
pub(crate) struct AwsCredentials {
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: Secret,
    pub(crate) session_token: Option<Secret>,
}

/// A variable's value, with an empty one read as unset.
pub(super) fn var(env: &impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests;
