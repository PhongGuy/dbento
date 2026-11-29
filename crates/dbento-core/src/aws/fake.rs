//! A scripted credentials provider for the chain, seed and client tests.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aws_credential_types::Credentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, future};

#[derive(Debug, Clone)]
pub(crate) enum Outcome {
    Ok(&'static str),
    NotLoaded(&'static str),
    Fail(&'static str),
    Hang,
}

#[derive(Debug)]
pub(crate) struct Fake {
    outcome: Outcome,
    calls: Arc<AtomicUsize>,
}

impl Fake {
    /// The provider and a count of how often it was asked.
    pub(crate) fn new(outcome: Outcome) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Fake {
                outcome,
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl ProvideCredentials for Fake {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let outcome = self.outcome.clone();
        future::ProvideCredentials::new(async move {
            match outcome {
                Outcome::Ok(key) => Ok(Credentials::new(key, "fake-secret", None, None, "fake")),
                Outcome::NotLoaded(why) => Err(CredentialsError::not_loaded(why)),
                Outcome::Fail(why) => Err(CredentialsError::provider_error(why)),
                Outcome::Hang => std::future::pending().await,
            }
        })
    }
}
