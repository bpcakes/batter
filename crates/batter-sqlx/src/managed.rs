//! Consumer-declared PostgreSQL routines, triggers, and [`Retirement`]s applied after
//! migrations. Validates [`ManagedObjectManifest`] purely before transactional apply or
//! read-only verification; ownership and extra grants stay application-owned.
//!
//! ```
//! use batter_sqlx::managed::{ManagedObject, ManagedObjectManifest, ManagedRevision, PublicExecute, Retirement};
//! use batter_sqlx::verification::{Identifier, QualifiedName, RoutineSignature, RoutineType};
//!
//! let touch = RoutineSignature::new("app", "touch_updated_at", [])?;
//! let manifest = ManagedObjectManifest::new(ManagedRevision::new(1).expect("valid revision"),
//!     QualifiedName::new("app", "managed_objects")?,
//!     PublicExecute::Revoke,
//!     [
//!         ManagedObject::function(
//!             touch,
//!             "CREATE OR REPLACE FUNCTION app.touch_updated_at() RETURNS trigger
//!              LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at := now(); RETURN NEW; END $$;",
//!         )?,
//!         ManagedObject::trigger(
//!             QualifiedName::new("app", "records")?,
//!             Identifier::new("records_touch")?,
//!             "CREATE OR REPLACE TRIGGER records_touch BEFORE UPDATE ON app.records
//!              FOR EACH ROW EXECUTE FUNCTION app.touch_updated_at();",
//!         )?,
//!         ManagedObject::function(
//!             RoutineSignature::new("app", "require_note", [])?,
//!             "CREATE OR REPLACE FUNCTION app.require_note() RETURNS trigger
//!              LANGUAGE plpgsql AS $$ BEGIN
//!                  IF NEW.note = '' THEN RAISE check_violation USING MESSAGE = 'note required'; END IF;
//!                  RETURN NULL;
//!              END $$;",
//!         )?,
//!         ManagedObject::constraint_trigger(
//!             QualifiedName::new("app", "records")?,
//!             Identifier::new("records_note_present")?,
//!             "CREATE CONSTRAINT TRIGGER records_note_present AFTER INSERT OR UPDATE ON app.records
//!              DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION app.require_note();",
//!         )?,
//!     ],
//!     [Retirement::function(RoutineSignature::new(
//!         "app",
//!         "touch_record",
//!         [RoutineType::new("pg_catalog", "int8")?],
//!     )?)],
//! )?;
//! assert_eq!(manifest.objects().len(), 4);
//! println!("managed object set {}", manifest.digest());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub(crate) mod application;
pub(crate) mod apply;
mod manifest;
mod revision;
pub(crate) use apply::ConnectionDisposition;
pub use manifest::ManagedObjectManifest;
pub use revision::{ManagedReleaseError, ManagedRevision};
mod catalog;
mod error;
mod source;
#[cfg(test)]
mod tests;

pub use application::ManagedApplyWithError;
pub(crate) use apply::migrate_and_apply;
pub use apply::{AppliedManagedObjects, ManagedApplyError};
pub(crate) use catalog::{
    CatalogError, LedgerRow, LedgerShape, LiveObject, RenderSettings, inspect_ledger_shape,
    load_ledger_rows, named_relation, public_execute_holders, render_hashes, rendered_set_digest,
    resolve_live,
};
pub use error::ManagedObjectError;

use crate::verification::{Identifier, QualifiedName, RoutineSignature, temporary_namespace};
use sha2::{Digest, Sha256};
use std::{borrow::Cow, collections::HashSet, fmt};

pub(crate) const MAX_MANAGED_OBJECTS: usize = 200_000;
pub(crate) const MAX_SOURCE_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_MANIFEST_SOURCE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const SET_ROW: &str = "manifest";

/// PostgreSQL object kind named by a managed entry or retirement.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ManagedObjectKind {
    /// A routine created with `CREATE OR REPLACE FUNCTION`.
    Function,
    /// A routine created with `CREATE OR REPLACE PROCEDURE`.
    Procedure,
    /// Table trigger created with `CREATE OR REPLACE TRIGGER` (always enabled for origin
    /// sessions after replace).
    Trigger,
    /// Constraint trigger created with `CREATE CONSTRAINT TRIGGER`; apply drops and re-creates
    /// it under `ACCESS EXCLUSIVE` on the table (enabled for origin sessions) in the same
    /// transaction as its bound routines.
    ConstraintTrigger,
}

impl ManagedObjectKind {
    /// Return the stable lowercase ledger `kind` string (`function`, `procedure`, `trigger`, or
    /// `constraint_trigger`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Procedure => "procedure",
            Self::Trigger => "trigger",
            Self::ConstraintTrigger => "constraint_trigger",
        }
    }

    pub(crate) const fn is_trigger(self) -> bool {
        match self {
            Self::Function | Self::Procedure => false,
            Self::Trigger | Self::ConstraintTrigger => true,
        }
    }

    pub(crate) const fn is_routine(self) -> bool {
        match self {
            Self::Function | Self::Procedure => true,
            Self::Trigger | Self::ConstraintTrigger => false,
        }
    }

    pub(crate) const fn sql_keyword(self) -> &'static str {
        match self {
            Self::Function => "FUNCTION",
            Self::Procedure => "PROCEDURE",
            Self::Trigger | Self::ConstraintTrigger => "TRIGGER",
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Identity {
    Routine(RoutineSignature),
    Trigger {
        table: QualifiedName,
        name: Identifier,
    },
}

impl Identity {
    fn render(&self) -> String {
        match self {
            Self::Routine(signature) => signature.as_str().to_owned(),
            Self::Trigger { table, name } => format!("{} ON {}", name.quoted(), table.quoted()),
        }
    }

    fn temporary(&self) -> bool {
        match self {
            Self::Routine(signature) => {
                temporary_namespace(signature.schema())
                    || signature
                        .arguments()
                        .iter()
                        .any(|argument| temporary_namespace(argument.schema()))
            }
            Self::Trigger { table, .. } => temporary_namespace(table.schema()),
        }
    }
}

/// Validated managed routine or trigger with its complete `CREATE` statement. Validates
/// statement count, header, and [`RoutineSignature`] or table-and-name identity offline;
/// PostgreSQL validates bodies and types at apply.
///
/// ```
/// use batter_sqlx::managed::{ManagedObject, ManagedObjectError};
/// use batter_sqlx::verification::{RoutineSignature, RoutineType};
///
/// let signature = RoutineSignature::new("app", "total", [RoutineType::new("pg_catalog", "int8")?])?;
/// let object = ManagedObject::function(
///     signature.clone(),
///     "CREATE OR REPLACE FUNCTION app.total(amount bigint) RETURNS bigint
///      LANGUAGE sql IMMUTABLE RETURN amount * 2;",
/// )?;
/// assert_eq!(object.identity(), r#""app"."total"("pg_catalog"."int8")"#);
///
/// // The header must name the declared routine, schema-qualified.
/// assert_eq!(
///     ManagedObject::function(signature.clone(), "CREATE OR REPLACE FUNCTION total(bigint) RETURNS bigint LANGUAGE sql RETURN 1;"),
///     Err(ManagedObjectError::SourceIdentity),
/// );
/// // One statement only.
/// assert_eq!(
///     ManagedObject::function(signature, "CREATE OR REPLACE FUNCTION app.total(bigint) RETURNS bigint LANGUAGE sql RETURN 1; DROP TABLE app.records;"),
///     Err(ManagedObjectError::SourceStatement),
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Eq, PartialEq)]
pub struct ManagedObject {
    kind: ManagedObjectKind,
    identity: Identity,
    rendered: String,
    source: Cow<'static, str>,
    checksum: [u8; 32],
}

impl ManagedObject {
    /// Declare a function from a single `CREATE OR REPLACE FUNCTION` statement naming
    /// `signature`. Returns [`ManagedObjectError`] on invalid source or namespace.
    pub fn function(
        signature: RoutineSignature,
        source: impl Into<Cow<'static, str>>,
    ) -> Result<Self, ManagedObjectError> {
        Self::new(
            ManagedObjectKind::Function,
            Identity::Routine(signature),
            source.into(),
        )
    }

    /// Declare a procedure from a single `CREATE OR REPLACE PROCEDURE` statement naming
    /// `signature`. Returns [`ManagedObjectError`] on invalid source or namespace.
    pub fn procedure(
        signature: RoutineSignature,
        source: impl Into<Cow<'static, str>>,
    ) -> Result<Self, ManagedObjectError> {
        Self::new(
            ManagedObjectKind::Procedure,
            Identity::Routine(signature),
            source.into(),
        )
    }

    /// Declare a plain trigger from one `CREATE OR REPLACE TRIGGER` statement on `table`
    /// (rejects `CREATE CONSTRAINT TRIGGER`). Returns [`ManagedObjectError`] on invalid source.
    pub fn trigger(
        table: QualifiedName,
        name: Identifier,
        source: impl Into<Cow<'static, str>>,
    ) -> Result<Self, ManagedObjectError> {
        Self::new(
            ManagedObjectKind::Trigger,
            Identity::Trigger { table, name },
            source.into(),
        )
    }

    /// Declare a constraint trigger from one `CREATE CONSTRAINT TRIGGER` statement on `table`
    /// (rejects `OR REPLACE`). Apply drops any existing trigger under `ACCESS EXCLUSIVE` and
    /// re-creates it after routines; returns [`ManagedObjectError`] on invalid source.
    ///
    /// ```
    /// use batter_sqlx::managed::{ManagedObject, ManagedObjectError, ManagedObjectKind};
    /// use batter_sqlx::verification::{Identifier, QualifiedName};
    ///
    /// let table = QualifiedName::new("app", "records")?;
    /// let name = Identifier::new("records_note_present")?;
    /// let object = ManagedObject::constraint_trigger(
    ///     table.clone(),
    ///     name.clone(),
    ///     "CREATE CONSTRAINT TRIGGER records_note_present AFTER INSERT ON app.records
    ///      DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION app.require_note();",
    /// )?;
    /// assert_eq!(object.kind(), ManagedObjectKind::ConstraintTrigger);
    /// assert_eq!(object.identity(), r#""records_note_present" ON "app"."records""#);
    ///
    /// // PostgreSQL has no OR REPLACE form for constraint triggers.
    /// assert_eq!(
    ///     ManagedObject::constraint_trigger(
    ///         table,
    ///         name,
    ///         "CREATE OR REPLACE CONSTRAINT TRIGGER records_note_present AFTER INSERT
    ///          ON app.records FOR EACH ROW EXECUTE FUNCTION app.require_note();",
    ///     ),
    ///     Err(ManagedObjectError::SourceHeader),
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn constraint_trigger(
        table: QualifiedName,
        name: Identifier,
        source: impl Into<Cow<'static, str>>,
    ) -> Result<Self, ManagedObjectError> {
        Self::new(
            ManagedObjectKind::ConstraintTrigger,
            Identity::Trigger { table, name },
            source.into(),
        )
    }

    fn new(
        kind: ManagedObjectKind,
        identity: Identity,
        source: Cow<'static, str>,
    ) -> Result<Self, ManagedObjectError> {
        if identity.temporary() {
            return Err(ManagedObjectError::TemporaryNamespace);
        }
        source::validate(kind, &identity, &source)?;
        let checksum = Sha256::digest(source.as_bytes()).into();
        Ok(Self {
            kind,
            rendered: identity.render(),
            identity,
            source,
            checksum,
        })
    }

    /// Return the declared object kind.
    pub const fn kind(&self) -> ManagedObjectKind {
        self.kind
    }

    /// Return the canonical identity recorded in ledgers and findings ([`RoutineSignature::as_str`]
    /// for routines, quoted `"name" ON "schema"."table"` for triggers).
    pub fn identity(&self) -> &str {
        &self.rendered
    }

    /// Return the source statement exactly as declared.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Return the SHA-256 checksum of the exact source bytes.
    pub const fn checksum(&self) -> &[u8; 32] {
        &self.checksum
    }

    pub(crate) const fn structural_identity(&self) -> &Identity {
        &self.identity
    }
}

impl fmt::Debug for ManagedObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManagedObject")
            .field("kind", &self.kind)
            .field("identity", &self.rendered)
            .field("checksum", &Hex(&self.checksum))
            .field("source_bytes", &self.source.len())
            .finish()
    }
}

/// Explicit instruction to drop a routine or trigger no longer declared in the manifest.
/// Apply drops only matching kinds without `CASCADE` (triggers under `ACCESS EXCLUSIVE`
/// before routines) and rejects retiring an identity declared in the same manifest. Dropping an
/// entry without one refuses the apply with [`ManagedApplyError::AbandonedObjects`].
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Retirement {
    kind: ManagedObjectKind,
    identity: Identity,
    rendered: String,
}

impl Retirement {
    /// Retire a function by its structural signature.
    pub fn function(signature: RoutineSignature) -> Self {
        Self::new(ManagedObjectKind::Function, Identity::Routine(signature))
    }

    /// Retire a procedure by its structural signature.
    pub fn procedure(signature: RoutineSignature) -> Self {
        Self::new(ManagedObjectKind::Procedure, Identity::Routine(signature))
    }

    /// Retire a plain trigger by `table` and `name`. Leaves any constraint trigger with that
    /// name untouched (use [`Self::constraint_trigger`] instead).
    pub fn trigger(table: QualifiedName, name: Identifier) -> Self {
        Self::new(
            ManagedObjectKind::Trigger,
            Identity::Trigger { table, name },
        )
    }

    /// Retire a constraint trigger by `table` and `name`, dropping it under `ACCESS EXCLUSIVE`
    /// only if the locked trigger is a constraint trigger.
    pub fn constraint_trigger(table: QualifiedName, name: Identifier) -> Self {
        Self::new(
            ManagedObjectKind::ConstraintTrigger,
            Identity::Trigger { table, name },
        )
    }

    fn new(kind: ManagedObjectKind, identity: Identity) -> Self {
        Self {
            kind,
            rendered: identity.render(),
            identity,
        }
    }

    /// Return the retired object kind.
    pub const fn kind(&self) -> ManagedObjectKind {
        self.kind
    }

    /// Return the canonical identity, rendered as for [`ManagedObject::identity`].
    pub fn identity(&self) -> &str {
        &self.rendered
    }

    pub(crate) const fn structural_identity(&self) -> &Identity {
        &self.identity
    }
}

/// Policy for whether apply revokes PostgreSQL's default `EXECUTE` grant to `PUBLIC` on
/// managed routines (explicit choice required; no default).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PublicExecute {
    /// Revoke `EXECUTE` from `PUBLIC` on all managed routines during apply and flag any
    /// retained `PUBLIC` `EXECUTE` during verification; touches no other grants.
    Revoke,
    /// Batter neither revokes nor checks `PUBLIC`'s `EXECUTE`; PostgreSQL
    /// defaults, default privileges and the application's own grants decide it.
    Unmanaged,
}

/// SHA-256 digest of a manifest's [`PublicExecute`] policy, sorted entries, and retirements
/// (excluding ledger name), formatted as lowercase hex by `Display`.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct ManagedObjectDigest([u8; 32]);

impl ManagedObjectDigest {
    /// Return the raw digest bytes recorded in the ledger.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ManagedObjectDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&Hex(&self.0), formatter)
    }
}

impl fmt::Debug for ManagedObjectDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ManagedObjectDigest({self})")
    }
}

struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl fmt::Debug for Hex<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

fn collect_bounded<T>(
    values: impl IntoIterator<Item = T>,
    limit: usize,
) -> Result<Vec<T>, ManagedObjectError> {
    let mut collected = Vec::new();
    for value in values {
        if collected.len() == limit {
            return Err(ManagedObjectError::Capacity);
        }
        collected.push(value);
    }
    Ok(collected)
}

fn set_digest(
    public_execute: PublicExecute,
    objects: &[ManagedObject],
    retirements: &[Retirement],
) -> ManagedObjectDigest {
    fn field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    let mut hasher = Sha256::new();
    field(&mut hasher, b"batter.managed-objects.v1");
    field(
        &mut hasher,
        match public_execute {
            PublicExecute::Revoke => b"public-execute:revoke",
            PublicExecute::Unmanaged => b"public-execute:unmanaged",
        },
    );
    hasher.update((objects.len() as u64).to_be_bytes());
    for object in objects {
        field(&mut hasher, object.kind.as_str().as_bytes());
        field(&mut hasher, object.rendered.as_bytes());
        hasher.update(object.checksum);
    }
    hasher.update((retirements.len() as u64).to_be_bytes());
    for retirement in retirements {
        field(&mut hasher, retirement.kind.as_str().as_bytes());
        field(&mut hasher, retirement.rendered.as_bytes());
    }
    ManagedObjectDigest(hasher.finalize().into())
}
