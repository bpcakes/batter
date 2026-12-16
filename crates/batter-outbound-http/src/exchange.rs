use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use std::fmt;

/// Local transport evidence for a single send attempt, never proof of provider state.
/// Only this crate constructs [`NotStarted`] and [`NotDispatched`].
///
/// ```compile_fail,E0451
/// use batter_outbound_http::{Exchange, NotStarted, StartRefusal};
/// let forged = Exchange::NotStarted(NotStarted { reason: StartRefusal::Cancelled });
/// ```
#[must_use = "an exchange records whether the peer may have received the request"]
#[derive(Debug)]
pub enum Exchange {
    /// The request was never handed to an HTTP connection.
    NotStarted(NotStarted),
    /// Connection establishment failed, so this attempt wrote no request bytes.
    NotDispatched(NotDispatched),
    /// The request may have reached the peer (or still arrive later) without an accepted
    /// response head; reconciliation must tolerate late arrival.
    Unknown(UnknownReason),
    /// A response head arrived, but reading the body stopped early or exceeded
    /// [`crate::ResponseLimit`]; treat the remote effect as unconfirmed.
    PartialResponse(PartialResponse),
    /// A complete response head and body arrived within [`crate::ResponseLimit`].
    /// Its status may still come from an intermediary; provider policy decides its meaning.
    Responded(Response),
}

impl Exchange {
    /// `true` only for [`Exchange::NotStarted`] and [`Exchange::NotDispatched`], proving this
    /// attempt wrote no bytes; it says nothing about prior attempts.
    pub fn proves_unsent(&self) -> bool {
        matches!(self, Self::NotStarted(_) | Self::NotDispatched(_))
    }

    /// A stable, value-free label for logs and metrics, such as
    /// `"not_dispatched.connect_failed"` or `"responded.body_too_large"`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::NotStarted(refusal) => match refusal.reason {
                StartRefusal::DeadlineTooClose => "not_started.deadline",
                StartRefusal::Cancelled => "not_started.cancelled",
            },
            Self::NotDispatched(failure) => match failure.failure {
                ConnectFailure::TimedOut => "not_dispatched.connect_timeout",
                ConnectFailure::Failed => "not_dispatched.connect_failed",
            },
            Self::Unknown(UnknownReason::Deadline) => "unknown.deadline",
            Self::Unknown(UnknownReason::Cancelled) => "unknown.cancelled",
            Self::Unknown(UnknownReason::Transport) => "unknown.transport",
            Self::PartialResponse(partial) => match partial.failure {
                IncompleteBody::TooLarge => "responded.body_too_large",
                IncompleteBody::Failed(BodyFailure::Deadline) => "responded.body_deadline",
                IncompleteBody::Failed(BodyFailure::Cancelled) => "responded.body_cancelled",
                IncompleteBody::Failed(BodyFailure::Transport) => "responded.body_transport",
            },
            Self::Responded(_) => "responded",
        }
    }
}

/// Evidence that the request was never handed to an HTTP connection.
///
/// Only this package constructs it, and it is not `Clone`.
#[derive(Debug, PartialEq, Eq)]
pub struct NotStarted {
    reason: StartRefusal,
}

impl NotStarted {
    pub(crate) fn new(reason: StartRefusal) -> Self {
        Self { reason }
    }

    /// Why the exchange did not start.
    pub fn reason(&self) -> StartRefusal {
        self.reason
    }
}

/// Evidence that connection setup failed before any request byte of this attempt was
/// written. Crate-constructed only and not `Clone`.
#[derive(Debug, PartialEq, Eq)]
pub struct NotDispatched {
    failure: ConnectFailure,
}

impl NotDispatched {
    pub(crate) fn new(failure: ConnectFailure) -> Self {
        Self { failure }
    }

    /// How connection establishment failed.
    pub fn failure(&self) -> ConnectFailure {
        self.failure
    }
}

/// Why an exchange did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartRefusal {
    /// Less than `RESERVE + MINIMUM_ATTEMPT` remained at entry, or the
    /// exchange deadline expired before handoff to the connection.
    DeadlineTooClose,
    /// The operation context was cancelled before handoff (`operation` feature).
    Cancelled,
}

/// How connection establishment failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    /// The [`crate::ConnectTimeout`] or OS connect timeout elapsed during connection setup.
    TimedOut,
    /// DNS resolution, TCP connection, TLS handshake, or HTTP/1 setup failed.
    Failed,
}

/// Why a possibly sent request has no response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownReason {
    /// The exchange deadline passed after handoff, before a response head arrived.
    Deadline,
    /// The operation context was cancelled after handoff (`operation` feature).
    Cancelled,
    /// The connection failed, closed before a complete response head, or delivered an
    /// unaccepted head after handoff; conservatively treated as unknown even if unwritten.
    Transport,
}

/// A complete response head and body received within [`crate::ResponseLimit`] (close-delimited
/// bodies cannot detect truncation). The crate zeroes the underlying buffer when the last
/// [`Bytes`] handle drops; copies made by the caller are not wiped.
///
/// ```compile_fail,E0308
/// use batter_outbound_http::{Exchange, PartialResponse};
///
/// fn cannot_treat_partial_as_complete(partial: PartialResponse) -> Exchange {
///     Exchange::Responded(partial)
/// }
/// ```
pub struct Response {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl Response {
    /// The received status code.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The received headers. Every value is marked sensitive, so `Debug` output
    /// of the map hides it.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The complete received body bytes, with chunked framing removed.
    pub fn body(&self) -> &Bytes {
        &self.body
    }

    /// Take the status, headers, and complete body bytes.
    pub fn into_parts(self) -> (StatusCode, HeaderMap, Bytes) {
        (self.status, self.headers, self.body)
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Response")
            .field("status", &self.status.as_u16())
            .field("headers", &self.headers.len())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// A received response head whose body was truncated, failed, or exceeded [`crate::ResponseLimit`].
pub struct PartialResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) failure: IncompleteBody,
}

impl PartialResponse {
    /// The received status code from the response head.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The received headers. Every value is marked sensitive, so `Debug` output
    /// of the map hides it.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Why reading the body did not complete.
    pub fn failure(&self) -> IncompleteBody {
        self.failure
    }

    /// Take the status, headers, and incomplete-body reason.
    pub fn into_parts(self) -> (StatusCode, HeaderMap, IncompleteBody) {
        (self.status, self.headers, self.failure)
    }
}

impl fmt::Debug for PartialResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PartialResponse")
            .field("status", &self.status.as_u16())
            .field("headers", &self.headers.len())
            .field("failure", &self.failure)
            .finish()
    }
}

/// Why reading a response body did not produce a complete [`Response`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncompleteBody {
    /// The declared or streamed length exceeded the [`crate::ResponseLimit`].
    TooLarge,
    /// Reading stopped before the end of the body.
    Failed(BodyFailure),
}

/// Why reading a body stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyFailure {
    /// The exchange deadline passed while reading.
    Deadline,
    /// The operation context was cancelled while reading (`operation` feature).
    Cancelled,
    /// The connection failed, or the body ended before its declared length.
    Transport,
}
