use super::VerificationError;

// Most rows one catalog query of a verification may return. Rights count one
// row per grantee, privilege and object, so the logins of an application
// multiply its columns here.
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
