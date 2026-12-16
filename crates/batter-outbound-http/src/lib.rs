//! Send-once outbound HTTP/1.1 exchanges returning exhaustive local dispatch evidence over
//! fresh TLS/TCP connections (no pools, redirects, proxies, or retries; requires Tokio with
//! time enabled). Body buffers are zeroed on drop; replay and reconciliation stay caller-owned.
//!
//! ```no_run
//! use batter_outbound_http::{
//!     Client, ConnectTimeout, Exchange, Origin, ResponseLimit,
//!     http::{HeaderName, HeaderValue, Method, StatusCode},
//!     low_level,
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
//! match low_level::send(request, deadline, ResponseLimit::new(64 * 1024)?).await {
//!     // Provably unsent: the application may release its own dispatch fence.
//!     Exchange::NotStarted(_) | Exchange::NotDispatched(_) => {}
//!     // The provider may have acted, or the response body was incomplete: keep the fence.
//!     Exchange::Unknown(_) | Exchange::PartialResponse(_) => {}
//!     // Complete response head and body; what status and body mean is provider policy.
//!     Exchange::Responded(response) => match response.status() {
//!         StatusCode::OK => {
//!             let _bytes = response.body();
//!         }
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
pub mod low_level;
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
    BodyFailure, ConnectFailure, Exchange, IncompleteBody, NotDispatched, NotStarted,
    PartialResponse, Response, StartRefusal, UnknownReason,
};
pub use limits::{ConnectTimeout, LimitError, ResponseLimit};
pub use origin::{Origin, OriginError};
pub use request::{PrepareError, PreparedRequest, RequestDraft};
pub use send::{MINIMUM_ATTEMPT, RESERVE};
