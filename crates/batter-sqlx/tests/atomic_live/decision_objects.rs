//! Server objects the decision live cases create, and the proof that a case
//! created them.
//!
//! Each attempt runs `CREATE <kind> <name>`, the case's definition and a
//! COMMENT carrying a fresh nonce in one implicit transaction. The CREATE comes
//! first, so the COMMENT can only mark an object that statement created: a
//! colliding object fails the CREATE and never carries the nonce. An attempt is
//! owned on its acknowledgement. After any error, a late acknowledgement
//! included, the catalog decides once every response still pending on the
//! observer has arrived. When even that check fails, the attempt stays
//! unresolved with its nonce and teardown checks it again. Teardown drops owned
//! objects in reverse order with RESTRICT, never CASCADE or IF EXISTS, so it
//! cannot remove an object the case does not own. An object that fails to drop
//! and an attempt still unresolved stay recorded, and their errors are kept.
//! Every statement waits for responses still pending from an earlier one, so a
//! late error is never mistaken for the next statement's.
use super::support::{Result, bounded, combine};
use sqlx::{AssertSqlSafe, Connection, PgConnection};

/// Run `sql` on the observer within the shared bound, once nothing an earlier
/// statement left pending remains.
pub(super) async fn run(observer: &mut PgConnection, sql: String) -> Result {
    settle(observer).await?;
    bounded(sqlx::raw_sql(AssertSqlSafe(sql)).execute(observer))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into))
}

/// Wait within the shared bound until every response still pending on the
/// observer has arrived, so an earlier statement's transaction has ended.
/// SQLx's ping sends Sync and drains those responses first; a database error
/// it returns is that earlier statement's own outcome, already reported by the
/// call that gave up on it.
async fn settle(observer: &mut PgConnection) -> Result {
    match bounded(observer.ping()).await? {
        Ok(()) | Err(sqlx::Error::Database(_)) => Ok(()),
        Err(error) => Err(error.into()),
    }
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

/// What the catalog shows about an attempt's object.
enum Ownership {
    /// The object carries the attempt's nonce: the case created it.
    Owned,
    /// No object, or one without the nonce: the case did not create it.
    NotOwned,
}

/// A recorded creation attempt.
enum Attempt {
    /// The case proved it created the object.
    Owned(Object),
    /// The outcome was never observed, so the CREATE may have committed: the
    /// nonce decides at teardown.
    Unresolved { object: Object, nonce: String },
}

/// The creation attempts a case recorded, in creation order.
#[derive(Default)]
pub(super) struct Created {
    attempts: Vec<Attempt>,
}

impl Created {
    pub(super) fn is_empty(&self) -> bool {
        self.attempts.is_empty()
    }

    /// The case proved it created the object named `name`.
    pub(super) fn owns(&self, name: &str) -> bool {
        self.attempts
            .iter()
            .any(|attempt| matches!(attempt, Attempt::Owned(object) if object.name == name))
    }

    /// An attempt on `name` is recorded, but its outcome is not yet known.
    pub(super) fn unresolved(&self, name: &str) -> bool {
        self.attempts.iter().any(
            |attempt| matches!(attempt, Attempt::Unresolved { object, .. } if object.name == name),
        )
    }

    /// Run `CREATE <kind> <name> <definition>`, marked with a fresh nonce in
    /// the same implicit transaction, and record what the attempt proved.
    pub(super) async fn create(
        &mut self,
        observer: &mut PgConnection,
        object: Object,
        definition: &str,
    ) -> Result {
        let nonce = format!("batter-decision-fixture-{}", uuid::Uuid::new_v4());
        let (keyword, name) = (object.kind.keyword(), &object.name);
        let marked = format!(
            "CREATE {keyword} {name} {definition}; COMMENT ON {keyword} {name} IS '{nonce}'"
        );
        let created = run(observer, marked).await;
        if created.is_ok() {
            self.attempts.push(Attempt::Owned(object));
            return created;
        }
        // The CREATE may have committed after the bound gave up on it.
        match ownership(observer, &object, &nonce).await {
            Ok(Ownership::Owned) => self.attempts.push(Attempt::Owned(object)),
            Ok(Ownership::NotOwned) => {}
            Err(error) => {
                self.attempts.push(Attempt::Unresolved { object, nonce });
                return combine(created, Err(error));
            }
        }
        created
    }

    /// Resolve and drop every recorded attempt in reverse order: an owned
    /// object drops with RESTRICT, an unresolved attempt is checked by its
    /// nonce first and forgotten when it does not carry it. An object that
    /// fails to drop and an attempt still unresolved stay recorded with their
    /// errors; the others are still processed.
    pub(super) async fn remove(&mut self, observer: &mut PgConnection) -> Result {
        let mut outcome = Ok(());
        let mut retained = Vec::new();
        while let Some(attempt) = self.attempts.pop() {
            let object = match attempt {
                Attempt::Owned(object) => object,
                Attempt::Unresolved { object, nonce } => {
                    match ownership(observer, &object, &nonce).await {
                        Ok(Ownership::Owned) => object,
                        Ok(Ownership::NotOwned) => continue,
                        Err(error) => {
                            outcome = combine(outcome, Err(error));
                            retained.push(Attempt::Unresolved { object, nonce });
                            continue;
                        }
                    }
                }
            };
            let drop = format!("DROP {} {} RESTRICT", object.kind.keyword(), object.name);
            if let Err(error) = run(observer, drop).await {
                outcome = combine(outcome, Err(error));
                retained.push(Attempt::Owned(object));
            }
        }
        retained.reverse();
        self.attempts = retained;
        outcome
    }
}

/// Whether `object` carries `nonce`, read once the attempt's transaction has
/// ended.
async fn ownership(observer: &mut PgConnection, object: &Object, nonce: &str) -> Result<Ownership> {
    settle(observer).await?;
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
