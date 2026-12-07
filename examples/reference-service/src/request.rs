//! Application-owned trusted request metadata from [`axum::extract::ConnectInfo`].
//! Ignores forwarding/trace headers; handlers extract [`crate::delivery::OwnerId`] and
//! [`batter::operation::OperationContext`] separately as diagnostic and admission inputs.
//!
//! ```
//! use axum::Extension;
//! use batter::axum::AdmittedRequest;
//! use batter_example_reference_service::{
//!     delivery::OwnerId,
//!     request::TrustedRequestMetadata,
//! };
//!
//! async fn handle(
//!     Extension(owner): Extension<OwnerId>,
//!     Extension(metadata): Extension<TrustedRequestMetadata>,
//!     admitted: AdmittedRequest,
//! ) {
//!     let _authority = owner.as_uuid();
//!     let _request_id = metadata.correlation_id().as_str();
//!     let _direct_peer = metadata.peer().ip();
//!     let _remaining = admitted.context().remaining();
//! }
//! ```

use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::Response,
};
use batter::axum::{AdmittedRequest, CorrelationId, HttpFailure, render_infrastructure_failure};
use std::net::{IpAddr, SocketAddr};

/// Trusted IP from the accepted TCP socket, never from an HTTP header.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct TrustedPeer(IpAddr);

impl TrustedPeer {
    /// Return the direct peer IP for application-owned admission policy.
    #[must_use]
    pub const fn ip(self) -> IpAddr {
        self.0
    }
}

impl std::fmt::Debug for TrustedPeer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TrustedPeer([REDACTED])")
    }
}

/// Server-generated [`CorrelationId`] and native [`ConnectInfo<SocketAddr>`] peer metadata.
/// Created only by middleware or in-process `ConnectInfo` insertion; carries no authority
/// or deadline, and [`Self::correlation_id`] never falls back to headers.
#[derive(Clone)]
pub struct TrustedRequestMetadata {
    correlation_id: CorrelationId,
    peer: TrustedPeer,
}

impl TrustedRequestMetadata {
    /// Borrow the shared server-generated correlation value.
    #[must_use]
    pub const fn correlation_id(&self) -> &CorrelationId {
        &self.correlation_id
    }

    /// Return the trusted direct socket peer.
    #[must_use]
    pub const fn peer(&self) -> TrustedPeer {
        self.peer
    }
}

impl std::fmt::Debug for TrustedRequestMetadata {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TrustedRequestMetadata([REDACTED])")
    }
}

/// Explicit direct-peer trust policy for the production listener.
/// Trusts only the accepted socket peer IP and ignores all forwarding and trace headers.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrustedPeerPolicy {
    _private: (),
}

impl TrustedPeerPolicy {
    /// Select direct-socket peers without proxy-header interpretation.
    #[must_use]
    pub const fn direct() -> Self {
        Self { _private: () }
    }

    fn metadata(self, correlation_id: CorrelationId, peer: SocketAddr) -> TrustedRequestMetadata {
        TrustedRequestMetadata {
            correlation_id,
            peer: TrustedPeer(peer.ip()),
        }
    }
}

pub(crate) async fn install_trusted_request_metadata(
    State(policy): State<TrustedPeerPolicy>,
    admitted: AdmittedRequest,
    mut request: Request,
    next: Next,
) -> Response {
    request.extensions_mut().remove::<TrustedRequestMetadata>();
    let correlation_id = admitted.correlation_id().clone();
    let Some(peer) = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0)
    else {
        return render_infrastructure_failure(HttpFailure::Internal, Some(&correlation_id));
    };
    request
        .extensions_mut()
        .insert(policy.metadata(correlation_id, peer));
    next.run(request).await
}
