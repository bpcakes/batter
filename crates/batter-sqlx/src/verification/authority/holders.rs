use super::required::inherited_roles;
use super::{Membership, RoleGraph, RoleInfo};

/// The role OIDs whose rights can change the verdict: `PUBLIC` (0), every role
/// the session can reach and every role the current user inherits. The rights
/// of other logins are left in PostgreSQL, so their number does not add rows.
pub(super) struct RightHolders {
    oids: Vec<i64>,
    active_superuser: bool,
}

impl RightHolders {
    pub(super) fn new(
        roles: &[RoleInfo],
        memberships: &[Membership],
        root: Option<i64>,
        database_owner: i64,
        current_user: &str,
    ) -> Self {
        let graph = RoleGraph::new(roles, memberships, root, database_owner);
        let mut oids = vec![0];
        oids.extend(graph.capability_roles().iter().map(|role| role.oid));
        if let Some(current) = roles.iter().find(|role| role.name == current_user) {
            oids.extend(inherited_roles(
                roles,
                memberships,
                database_owner,
                current.oid,
            ));
        }
        oids.sort_unstable();
        oids.dedup();
        Self {
            oids,
            active_superuser: graph.has_active_superuser(),
        }
    }

    pub(super) fn oids(&self) -> &[i64] {
        &self.oids
    }

    /// A superuser holds every column right without an ACL entry, so a column
    /// without one is evaluated too.
    pub(super) fn need_every_column(&self) -> bool {
        self.active_superuser
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(oid: i64, name: &str) -> RoleInfo {
        RoleInfo {
            oid,
            name: name.to_owned(),
            superuser: false,
            createdb: false,
            createrole: false,
            replication: false,
            bypassrls: false,
        }
    }

    fn inheriting(role: i64, member: i64) -> Membership {
        Membership {
            role,
            member,
            admin: false,
            inherit: true,
            set: false,
        }
    }

    fn settable(role: i64, member: i64) -> Membership {
        Membership {
            inherit: false,
            set: true,
            ..inheriting(role, member)
        }
    }

    #[test]
    fn holders_are_public_and_the_roles_the_session_or_current_user_can_use() {
        let mut roles = vec![
            role(1, "pg_database_owner"),
            role(10, "login"),
            role(11, "inherited"),
            role(12, "settable"),
            role(13, "inherited_through_settable"),
            role(20, "current"),
            role(21, "current_inherits"),
            role(30, "other_login"),
        ];
        let memberships = [
            inheriting(11, 10),
            settable(12, 10),
            inheriting(13, 12),
            inheriting(21, 20),
            inheriting(11, 30),
        ];
        let holders = RightHolders::new(&roles, &memberships, Some(10), 999, "current");
        assert_eq!(holders.oids(), [0, 10, 11, 12, 13, 20, 21]);
        assert!(!holders.need_every_column());

        roles[3].superuser = true;
        assert!(
            RightHolders::new(&roles, &memberships, Some(10), 999, "current").need_every_column()
        );
    }

    #[test]
    fn the_database_owner_also_uses_the_rights_of_pg_database_owner() {
        let roles = [role(1, "pg_database_owner"), role(10, "login")];
        let holders = RightHolders::new(&roles, &[], Some(10), 10, "login");
        assert_eq!(holders.oids(), [0, 1, 10]);
    }
}
