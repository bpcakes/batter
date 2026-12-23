use crate::verification::authority::database::parameters::SettingsVisibility;

mod parameters;
pub(in crate::verification::authority) use parameters::ParameterCatalog;
use parameters::{load_parameters, settings_visible};

use super::super::PgTransaction;
use super::super::catalog_rows::{OidCursor, PORTION};
use super::super::policy::{AuthorityPolicy, ObjectPrivilege};
use super::super::report::VerificationError;
use super::holders::RightHolders;
use super::selection::{CatalogSelection, SelectedColumns};
use super::{
    AclEntry, ColumnObject, DatabaseObject, Membership, ParameterObject, RelationObject, RoleInfo,
    RoutineObject, SchemaObject, TypeName, TypeObject,
};
use std::collections::{HashMap, HashSet};

impl super::CatalogSnapshot {
    pub(super) async fn load(
        transaction: &mut PgTransaction<'_>,
        policy: &AuthorityPolicy,
        session_user: String,
        current_user: String,
    ) -> Result<Self, VerificationError> {
        let mut selection = CatalogSelection::from_policy(policy);
        super::discovery::select(transaction, policy, &mut selection).await?;
        let (roles, memberships, root) = load_roles(transaction, &session_user).await?;
        let (database_oid, mut database) = load_database(transaction).await?;
        let holders = RightHolders::new(&roles, &memberships, root, database.owner, &current_user);
        database.acl = load_database_acl(transaction, database_oid, &holders).await?;

        let mut schemas = Vec::new();
        for names in selection.schemas.chunks(PORTION) {
            schemas.extend(load_schemas(transaction, names, &holders).await?);
        }
        let mut relations = Vec::new();
        let mut types = Vec::new();
        let mut type_oids = HashSet::new();
        for names in selection.types.chunks(PORTION) {
            let named = load_type_identities(transaction, TypeSelection::Names(names)).await?;
            types.extend(load_types(transaction, named, &mut type_oids, &holders).await?);
        }
        for names in selection.relations.chunks(PORTION) {
            let mut portion = load_relations(transaction, names, &holders).await?;
            load_columns(transaction, &mut portion, &selection.columns, &holders).await?;
            let relation_oids = portion
                .iter()
                .filter(|relation| relation.kind != "S")
                .map(|relation| relation.oid)
                .collect::<Vec<_>>();
            let row_types =
                load_type_identities(transaction, TypeSelection::Rows(&relation_oids)).await?;
            types.extend(load_types(transaction, row_types, &mut type_oids, &holders).await?);
            relations.extend(portion);
        }
        let mut routines = Vec::new();
        for names in selection.routines.chunks(PORTION) {
            routines.extend(load_routines(transaction, names, &holders).await?);
        }
        let type_names = load_type_names(transaction, &routines).await?;
        let parameters = load_parameters(
            transaction,
            &selection.parameters,
            &holders,
            if settings_visible(&roles, &memberships, &current_user) {
                SettingsVisibility::Visible
            } else {
                SettingsVisibility::Hidden
            },
        )
        .await?;
        Ok(Self {
            session_user,
            current_user,
            roles,
            memberships,
            root,
            schemas,
            relations,
            types,
            type_names,
            routines,
            database,
            parameters,
        })
    }
}

pub(super) async fn load_roles(
    transaction: &mut PgTransaction<'_>,
    session_user: &str,
) -> Result<(Vec<RoleInfo>, Vec<Membership>, Option<i64>), VerificationError> {
    let mut roles = Vec::new();
    let mut cursor = OidCursor::default();
    // Qualify OID in ORDER BY so PostgreSQL resolves it to the native indexed
    // oid column instead of the `oid::bigint` output expression.
    while let Some(after) = cursor.next() {
        let rows = sqlx::query_as::<_, (i64, String, bool, bool, bool, bool, bool)>(
            "SELECT r.oid::bigint, r.rolname::text, r.rolsuper,
                    r.rolcreatedb, r.rolcreaterole, r.rolreplication, r.rolbypassrls
             FROM pg_catalog.pg_roles AS r
             WHERE r.oid > $1::bigint::oid ORDER BY r.oid LIMIT $2",
        )
        .bind(after)
        .bind(PORTION as i64)
        .fetch_all(&mut **transaction)
        .await
        .map_err(|error| VerificationError::Native(error.into()))?;
        cursor.read(rows.iter().map(|row| row.0));
        roles.extend(rows.into_iter().map(
            |(oid, name, superuser, createdb, createrole, replication, bypassrls)| RoleInfo {
                oid,
                name,
                superuser,
                createdb,
                createrole,
                replication,
                bypassrls,
            },
        ));
    }
    let mut memberships = Vec::new();
    let mut cursor = OidCursor::default();
    while let Some(after) = cursor.next() {
        let rows = sqlx::query_as::<_, (i64, i64, i64, bool, bool, bool)>(
            "SELECT m.oid::bigint, m.roleid::bigint, m.member::bigint, m.admin_option,
                    m.inherit_option, m.set_option
             FROM pg_catalog.pg_auth_members AS m
             WHERE m.oid > $1::bigint::oid ORDER BY m.oid LIMIT $2",
        )
        .bind(after)
        .bind(PORTION as i64)
        .fetch_all(&mut **transaction)
        .await
        .map_err(|error| VerificationError::Native(error.into()))?;
        cursor.read(rows.iter().map(|row| row.0));
        memberships.extend(
            rows.into_iter()
                .map(|(_, role, member, admin, inherit, set)| Membership {
                    role,
                    member,
                    admin,
                    inherit,
                    set,
                }),
        );
    }
    let root = roles
        .iter()
        .find(|role| role.name == session_user)
        .map(|role| role.oid);
    Ok((roles, memberships, root))
}

async fn load_schemas(
    transaction: &mut PgTransaction<'_>,
    names: &[String],
    holders: &RightHolders,
) -> Result<Vec<SchemaObject>, VerificationError> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let objects = sqlx::query_as::<_, (i64, String, i64)>(
        "SELECT n.oid::bigint, n.nspname::text, n.nspowner::bigint
         FROM pg_catalog.pg_namespace AS n
         WHERE n.nspname = ANY($1::text[])",
    )
    .bind(names)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let object_oids = objects.iter().map(|(oid, _, _)| *oid).collect::<Vec<_>>();
    let acl_rows = sqlx::query_as::<_, (i64, i64, String, bool)>(
        "SELECT n.oid::bigint, acl.grantee::bigint,
                acl.privilege_type::text, acl.is_grantable
         FROM pg_catalog.pg_namespace AS n
         CROSS JOIN LATERAL pg_catalog.aclexplode(
             COALESCE(n.nspacl, pg_catalog.acldefault('n'::\"char\", n.nspowner))) AS acl
         WHERE n.oid = ANY($1::bigint[]::oid[])
           AND acl.grantee = ANY($2::bigint[]::oid[])",
    )
    .bind(&object_oids)
    .bind(holders.oids())
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let mut acls = group_acl_rows(acl_rows, AclKind::Schema);
    Ok(objects
        .into_iter()
        .map(|(oid, name, owner)| SchemaObject {
            name,
            owner,
            acl: acls.remove(&oid).unwrap_or_default(),
        })
        .collect())
}

async fn load_relations(
    transaction: &mut PgTransaction<'_>,
    names: &[(String, String)],
    holders: &RightHolders,
) -> Result<Vec<RelationObject>, VerificationError> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let schemas = names
        .iter()
        .map(|(schema, _)| schema.clone())
        .collect::<Vec<_>>();
    let objects_names = names
        .iter()
        .map(|(_, name)| name.clone())
        .collect::<Vec<_>>();
    let objects = sqlx::query_as::<_, (i64, String, String, String, i64)>(
        "SELECT c.oid::bigint, n.nspname::text, c.relname::text,
                c.relkind::text, c.relowner::bigint
         FROM unnest($1::text[], $2::text[]) AS requested(schema_name, object_name)
         JOIN pg_catalog.pg_namespace AS n ON n.nspname = requested.schema_name
         JOIN pg_catalog.pg_class AS c
           ON c.relnamespace = n.oid AND c.relname = requested.object_name
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S')",
    )
    .bind(&schemas)
    .bind(&objects_names)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let object_oids = objects
        .iter()
        .map(|(oid, _, _, _, _)| *oid)
        .collect::<Vec<_>>();
    let acl_rows = sqlx::query_as::<_, (i64, i64, String, bool)>(
        "SELECT c.oid::bigint, acl.grantee::bigint,
                acl.privilege_type::text, acl.is_grantable
         FROM pg_catalog.pg_class AS c
         CROSS JOIN LATERAL pg_catalog.aclexplode(
             COALESCE(
                 c.relacl,
                 pg_catalog.acldefault(
                     CASE WHEN c.relkind = 'S'::\"char\"
                          THEN 's'::\"char\" ELSE 'r'::\"char\" END,
                     c.relowner))) AS acl
         WHERE c.oid = ANY($1::bigint[]::oid[])
           AND acl.grantee = ANY($2::bigint[]::oid[])",
    )
    .bind(&object_oids)
    .bind(holders.oids())
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let mut acls = group_acl_rows(acl_rows, AclKind::Relation);
    Ok(objects
        .into_iter()
        .map(|(oid, schema, name, kind, owner)| RelationObject {
            oid,
            schema,
            name,
            kind,
            owner,
            acl: acls.remove(&oid).unwrap_or_default(),
            columns: Vec::new(),
        })
        .collect())
}

async fn load_columns(
    transaction: &mut PgTransaction<'_>,
    relations: &mut [RelationObject],
    selected: &SelectedColumns,
    holders: &RightHolders,
) -> Result<(), VerificationError> {
    let mut relation_oids = Vec::new();
    let mut named_oids = Vec::new();
    let mut named_columns = Vec::new();
    for relation in relations.iter().filter(|relation| relation.kind != "S") {
        relation_oids.push(relation.oid);
        let key = (relation.schema.clone(), relation.name.clone());
        for column in selected.get(&key).into_iter().flatten() {
            named_oids.push(relation.oid);
            named_columns.push(column.as_str());
        }
    }
    if relation_oids.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query_as::<_, (i64, String, Option<i64>, Option<String>, Option<bool>)>(
        "SELECT a.attrelid::bigint, a.attname::text, acl.grantee::bigint,
                acl.privilege_type::text, acl.is_grantable
         FROM pg_catalog.pg_attribute AS a
         LEFT JOIN LATERAL (
             SELECT entry.grantee, entry.privilege_type, entry.is_grantable
             FROM pg_catalog.aclexplode(a.attacl) AS entry
             WHERE entry.grantee = ANY($2::bigint[]::oid[])) AS acl ON true
         WHERE a.attnum > 0 AND NOT a.attisdropped
           AND a.attrelid = ANY($1::bigint[]::oid[])
           AND (acl.grantee IS NOT NULL OR $3
                OR (a.attrelid, a.attname::text) IN (
                    SELECT named.relation::oid, named.column_name
                    FROM unnest($4::bigint[], $5::text[])
                         AS named(relation, column_name)))",
    )
    .bind(&relation_oids)
    .bind(holders.oids())
    .bind(holders.need_every_column())
    .bind(&named_oids)
    .bind(&named_columns)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let mut grouped: HashMap<i64, HashMap<String, Vec<AclEntry>>> = HashMap::new();
    for (relation, column, grantee, privilege, grant_option) in rows {
        let acl = grouped
            .entry(relation)
            .or_default()
            .entry(column)
            .or_default();
        if let (Some(grantee), Some(privilege), Some(grant_option)) =
            (grantee, privilege, grant_option)
            && let Some(privilege) = map_privilege(AclKind::Column, &privilege)
        {
            acl.push(AclEntry {
                grantee,
                privilege,
                grant_option,
            });
        }
    }
    for relation in relations {
        relation.columns = grouped
            .remove(&relation.oid)
            .into_iter()
            .flatten()
            .map(|(name, acl)| ColumnObject { name, acl })
            .collect();
    }
    Ok(())
}

async fn load_type_names(
    transaction: &mut PgTransaction<'_>,
    routines: &[RoutineObject],
) -> Result<HashMap<i64, TypeName>, VerificationError> {
    let mut argument_oids = routines
        .iter()
        .flat_map(|routine| routine.argument_types.iter().copied())
        .collect::<Vec<_>>();
    argument_oids.sort_unstable();
    argument_oids.dedup();
    let mut names = HashMap::new();
    for argument_oids in argument_oids.chunks(PORTION) {
        names.extend(load_type_name_portion(transaction, argument_oids).await?);
    }
    Ok(names)
}

async fn load_type_name_portion(
    transaction: &mut PgTransaction<'_>,
    argument_oids: &[i64],
) -> Result<HashMap<i64, TypeName>, VerificationError> {
    let rows = sqlx::query_as::<_, (i64, String, String, Option<i64>)>(
        "WITH RECURSIVE selected(oid) AS (
             SELECT requested.oid::oid
             FROM unnest($1::bigint[]) AS requested(oid)
             UNION
             SELECT t.typelem
             FROM pg_catalog.pg_type AS t
             JOIN selected ON selected.oid = t.oid
             JOIN pg_catalog.pg_type AS element ON element.oid = t.typelem
             WHERE t.typsubscript = 'pg_catalog.array_subscript_handler'::regproc
               AND t.typelem <> 0
               AND element.typarray = t.oid
         )
         SELECT t.oid::bigint, n.nspname::text, t.typname::text,
                CASE
                    WHEN t.typsubscript = 'pg_catalog.array_subscript_handler'::regproc
                     AND element.typarray = t.oid
                    THEN NULLIF(t.typelem, 0)::bigint
                END
         FROM selected
         JOIN pg_catalog.pg_type AS t ON t.oid = selected.oid
         JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace
         LEFT JOIN pg_catalog.pg_type AS element ON element.oid = t.typelem",
    )
    .bind(argument_oids)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    Ok(rows
        .into_iter()
        .map(|(oid, schema, name, array_element)| {
            (
                oid,
                TypeName {
                    schema,
                    name,
                    array_element,
                },
            )
        })
        .collect())
}

type TypeIdentity = (i64, String, String, i64, i64, i64);

#[derive(Clone, Copy)]
enum TypeSelection<'a> {
    Names(&'a [(String, String)]),
    Rows(&'a [i64]),
}

// PostgreSQL ACL resolution follows IsTrueArrayType (element + handler),
// then multirange -> range. Unlike routine identity/discovery alias
// detection this deliberately includes oidvector and int2vector.
macro_rules! type_identities {
    ($from:literal) => {
        concat!(
            "SELECT t.oid::bigint, n.nspname::text, t.typname::text,
                    effective.oid::bigint, effective.typowner::bigint, effective.typrelid::bigint
             FROM ",
            $from,
            " LEFT JOIN pg_catalog.pg_type element
               ON element.oid = t.typelem
              AND t.typsubscript = 'pg_catalog.array_subscript_handler'::regproc
             LEFT JOIN pg_catalog.pg_range range_type
               ON range_type.rngmultitypid = COALESCE(element.oid, t.oid)
             JOIN pg_catalog.pg_type effective
               ON effective.oid = COALESCE(range_type.rngtypid, element.oid, t.oid)"
        )
    };
}

async fn load_type_identities(
    transaction: &mut PgTransaction<'_>,
    selection: TypeSelection<'_>,
) -> Result<Vec<TypeIdentity>, VerificationError> {
    let query = match selection {
        TypeSelection::Names(names) => {
            let (schemas, names): (Vec<_>, Vec<_>) = names
                .iter()
                .map(|(schema, name)| (schema.as_str(), name.as_str()))
                .unzip();
            sqlx::query_as::<_, TypeIdentity>(type_identities!(
                "unnest($1::text[], $2::text[]) AS requested(schema_name, type_name)
                 JOIN pg_catalog.pg_namespace AS n ON n.nspname = requested.schema_name
                 JOIN pg_catalog.pg_type AS t
                   ON t.typnamespace = n.oid AND t.typname = requested.type_name"
            ))
            .bind(schemas)
            .bind(names)
        }
        TypeSelection::Rows(relations) => sqlx::query_as::<_, TypeIdentity>(type_identities!(
            "pg_catalog.pg_class AS relation
             JOIN pg_catalog.pg_type AS t ON t.oid = relation.reltype
             JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace
              AND relation.oid = ANY($1::bigint[]::oid[])"
        ))
        .bind(relations),
    };
    query
        .fetch_all(&mut **transaction)
        .await
        .map_err(|error| VerificationError::Native(error.into()))
}

// A row type selected by name and again by its relation is deduplicated via `seen`.
async fn load_types(
    transaction: &mut PgTransaction<'_>,
    mut objects: Vec<TypeIdentity>,
    seen: &mut HashSet<i64>,
    holders: &RightHolders,
) -> Result<Vec<TypeObject>, VerificationError> {
    objects.retain(|(oid, ..)| seen.insert(*oid));
    if objects.is_empty() {
        return Ok(Vec::new());
    }
    let source_oids = objects
        .iter()
        .map(|(_, _, _, source, _, _)| *source)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let acl_rows = sqlx::query_as::<_, (i64, i64, String, bool)>(
        "SELECT effective.oid::bigint, acl.grantee::bigint,
                acl.privilege_type::text, acl.is_grantable
         FROM pg_catalog.pg_type effective
         CROSS JOIN LATERAL pg_catalog.aclexplode(
             COALESCE(effective.typacl, pg_catalog.acldefault('T'::\"char\", effective.typowner))) AS acl
         WHERE effective.oid = ANY($1::bigint[]::oid[])
           AND acl.grantee = ANY($2::bigint[]::oid[])",
    )
    .bind(&source_oids)
    .bind(holders.oids())
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let acls: HashMap<_, std::sync::Arc<[AclEntry]>> = group_acl_rows(acl_rows, AclKind::Type)
        .into_iter()
        .map(|(oid, acl)| (oid, acl.into()))
        .collect();
    Ok(objects
        .into_iter()
        .map(
            |(_, schema, name, source, owner, relation_oid)| TypeObject {
                schema,
                name,
                owner,
                relation_oid,
                acl: acls.get(&source).cloned().unwrap_or_default(),
            },
        )
        .collect())
}

async fn load_routines(
    transaction: &mut PgTransaction<'_>,
    names: &[(String, String)],
    holders: &RightHolders,
) -> Result<Vec<RoutineObject>, VerificationError> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let schemas = names
        .iter()
        .map(|(schema, _)| schema.clone())
        .collect::<Vec<_>>();
    let routine_names = names
        .iter()
        .map(|(_, name)| name.clone())
        .collect::<Vec<_>>();
    let objects = sqlx::query_as::<_, (i64, String, String, i64, bool, Vec<i64>)>(
        "SELECT p.oid::bigint, n.nspname::text, p.proname::text,
                p.proowner::bigint, p.prosecdef,
                ARRAY(SELECT argument::bigint FROM unnest(p.proargtypes) AS argument)
         FROM unnest($1::text[], $2::text[]) AS requested(schema_name, routine_name)
         JOIN pg_catalog.pg_namespace AS n ON n.nspname = requested.schema_name
         JOIN pg_catalog.pg_proc AS p
           ON p.pronamespace = n.oid AND p.proname = requested.routine_name",
    )
    .bind(&schemas)
    .bind(&routine_names)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let object_oids = objects
        .iter()
        .map(|(oid, _, _, _, _, _)| *oid)
        .collect::<Vec<_>>();
    let acl_rows = sqlx::query_as::<_, (i64, i64, String, bool)>(
        "SELECT p.oid::bigint, acl.grantee::bigint,
                acl.privilege_type::text, acl.is_grantable
         FROM pg_catalog.pg_proc AS p
         CROSS JOIN LATERAL pg_catalog.aclexplode(
             COALESCE(p.proacl, pg_catalog.acldefault('f'::\"char\", p.proowner))) AS acl
         WHERE p.oid = ANY($1::bigint[]::oid[])
           AND acl.grantee = ANY($2::bigint[]::oid[])",
    )
    .bind(&object_oids)
    .bind(holders.oids())
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    let mut acls = group_acl_rows(acl_rows, AclKind::Routine);
    Ok(objects
        .into_iter()
        .map(
            |(oid, schema, name, owner, security_definer, argument_types)| RoutineObject {
                schema,
                name,
                owner,
                security_definer,
                argument_types,
                acl: acls.remove(&oid).unwrap_or_default(),
            },
        )
        .collect())
}

async fn load_database(
    transaction: &mut PgTransaction<'_>,
) -> Result<(i64, DatabaseObject), VerificationError> {
    let (oid, name, owner) = sqlx::query_as::<_, (i64, String, i64)>(
        "SELECT d.oid::bigint, d.datname::text, d.datdba::bigint
         FROM pg_catalog.pg_database AS d
         WHERE d.datname = current_database()",
    )
    .fetch_one(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    Ok((
        oid,
        DatabaseObject {
            name,
            owner,
            acl: Vec::new(),
        },
    ))
}

async fn load_database_acl(
    transaction: &mut PgTransaction<'_>,
    oid: i64,
    holders: &RightHolders,
) -> Result<Vec<AclEntry>, VerificationError> {
    let acl_rows = sqlx::query_as::<_, (i64, i64, String, bool)>(
        "SELECT d.oid::bigint, acl.grantee::bigint,
                acl.privilege_type::text, acl.is_grantable
         FROM pg_catalog.pg_database AS d
         CROSS JOIN LATERAL pg_catalog.aclexplode(
             COALESCE(d.datacl, pg_catalog.acldefault('d'::\"char\", d.datdba))) AS acl
         WHERE d.oid = $1::bigint::oid
           AND acl.grantee = ANY($2::bigint[]::oid[])",
    )
    .bind(oid)
    .bind(holders.oids())
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| VerificationError::Native(error.into()))?;
    Ok(group_acl_rows(acl_rows, AclKind::Database)
        .remove(&oid)
        .unwrap_or_default())
}

#[derive(Clone, Copy)]
enum AclKind {
    Schema,
    Relation,
    Column,
    Type,
    Routine,
    Database,
    Parameter,
}

fn group_acl_rows(
    rows: Vec<(i64, i64, String, bool)>,
    kind: AclKind,
) -> HashMap<i64, Vec<AclEntry>> {
    let mut grouped = HashMap::new();
    for (oid, grantee, privilege, grant_option) in rows {
        if let Some(privilege) = map_privilege(kind, &privilege) {
            grouped.entry(oid).or_insert_with(Vec::new).push(AclEntry {
                grantee,
                privilege,
                grant_option,
            });
        }
    }
    grouped
}

fn map_privilege(kind: AclKind, privilege: &str) -> Option<ObjectPrivilege> {
    match (kind, privilege) {
        (AclKind::Schema, "USAGE") => Some(ObjectPrivilege::Usage),
        (AclKind::Schema, "CREATE") => Some(ObjectPrivilege::Create),
        (AclKind::Relation | AclKind::Column, "SELECT") => Some(ObjectPrivilege::Select),
        (AclKind::Relation | AclKind::Column, "INSERT") => Some(ObjectPrivilege::Insert),
        (AclKind::Relation | AclKind::Column, "UPDATE") => Some(ObjectPrivilege::Update),
        (AclKind::Relation, "DELETE") => Some(ObjectPrivilege::Delete),
        (AclKind::Relation, "TRUNCATE") => Some(ObjectPrivilege::Truncate),
        (AclKind::Relation | AclKind::Column, "REFERENCES") => Some(ObjectPrivilege::References),
        (AclKind::Relation, "TRIGGER") => Some(ObjectPrivilege::Trigger),
        (AclKind::Relation, "MAINTAIN") => Some(ObjectPrivilege::Maintain),
        (AclKind::Relation, "USAGE") => Some(ObjectPrivilege::Usage),
        (AclKind::Type, "USAGE") => Some(ObjectPrivilege::Usage),
        (AclKind::Routine, "EXECUTE") => Some(ObjectPrivilege::Execute),
        (AclKind::Database, "CONNECT") => Some(ObjectPrivilege::Connect),
        (AclKind::Database, "CREATE") => Some(ObjectPrivilege::Create),
        (AclKind::Database, "TEMPORARY") => Some(ObjectPrivilege::Temporary),
        (AclKind::Parameter, "SET") => Some(ObjectPrivilege::Set),
        (AclKind::Parameter, "ALTER SYSTEM") => Some(ObjectPrivilege::AlterSystem),
        _ => None,
    }
}
