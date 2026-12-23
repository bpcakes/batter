use super::{
    CapacityUse, InspectionFragment, PgTransaction, VerificationError,
    catalog_rows::{CATALOG_ROW_SENTINEL, MAX_CATALOG_ROWS, bounded_rows},
    report::{Finding, FindingKind, SupportedSurface, UnsupportedSurface},
    request::SchemaInspectionPolicy,
};
use std::collections::HashMap;

const MAX_CONFIGURATION_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONFIGURATION_ENTRY_BYTES: usize = 1_024;

type ConfigurationRow = (
    i64,
    i64,
    bool,
    bool,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<Vec<u8>>,
);

// Enforce row, entry and aggregate byte limits in SQL before transmitting
// proconfig text so oversized settings never buffer past 8 MiB in memory.
const CONFIGURATION_ROWS_SQL: &str = "WITH bounded AS (
         SELECT p.oid,
                config.position,
                octet_length(pg_catalog.convert_to(config.value, 'UTF8'))::bigint AS entry_bytes
         FROM pg_catalog.pg_proc AS p
         JOIN pg_catalog.pg_namespace AS n ON n.oid = p.pronamespace
         LEFT JOIN LATERAL unnest(p.proconfig) WITH ORDINALITY
              AS config(value, position) ON true
         WHERE p.prosecdef AND n.nspname = ANY($1::text[])
         ORDER BY p.oid, config.position
         LIMIT $2
     ),
     totals AS (
         SELECT count(*)::bigint AS total_rows,
                COALESCE(sum(entry_bytes), 0)::bigint AS total_bytes,
                COALESCE(sum(COALESCE(entry_bytes, 0)), 0) > $3::bigint AS bytes_exceeded,
                COALESCE(bool_or(entry_bytes > $4::bigint), false) AS entry_exceeded
         FROM bounded
     )
     SELECT t.total_rows, t.total_bytes, t.bytes_exceeded, t.entry_exceeded,
            b.oid::bigint, n.nspname::text, p.proname::text,
            CASE
                WHEN b.position IS NOT NULL THEN
                    CASE
                        WHEN pg_catalog.starts_with(
                            p.proconfig[pg_catalog.array_lower(p.proconfig, 1) + b.position::integer - 1],
                            'search_path='
                        )
                        THEN pg_catalog.convert_to(
                            p.proconfig[pg_catalog.array_lower(p.proconfig, 1) + b.position::integer - 1],
                            'UTF8'
                        )
                    END
            END
     FROM totals AS t
     LEFT JOIN bounded AS b
       ON t.total_rows <= $5::bigint AND NOT t.bytes_exceeded AND NOT t.entry_exceeded
     LEFT JOIN pg_catalog.pg_proc AS p ON p.oid = b.oid
     LEFT JOIN pg_catalog.pg_namespace AS n ON n.oid = p.pronamespace
     ORDER BY b.oid, b.position";

#[derive(Clone, Copy)]
struct ConfigurationTotals {
    total_rows: i64,
    bytes_exceeded: bool,
    entry_exceeded: bool,
}

#[derive(Debug)]
struct RoutineSettings {
    object: String,
    search_paths: Vec<Vec<u8>>,
}

pub(super) async fn inspect(
    transaction: &mut PgTransaction<'_>,
    policy: &SchemaInspectionPolicy,
) -> Result<InspectionFragment, VerificationError> {
    let schemas = policy
        .schemas()
        .iter()
        .map(|schema| schema.as_str())
        .collect::<Vec<_>>();
    let observed_schemas = sqlx::query_scalar::<_, String>(
        "SELECT n.nspname::text
         FROM pg_catalog.pg_namespace AS n
         WHERE n.nspname = ANY($1::text[])",
    )
    .bind(&schemas)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let rows = sqlx::query_as::<_, ConfigurationRow>(CONFIGURATION_ROWS_SQL)
        .bind(&schemas)
        .bind(CATALOG_ROW_SENTINEL)
        .bind(MAX_CONFIGURATION_BYTES as i64)
        .bind(MAX_CONFIGURATION_ENTRY_BYTES as i64)
        .bind(MAX_CATALOG_ROWS as i64)
        .fetch_all(&mut **transaction)
        .await
        .map_err(|error| VerificationError::Native(error.into()))
        .and_then(|rows| bounded_rows("pg_proc SECURITY DEFINER settings", rows))?;
    let Some(&(total_rows, total_bytes, bytes_exceeded, entry_exceeded, ..)) = rows.first() else {
        return Err(VerificationError::CatalogCapacity);
    };
    check_configuration_totals(ConfigurationTotals {
        total_rows,
        bytes_exceeded,
        entry_exceeded,
    })?;
    if !configuration_is_within_bounds(
        rows.iter()
            .map(|row| row.7.as_deref().map(|setting| setting.len() as i64)),
    ) {
        return Err(VerificationError::CatalogCapacity);
    }

    let mut row_count = 0usize;
    let mut routines = HashMap::<i64, RoutineSettings>::new();
    for (_, _, _, _, oid, schema, name, setting) in rows {
        let Some(oid) = oid else {
            continue;
        };
        let (Some(schema), Some(name)) = (schema, name) else {
            return Err(VerificationError::CatalogCapacity);
        };
        row_count += 1;
        let routine = routines.entry(oid).or_insert_with(|| RoutineSettings {
            object: routine_object(&schema, &name, oid),
            search_paths: Vec::new(),
        });
        if let Some(setting) = setting
            && setting.starts_with(b"search_path=")
        {
            routine.search_paths.push(setting);
        }
    }
    if usize::try_from(total_rows).ok() != Some(row_count) {
        return Err(VerificationError::CatalogCapacity);
    }
    let mut fragment = InspectionFragment {
        supported: vec![SupportedSurface::SecurityDefinerConfiguration],
        unsupported: vec![UnsupportedSurface::SecurityDefinerBody],
        evaluated_items: observed_schemas.len().saturating_add(row_count),
        capacity: configuration_capacity(row_count, usize::try_from(total_bytes).unwrap_or(0)),
        ..InspectionFragment::default()
    };
    inspect_schema_presence(policy, observed_schemas, &mut fragment.findings);
    evaluate(policy, routines.into_values(), &mut fragment.findings);
    Ok(fragment)
}

fn configuration_capacity(rows: usize, bytes: usize) -> Vec<CapacityUse> {
    [
        CapacityUse::at_half("SECURITY DEFINER settings", rows, MAX_CATALOG_ROWS),
        CapacityUse::at_half(
            "bytes of SECURITY DEFINER settings",
            bytes,
            MAX_CONFIGURATION_BYTES,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn check_configuration_totals(totals: ConfigurationTotals) -> Result<(), VerificationError> {
    let Ok(row_count) = usize::try_from(totals.total_rows) else {
        return Err(VerificationError::CatalogCapacity);
    };
    if row_count > MAX_CATALOG_ROWS {
        return Err(VerificationError::CatalogRows {
            catalog: "pg_proc SECURITY DEFINER settings",
            limit: MAX_CATALOG_ROWS,
        });
    }
    if totals.bytes_exceeded || totals.entry_exceeded {
        return Err(VerificationError::CatalogCapacity);
    }
    Ok(())
}

fn configuration_is_within_bounds(lengths: impl IntoIterator<Item = Option<i64>>) -> bool {
    lengths
        .into_iter()
        .try_fold(0usize, |total, length| {
            let length = usize::try_from(length.unwrap_or(0)).ok()?;
            if length > MAX_CONFIGURATION_ENTRY_BYTES {
                return None;
            }
            total.checked_add(length)
        })
        .is_some_and(|bytes| bytes <= MAX_CONFIGURATION_BYTES)
}

fn routine_object(schema: &str, name: &str, oid: i64) -> String {
    format!("{}.{}#{oid}", quote(schema), quote(name))
}

fn inspect_schema_presence(
    policy: &SchemaInspectionPolicy,
    observed_schemas: impl IntoIterator<Item = String>,
    findings: &mut Vec<Finding>,
) {
    let observed = observed_schemas
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    for schema in policy
        .schemas()
        .iter()
        .filter(|schema| !observed.contains(schema.as_str()))
    {
        findings.push(Finding::new(
            FindingKind::MissingObject,
            Some(format!("schema:{}", quote(schema.as_str()))),
            None::<String>,
            None,
        ));
    }
}

fn evaluate(
    policy: &SchemaInspectionPolicy,
    routines: impl IntoIterator<Item = RoutineSettings>,
    findings: &mut Vec<Finding>,
) {
    for routine in routines {
        if routine.search_paths.len() != 1
            || routine.search_paths[0].as_slice() != policy.expected_search_path().as_bytes()
        {
            findings.push(Finding::new(
                FindingKind::SecurityDefinerSearchPath,
                Some(routine.object),
                None::<String>,
                None,
            ));
        }
    }
}

fn quote(identifier: &str) -> String {
    super::policy::quote_identifier(identifier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification::Identifier;

    fn policy() -> SchemaInspectionPolicy {
        SchemaInspectionPolicy::canonical([Identifier::new("service").unwrap()]).unwrap()
    }

    #[test]
    fn exact_search_path_is_required_once_and_unrelated_settings_are_ignored() {
        let exact = RoutineSettings {
            object: "exact".to_owned(),
            search_paths: vec![b"search_path=pg_catalog, pg_temp".to_vec()],
        };
        let missing = RoutineSettings {
            object: "missing".to_owned(),
            search_paths: Vec::new(),
        };
        let duplicate = RoutineSettings {
            object: "duplicate".to_owned(),
            search_paths: vec![
                b"search_path=pg_catalog, pg_temp".to_vec(),
                b"search_path=pg_catalog, pg_temp".to_vec(),
            ],
        };
        let alternate = RoutineSettings {
            object: "alternate".to_owned(),
            search_paths: vec![b"search_path=pg_catalog,pg_temp".to_vec()],
        };
        let mut findings = Vec::new();
        evaluate(
            &policy(),
            [exact, missing, duplicate, alternate],
            &mut findings,
        );
        assert_eq!(findings.len(), 3);
        assert!(!findings.iter().any(|finding| {
            finding.kind == FindingKind::SecurityDefinerSearchPath
                && finding.object.as_deref() == Some("exact")
        }));
    }

    #[test]
    fn every_selected_schema_must_exist() {
        let policy = SchemaInspectionPolicy::canonical([
            Identifier::new("audit").unwrap(),
            Identifier::new("service").unwrap(),
        ])
        .unwrap();
        let mut findings = Vec::new();
        inspect_schema_presence(&policy, ["service".to_owned()], &mut findings);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, FindingKind::MissingObject);
        assert_eq!(findings[0].object.as_deref(), Some("schema:\"audit\""));
    }

    #[test]
    fn configuration_bounds_cover_entries_and_aggregate_bytes() {
        assert!(configuration_is_within_bounds([Some(1_024)]));
        assert!(!configuration_is_within_bounds([Some(1_025)]));
        assert!(!configuration_is_within_bounds(std::iter::repeat_n(
            Some(1_024),
            8_193
        )));
    }

    #[test]
    fn half_used_settings_limits_are_reported() {
        assert_eq!(configuration_capacity(49_999, 4_194_303), []);
        let reported = configuration_capacity(50_000, 4_194_304);
        assert_eq!(
            reported.iter().map(|used| used.used).collect::<Vec<_>>(),
            [50_000, 4_194_304]
        );
    }

    #[test]
    fn configuration_totals_prioritize_row_limit_before_byte_limits() {
        let check = |total_rows, bytes_exceeded, entry_exceeded| {
            check_configuration_totals(ConfigurationTotals {
                total_rows,
                bytes_exceeded,
                entry_exceeded,
            })
        };
        check(0, false, false).unwrap();
        check(MAX_CATALOG_ROWS as i64, false, false).unwrap();
        assert!(matches!(
            check(CATALOG_ROW_SENTINEL, true, true),
            Err(VerificationError::CatalogRows {
                catalog: "pg_proc SECURITY DEFINER settings",
                limit: MAX_CATALOG_ROWS,
            })
        ));
        assert!(matches!(
            check(1, true, false),
            Err(VerificationError::CatalogCapacity)
        ));
        assert!(matches!(
            check(1, false, true),
            Err(VerificationError::CatalogCapacity)
        ));
        assert!(matches!(
            check(-1, false, false),
            Err(VerificationError::CatalogCapacity)
        ));
    }

    #[test]
    fn routine_object_is_snapshot_specific_and_unambiguous() {
        assert_eq!(
            routine_object("odd schema", "routine\"name", 42),
            "\"odd schema\".\"routine\"\"name\"#42"
        );
    }
}
