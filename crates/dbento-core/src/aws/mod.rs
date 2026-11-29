//! Region, credential and HTTP helpers shared by the AWS engines.

mod cancel;
pub(crate) mod chain;
mod creds;
#[cfg(test)]
pub(crate) mod fake;
mod http;
pub(crate) mod identity;
mod retry;
pub(crate) mod seeded;
#[cfg(feature = "dynamodb")]
pub(crate) mod tunnel;

pub(crate) use cancel::AwsCancel;
pub(crate) use http::{endpoint_origin, https_client};
pub(crate) use retry::own_retry_quota;
#[cfg(test)]
pub(crate) mod replay;
