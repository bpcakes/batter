//! Server objects the decision live cases create, and the proof that a case
//! created them.
//!
//! An object is owned only when the case proves it created it: its CREATE and a
//! COMMENT carrying a fresh nonce run in one implicit transaction, and the
//! object is recorded on that acknowledgement or, after any error (a late
//! acknowledgement included), when the catalog shows it carries the nonce. A
//! colliding object never carries it. Teardown drops owned objects in reverse
//! order with RESTRICT, never CASCADE or IF EXISTS, so it cannot remove an
//! object the case does not own, and an object that fails to drop stays owned.
use super::support::{Result, bounded, combine};
use sqlx::{AssertSqlSafe, PgConnection};

/// Run `sql` on the observer within the shared bound.
pub(super) async fn run(observer: &mut PgConnection, sql: String) -> Result {
    bounded(sqlx::raw_sql(AssertSqlSafe(sql)).execute(observer))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into))
}

/// The kinds of server object a case creates.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Table,
    View,
    Type,
    Schema,
}

impl Kind {
    fn keyword(self) -> &'static str {
        match self {
            Self::Table => "TABLE",
            Self::View => "VIEW",
            Self::Type => "TYPE",
            Self::Schema => "SCHEMA",
        }
    }

    // The comment on the named object, NULL when it does not exist.
    fn comment(self) -> &'static str {
        match self {
            Self::Table | Self::View => "SELECT obj_description(to_regclass($1)::oid, 'pg_class')",
            Self::Type => "SELECT obj_description(to_regtype($1)::oid, 'pg_type')",
            Self::Schema => {
                "SELECT obj_description((SELECT oid FROM pg_catalog.pg_namespace \
                 WHERE nspname = $1), 'pg_namespace')"
            }
        }
    }
}

/// One server object by kind and qualified name.
pub(super) struct Object {
    kind: Kind,
    name: String,
}

impl Object {
    pub(super) fn new(kind: Kind, name: &str) -> Self {
        Self {
            kind,
            name: name.to_owned(),
        }
    }
}

/// What a creation attempt proved about its object.
enum Ownership {
    /// The object carries this attempt's nonce: the case created it.
    Owned,
    /// No object, or one without the nonce: the case did not create it.
    NotOwned,
}

/// The objects a case proved it created, in creation order.
#[derive(Default)]
pub(super) struct Created {
    owned: Vec<Object>,
}

impl Created {
    pub(super) fn is_empty(&self) -> bool {
        self.owned.is_empty()
    }

    pub(super) fn owns(&self, name: &str) -> bool {
        self.owned.iter().any(|object| object.name == name)
    }

    /// Create `object` with `create`, marked with a fresh nonce in the same
    /// implicit transaction, and own it once its creation is proven.
    pub(super) async fn create(
        &mut self,
        observer: &mut PgConnection,
        object: Object,
        create: String,
    ) -> Result {
        let nonce = format!("batter-decision-fixture-{}", uuid::Uuid::new_v4());
        let marked = format!(
            "{create}; COMMENT ON {} {} IS '{nonce}'",
            object.kind.keyword(),
            object.name
        );
        let created = run(observer, marked).await;
        let ownership = match &created {
            Ok(()) => Ok(Ownership::Owned),
            // The CREATE may have committed after the bound gave up on it.
            Err(_) => ownership(observer, &object, &nonce).await,
        };
        match ownership {
            Ok(Ownership::Owned) => self.owned.push(object),
            Ok(Ownership::NotOwned) => {}
            Err(error) => return combine(created, Err(error)),
        }
        created
    }

    /// Drop every owned object in reverse order with RESTRICT. An object that
    /// fails to drop stays owned and its error is kept; the others still drop.
    pub(super) async fn remove(&mut self, observer: &mut PgConnection) -> Result {
        let mut outcome = Ok(());
        let mut retained = Vec::new();
        while let Some(object) = self.owned.pop() {
            let drop = format!("DROP {} {} RESTRICT", object.kind.keyword(), object.name);
            if let Err(error) = run(observer, drop).await {
                outcome = combine(outcome, Err(error));
                retained.push(object);
            }
        }
        retained.reverse();
        self.owned = retained;
        outcome
    }
}

async fn ownership(observer: &mut PgConnection, object: &Object, nonce: &str) -> Result<Ownership> {
    let comment: Option<String> = bounded(
        sqlx::query_scalar(object.kind.comment())
            .bind(&object.name)
            .fetch_one(&mut *observer),
    )
    .await??;
    Ok(match comment {
        Some(comment) if comment == nonce => Ownership::Owned,
        _ => Ownership::NotOwned,
    })
}
