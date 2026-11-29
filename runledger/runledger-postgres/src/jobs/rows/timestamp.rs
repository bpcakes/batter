use chrono::{DateTime, Utc};
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgTypeInfo, PgValueFormat, PgValueRef};
use sqlx::{Decode, Postgres, Type};

use crate::{Error, JobLeaseDecodeError, JobLeaseTimestampField, QueryError, Result};

/// Unix timestamp of PostgreSQL's `2000-01-01T00:00:00Z` epoch in microseconds.
const POSTGRES_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;

/// Explicit range-checked representation of a PostgreSQL `TIMESTAMPTZ` column.
///
/// PostgreSQL accepts `-infinity`, `infinity`, and years up to `294276 AD`,
/// which fall outside `chrono::DateTime<Utc>` and cause SQLx's binary
/// `DateTime<Utc>` decoder to panic during `fetch_all`. Decoding into
/// `RawPgTimestamp` preserves per-row isolation at the SQLx boundary so
/// out-of-range persisted timestamps become typed [`JobLeaseDecodeError`] values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::jobs) enum RawPgTimestamp {
    Finite(DateTime<Utc>),
    OutOfRange,
}

impl RawPgTimestamp {
    pub(in crate::jobs) fn into_finite(
        self,
        field: JobLeaseTimestampField,
    ) -> Result<DateTime<Utc>> {
        match self {
            Self::Finite(ts) => Ok(ts),
            Self::OutOfRange => Err(Error::QueryError(QueryError::from_lease_decode_error(
                JobLeaseDecodeError::TimestampOutOfRange { field },
            ))),
        }
    }

    pub(in crate::jobs) fn from_postgres_micros(micros: i64) -> Self {
        if micros == i64::MIN || micros == i64::MAX {
            return Self::OutOfRange;
        }
        match POSTGRES_EPOCH_UNIX_MICROS
            .checked_add(micros)
            .and_then(DateTime::<Utc>::from_timestamp_micros)
        {
            Some(ts) => Self::Finite(ts),
            None => Self::OutOfRange,
        }
    }

    fn from_postgres_text(text: &str) -> std::result::Result<Self, BoxDynError> {
        let trimmed = text.trim();
        if trimmed.eq_ignore_ascii_case("infinity") || trimmed.eq_ignore_ascii_case("-infinity") {
            return Ok(Self::OutOfRange);
        }
        if let Ok(parsed) = DateTime::parse_from_rfc3339(trimmed) {
            return Ok(Self::Finite(parsed.with_timezone(&Utc)));
        }
        for format in [
            "%Y-%m-%d %H:%M:%S%.f%#z",
            "%Y-%m-%d %H:%M:%S%#z",
            "%Y-%m-%d %H:%M:%S%.f %Z",
        ] {
            if let Ok(parsed) = DateTime::parse_from_str(trimmed, format) {
                return Ok(Self::Finite(parsed.with_timezone(&Utc)));
            }
        }
        // PostgreSQL text timestamps with years beyond chrono's range (e.g.
        // 280000-01-01 00:00:00+00) contain a 5+ digit year prefix.
        if has_out_of_range_year_prefix(trimmed) {
            return Ok(Self::OutOfRange);
        }
        Err(format!("unsupported PostgreSQL timestamptz text representation: {trimmed}").into())
    }
}

fn has_out_of_range_year_prefix(text: &str) -> bool {
    let digits = text.trim_start_matches(['+', '-']);
    let year_digits = digits.bytes().take_while(u8::is_ascii_digit).count();
    year_digits > 4
}

impl From<DateTime<Utc>> for RawPgTimestamp {
    fn from(value: DateTime<Utc>) -> Self {
        Self::Finite(value)
    }
}

impl Type<Postgres> for RawPgTimestamp {
    fn type_info() -> PgTypeInfo {
        <DateTime<Utc> as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        <DateTime<Utc> as Type<Postgres>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Postgres> for RawPgTimestamp {
    fn decode(value: PgValueRef<'r>) -> std::result::Result<Self, BoxDynError> {
        match value.format() {
            PgValueFormat::Binary => {
                let bytes = value.as_bytes()?;
                let raw: [u8; 8] = bytes.try_into().map_err(|_| {
                    format!(
                        "invalid PostgreSQL timestamptz binary length: expected 8 bytes, got {}",
                        bytes.len()
                    )
                })?;
                Ok(Self::from_postgres_micros(i64::from_be_bytes(raw)))
            }
            PgValueFormat::Text => Self::from_postgres_text(value.as_str()?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_postgres_micros_handles_epoch_bounds_and_infinities() {
        let epoch = DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
            .expect("valid pg epoch")
            .with_timezone(&Utc);
        assert_eq!(
            RawPgTimestamp::from_postgres_micros(0),
            RawPgTimestamp::Finite(epoch)
        );
        assert_eq!(
            RawPgTimestamp::from_postgres_micros(i64::MIN),
            RawPgTimestamp::OutOfRange
        );
        assert_eq!(
            RawPgTimestamp::from_postgres_micros(i64::MAX),
            RawPgTimestamp::OutOfRange
        );
        // Year 290,000 AD exceeds chrono's +262142 max year without panicking.
        let year_290k_micros = 288_000_i64 * 365 * 86_400 * 1_000_000;
        assert_eq!(
            RawPgTimestamp::from_postgres_micros(year_290k_micros),
            RawPgTimestamp::OutOfRange
        );
    }

    #[test]
    fn text_postgres_timestamps_handle_infinities_and_standard_formats() {
        assert_eq!(
            RawPgTimestamp::from_postgres_text("-infinity").expect("decode -infinity"),
            RawPgTimestamp::OutOfRange
        );
        assert_eq!(
            RawPgTimestamp::from_postgres_text("infinity").expect("decode infinity"),
            RawPgTimestamp::OutOfRange
        );
        assert_eq!(
            RawPgTimestamp::from_postgres_text("290000-01-01 00:00:00+00")
                .expect("decode far future year"),
            RawPgTimestamp::OutOfRange
        );
        let parsed = RawPgTimestamp::from_postgres_text("2026-11-29 12:34:56.123456+00")
            .expect("decode standard pg timestamptz");
        assert!(matches!(parsed, RawPgTimestamp::Finite(_)));
    }
}
