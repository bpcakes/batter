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
