use super::{ManagedApplyError, ManagedReleaseError};
use crate::managed::catalog::{self, LedgerRow, LiveObject, Touched};
use crate::managed::{ManagedObjectKind, ManagedObjectManifest, SET_ROW};
use crate::verification::{Identifier, QualifiedName, RoutineSignature, RoutineType};
use sqlx::PgConnection;
use std::collections::{HashMap, HashSet};

// A ledger row can be the only record of an omitted live object. Late
// apply must also check before the callback could rename it out of sight.
pub(super) async fn refuse(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    rows: &[LedgerRow],
) -> Result<(), ManagedApplyError> {
    refuse_except(connection, manifest, rows, &HashSet::new()).await
}

pub(super) async fn refuse_except(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    rows: &[LedgerRow],
    retiring: &HashSet<(&str, &str)>,
) -> Result<(), ManagedApplyError> {
    let declared = manifest
        .objects()
        .iter()
        .map(|object| object.identity())
        .chain([SET_ROW])
        .collect::<HashSet<_>>();
    let undeclared = rows
        .iter()
        .filter(|row| {
            !declared.contains(row.identity.as_str())
                && !retiring.contains(&(row.identity.as_str(), row.kind.as_str()))
        })
        .collect::<Vec<_>>();
    let mut routines = Vec::new();
    let mut triggers = Vec::new();
    for row in &undeclared {
        match recorded_name(row) {
            Some(RecordedName::Routine { schema, name }) => routines.push((schema, name)),
            Some(RecordedName::Trigger {
                schema,
                table,
                name,
            }) => triggers.push((schema, table, name)),
            None => {
                return Err(ManagedApplyError::Release(
                    ManagedReleaseError::InvalidLedger,
                ));
            }
        }
    }
    let routines = routines
        .iter()
        .map(|(schema, name)| (schema.as_str(), name.as_str()))
        .collect::<Vec<_>>();
    let triggers = triggers
        .iter()
        .map(|(schema, table, name)| (schema.as_str(), table.as_str(), name.as_str()))
        .collect::<Vec<_>>();
    let mut live = catalog::resolve_routines(connection, &routines, Touched::Ignore).await?;
    live.extend(catalog::resolve_triggers(connection, &triggers, Touched::Ignore).await?);
    let mut identities = undeclared
        .iter()
        .filter(|row| {
            live.get(&row.identity)
                .and_then(|live| live.kind)
                .is_some_and(|kind| kind.as_str() == row.kind)
        })
        .map(|row| row.identity.clone())
        .collect::<Vec<_>>();
    if identities.is_empty() {
        return Ok(());
    }
    identities.sort_unstable();
    Err(ManagedApplyError::AbandonedObjects { identities })
}

// Catch ledger-recorded retirements recreated as side effects of create()
// (for example, a parent trigger cloning a trigger onto a partition whose
// standalone trigger was retired in the same manifest).
pub(super) fn refuse_reappeared_retirements(
    manifest: &ManagedObjectManifest,
    recorded: &HashMap<&str, &LedgerRow>,
    live: &HashMap<String, LiveObject>,
) -> Result<(), ManagedApplyError> {
    let mut identities = manifest
        .retirements()
        .iter()
        .filter_map(|retirement| recorded.get(retirement.identity()))
        .filter(|row| {
            live.get(&row.identity)
                .and_then(|live| live.kind)
                .is_some_and(|kind| kind.as_str() == row.kind)
        })
        .map(|row| row.identity.clone())
        .collect::<Vec<_>>();
    if identities.is_empty() {
        return Ok(());
    }
    identities.sort_unstable();
    identities.dedup();
    Err(ManagedApplyError::AbandonedObjects { identities })
}

#[derive(Debug, Eq, PartialEq)]
enum RecordedName {
    Routine {
        schema: String,
        name: String,
    },
    Trigger {
        schema: String,
        table: String,
        name: String,
    },
}

fn recorded_name(row: &LedgerRow) -> Option<RecordedName> {
    let is = |kind: ManagedObjectKind| row.kind == kind.as_str();
    let (first, rest) = quoted_identifier(&row.identity)?;
    if is(ManagedObjectKind::Function) || is(ManagedObjectKind::Procedure) {
        let (name, rest) = quoted_identifier(rest.strip_prefix('.')?)?;
        let args = parse_routine_args(rest)?;
        let canonical = RoutineSignature::new(first.as_str(), name.as_str(), args).ok()?;
        return (canonical.as_str() == row.identity).then_some(RecordedName::Routine {
            schema: first.as_str().to_owned(),
            name: name.as_str().to_owned(),
        });
    }
    if is(ManagedObjectKind::Trigger) || is(ManagedObjectKind::ConstraintTrigger) {
        let (schema, rest) = quoted_identifier(rest.strip_prefix(" ON ")?)?;
        let (table, rest) = quoted_identifier(rest.strip_prefix('.')?)?;
        if !rest.is_empty() {
            return None;
        }
        let qualified = QualifiedName::new(schema.as_str(), table.as_str()).ok()?;
        let canonical = format!("{} ON {}", first.quoted(), qualified.quoted());
        return (canonical == row.identity).then_some(RecordedName::Trigger {
            schema: schema.as_str().to_owned(),
            table: table.as_str().to_owned(),
            name: first.as_str().to_owned(),
        });
    }
    None
}

fn parse_routine_args(text: &str) -> Option<Vec<RoutineType>> {
    let mut rest = text.strip_prefix('(')?;
    let mut args = Vec::new();
    if let Some(after) = rest.strip_prefix(')') {
        return after.is_empty().then_some(args);
    }
    loop {
        let (schema, after_schema) = quoted_identifier(rest)?;
        let (name, after_name) = quoted_identifier(after_schema.strip_prefix('.')?)?;
        let (ty, after_type) = match after_name.strip_prefix("[]") {
            Some(after_array) => (
                RoutineType::array(schema.as_str(), name.as_str()).ok()?,
                after_array,
            ),
            None => (
                RoutineType::new(schema.as_str(), name.as_str()).ok()?,
                after_name,
            ),
        };
        args.push(ty);
        if let Some(after_close) = after_type.strip_prefix(')') {
            return after_close.is_empty().then_some(args);
        }
        rest = after_type.strip_prefix(", ")?;
    }
}

fn quoted_identifier(text: &str) -> Option<(Identifier, &str)> {
    let mut rest = text.strip_prefix('"')?;
    let mut identifier = String::new();
    loop {
        let (part, after) = rest.split_once('"')?;
        identifier.push_str(part);
        match after.strip_prefix('"') {
            Some(after) => {
                identifier.push('"');
                rest = after;
            }
            None => return Some((Identifier::new(identifier).ok()?, after)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::Retirement;

    fn row(kind: &str, identity: &str) -> LedgerRow {
        LedgerRow {
            identity: identity.to_owned(),
            kind: kind.to_owned(),
            source_checksum: Vec::new(),
            rendered_checksum: Vec::new(),
            release_revision: 0,
        }
    }

    #[test]
    fn rendered_identities_round_trip_through_the_ledger_text() {
        for part in ["plain", "MiXed", "a\"b", "a.b", "x ON y", "(\"", "\"\""] {
            let routine = Retirement::procedure(
                RoutineSignature::new(
                    part,
                    part,
                    [
                        RoutineType::new(part, part).unwrap(),
                        RoutineType::array("pg_catalog", "text").unwrap(),
                    ],
                )
                .unwrap(),
            );
            assert_eq!(
                recorded_name(&row("procedure", routine.identity())),
                Some(RecordedName::Routine {
                    schema: part.to_owned(),
                    name: part.to_owned(),
                })
            );
            let zero_arg = Retirement::function(RoutineSignature::new(part, part, []).unwrap());
            assert_eq!(
                recorded_name(&row("function", zero_arg.identity())),
                Some(RecordedName::Routine {
                    schema: part.to_owned(),
                    name: part.to_owned(),
                })
            );
            let trigger = Retirement::constraint_trigger(
                QualifiedName::new(part, "records").unwrap(),
                Identifier::new(part).unwrap(),
            );
            assert_eq!(
                recorded_name(&row("constraint_trigger", trigger.identity())),
                Some(RecordedName::Trigger {
                    schema: part.to_owned(),
                    table: "records".to_owned(),
                    name: part.to_owned(),
                })
            );
        }
    }

    #[test]
    fn unreadable_ledger_text_is_never_taken_for_a_missing_object() {
        let overlong = format!("\"{}\".\"total\"()", "a".repeat(64));
        for (kind, identity) in [
            ("function", ""),
            ("function", "app.total()"),
            ("function", "\"app\".\"total\""),
            ("function", "\"app\".\"total"),
            ("function", "\"app\".\"total\"("),
            ("function", "\"app\".\"total\"(broken"),
            ("function", "\"app\".\"total\"() trailing"),
            ("function", "\"app\".\"total\"(bigint)"),
            (
                "function",
                "\"app\".\"total\"(\"pg_catalog\".\"int8\",\"pg_catalog\".\"text\")",
            ),
            ("function", "\"\".\"\"()"),
            ("function", overlong.as_str()),
            ("trigger", "\"\" ON \"\".\"\""),
            ("trigger", "\"touch\" ON \"app\""),
            ("trigger", "\"touch\" ON \"app\".\"records\" extra"),
            ("view", "\"app\".\"total\"()"),
        ] {
            assert_eq!(recorded_name(&row(kind, identity)), None, "{identity}");
        }
    }

    #[test]
    fn abandoned_objects_error_formatting_and_redaction() {
        let empty = ManagedApplyError::AbandonedObjects {
            identities: Vec::new(),
        };
        assert_eq!(
            empty.to_string(),
            "managed objects still exist but are neither declared nor retired"
        );
        let one = ManagedApplyError::AbandonedObjects {
            identities: vec!["\"app\".\"one\"()".to_owned()],
        };
        assert_eq!(
            one.to_string(),
            "managed objects still exist but are neither declared nor retired: \"app\".\"one\"()"
        );
        let many = ManagedApplyError::AbandonedObjects {
            identities: vec![
                "\"app\".\"a\"()".to_owned(),
                "\"app\".\"b\"()".to_owned(),
                "\"app\".\"c\"()".to_owned(),
            ],
        };
        assert_eq!(
            many.to_string(),
            "managed objects still exist but are neither declared nor retired: \"app\".\"a\"() and 2 more"
        );
        assert_eq!(format!("{many:?}"), "ManagedApplyError::AbandonedObjects");
    }

    #[test]
    fn reappeared_retired_ledger_rows_are_refused() {
        let ledger = QualifiedName::new("app", "managed_objects").unwrap();
        let trigger = Retirement::trigger(
            QualifiedName::new("app", "parted_east").unwrap(),
            Identifier::new("parted_audit").unwrap(),
        );
        let identity = trigger.identity().to_owned();
        let manifest = ManagedObjectManifest::new(
            crate::managed::ManagedRevision::new(1).unwrap(),
            ledger,
            crate::managed::PublicExecute::Revoke,
            [],
            [trigger],
        )
        .unwrap();
        let ledger_row = row("trigger", &identity);
        let recorded = HashMap::from([(ledger_row.identity.as_str(), &ledger_row)]);
        let live = HashMap::from([(
            identity.clone(),
            LiveObject {
                oid: 42,
                kind: Some(ManagedObjectKind::Trigger),
                touched: false,
            },
        )]);

        let error = refuse_reappeared_retirements(&manifest, &recorded, &live)
            .expect_err("reappeared retired ledger identity must be refused");
        assert!(matches!(
            error,
            ManagedApplyError::AbandonedObjects { identities } if identities == vec![identity]
        ));
        assert!(refuse_reappeared_retirements(&manifest, &recorded, &HashMap::new()).is_ok());
        assert!(refuse_reappeared_retirements(&manifest, &HashMap::new(), &live).is_ok());
    }
}
