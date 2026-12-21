use crate::exchange::{
    ConnectFailure, IncompleteBody, NotDispatched, NotStarted, PartialResponse, Response,
    StartRefusal, UnknownReason,
};
use std::fmt;

/// Application decision returned to `PreparedRequest::send_decided_in` (`operation` feature) or
/// [`crate::low_level::send_decided`] after connection setup. `Debug` shows only the variant name, never `A` or `R`.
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

/// Local outcome evidence established by a decided exchange.
/// Every variant except `Handed` carries un-cloneable, crate-constructed proof that this
/// attempt wrote no request bytes. `Debug` redacts `A`, `R`, URLs, headers, and bodies.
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
/// ```
/// use batter_outbound_http::{DecidedExchange, Handed, NotAsked, Response};
///
/// /// What the application's dispatch fence becomes after one decided exchange.
/// enum Fence { Released, Held, Settled }
///
/// /// This example's provider protocol: a complete 2xx answer carries the receipt.
/// /// An accepted head without its full body arrives as `Handed::PartialResponse`, so
/// /// the fence stays held until the application reconciles.
/// fn is_receipt(response: &Response) -> bool {
///     response.status().is_success()
/// }
///
/// fn settle<A, R>(outcome: &DecidedExchange<A, R>) -> Fence {
///     match outcome {
///         // Nothing of this attempt was handed off.
///         DecidedExchange::NotAsked(_)
///         | DecidedExchange::Undecided(_)
///         | DecidedExchange::Refused(..)
///         | DecidedExchange::AllowedUnsent(..) => Fence::Released,
///         // The provider may have acted, or the body was incomplete.
///         DecidedExchange::Handed(_, Handed::Unknown(_) | Handed::PartialResponse(_)) => Fence::Held,
///         // Complete response; what status and body mean is the application's reading.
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
    /// The decision future was still pending at stop/deadline and was dropped without
    /// handing off the request.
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
    /// `true` for every variant except [`DecidedExchange::Handed`], proving this attempt
    /// wrote no request bytes (without implying anything about other attempts or decisions).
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
            Self::Handed(_, Handed::PartialResponse(partial)) => match partial.failure {
                IncompleteBody::TooLarge => "handed.partial_response.too_large",
                IncompleteBody::Deadline => "handed.partial_response.deadline",
                IncompleteBody::Cancelled => "handed.partial_response.cancelled",
                IncompleteBody::Transport => "handed.partial_response.transport",
            },
            Self::Handed(_, Handed::Responded(_)) => "handed.responded",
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

struct Elided;

impl fmt::Debug for Elided {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("..")
    }
}

/// Opaque unsent evidence from before the decision was asked, wrapping
/// [`crate::Exchange::NotStarted`] or [`crate::Exchange::NotDispatched`].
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

/// Un-cloneable evidence that the decision was still pending when the exchange stopped
/// and was dropped without handoff.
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

    /// Why the exchange stopped while the decision was pending: [`StartRefusal::Cancelled`] or
    /// [`StartRefusal::DeadlineTooClose`].
    pub fn reason(&self) -> StartRefusal {
        self.reason
    }
}

/// Un-cloneable, crate-constructed evidence that the decision refused handoff for
/// [`DecidedExchange::Refused`]. `Debug` shows only the type name.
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

/// Un-cloneable, crate-constructed evidence that the decision allowed the request but
/// stop or connection end prevented handoff.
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

/// Why an allowed request was not handed off: cancellation outranks deadline, and both
/// outrank an ended connection.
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
    /// Idle connection polling observed peer close, unexpected pre-request bytes, or an
    /// I/O failure before handoff.
    ConnectionEnded,
}

/// What followed the handoff of an allowed request: the same evidence as
/// [`crate::Exchange::Unknown`], [`crate::Exchange::PartialResponse`], and
/// [`crate::Exchange::Responded`].
///
/// ```
/// use batter_outbound_http::{Handed, UnknownReason};
///
/// fn record(handed: &Handed) -> &'static str {
///     match handed {
///         Handed::Unknown(UnknownReason::Transport) => "transport failed after handoff",
///         Handed::Unknown(_) => "stopped after handoff",
///         Handed::PartialResponse(_) => "status without a complete body",
///         Handed::Responded(_) => "response",
///     }
/// }
/// assert_eq!(record(&Handed::Unknown(UnknownReason::Deadline)), "stopped after handoff");
/// ```
/// ```compile_fail,E0308
/// use batter_outbound_http::{Handed, PartialResponse};
///
/// fn cannot_treat_partial_as_handed_responded(partial: PartialResponse) -> Handed {
///     Handed::Responded(partial)
/// }
/// ```
#[derive(Debug)]
pub enum Handed {
    /// The request may have reached the peer (or still arrive later), and no accepted response
    /// head arrived.
    Unknown(UnknownReason),
    /// A response head arrived, but reading the body stopped early or exceeded
    /// [`crate::ResponseLimit`].
    PartialResponse(PartialResponse),
    /// A complete response head and body arrived within [`crate::ResponseLimit`]
    /// (close-delimited bodies cannot detect truncation).
    Responded(Response),
}

#[cfg(test)]
mod tests;
