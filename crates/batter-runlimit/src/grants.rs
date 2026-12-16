//! Exact-role grant requirements for `runlimit-postgres` statements, exposed as a
//! [`GrantFragment`] for [`batter_sqlx::verification::ExactRoleManifest`].
//! Grants are additive. See [`crate::maintenance`] for cleanup login requirements.

mod inventory;

use batter_sqlx::verification::{
    DeclarationPurpose, FragmentObjectPolicy, GrantFragment, ManifestError, ObjectPrivilege,
    RoutineGrantSpec, RoutineSignature, RoutineType,
};
use std::collections::BTreeSet;

pub use inventory::RunlimitOperation;

/// A native Runlimit grant selection that cannot be turned into requirements.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RunlimitGrantError {
    /// The selection named no operation.
    #[error("a native Runlimit grant selection must name at least one operation")]
    EmptySelection,
    /// The resulting declarations are invalid or exceed the manifest bound.
    #[error("native Runlimit grant declarations cannot be expressed in this manifest")]
    Declaration(#[from] ManifestError),
}

/// Build additive object grant requirements for `selection` under `policy`.
/// Returns [`RunlimitGrantError::EmptySelection`] or [`RunlimitGrantError::Declaration`] on
/// invalid inputs.
///
/// ```
/// use batter_runlimit::grants::{RunlimitOperation, grant_fragment};
/// use batter_sqlx::verification::{
///     DiscoveryScope, ExactRoleManifest, FragmentObjectPolicy, Identifier,
/// };
///
/// let schema = Identifier::new("quotas")?;
/// let policy = FragmentObjectPolicy::new(schema.clone()).row_type_public_usage(batter_sqlx::verification::AuthorityAllowance::Allow);
/// let fragment = grant_fragment(&policy, [RunlimitOperation::GcraAdmission])?;
/// let compiled = ExactRoleManifest::new(schema, DiscoveryScope::Declared)?
///     .with_fragment(fragment)?
///     .compile()?;
/// assert!(compiled.grant_plan().render(&Identifier::new("quota_service")?, None)?.contains(
///     "GRANT SELECT (\"observed_at_ms\"), UPDATE (\"observed_at_ms\") \
///      ON TABLE \"quotas\".\"runlimit_gcra_shards\" TO \"quota_service\";",
/// ));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn grant_fragment(
    policy: &FragmentObjectPolicy,
    operations: impl IntoIterator<Item = RunlimitOperation>,
) -> Result<GrantFragment, RunlimitGrantError> {
    let operations: BTreeSet<_> = operations.into_iter().collect();
    if operations.is_empty() {
        return Err(RunlimitGrantError::EmptySelection);
    }
    let mut fragment = policy.declare_schema(GrantFragment::new())?;
    for operation in operations {
        if operation == RunlimitOperation::GcraAdmission {
            fragment = fragment.with_routine(gcra_admission(policy)?)?;
        }
        for requirement in inventory::requirements(operation) {
            fragment = policy.declare_relations(
                fragment,
                [requirement.relation],
                requirement.relation_privileges.iter().copied(),
            )?;
            for (columns, privilege) in [
                (requirement.select, ObjectPrivilege::Select),
                (requirement.insert, ObjectPrivilege::Insert),
                (requirement.update, ObjectPrivilege::Update),
            ] {
                if columns.is_empty() {
                    continue;
                }
                fragment = policy.declare_columns(
                    fragment,
                    requirement.relation,
                    columns.iter().copied(),
                    [privilege],
                )?;
            }
        }
    }
    Ok(fragment)
}

fn gcra_admission(policy: &FragmentObjectPolicy) -> Result<RoutineGrantSpec, ManifestError> {
    let keys = RoutineType::array("pg_catalog", "bytea")?;
    let values = RoutineType::array("pg_catalog", "int8")?;
    let signature = RoutineSignature::new(
        policy.schema().as_str(),
        "runlimit_gcra_admit",
        [
            keys.clone(),
            keys,
            values.clone(),
            values.clone(),
            values.clone(),
            values,
            RoutineType::new("pg_catalog", "int8")?,
        ],
    )?;
    RoutineGrantSpec::new(
        signature,
        [ObjectPrivilege::Execute],
        DeclarationPurpose::RequiredAndProvisioned,
    )
}
