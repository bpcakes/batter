use super::{
    AuthorityPolicy, AuthorityPolicyBuilder, DatabasePolicy, DiscoveryDefaults, DiscoveryScope,
    ParameterPolicy, PolicyError, PublicAllowance, PublicGrant, PublicObject, RelationPolicy,
    RequiredPrivilege, RequiredSurface, RolePolicy, RoutinePolicy, SchemaPolicy, SequencePolicy,
    TypePolicy, ensure_authority_inputs,
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum AllowanceCap {
    Enforce,
    Unchecked,
}

struct PolicyParts<'a> {
    required_privileges: &'a [RequiredPrivilege],
    discovery: &'a DiscoveryScope,
    defaults: &'a DiscoveryDefaults,
    roles: &'a RolePolicy,
    relations: &'a [RelationPolicy],
    sequences: &'a [SequencePolicy],
    schemas: &'a [SchemaPolicy],
    routines: &'a [RoutinePolicy],
    types: &'a [TypePolicy],
    parameters: &'a [ParameterPolicy],
    database: &'a DatabasePolicy,
    public_grants: &'a [PublicGrant],
    public_overrides: &'a [PublicAllowance],
    required_surfaces: &'a [RequiredSurface],
}

impl<'a> PolicyParts<'a> {
    fn from_builder(policy: &'a AuthorityPolicyBuilder) -> Self {
        Self {
            required_privileges: &policy.required_privileges,
            discovery: &policy.discovery,
            defaults: &policy.defaults,
            roles: &policy.roles,
            relations: &policy.relations,
            sequences: &policy.sequences,
            schemas: &policy.schemas,
            routines: &policy.routines,
            types: &policy.types,
            parameters: &policy.parameters,
            database: &policy.database,
            public_grants: &policy.public_grants,
            public_overrides: &policy.public_overrides,
            required_surfaces: &policy.required_surfaces,
        }
    }

    fn from_policy(policy: &'a AuthorityPolicy) -> Self {
        Self {
            required_privileges: &policy.required_privileges,
            discovery: &policy.discovery,
            defaults: &policy.defaults,
            roles: &policy.roles,
            relations: &policy.relations,
            sequences: &policy.sequences,
            schemas: &policy.schemas,
            routines: &policy.routines,
            types: &policy.types,
            parameters: &policy.parameters,
            database: &policy.database,
            public_grants: &policy.public_grants,
            public_overrides: &policy.public_overrides,
            required_surfaces: &policy.required_surfaces,
        }
    }

    fn count_inputs(&self, allowance_cap: AllowanceCap) -> Result<usize, PolicyError> {
        let mut used = 0usize;
        let mut charge = |count: usize| used = used.saturating_add(count);
        for count in [
            self.relations.len(),
            self.sequences.len(),
            self.schemas.len(),
            self.types.len(),
            self.routines.len(),
            self.parameters.len(),
            self.public_grants.len(),
            self.public_overrides.len(),
            self.required_privileges.len(),
            self.required_surfaces.len(),
            self.roles.allowed_admin_roles.len(),
            self.roles.allowed_predefined_roles.len(),
        ] {
            charge(count);
        }
        if let DiscoveryScope::Schemas(names) = self.discovery {
            charge(names.len());
        }
        for relation in self.relations {
            charge(relation.columns.len());
        }
        for routine in self.routines.iter().map(|entry| &entry.routine).chain(
            self.public_grants
                .iter()
                .map(|entry| &entry.object)
                .chain(self.public_overrides.iter().map(|entry| &entry.object))
                .chain(self.required_privileges.iter().map(|entry| &entry.object))
                .filter_map(|object| {
                    if let PublicObject::Routine(routine) = object {
                        Some(routine)
                    } else {
                        None
                    }
                }),
        ) {
            charge(routine.arguments().len());
        }
        let defaults = self.defaults;
        let default_lists = [
            &defaults.relations,
            &defaults.columns,
            &defaults.sequences,
            &defaults.schemas,
            &defaults.types,
            &defaults.invoker_routines,
            &defaults.definer_routines,
        ];
        for privileges in self
            .relations
            .iter()
            .map(|entry| &entry.privileges)
            .chain(
                self.relations
                    .iter()
                    .flat_map(|entry| entry.columns.iter().map(|column| &column.privileges)),
            )
            .chain(self.sequences.iter().map(|entry| &entry.privileges))
            .chain(self.schemas.iter().map(|entry| &entry.privileges))
            .chain(self.types.iter().map(|entry| &entry.privileges))
            .chain(self.routines.iter().map(|entry| &entry.privileges))
            .chain(self.parameters.iter().map(|entry| &entry.privileges))
            .chain(self.public_overrides.iter().map(|entry| &entry.privileges))
            .chain(std::iter::once(&self.database.privileges))
            .chain(
                default_lists
                    .into_iter()
                    .flat_map(|entry| [&entry.privileges, &entry.public_privileges]),
            )
        {
            if allowance_cap == AllowanceCap::Enforce && privileges.len() > 32 {
                return Err(PolicyError::AuthorityCapacity);
            }
            charge(privileges.len());
        }
        Ok(used)
    }
}

// Bound validation and default expansion before either walks caller data.
// The entry budget includes nested columns, arguments and allowance entries;
// counting reads only lengths, so the refusal can report the exact total.
pub(super) fn validate_builder(policy: &AuthorityPolicyBuilder) -> Result<(), PolicyError> {
    let used = PolicyParts::from_builder(policy).count_inputs(AllowanceCap::Enforce)?;
    ensure_authority_inputs(used)
}

pub(super) fn count_policy(policy: &AuthorityPolicy) -> usize {
    PolicyParts::from_policy(policy)
        .count_inputs(AllowanceCap::Unchecked)
        .expect("unchecked input counting never returns an error")
}
