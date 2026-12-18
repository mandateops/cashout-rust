//! The HTTP mechanics both rails share: one client per provider, a per-attempt deadline, and the
//! mapping of transport failures to attempt ends.

use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde_json::Value;
use tokio::time::Instant;

use crate::lifecycle::AttemptEnd;

/// Replies larger than this are not read; they count as malformed.
const REPLY_LIMIT_BYTES: usize = 64 * 1024;

/// Builds a provider client that never follows redirects, so a reply cannot steer a request to
/// another host.
///
/// # Errors
/// [`reqwest::Error`] when the TLS backend cannot start.
pub fn client() -> Result<Client, reqwest::Error> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

/// Time left before `deadline`, or `None` when it has passed.
#[must_use]
pub fn remaining(deadline: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    (!left.is_zero()).then_some(left)
}

/// A reply read in full: status and JSON body, or `None` for a body that is not JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// HTTP status.
    pub status: StatusCode,
    /// Parsed body.
    pub body: Option<Value>,
}

/// How a request failed in transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportFailure {
    /// No connection was established: the request never left.
    NotDelivered,
    /// The request may have been delivered; how it ended.
    Indeterminate(AttemptEnd),
}

/// Sends `request` and reads its reply within `timeout`.
///
/// # Errors
/// [`TransportFailure`] distinguishing a request that never left from one that may have.
pub async fn exchange(
    request: reqwest::RequestBuilder,
    timeout: Duration,
) -> Result<Reply, TransportFailure> {
    let mut response = request.timeout(timeout).send().await.map_err(classify)?;
    let status = response.status();
    let mut bytes = Vec::new();
    // Reads chunk by chunk and stops at the limit, so an oversized reply is never held in full.
    while let Some(chunk) = response.chunk().await.map_err(classify)? {
        if !within_limit(bytes.len(), chunk.len()) {
            return Ok(Reply { status, body: None });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Reply {
        status,
        body: serde_json::from_slice(&bytes).ok(),
    })
}

/// Whether `read` bytes plus a `chunk` more stay within [`REPLY_LIMIT_BYTES`].
fn within_limit(read: usize, chunk: usize) -> bool {
    read.checked_add(chunk)
        .is_some_and(|total| total <= REPLY_LIMIT_BYTES)
}

fn classify(error: reqwest::Error) -> TransportFailure {
    if error.is_connect() {
        TransportFailure::NotDelivered
    } else if error.is_timeout() {
        TransportFailure::Indeterminate(AttemptEnd::Timeout)
    } else {
        TransportFailure::Indeterminate(AttemptEnd::ConnectionLost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_limit_is_inclusive_and_overflow_safe() {
        assert!(within_limit(0, REPLY_LIMIT_BYTES));
        assert!(within_limit(REPLY_LIMIT_BYTES - 1, 1));
        assert!(!within_limit(REPLY_LIMIT_BYTES, 1));
        assert!(!within_limit(usize::MAX, 1));
    }

    #[tokio::test]
    async fn oversized_reply_is_read_no_further_than_the_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free local port is available");
        let address = listener
            .local_addr()
            .expect("a bound listener has an address");
        let oversized = "x".repeat(REPLY_LIMIT_BYTES + 1);
        let router = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let body = oversized.clone();
                async move { body }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, router).await });
        let client = client().expect("the HTTP client starts");
        let reply = exchange(
            client.get(format!("http://{address}/")),
            Duration::from_secs(5),
        )
        .await
        .expect("the local server answers");
        assert_eq!(
            reply,
            Reply {
                status: StatusCode::OK,
                body: None
            }
        );
    }
}
