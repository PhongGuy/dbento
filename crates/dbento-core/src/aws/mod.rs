//! Region, credential and HTTP helpers shared by the AWS engines.

mod cancel;
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "wired into the clients in Part 2")
)]
pub(crate) mod chain;
mod creds;
#[cfg(test)]
pub(crate) mod fake;
mod http;
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "wired into the clients in Part 2")
)]
pub(crate) mod identity;
mod retry;
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "read by the clients and their error mapping in Part 2"
    )
)]
pub(crate) mod seeded;

pub(crate) use cancel::AwsCancel;
pub(crate) use creds::{AwsCredentials, resolve_credentials, resolve_region};
pub(crate) use http::{endpoint_origin, https_client};
pub(crate) use retry::own_retry_quota;
#[cfg(test)]
pub(crate) mod replay;
