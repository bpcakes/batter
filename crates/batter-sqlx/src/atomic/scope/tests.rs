//! The continuity checker without a server: a reading of the original XID
//! identifies the transaction only with its original isolation and access
//! mode, and the boundary outranks both modes.
use super::*;

fn reading(xid: Option<&str>, isolation: &str, read_only: &str) -> Continuity {
    Continuity {
        xid: xid.map(str::to_owned),
        isolation: isolation.to_owned(),
        read_only: read_only.to_owned(),
    }
}

#[test]
fn the_original_xid_with_a_changed_mode_is_a_change() {
    assert!(
        reading(Some("7"), "read committed", "off")
            .check("7")
            .is_ok(),
        "the original transaction"
    );
    for isolation in ["repeatable read", "serializable", "read uncommitted"] {
        assert!(
            matches!(
                reading(Some("7"), isolation, "off").check("7"),
                Err(PgTransactionError::TransactionIsolationChanged)
            ),
            "{isolation}"
        );
    }
    assert!(
        matches!(
            reading(Some("7"), "read committed", "on").check("7"),
            Err(PgTransactionError::TransactionAccessChanged)
        ),
        "a read-only transaction"
    );
    assert!(
        matches!(
            reading(Some("7"), "serializable", "on").check("7"),
            Err(PgTransactionError::TransactionIsolationChanged)
        ),
        "isolation is compared before access"
    );
}

#[test]
fn another_or_no_transaction_outranks_the_modes() {
    for xid in [None, Some("8")] {
        assert!(
            matches!(
                reading(xid, "serializable", "on").check("7"),
                Err(PgTransactionError::TransactionBoundaryLost)
            ),
            "{xid:?}"
        );
    }
}

// The three profile parts one observation can hold.
fn withheld() -> ProfileReading {
    ProfileReading::Withheld
}
fn matched() -> ProfileReading {
    ProfileReading::Evaluated(Ok(()))
}
fn drifted() -> ProfileReading {
    ProfileReading::Evaluated(Err(sqlx::Error::RowNotFound))
}

// A closed gate is the answer for a changed transaction, never a failure of
// its own; whatever the profile part holds, the change is what is reported.
#[test]
fn a_changed_transaction_outranks_every_profile_part() {
    for part in [withheld, matched, drifted] {
        assert!(matches!(
            reading(Some("8"), "read committed", "off").check_profiled("7", part()),
            Err(PgTransactionError::TransactionBoundaryLost)
        ));
        assert!(matches!(
            reading(Some("7"), "serializable", "off").check_profiled("7", part()),
            Err(PgTransactionError::TransactionIsolationChanged)
        ));
        assert!(matches!(
            reading(Some("7"), "read committed", "on").check_profiled("7", part()),
            Err(PgTransactionError::TransactionAccessChanged)
        ));
    }
}

// In the original transaction the gate was open: matching facts pass, drift
// is a native failure, and facts the server withheld are one too.
#[test]
fn the_original_transaction_is_decided_by_its_evaluated_facts() {
    let original = reading(Some("7"), "read committed", "off");
    assert!(original.check_profiled("7", matched()).is_ok());
    assert!(matches!(
        original.check_profiled("7", drifted()),
        Err(PgTransactionError::Query(_))
    ));
    assert!(matches!(
        original.check_profiled("7", withheld()),
        Err(PgTransactionError::Query(_))
    ));
}
