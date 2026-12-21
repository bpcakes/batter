use std::time::Duration;

use runlimit_core::Check;
use sqlx::{
    Row,
    postgres::PgRow,
    types::chrono::{DateTime, Utc},
};

use super::BatchPreflight;
use crate::{
    CheckError,
    pending::{PendingAllowance, PendingDenial, PendingQuotaDenial},
    protocol::{CAPACITY_SHARD_COUNT, shard_admits_new_row},
};

const BATCH_UPDATE_RETURNED_UNDECODABLE_USAGE: &str = "batch update returned undecodable usage";

fn field<'r, T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>>(
    row: &'r PgRow,
    name: &str,
    detail: &'static str,
) -> Result<T, CheckError> {
    row.try_get(name)
        .map_err(|error| CheckError::storage_decode_invariant(detail, error))
}

fn batch_input<'a, T>(
    inputs: &'a [T],
    index: i64,
    invalid: &'static str,
    out_of_range: &'static str,
) -> Result<(usize, &'a T), CheckError> {
    let index = usize::try_from(index).map_err(|_| CheckError::storage_invariant(invalid))?;
    let input = inputs
        .get(index)
        .ok_or_else(|| CheckError::storage_invariant(out_of_range))?;
    Ok((index, input))
}

pub(super) fn capacity_denial(
    rows: &[PgRow],
    capacity_shards: &[i16],
    maximum_rows_per_shard: u32,
) -> Result<Option<(usize, PendingDenial)>, CheckError> {
    let mut pending_insertions = [0_u32; CAPACITY_SHARD_COUNT];
    for row in rows {
        let index = field(
            row,
            "input_index",
            "capacity preflight returned an undecodable input index",
        )?;
        let (index, &expected) = batch_input(
            capacity_shards,
            index,
            "capacity preflight returned an invalid input index",
            "capacity preflight returned an out-of-range input index",
        )?;
        let shard: i16 = field(
            row,
            "capacity_shard",
            "capacity preflight returned an undecodable shard",
        )?;
        if shard != expected {
            return Err(CheckError::storage_invariant(
                "capacity preflight returned a mismatched shard",
            ));
        }
        let shard_index = usize::try_from(shard).map_err(|_| {
            CheckError::storage_invariant("capacity preflight returned a negative shard")
        })?;
        let pending = pending_insertions.get_mut(shard_index).ok_or_else(|| {
            CheckError::storage_invariant("capacity preflight returned an out-of-range shard")
        })?;
        let count: Option<i64> = field(
            row,
            "row_count",
            "capacity preflight returned an undecodable ledger count",
        )?;
        let count = count
            .ok_or_else(|| CheckError::storage_invariant("capacity shard ledger row is missing"))?;
        let count = u64::try_from(count).map_err(|_| {
            CheckError::storage_invariant("capacity shard ledger count is negative")
        })?;
        if !shard_admits_new_row(count, *pending, maximum_rows_per_shard) {
            return Ok(Some((index, PendingDenial::StorageCapacity)));
        }
        *pending += 1;
    }
    Ok(None)
}

pub(super) fn preflight(row: &PgRow, checks: &[Check<'_>]) -> Result<BatchPreflight, CheckError> {
    let database_now = field(
        row,
        "database_now",
        "batch preflight returned an undecodable database time",
    )?;
    let response_now = field(
        row,
        "response_now",
        "batch preflight returned an undecodable response time",
    )?;
    let denied_index = field(
        row,
        "input_index",
        "batch preflight returned an undecodable denial index",
    )?;
    let denied_expiry = field(
        row,
        "window_expires_at",
        "batch preflight returned an undecodable denial expiry",
    )?;
    let denial = match (denied_index, denied_expiry) {
        (Some(index), Some(expires_at)) => {
            let (index, check) = batch_input(
                checks,
                index,
                "batch preflight returned an invalid input index",
                "batch preflight returned an out-of-range input index",
            )?;
            Some((
                index,
                PendingDenial::Quota(PendingQuotaDenial {
                    limit: check.policy().limit(),
                    retry_from_sample: duration_until(expires_at, database_now)?,
                }),
            ))
        }
        (None, None) => None,
        _ => {
            return Err(CheckError::storage_invariant(
                "batch preflight returned an incomplete denial",
            ));
        }
    };
    Ok(BatchPreflight {
        database_now,
        response_now,
        denial,
    })
}

pub(super) fn allowances(
    rows: &[PgRow],
    checks: &[Check<'_>],
    database_now: DateTime<Utc>,
) -> Result<(Vec<PendingAllowance>, DateTime<Utc>), CheckError> {
    let first = rows.first().ok_or_else(|| {
        CheckError::storage_invariant("allowed batch update returned no decisions")
    })?;
    let response_now = field(
        first,
        "response_now",
        "batch update returned an undecodable response time",
    )?;
    let mut allowances = Vec::with_capacity(checks.len());
    for (position, row) in rows.iter().enumerate() {
        let index = field(
            row,
            "input_index",
            "batch update returned an undecodable input index",
        )?;
        let (index, check) = batch_input(
            checks,
            index,
            "batch evaluation returned an invalid input index",
            "batch evaluation returned an out-of-range input index",
        )?;
        let expires_at = field(
            row,
            "window_expires_at",
            "batch update returned undecodable expiry",
        )?;
        let remaining = duration_until(expires_at, database_now)?;
        if index != position {
            return Err(CheckError::storage_invariant(
                "allowed batch decisions were not returned in caller order",
            ));
        }
        let used: i64 = field(row, "used", BATCH_UPDATE_RETURNED_UNDECODABLE_USAGE)?;
        let used = u64::try_from(used)
            .map_err(|_| CheckError::storage_invariant("stored usage is negative"))?;
        allowances.push(PendingAllowance::new(
            check.policy().limit(),
            used,
            remaining,
        )?);
    }
    if allowances.len() != checks.len() {
        return Err(CheckError::storage_invariant(
            "allowed batch returned an incomplete decision set",
        ));
    }
    Ok((allowances, response_now))
}

fn duration_until(
    expires_at: DateTime<Utc>,
    database_now: DateTime<Utc>,
) -> Result<Duration, CheckError> {
    expires_at
        .signed_duration_since(database_now)
        .to_std()
        .map_err(|_| CheckError::storage_invariant("stored window is already expired"))
}

#[cfg(test)]
mod tests {
    use super::{BATCH_UPDATE_RETURNED_UNDECODABLE_USAGE, CheckError, batch_input};

    #[test]
    fn database_indexes_must_name_a_submitted_input() {
        let inputs = ["first", "second"];
        let read = |index| batch_input(&inputs, index, "invalid", "out of range");
        assert_eq!(read(0).unwrap(), (0, &"first"));
        assert_eq!(read(1).unwrap(), (1, &"second"));
        for (index, detail) in [(-1, "invalid"), (2, "out of range")] {
            let Err(CheckError::StorageInvariant(error)) = read(index) else {
                panic!("unexpected result for index {index}");
            };
            assert_eq!(error.detail(), detail);
        }
    }

    #[test]
    fn stable_storage_invariant_classification_is_pinned_without_a_database() {
        assert_eq!(
            BATCH_UPDATE_RETURNED_UNDECODABLE_USAGE,
            "batch update returned undecodable usage"
        );
    }
}
