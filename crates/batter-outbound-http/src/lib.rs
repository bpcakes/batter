//! Send-once outbound HTTP/1.1 exchanges returning exhaustive local dispatch evidence over
//! fresh TLS/TCP connections (no pools, redirects, proxies, or retries; requires Tokio time).
//! Prefer `PreparedRequest::send_in` / `send_decided_in` (`operation` feature) over [`low_level`].
//!
//! ```no_run
//! # #[cfg(feature = "operation")]
//! # async fn example(token: &str) -> Result<(), Box<dyn std::error::Error>> {
//! use batter_core::operation::OperationOwner;
//! use batter_outbound_http::{
//!     Client, ConnectTimeout, Exchange, Origin, ResponseLimit,
//!     http::{HeaderName, HeaderValue, Method, StatusCode},
//! };
//! use std::time::Duration;
//!
//! let client = Client::new(
//!     Origin::https("https://provider.example")?,
//!     ConnectTimeout::new(Duration::from_secs(5))?,
//! )?;
//! let request = client
//!     .request(Method::POST, ["v1", "effects"])
//!     .header(HeaderName::from_static("authorization"), HeaderValue::from_str(token)?)
//!     .json(&serde_json::json!({ "effect": "example" }))
//!     .prepare()?;
//! let context = OperationOwner::new(Duration::from_secs(10))?.into_context();
//! let phases = context.reserve_finalization(Duration::from_millis(500))?;
//! match request.send_in(phases.work(), ResponseLimit::new(64 * 1024)?).await {
//!     // Provably unsent: the application may release its own dispatch fence.
//!     Exchange::NotStarted(_) | Exchange::NotDispatched(_) => {}
//!     // The provider may have acted, or the response body was incomplete: keep the fence.
//!     Exchange::Unknown(_) | Exchange::PartialResponse(_) => {}
//!     // Complete response head and body; what status and body mean is provider policy.
//!     Exchange::Responded(response) => match response.status() {
//!         StatusCode::OK => {
//!             let _bytes = response.body().as_slice();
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
    ConnectFailure, Exchange, IncompleteBody, NotDispatched, NotStarted, PartialResponse, Response,
    ResponseBody, StartRefusal, UnknownReason,
};
pub use limits::{ConnectTimeout, LimitError, ResponseLimit};
pub use origin::{Origin, OriginError};
pub use request::{PrepareError, PreparedRequest, RequestDraft};
pub use send::{MINIMUM_ATTEMPT, RESERVE};
