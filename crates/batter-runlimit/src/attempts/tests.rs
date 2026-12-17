use super::*;
use runlimit_core::Delay;
use std::{convert::Infallible, time::Duration};

#[test]
fn output_debug_never_formats_application_payloads() {
    struct Secret;
    let accepted: Authentication<_, Secret> = Authentication::Accepted(Secret);
    let rejected: Authentication<Secret, _> = Authentication::Rejected(Secret);
    assert_eq!(
        format!("{accepted:?}"),
        "Authentication::Accepted",
        "accepted debug must omit payload"
    );
    assert_eq!(
        format!("{rejected:?}"),
        "Authentication::Rejected",
        "rejected debug must omit payload"
    );
}

#[test]
fn native_attempt_denials_split_lease_throttling_from_storage_capacity() {
    let delay = Delay::new(Duration::from_secs(5));
    let busy: AttemptError<(), (), Infallible, Infallible> =
        map_denial(AttemptDenial::Busy { retry_after: delay });
    assert!(
        matches!(busy, AttemptError::Denied(LeaseDenial::Busy { retry_after }) if retry_after == delay),
        "busy denial must map to LeaseDenial::Busy"
    );
    assert_eq!(
        format!("{busy} {busy:?}"),
        "AttemptError::Denied AttemptError::Denied",
        "denied formatting must be redacted"
    );
    assert!(busy.source().is_none(), "denied error has no source");

    let backoff: AttemptError<(), (), Infallible, Infallible> =
        map_denial(AttemptDenial::Backoff { retry_after: delay });
    assert!(
        matches!(backoff, AttemptError::Denied(LeaseDenial::Backoff { retry_after }) if retry_after == delay),
        "backoff denial must map to LeaseDenial::Backoff"
    );

    let storage: AttemptError<(), (), Infallible, Infallible> =
        map_denial(AttemptDenial::StorageCapacity);
    assert!(
        matches!(storage, AttemptError::StorageCapacity),
        "storage exhaustion must map to AttemptError::StorageCapacity"
    );
    assert_eq!(
        format!("{storage} {storage:?}"),
        "AttemptError::StorageCapacity AttemptError::StorageCapacity",
        "storage capacity formatting must be distinct"
    );
    assert!(
        storage.source().is_none(),
        "storage capacity error has no source"
    );
}
