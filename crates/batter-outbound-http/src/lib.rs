//! Send-once outbound HTTP/1.1 exchanges returning exhaustive local dispatch evidence over
//! fresh TLS/TCP connections (no pools, redirects, proxies, or retries; requires Tokio with
//! time enabled). Body buffers are zeroed on drop; replay and reconciliation stay caller-owned.
//!
//! ```no_run
//! use batter_outbound_http::{
//!     Body, Client, ConnectTimeout, Exchange, Origin, ResponseLimit,
//!     http::{HeaderName, HeaderValue, Method, StatusCode},
//! };
//! use std::time::Duration;
//!
//! # async fn example(token: &str) -> Result<(), Box<dyn std::error::Error>> {
//! let client = Client::new(
//!     Origin::https("https://provider.example")?,
//!     ConnectTimeout::new(Duration::from_secs(5))?,
//! )?;
//! let request = client
//!     .request(Method::POST, ["v1", "effects"])
//!     .header(HeaderName::from_static("authorization"), HeaderValue::from_str(token)?)
//!     .json(&serde_json::json!({ "effect": "example" }))
//!     .prepare()?;
//! let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
//! match request.send(deadline, ResponseLimit::new(64 * 1024)?).await {
//!     // Provably unsent: the application may release its own dispatch fence.
//!     Exchange::NotStarted(_) | Exchange::NotDispatched(_) => {}
//!     // The provider may have acted: keep the fence and reconcile later.
//!     Exchange::Unknown(_) => {}
//!     // What a status and body mean is provider policy, decided here.
//!     Exchange::Responded(response) => match (response.status(), response.body()) {
//!         (StatusCode::OK, Body::Complete(_bytes)) => {}
//!         _ => {}
//!     },
//! }
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod client;
mod decided;
mod exchange;
mod limits;
#[cfg(feature = "operation")]
mod operation;
mod origin;
mod request;
mod send;
mod transport;

pub use bytes::Bytes;
/// The `http` 1.x types used in this package's public API.
pub use http;

pub use client::{Client, ClientError};
pub use decided::{
    AllowedUnsent, DecidedExchange, Handed, NotAsked, Refused, Undecided, UnsentReason, Verdict,
};
pub use exchange::{
    Body, BodyFailure, ConnectFailure, Exchange, NotDispatched, NotStarted, Response, StartRefusal,
    UnknownReason,
};
pub use limits::{ConnectTimeout, LimitError, ResponseLimit};
pub use origin::{Origin, OriginError};
pub use request::{PrepareError, PreparedRequest, RequestDraft};
pub use send::{MINIMUM_ATTEMPT, RESERVE};
