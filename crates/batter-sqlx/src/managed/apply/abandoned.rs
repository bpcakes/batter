use super::ManagedApplyError;
use crate::managed::catalog::{self, LedgerRow, Touched};
use crate::managed::{ManagedObjectKind, ManagedObjectManifest, SET_ROW};
use sqlx::PgConnection;
use std::collections::HashSet;

// Runs after retirement and before the ledger forgets undeclared rows: a row is
// the only record of an object no manifest names, so its object must be gone.
pub(super) async fn refuse(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    rows: &[LedgerRow],
) -> Result<(), ManagedApplyError> {
    let declared = manifest
        .objects()
        .iter()
        .map(|object| object.identity())
        .chain([SET_ROW])
        .collect::<HashSet<_>>();
    let undeclared = rows
        .iter()
        .filter(|row| !declared.contains(row.identity.as_str()))
        .collect::<Vec<_>>();
    let mut routines = Vec::new();
    let mut triggers = Vec::new();
    let mut identities = Vec::new();
    for row in &undeclared {
        match recorded_name(row) {
            Some(RecordedName::Routine { schema, name }) => routines.push((schema, name)),
            Some(RecordedName::Trigger {
                schema,
                table,
                name,
            }) => triggers.push((schema, table, name)),
            None => identities.push(row.identity.clone()),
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
    identities.extend(
        undeclared
            .iter()
            .filter(|row| {
                live.get(&row.identity)
                    .and_then(|live| live.kind)
                    .is_some_and(|kind| kind.as_str() == row.kind)
            })
            .map(|row| row.identity.clone()),
    );
    if identities.is_empty() {
        return Ok(());
    }
    identities.sort_unstable();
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
        return rest.starts_with('(').then_some(RecordedName::Routine {
            schema: first,
            name,
        });
    }
    if is(ManagedObjectKind::Trigger) || is(ManagedObjectKind::ConstraintTrigger) {
        let (schema, rest) = quoted_identifier(rest.strip_prefix(" ON ")?)?;
        let (table, rest) = quoted_identifier(rest.strip_prefix('.')?)?;
        return rest.is_empty().then_some(RecordedName::Trigger {
            schema,
            table,
            name: first,
        });
    }
    None
}

fn quoted_identifier(text: &str) -> Option<(String, &str)> {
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
            None => return Some((identifier, after)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::Retirement;
    use crate::verification::{Identifier, QualifiedName, RoutineSignature, RoutineType};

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
                RoutineSignature::new(part, part, [RoutineType::new(part, part).unwrap()]).unwrap(),
            );
            assert_eq!(
                recorded_name(&row("procedure", routine.identity())),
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
        for (kind, identity) in [
            ("function", ""),
            ("function", "app.total()"),
            ("function", "\"app\".\"total\""),
            ("function", "\"app\".\"total"),
            ("trigger", "\"touch\" ON \"app\""),
            ("trigger", "\"touch\" ON \"app\".\"records\" extra"),
            ("view", "\"app\".\"total\"()"),
        ] {
            assert_eq!(recorded_name(&row(kind, identity)), None, "{identity}");
        }
    }
}
