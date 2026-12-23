use super::VerificationError;

// Objects read by one catalog query. A verification repeats the query until it
// has read them all, in its one snapshot, so this bounds a result, not a database.
pub(super) const PORTION: usize = 2_000;

/// Reads a catalog ordered by OID, one [`PORTION`] after the other. PostgreSQL
/// never assigns OID 0, so the first portion starts after it.
#[derive(Debug, Default)]
pub(super) struct OidCursor {
    after: i64,
    finished: bool,
}

impl OidCursor {
    /// The OID the next portion starts after, until a portion was empty.
    pub(super) fn next(&self) -> Option<i64> {
        (!self.finished).then_some(self.after)
    }

    pub(super) fn read(&mut self, oids: impl Iterator<Item = i64>) {
        match oids.max() {
            Some(last) => self.after = last,
            None => self.finished = true,
        }
    }
}

// Most rows a query may return whose object has no portions: a ledger's
// columns, the settings of SECURITY DEFINER routines and reachable ownership.
pub(super) const MAX_CATALOG_ROWS: usize = 100_000;

// Each query's `LIMIT`: one row over the bound shows that it was passed.
pub(super) const CATALOG_ROW_SENTINEL: i64 = MAX_CATALOG_ROWS as i64 + 1;

// Reject the sentinel before any truncated result is evaluated.
pub(super) fn bounded_rows<T>(
    catalog: &'static str,
    rows: Vec<T>,
) -> Result<Vec<T>, VerificationError> {
    if rows.len() > MAX_CATALOG_ROWS {
        Err(VerificationError::CatalogRows {
            catalog,
            limit: MAX_CATALOG_ROWS,
        })
    } else {
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqlxFailure;
    use batter_core::RedactedDiagnostic;
    use std::error::Error;

    #[test]
    fn an_oid_cursor_continues_after_the_last_oid_until_a_portion_is_empty() {
        let mut cursor = OidCursor::default();
        assert_eq!(cursor.next(), Some(0));
        cursor.read([7, 9].into_iter());
        assert_eq!(cursor.next(), Some(9));
        cursor.read([12].into_iter());
        assert_eq!(cursor.next(), Some(12));
        cursor.read([].into_iter());
        assert_eq!(cursor.next(), None);
    }

    #[test]
    fn overflow_sentinel_never_becomes_a_partial_catalog_and_names_it() {
        assert_eq!(CATALOG_ROW_SENTINEL, 100_001);
        assert_eq!(
            bounded_rows("pg_class", vec![0u8; 100_000]).unwrap().len(),
            100_000
        );
        let error = bounded_rows("pg_class", vec![0u8; 100_001]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "PostgreSQL verification catalog capacity exceeded: pg_class returned more than 100000 rows"
        );
        assert_eq!(format!("{error:?}"), "VerificationError::CatalogRows");
        assert!(error.source().is_none());
        let cause = error.diagnostic_cause();
        assert_eq!(cause.code, "sqlx.verification_catalog_capacity");
        assert_eq!(
            cause.summary,
            "PostgreSQL verification catalog capacity exceeded"
        );
        let rollback = VerificationError::Rollback {
            primary: Some(Box::new(error)),
            source: SqlxFailure::from(sqlx::Error::PoolClosed),
        };
        assert_eq!(
            rollback.diagnostic_cause().code,
            "sqlx.verification_rollback_failed"
        );
    }
}
