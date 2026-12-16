use super::*;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, StatusCode};
use std::collections::HashSet;

const GRANT: &str = "grant-marker-c7";
const REFUSAL: &str = "refusal-marker-d8";
const RECEIVED: &str = "received-marker-e9";

fn responded(body: Bytes) -> Handed {
    let mut headers = HeaderMap::new();
    let mut value = HeaderValue::from_static(RECEIVED);
    value.set_sensitive(true);
    headers.insert("x-echo", value);
    Handed::Responded(Response {
        status: StatusCode::OK,
        headers,
        body,
    })
}

fn partial(failure: IncompleteBody) -> Handed {
    let mut headers = HeaderMap::new();
    let mut value = HeaderValue::from_static(RECEIVED);
    value.set_sensitive(true);
    headers.insert("x-echo", value);
    Handed::PartialResponse(PartialResponse {
        status: StatusCode::OK,
        headers,
        failure,
    })
}

fn every_outcome() -> Vec<DecidedExchange<String, String>> {
    let grant = || GRANT.to_owned();
    vec![
        DecidedExchange::NotAsked(NotAsked::NotStarted(NotStarted::new(
            StartRefusal::DeadlineTooClose,
        ))),
        DecidedExchange::NotAsked(NotAsked::NotStarted(NotStarted::new(
            StartRefusal::Cancelled,
        ))),
        DecidedExchange::NotAsked(NotAsked::NotDispatched(NotDispatched::new(
            ConnectFailure::TimedOut,
        ))),
        DecidedExchange::NotAsked(NotAsked::NotDispatched(NotDispatched::new(
            ConnectFailure::Failed,
        ))),
        DecidedExchange::Undecided(Undecided::new(StartRefusal::DeadlineTooClose)),
        DecidedExchange::Undecided(Undecided::new(StartRefusal::Cancelled)),
        DecidedExchange::Refused(REFUSAL.to_owned(), Refused::new()),
        DecidedExchange::AllowedUnsent(grant(), AllowedUnsent::new(UnsentReason::DeadlineTooClose)),
        DecidedExchange::AllowedUnsent(grant(), AllowedUnsent::new(UnsentReason::Cancelled)),
        DecidedExchange::AllowedUnsent(grant(), AllowedUnsent::new(UnsentReason::ConnectionEnded)),
        DecidedExchange::Handed(grant(), Handed::Unknown(UnknownReason::Deadline)),
        DecidedExchange::Handed(grant(), Handed::Unknown(UnknownReason::Cancelled)),
        DecidedExchange::Handed(grant(), Handed::Unknown(UnknownReason::Transport)),
        DecidedExchange::Handed(grant(), responded(Bytes::from(RECEIVED))),
        DecidedExchange::Handed(grant(), partial(IncompleteBody::TooLarge)),
        DecidedExchange::Handed(
            grant(),
            partial(IncompleteBody::Failed(BodyFailure::Deadline)),
        ),
        DecidedExchange::Handed(
            grant(),
            partial(IncompleteBody::Failed(BodyFailure::Cancelled)),
        ),
        DecidedExchange::Handed(
            grant(),
            partial(IncompleteBody::Failed(BodyFailure::Transport)),
        ),
    ]
}

#[test]
fn eighteen_stable_labels_name_where_the_exchange_stopped() {
    let labels: Vec<_> = every_outcome().iter().map(DecidedExchange::label).collect();
    assert_eq!(
        labels,
        [
            "not_asked.deadline",
            "not_asked.cancelled",
            "not_asked.connect_timeout",
            "not_asked.connect_failed",
            "undecided.deadline",
            "undecided.cancelled",
            "refused",
            "allowed_unsent.deadline",
            "allowed_unsent.cancelled",
            "allowed_unsent.connection_ended",
            "handed.unknown.deadline",
            "handed.unknown.cancelled",
            "handed.unknown.transport",
            "handed.responded",
            "handed.responded.body_too_large",
            "handed.responded.body_deadline",
            "handed.responded.body_cancelled",
            "handed.responded.body_transport",
        ],
        "label table changed"
    );
    assert_eq!(
        labels.iter().collect::<HashSet<_>>().len(),
        labels.len(),
        "labels must be distinct"
    );
}

#[test]
fn only_a_handed_off_request_lacks_unsent_proof() {
    for outcome in every_outcome() {
        assert_eq!(
            outcome.proves_unsent(),
            !matches!(outcome, DecidedExchange::Handed(..)),
            "{}",
            outcome.label()
        );
    }
}

#[test]
fn debug_never_formats_application_or_received_values() {
    for outcome in every_outcome() {
        for rendered in [format!("{outcome:?}"), format!("{outcome:#?}")] {
            for marker in [GRANT, REFUSAL, RECEIVED] {
                assert!(!rendered.contains(marker), "{marker} leaked: {rendered}");
            }
        }
    }
    assert_eq!(
        format!(
            "{:?}",
            DecidedExchange::<String, String>::AllowedUnsent(
                GRANT.to_owned(),
                AllowedUnsent::new(UnsentReason::ConnectionEnded),
            )
        ),
        "AllowedUnsent(.., AllowedUnsent { reason: ConnectionEnded })",
        "redacted shape"
    );
    let refused = DecidedExchange::<String, String>::Refused(REFUSAL.to_owned(), Refused::new());
    assert_eq!(
        format!("{refused:?}"),
        "Refused(.., Refused)",
        "redacted shape"
    );
    let verdicts: [Verdict<String, String>; 2] = [
        Verdict::Allow(GRANT.to_owned()),
        Verdict::Refuse(REFUSAL.to_owned()),
    ];
    let rendered: Vec<_> = verdicts
        .iter()
        .map(|verdict| format!("{verdict:?}"))
        .collect();
    assert_eq!(rendered, ["Allow(..)", "Refuse(..)"], "redacted verdicts");
}
