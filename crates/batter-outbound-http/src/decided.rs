//! The closed outcome of an exchange that asks the application's decision after
//! connection setup and before handoff.

use crate::exchange::{
    Body, BodyFailure, ConnectFailure, NotDispatched, NotStarted, Response, StartRefusal,
    UnknownReason,
};
use std::fmt;

/// The application's answer when a decided exchange asks whether to hand its
/// request to the connection.
///
/// [`PreparedRequest::send_decided`](crate::PreparedRequest::send_decided) asks
/// only after connection setup succeeded. `Allow` arriving with no stop ready
/// while the connection is still running hands the request off. If the
/// exchange has stopped, or its own idle poll has seen the connection end, it
/// does not; the allow value comes back with the outcome either way (see
/// `send_decided`). `Refuse` hands nothing off and comes back as
/// [`DecidedExchange::Refused`]. What the decision checks stays with the
/// application.
///
/// `Debug` shows which verdict it is, never either value.
///
/// ```
/// use batter_outbound_http::Verdict;
///
/// // The application's own last check, for example a still-live key lease.
/// fn decide(lease_live: bool) -> Verdict<u64, &'static str> {
///     if lease_live { Verdict::Allow(7) } else { Verdict::Refuse("lease expired") }
/// }
/// assert!(matches!(decide(true), Verdict::Allow(7)));
/// assert_eq!(format!("{:?}", decide(false)), "Refuse(..)");
/// ```
pub enum Verdict<A, R> {
    /// Hand the request to the connection. The value returns with the outcome.
    Allow(A),
    /// Hand nothing off. The value returns as [`DecidedExchange::Refused`].
    Refuse(R),
}

impl<A, R> fmt::Debug for Verdict<A, R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Allow(_) => formatter.debug_tuple("Allow").field(&Elided).finish(),
            Self::Refuse(_) => formatter.debug_tuple("Refuse").field(&Elided).finish(),
        }
    }
}

/// What a decided exchange established, by where it stopped. Every variant is
/// local evidence about this attempt, never a statement about what the
/// provider did.
///
/// | Variant | The decision | The request |
/// | --- | --- | --- |
/// | `NotAsked` | Never invoked: the exchange stopped before invocation, or setup failed or timed out | Never handed off |
/// | `Undecided` | Invoked, still pending at cancellation or the exchange deadline, then dropped | Never handed off |
/// | `Refused` | Returned [`Verdict::Refuse`] | Never handed off |
/// | `AllowedUnsent` | Returned [`Verdict::Allow`], then the exchange had stopped or the connection had ended | Never handed off |
/// | `Handed` | Returned [`Verdict::Allow`] | Handed to the connection: [`Handed::Unknown`] or [`Handed::Responded`] |
///
/// The enum is exhaustive and must be used, like [`crate::Exchange`]. Every
/// variant for which [`DecidedExchange::proves_unsent`] holds carries evidence
/// that only this package constructs and that is not `Clone`: `NotAsked`'s
/// [`NotStarted`] or [`NotDispatched`], [`Undecided`], [`Refused`] and
/// [`AllowedUnsent`]. Code that wraps an exchange therefore cannot create
/// unsent proof from an interruption or from a value of its own, and no
/// variant can hold evidence of another state. The evidence is not tied to the
/// exchange that produced it or to the application value beside it: code that
/// holds a genuine outcome can move its evidence, once, into another outcome
/// value, as it can with `Exchange`'s `NotStarted` and `NotDispatched`.
///
/// ```compile_fail,E0451
/// use batter_outbound_http::{DecidedExchange, StartRefusal, Undecided};
/// let forged: DecidedExchange<(), ()> =
///     DecidedExchange::Undecided(Undecided { reason: StartRefusal::Cancelled });
/// ```
///
/// ```compile_fail,E0451
/// use batter_outbound_http::{DecidedExchange, Refused};
/// // A wrapper cannot claim a refusal that this package never observed.
/// let forged: DecidedExchange<(), &str> =
///     DecidedExchange::Refused("revoked", Refused { _sealed: () });
/// ```
///
/// ```compile_fail,E0061
/// use batter_outbound_http::DecidedExchange;
/// // The refusal value alone is not evidence.
/// let forged: DecidedExchange<(), &str> = DecidedExchange::Refused("revoked");
/// ```
///
/// ```compile_fail,E0451
/// use batter_outbound_http::{AllowedUnsent, DecidedExchange, UnsentReason};
/// let forged: DecidedExchange<(), ()> = DecidedExchange::AllowedUnsent(
///     (),
///     AllowedUnsent { reason: UnsentReason::ConnectionEnded },
/// );
/// ```
///
/// ```compile_fail,E0308
/// use batter_outbound_http::{DecidedExchange, Exchange, UnknownReason};
/// // A decision that was never asked cannot hold a handed-off outcome.
/// let invalid: DecidedExchange<(), ()> =
///     DecidedExchange::NotAsked(Exchange::Unknown(UnknownReason::Transport));
/// ```
///
/// ```compile_fail,E0308
/// use batter_outbound_http::{DecidedExchange, Handed, NotAsked};
/// // A handed-off outcome cannot carry unsent evidence.
/// fn relabel(evidence: NotAsked) -> DecidedExchange<(), ()> {
///     DecidedExchange::Handed((), Handed::Unknown(evidence))
/// }
/// ```
///
/// ```compile_fail,E0599
/// use batter_outbound_http::AllowedUnsent;
/// fn twice(evidence: AllowedUnsent) -> (AllowedUnsent, AllowedUnsent) {
///     (evidence.clone(), evidence)
/// }
/// ```
///
/// ```compile_fail,E0599
/// use batter_outbound_http::Refused;
/// fn twice(evidence: Refused) -> (Refused, Refused) {
///     (evidence.clone(), evidence)
/// }
/// ```
///
/// ```compile_fail,E0599
/// use batter_outbound_http::Undecided;
/// fn twice(evidence: Undecided) -> (Undecided, Undecided) {
///     (evidence.clone(), evidence)
/// }
/// ```
///
/// `Debug` shows the variant and the package's evidence, never `A`, `R`, URLs,
/// header values or bodies.
///
/// ```
/// use batter_outbound_http::{DecidedExchange, Handed, NotAsked, Response};
///
/// /// What the application's dispatch fence becomes after one decided exchange.
/// enum Fence { Released, Held, Settled }
///
/// /// This example's provider protocol: a 2xx answer whose body arrived whole
/// /// carries the receipt. A head without its body is not one, so the fence
/// /// stays held until the application reconciles.
/// fn is_receipt(response: &Response) -> bool {
///     response.status().is_success() && response.body().complete().is_some()
/// }
///
/// fn settle<A, R>(outcome: &DecidedExchange<A, R>) -> Fence {
///     match outcome {
///         // Nothing of this attempt was handed off.
///         DecidedExchange::NotAsked(_)
///         | DecidedExchange::Undecided(_)
///         | DecidedExchange::Refused(..)
///         | DecidedExchange::AllowedUnsent(..) => Fence::Released,
///         // The provider may have acted, or still may.
///         DecidedExchange::Handed(_, Handed::Unknown(_)) => Fence::Held,
///         // What a status and body mean is the application's reading.
///         DecidedExchange::Handed(_, Handed::Responded(response)) => {
///             if is_receipt(response) { Fence::Settled } else { Fence::Held }
///         }
///     }
/// }
///
/// /// As for the plain send, only a connection failure invites a new
/// /// preparation, with a backoff and a fresh budget check.
/// fn may_prepare_again<A, R>(outcome: &DecidedExchange<A, R>) -> bool {
///     matches!(outcome, DecidedExchange::NotAsked(NotAsked::NotDispatched(_)))
/// }
/// # let _ = (settle::<(), ()>, may_prepare_again::<(), ()>);
/// ```
#[must_use = "a decided exchange records whether the peer may have received the request"]
pub enum DecidedExchange<A, R> {
    /// The decision was never invoked: the entry budget was too short, or the
    /// exchange stopped before invocation, or connection setup failed or timed out.
    NotAsked(NotAsked),
    /// The decision was invoked and was still pending when cancellation or the
    /// exchange deadline arrived. Its future was dropped; nothing was handed
    /// off. Whatever it did before then is the application's to settle.
    Undecided(Undecided),
    /// The decision refused with its value. Nothing was handed off.
    Refused(R, Refused),
    /// The decision allowed the request, but the exchange had stopped or the
    /// connection had ended when the verdict arrived. Nothing was handed off.
    AllowedUnsent(A, AllowedUnsent),
    /// The decision allowed the request and it was handed to the connection.
    /// What followed is the same evidence as the plain send's.
    Handed(A, Handed),
}

impl<A, R> DecidedExchange<A, R> {
    /// `true` for every variant except [`DecidedExchange::Handed`]: the
    /// outcomes in which this attempt never handed its request to a
    /// connection, so it wrote no request bytes.
    ///
    /// Like [`crate::Exchange::proves_unsent`], it says nothing about earlier
    /// attempts or other requests in the same operation, nor about what the
    /// decision itself did.
    pub fn proves_unsent(&self) -> bool {
        !matches!(self, Self::Handed(..))
    }

    /// A stable, value-free label for logs and metrics, such as
    /// `"undecided.deadline"` or `"handed.responded"`. There are eighteen.
    pub fn label(&self) -> &'static str {
        match self {
            Self::NotAsked(NotAsked::NotStarted(refusal)) => match refusal.reason() {
                StartRefusal::DeadlineTooClose => "not_asked.deadline",
                StartRefusal::Cancelled => "not_asked.cancelled",
            },
            Self::NotAsked(NotAsked::NotDispatched(failure)) => match failure.failure() {
                ConnectFailure::TimedOut => "not_asked.connect_timeout",
                ConnectFailure::Failed => "not_asked.connect_failed",
            },
            Self::Undecided(undecided) => match undecided.reason {
                StartRefusal::DeadlineTooClose => "undecided.deadline",
                StartRefusal::Cancelled => "undecided.cancelled",
            },
            Self::Refused(..) => "refused",
            Self::AllowedUnsent(_, unsent) => match unsent.reason {
                UnsentReason::DeadlineTooClose => "allowed_unsent.deadline",
                UnsentReason::Cancelled => "allowed_unsent.cancelled",
                UnsentReason::ConnectionEnded => "allowed_unsent.connection_ended",
            },
            Self::Handed(_, Handed::Unknown(reason)) => match reason {
                UnknownReason::Deadline => "handed.unknown.deadline",
                UnknownReason::Cancelled => "handed.unknown.cancelled",
                UnknownReason::Transport => "handed.unknown.transport",
            },
            Self::Handed(_, Handed::Responded(response)) => match response.body {
                Body::Complete(_) => "handed.responded",
                Body::TooLarge => "handed.responded.body_too_large",
                Body::Failed(BodyFailure::Deadline) => "handed.responded.body_deadline",
                Body::Failed(BodyFailure::Cancelled) => "handed.responded.body_cancelled",
                Body::Failed(BodyFailure::Transport) => "handed.responded.body_transport",
            },
        }
    }
}

impl<A, R> fmt::Debug for DecidedExchange<A, R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAsked(evidence) => formatter.debug_tuple("NotAsked").field(evidence).finish(),
            Self::Undecided(evidence) => {
                formatter.debug_tuple("Undecided").field(evidence).finish()
            }
            Self::Refused(_, evidence) => formatter
                .debug_tuple("Refused")
                .field(&Elided)
                .field(evidence)
                .finish(),
            Self::AllowedUnsent(_, evidence) => formatter
                .debug_tuple("AllowedUnsent")
                .field(&Elided)
                .field(evidence)
                .finish(),
            Self::Handed(_, handed) => formatter
                .debug_tuple("Handed")
                .field(&Elided)
                .field(handed)
                .finish(),
        }
    }
}

/// Stands in for an application value that `Debug` never formats.
struct Elided;

impl fmt::Debug for Elided {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("..")
    }
}

/// Unsent evidence from before the decision was asked: the opaque values that
/// [`crate::Exchange::NotStarted`] and [`crate::Exchange::NotDispatched`]
/// carry for the plain send.
///
/// ```
/// use batter_outbound_http::{DecidedExchange, NotAsked, StartRefusal};
///
/// fn stopped_before_asking<A, R>(outcome: &DecidedExchange<A, R>) -> Option<StartRefusal> {
///     match outcome {
///         DecidedExchange::NotAsked(NotAsked::NotStarted(refusal)) => Some(refusal.reason()),
///         _ => None,
///     }
/// }
/// # let _ = stopped_before_asking::<(), ()>;
/// ```
#[derive(Debug)]
pub enum NotAsked {
    /// The entry budget was too short, or the exchange expired or was cancelled
    /// before the decision was invoked.
    NotStarted(NotStarted),
    /// Connection setup failed or its connect timeout elapsed.
    NotDispatched(NotDispatched),
}

/// Evidence that the decision was invoked and was still pending when the
/// exchange stopped, so its future was dropped and nothing was handed off.
///
/// Only this package constructs it, and it is not `Clone`.
///
/// ```
/// use batter_outbound_http::{DecidedExchange, StartRefusal};
///
/// fn interrupted_by_cancellation<A, R>(outcome: &DecidedExchange<A, R>) -> bool {
///     matches!(outcome, DecidedExchange::Undecided(undecided)
///         if undecided.reason() == StartRefusal::Cancelled)
/// }
/// # let _ = interrupted_by_cancellation::<(), ()>;
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Undecided {
    reason: StartRefusal,
}

impl Undecided {
    pub(crate) fn new(reason: StartRefusal) -> Self {
        Self { reason }
    }

    /// What stopped the exchange while the decision was pending:
    /// [`StartRefusal::Cancelled`], or [`StartRefusal::DeadlineTooClose`] when
    /// the exchange deadline passed.
    pub fn reason(&self) -> StartRefusal {
        self.reason
    }
}

/// Evidence that a decision this package asked refused, so nothing was handed
/// off. The refusal value is the application's, the first field of
/// [`DecidedExchange::Refused`]; this second field is the part no caller can
/// construct. Like the other evidence, it is not tied to its exchange or to
/// the value beside it; see [`DecidedExchange`].
///
/// Only this package constructs it, and it is not `Clone`. `Debug` shows only
/// its name.
///
/// ```
/// use batter_outbound_http::DecidedExchange;
///
/// // The refusal value is reachable by value and by reference.
/// fn refusal<A, R>(outcome: DecidedExchange<A, R>) -> Option<R> {
///     match outcome {
///         DecidedExchange::Refused(refusal, _evidence) => Some(refusal),
///         _ => None,
///     }
/// }
/// fn is_refusal<A, R: PartialEq>(outcome: &DecidedExchange<A, R>, expected: &R) -> bool {
///     matches!(outcome, DecidedExchange::Refused(refusal, _) if refusal == expected)
/// }
/// # let _ = (refusal::<(), ()>, is_refusal::<(), ()>);
/// ```
#[derive(PartialEq, Eq)]
pub struct Refused {
    _sealed: (),
}

impl Refused {
    pub(crate) fn new() -> Self {
        Self { _sealed: () }
    }
}

impl fmt::Debug for Refused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Refused")
    }
}

/// Evidence that the decision allowed the request and the exchange still did
/// not hand it off: a synchronous check after the verdict found the exchange
/// stopped or the connection ended.
///
/// Only this package constructs it, and it is not `Clone`.
///
/// ```
/// use batter_outbound_http::{DecidedExchange, UnsentReason};
///
/// fn connection_ended_first<A, R>(outcome: &DecidedExchange<A, R>) -> bool {
///     matches!(outcome, DecidedExchange::AllowedUnsent(_, unsent)
///         if unsent.reason() == UnsentReason::ConnectionEnded)
/// }
/// # let _ = connection_ended_first::<(), ()>;
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct AllowedUnsent {
    reason: UnsentReason,
}

impl AllowedUnsent {
    pub(crate) fn new(reason: UnsentReason) -> Self {
        Self { reason }
    }

    /// Why the allowed request was not handed off.
    pub fn reason(&self) -> UnsentReason {
        self.reason
    }
}

/// Why an allowed request was not handed off: what the exchange observed when
/// the verdict arrived, not which event happened first. Cancellation outranks
/// the deadline, and either outranks an ended connection, so a connection that
/// ended before the deadline passed still yields `DeadlineTooClose` once both
/// hold.
///
/// ```
/// use batter_outbound_http::UnsentReason;
///
/// fn describe(reason: UnsentReason) -> &'static str {
///     match reason {
///         UnsentReason::DeadlineTooClose => "the exchange deadline had passed at the verdict",
///         UnsentReason::Cancelled => "cancellation had been observed at the verdict",
///         UnsentReason::ConnectionEnded => "the connection had been seen to end before the verdict",
///     }
/// }
/// assert_eq!(
///     describe(UnsentReason::ConnectionEnded),
///     "the connection had been seen to end before the verdict"
/// );
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsentReason {
    /// The exchange deadline had passed when the verdict arrived.
    DeadlineTooClose,
    /// The operation context had been cancelled when the verdict arrived
    /// (`operation` feature).
    Cancelled,
    /// The exchange had seen the connection end before the verdict: its own
    /// idle poll of the connection had returned the peer's close, bytes the
    /// peer sent before any request, or a connection failure, such as a failed
    /// read or flush.
    ConnectionEnded,
}

/// What followed the handoff of an allowed request: the same evidence as
/// [`crate::Exchange::Unknown`] and [`crate::Exchange::Responded`].
///
/// ```
/// use batter_outbound_http::{Body, Handed, UnknownReason};
///
/// fn record(handed: &Handed) -> &'static str {
///     match handed {
///         Handed::Unknown(UnknownReason::Transport) => "transport failed after handoff",
///         Handed::Unknown(_) => "stopped after handoff",
///         Handed::Responded(response) => match response.body() {
///             Body::Complete(_) => "response",
///             Body::TooLarge | Body::Failed(_) => "status without a complete body",
///         },
///     }
/// }
/// assert_eq!(record(&Handed::Unknown(UnknownReason::Deadline)), "stopped after handoff");
/// ```
#[derive(Debug)]
pub enum Handed {
    /// The request may have reached the peer, and no response head that the
    /// HTTP client accepted arrived. It may also still reach the peer after
    /// this outcome is returned.
    Unknown(UnknownReason),
    /// A response head arrived. Its status may come from an intermediary, and
    /// it is kept even when the body then fails.
    Responded(Response),
}

#[cfg(test)]
mod tests;
