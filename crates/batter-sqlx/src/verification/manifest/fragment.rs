use super::AuthorityAllowance;
use super::{
    ColumnGrantGroup, DeclarationPurpose, ExactRoleManifest, Identifier, MAX_MANIFEST_INPUTS,
    ManifestError, ObjectPrivilege, PolicyError, PublicDelivery, QualifiedName, RelationGrantGroup,
    RoutineGrantSpec, SchemaGrantSpec, checked_add, collect_bounded,
};

/// Additive schema, relation, column, and routine declarations for an exact role.
/// Builders consume `self` on error; [`ExactRoleManifest::with_fragment`] compiles and merges
/// fragments without altering manifest-level scope, ceilings, or ownership guards.
///
/// ```
/// use batter_sqlx::verification::{
///     DeclarationPurpose, GrantFragment, ObjectPrivilege, QualifiedName, RelationGrantGroup,
/// };
///
/// let ledger = QualifiedName::new("service", "ledger")?;
/// let fragment = GrantFragment::new().with_relations(RelationGrantGroup::new(
///     [ledger],
///     [ObjectPrivilege::Select],
///     DeclarationPurpose::RequiredAndProvisioned,
/// )?)?;
/// assert!(!fragment.is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GrantFragment {
    schemas: Vec<SchemaGrantSpec>,
    relations: Vec<RelationGrantGroup>,
    columns: Vec<ColumnGrantGroup>,
    routines: Vec<RoutineGrantSpec>,
}

impl GrantFragment {
    /// Begin an empty fragment.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare a schema required by the fragment's objects.
    /// Errors with [`ManifestError::Policy`] ([`PolicyError::AuthorityCapacity`]) on overflow.
    pub fn with_schema(mut self, spec: SchemaGrantSpec) -> Result<Self, ManifestError> {
        self.ensure_capacity(spec.input_size())?;
        self.schemas.push(spec);
        Ok(self)
    }

    /// Declare a grouped relation requirement.
    /// Errors with [`ManifestError::Policy`] ([`PolicyError::AuthorityCapacity`]) on overflow.
    pub fn with_relations(mut self, group: RelationGrantGroup) -> Result<Self, ManifestError> {
        self.ensure_capacity(group.input_size())?;
        self.relations.push(group);
        Ok(self)
    }

    /// Declare a grouped column requirement on an already declared parent relation.
    /// Errors with [`ManifestError::MissingRelationDeclaration`] if the parent is missing, or
    /// [`ManifestError::Policy`] ([`PolicyError::AuthorityCapacity`]) on overflow.
    pub fn with_columns(mut self, group: ColumnGrantGroup) -> Result<Self, ManifestError> {
        if !self.declares_relation(&group.relation) {
            return Err(ManifestError::MissingRelationDeclaration);
        }
        self.ensure_capacity(group.input_size())?;
        self.columns.push(group);
        Ok(self)
    }

    /// Declare an exact routine overload invoked by the fragment's statements.
    /// Errors with [`ManifestError::Policy`] ([`PolicyError::AuthorityCapacity`]) on overflow.
    pub fn with_routine(mut self, spec: RoutineGrantSpec) -> Result<Self, ManifestError> {
        self.ensure_capacity(spec.input_size())?;
        self.routines.push(spec);
        Ok(self)
    }

    /// Return whether the fragment declares nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty()
            && self.relations.is_empty()
            && self.columns.is_empty()
            && self.routines.is_empty()
    }

    fn declares_relation(&self, relation: &QualifiedName) -> bool {
        self.relations
            .iter()
            .any(|group| group.relations.contains(relation))
    }

    fn ensure_capacity(&self, additional: usize) -> Result<(), ManifestError> {
        self.input_size()?
            .checked_add(additional)
            .filter(|size| *size <= MAX_MANIFEST_INPUTS)
            .ok_or(ManifestError::Policy(PolicyError::AuthorityCapacity))
            .map(|_| ())
    }

    pub(super) fn input_size(&self) -> Result<usize, ManifestError> {
        self.schemas
            .iter()
            .map(SchemaGrantSpec::input_size)
            .chain(self.relations.iter().map(RelationGrantGroup::input_size))
            .chain(self.columns.iter().map(ColumnGrantGroup::input_size))
            .chain(self.routines.iter().map(RoutineGrantSpec::input_size))
            .try_fold(0, checked_add)
    }
}

impl ExactRoleManifest {
    /// Merge a fragment's object declarations without changing scope, ceilings, or DB guards.
    /// Consumes `self`; rejects conflicting options or overflow with [`ManifestError::Policy`]
    /// ([`PolicyError::AuthorityCapacity`]).
    pub fn with_fragment(mut self, fragment: GrantFragment) -> Result<Self, ManifestError> {
        self.ensure_input_capacity(fragment.input_size()?)?;
        self.schemas.extend(fragment.schemas);
        self.relations.extend(fragment.relations);
        self.columns.extend(fragment.columns);
        self.routines.extend(fragment.routines);
        Ok(self)
    }
}

/// Application policy for one library fragment's schema, relations, and columns.
/// Defaults to schema `USAGE` only, denying ownership, `PUBLIC` delivery, and grant options.
///
/// ```
/// use batter_sqlx::verification::{FragmentObjectPolicy, Identifier, ObjectPrivilege};
///
/// let policy = FragmentObjectPolicy::new(Identifier::new("Jobs")?)
///     .row_type_public_usage(batter_sqlx::verification::AuthorityAllowance::Allow)
///     .with_public_delivered_privileges([ObjectPrivilege::Select])?;
/// assert_eq!(policy.schema().as_str(), "Jobs");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FragmentObjectPolicy {
    schema: Identifier,
    schema_privileges: Vec<ObjectPrivilege>,
    schema_owner: bool,
    relation_owner: bool,
    public_delivered: Vec<ObjectPrivilege>,
    row_type_public_usage: bool,
}

impl FragmentObjectPolicy {
    /// Begin a policy for objects in one exact schema, always provisioning `USAGE`.
    #[must_use]
    pub fn new(schema: Identifier) -> Self {
        Self {
            schema,
            schema_privileges: vec![ObjectPrivilege::Usage],
            schema_owner: false,
            relation_owner: false,
            public_delivered: Vec::new(),
            row_type_public_usage: false,
        }
    }

    /// Declare additional schema privileges provisioned by the application.
    /// Errors with [`ManifestError::Policy`] ([`PolicyError::AuthorityCapacity`]) on overflow.
    pub fn with_schema_privileges(
        mut self,
        privileges: impl IntoIterator<Item = ObjectPrivilege>,
    ) -> Result<Self, ManifestError> {
        self.schema_privileges.extend(collect_bounded(privileges)?);
        self.schema_privileges = collect_bounded(self.schema_privileges)?;
        Ok(self)
    }

    #[must_use]
    /// Migration: replaces `allow_schema_owner(allow)` with an explicit allowance.
    /// See [`AuthorityAllowance`] for a construction example.
    pub const fn schema_ownership(mut self, allow: AuthorityAllowance) -> Self {
        let allow = matches!(allow, AuthorityAllowance::Allow);
        self.schema_owner = allow;
        self
    }

    #[must_use]
    /// Migration: replaces `allow_relation_owner(allow)` with an explicit allowance.
    /// See [`AuthorityAllowance`] for a construction example.
    pub const fn relation_ownership(mut self, allow: AuthorityAllowance) -> Self {
        let allow = matches!(allow, AuthorityAllowance::Allow);
        self.relation_owner = allow;
        self
    }

    /// Permit `PUBLIC` delivery of exact privileges (e.g. [`ObjectPrivilege::Usage`]) on objects
    /// declared by this policy. Errors with [`ManifestError::Policy`]
    /// ([`PolicyError::AuthorityCapacity`]) on overflow.
    pub fn with_public_delivered_privileges(
        mut self,
        privileges: impl IntoIterator<Item = ObjectPrivilege>,
    ) -> Result<Self, ManifestError> {
        self.public_delivered.extend(collect_bounded(privileges)?);
        self.public_delivered = collect_bounded(self.public_delivered)?;
        Ok(self)
    }

    #[must_use]
    /// Migration: replaces `allow_row_type_public_usage(allow)` with an explicit allowance.
    /// See [`AuthorityAllowance`] for a construction example.
    pub const fn row_type_public_usage(mut self, allow: AuthorityAllowance) -> Self {
        let allow = matches!(allow, AuthorityAllowance::Allow);
        self.row_type_public_usage = allow;
        self
    }

    /// Return the exact schema these objects live in.
    #[must_use]
    pub const fn schema(&self) -> &Identifier {
        &self.schema
    }

    /// Add this policy's schema declaration to a fragment, honoring `PUBLIC` choices.
    /// Errors with [`ManifestError`] on invalid declarations or capacity overflow.
    pub fn declare_schema(&self, fragment: GrantFragment) -> Result<GrantFragment, ManifestError> {
        let (denied, delivered) = self.split(self.schema_privileges.iter().copied())?;
        let mut fragment =
            fragment.with_schema(self.schema_group(denied, PublicDelivery::Deny)?)?;
        if !delivered.is_empty() {
            fragment = fragment
                .with_schema(self.schema_group(delivered, PublicDelivery::AllowDeclared)?)?;
        }
        Ok(fragment)
    }

    /// Declare relation-level privileges (or empty lists) qualified by this policy's schema.
    /// Errors with [`ManifestError`] on invalid names, privileges, or capacity overflow.
    pub fn declare_relations<'a>(
        &self,
        fragment: GrantFragment,
        relations: impl IntoIterator<Item = &'a str>,
        privileges: impl IntoIterator<Item = ObjectPrivilege>,
    ) -> Result<GrantFragment, ManifestError> {
        let names = self.qualified(relations)?;
        let (denied, delivered) = self.split(privileges)?;
        let mut fragment = fragment.with_relations(self.relation_group(
            &names,
            denied,
            PublicDelivery::Deny,
        )?)?;
        if !delivered.is_empty() {
            fragment = fragment.with_relations(self.relation_group(
                &names,
                delivered,
                PublicDelivery::AllowDeclared,
            )?)?;
        }
        Ok(fragment)
    }

    /// Declare column-level privileges on an already declared relation.
    /// Errors with [`ManifestError::MissingRelationDeclaration`] if undeclared, or
    /// [`ManifestError`] on invalid names, privileges, or capacity overflow.
    pub fn declare_columns<'a>(
        &self,
        fragment: GrantFragment,
        relation: &str,
        columns: impl IntoIterator<Item = &'a str>,
        privileges: impl IntoIterator<Item = ObjectPrivilege>,
    ) -> Result<GrantFragment, ManifestError> {
        let relation = QualifiedName::new(self.schema.as_str(), relation)?;
        let columns = collect_bounded(columns)?;
        let (denied, delivered) = self.split(privileges)?;
        let mut fragment = fragment;
        for (privileges, delivery) in [
            (denied, PublicDelivery::Deny),
            (delivered, PublicDelivery::AllowDeclared),
        ] {
            if privileges.is_empty() {
                continue;
            }
            fragment = fragment.with_columns(
                ColumnGrantGroup::new(
                    relation.clone(),
                    columns
                        .iter()
                        .map(|column| Identifier::new(*column))
                        .collect::<Result<Vec<_>, _>>()?,
                    privileges,
                    DeclarationPurpose::RequiredAndProvisioned,
                )?
                .public_delivery(delivery),
            )?;
        }
        Ok(fragment)
    }

    fn schema_group(
        &self,
        privileges: Vec<ObjectPrivilege>,
        delivery: PublicDelivery,
    ) -> Result<SchemaGrantSpec, ManifestError> {
        Ok(SchemaGrantSpec::new(
            self.schema.clone(),
            privileges,
            DeclarationPurpose::RequiredAndProvisioned,
        )?
        .public_delivery(delivery)
        .ownership(if self.schema_owner {
            AuthorityAllowance::Allow
        } else {
            AuthorityAllowance::Deny
        }))
    }

    fn relation_group(
        &self,
        relations: &[QualifiedName],
        privileges: Vec<ObjectPrivilege>,
        delivery: PublicDelivery,
    ) -> Result<RelationGrantGroup, ManifestError> {
        Ok(RelationGrantGroup::new(
            relations.iter().cloned(),
            privileges,
            DeclarationPurpose::RequiredAndProvisioned,
        )?
        .public_delivery(delivery)
        .ownership(if self.relation_owner {
            AuthorityAllowance::Allow
        } else {
            AuthorityAllowance::Deny
        })
        .row_type_public_usage(if self.row_type_public_usage {
            AuthorityAllowance::Allow
        } else {
            AuthorityAllowance::Deny
        }))
    }

    fn qualified<'a>(
        &self,
        relations: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<QualifiedName>, ManifestError> {
        collect_bounded(relations)?
            .into_iter()
            .map(|relation| {
                QualifiedName::new(self.schema.as_str(), relation).map_err(ManifestError::from)
            })
            .collect()
    }

    fn split(
        &self,
        privileges: impl IntoIterator<Item = ObjectPrivilege>,
    ) -> Result<(Vec<ObjectPrivilege>, Vec<ObjectPrivilege>), ManifestError> {
        Ok(collect_bounded(privileges)?
            .into_iter()
            .partition(|privilege| !self.public_delivered.contains(privilege)))
    }
}
