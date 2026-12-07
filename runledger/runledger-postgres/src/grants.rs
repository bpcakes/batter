//! Exact-role [`GrantFragment`] requirements published for this Runledger schema version.
//! Describes required SQL privileges per operation, not applied migrations or tenant isolation.
//! Row-locking `SELECT` and `MAINTAIN` grants still confer underlying SQL mutation authority.

mod inventory;

use batter_sqlx::verification::{
    FragmentObjectPolicy, GrantFragment, ManifestError, ObjectPrivilege,
};
use std::{collections::BTreeSet, error::Error, fmt};

pub use inventory::RunledgerOperation;

#[derive(Debug)]
#[non_exhaustive]
pub enum RunledgerGrantError {
    EmptySelection,
    Declaration(ManifestError),
}

impl fmt::Display for RunledgerGrantError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::EmptySelection => {
                "a native Runledger grant selection must name at least one operation"
            }
            Self::Declaration(_) => {
                "native Runledger grant declarations cannot be expressed in this manifest"
            }
        })
    }
}

impl Error for RunledgerGrantError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::EmptySelection => None,
            Self::Declaration(error) => Some(error),
        }
    }
}

impl From<ManifestError> for RunledgerGrantError {
    fn from(error: ManifestError) -> Self {
        Self::Declaration(error)
    }
}

/// Builds an additive [`GrantFragment`] for the selected Runledger operations.
/// Returns [`RunledgerGrantError::EmptySelection`] on an empty selection or
/// [`RunledgerGrantError::Declaration`] if declarations exceed the manifest bound.
///
/// ```
/// use batter_sqlx::verification::{
///     DiscoveryScope, ExactRoleManifest, FragmentObjectPolicy, Identifier,
/// };
/// use runledger_postgres::grants::{RunledgerOperation, grant_fragment};
///
/// let schema = Identifier::new("jobs")?;
/// let policy = FragmentObjectPolicy::new(schema.clone());
/// let fragment = grant_fragment(&policy, [RunledgerOperation::IntentSubmission])?;
/// let compiled = ExactRoleManifest::new(schema, DiscoveryScope::Declared)?
///     .with_fragment(fragment)?
///     .compile()?;
/// let rendered = compiled
///     .grant_plan()
///     .render(&Identifier::new("intent_writer")?, None)?;
/// assert!(rendered.contains(
///     "GRANT SELECT (\"id\"), UPDATE (\"id\") ON TABLE \"jobs\".\"job_enqueue_intents\"",
/// ));
/// assert!(!rendered.contains("job_queue"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn grant_fragment(
    policy: &FragmentObjectPolicy,
    operations: impl IntoIterator<Item = RunledgerOperation>,
) -> Result<GrantFragment, RunledgerGrantError> {
    let operations: BTreeSet<_> = operations.into_iter().collect();
    if operations.is_empty() {
        return Err(RunledgerGrantError::EmptySelection);
    }
    let mut fragment = policy.declare_schema(GrantFragment::new())?;
    for operation in operations {
        for requirement in inventory::requirements(operation) {
            fragment = declare(policy, fragment, requirement)?;
        }
    }
    Ok(fragment)
}

fn declare(
    policy: &FragmentObjectPolicy,
    fragment: GrantFragment,
    requirement: &inventory::Requirement,
) -> Result<GrantFragment, ManifestError> {
    let mut fragment = policy.declare_relations(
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
    Ok(fragment)
}
