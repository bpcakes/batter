use super::{CatalogError, LiveObject};
use sqlx::PgConnection;
use std::sync::atomic::{AtomicU64, Ordering};

// 10x manifest bound because routine resolution returns all overloads.
pub(super) const MAX_CATALOG_ROWS: usize = 2_000_000;
pub(super) const PORTION: usize = 2_000;
// Matches authority verification's routine-signature memory budget.
pub(super) const MAX_ROUTINE_SIGNATURE_BYTES: usize = 256 * 1024 * 1024;
const MAX_CURSOR_NAME_ATTEMPTS: usize = 10_001;
static NEXT_CURSOR_ID: AtomicU64 = AtomicU64::new(0);

pub(super) fn charge_catalog_rows(seen: &mut usize, added: usize) -> Result<(), CatalogError> {
    *seen = seen.saturating_add(added);
    if *seen > MAX_CATALOG_ROWS {
        return Err(CatalogError::Capacity);
    }
    Ok(())
}

pub(super) fn charge_routine_signature_bytes(
    used: &mut usize,
    signature_len: usize,
) -> Result<(), CatalogError> {
    let entry_bytes = signature_len
        .saturating_add(std::mem::size_of::<String>())
        .saturating_add(std::mem::size_of::<LiveObject>());
    *used = used.saturating_add(entry_bytes);
    if *used > MAX_ROUTINE_SIGNATURE_BYTES {
        return Err(CatalogError::Capacity);
    }
    Ok(())
}

pub(super) async fn available_cursor_name(
    connection: &mut PgConnection,
) -> Result<String, CatalogError> {
    for _ in 0..MAX_CURSOR_NAME_ATTEMPTS {
        let id = NEXT_CURSOR_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("batter_managed_catalog_{id}");
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_cursors WHERE name = $1)",
        )
        .bind(&name)
        .fetch_one(&mut *connection)
        .await?;
        if !exists {
            return Ok(name);
        }
    }
    Err(CatalogError::Capacity)
}

async fn close_cursor(connection: &mut PgConnection, cursor: &str) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!("CLOSE {cursor}")))
        .persistent(false)
        .execute(connection)
        .await
        .map(|_| ())
}

pub(super) async fn finish_cursor<T>(
    connection: &mut PgConnection,
    cursor: &str,
    result: Result<T, CatalogError>,
) -> Result<T, CatalogError> {
    match result {
        Ok(value) => {
            close_cursor(connection, cursor).await?;
            Ok(value)
        }
        Err(CatalogError::Capacity) => {
            let _ = close_cursor(connection, cursor).await;
            Err(CatalogError::Capacity)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_resolution_enforces_cumulative_row_and_signature_byte_bounds() {
        let mut rows = MAX_CATALOG_ROWS - 1;
        charge_catalog_rows(&mut rows, 1).unwrap();
        assert!(matches!(
            charge_catalog_rows(&mut rows, 1),
            Err(CatalogError::Capacity)
        ));

        let mut bytes = MAX_ROUTINE_SIGNATURE_BYTES
            - std::mem::size_of::<String>()
            - std::mem::size_of::<LiveObject>();
        charge_routine_signature_bytes(&mut bytes, 0).unwrap();
        assert!(matches!(
            charge_routine_signature_bytes(&mut bytes, 1),
            Err(CatalogError::Capacity)
        ));
    }
}
