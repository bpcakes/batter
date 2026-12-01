//! Server objects the decision live cases create, and the proof that a case
//! created them.
//!
//! A fresh nonce is each object's identity, from creation to removal. Each
//! attempt runs `CREATE <kind> <name>`, the case's definition and a COMMENT
//! carrying the nonce in one implicit transaction. The CREATE comes first, so
//! the COMMENT can only mark an object that statement created: a colliding
//! object fails the CREATE and never carries the nonce.
//!
//! An attempt is owned on its acknowledgement. After any error, a late
//! acknowledgement included, it is owned when an object carrying its nonce
//! exists once every response still pending on the observer has arrived, and
//! it stays unresolved when even that check fails.
//!
//! Removal looks only for the object that carries the nonce, wherever it now
//! is. In one transaction it renames that object to a fresh name, verifies
//! that the renamed object is the carrier, and drops it with RESTRICT, never
//! CASCADE or IF EXISTS. A replacement that merely took a name the case used is
//! never dropped, and a refused drop rolls the rename back. When removal fails,
//! the carrier is looked up again: an attempt whose carrier still exists stays
//! owned, one whose check fails stays unresolved, and both keep their errors.
//!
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

    /// The system catalog that holds this kind's objects and their comments.
    fn catalog(self) -> &'static str {
        match self {
            Self::Table | Self::View => "pg_class",
            Self::Type => "pg_type",
            Self::Schema => "pg_namespace",
        }
    }

    /// SQL naming the object with identifier `target` as it is called now.
    fn current(self) -> &'static str {
        match self {
            Self::Table | Self::View => "target::regclass::text",
            Self::Type => "target::regtype::text",
            Self::Schema => {
                "(SELECT quote_ident(nspname) FROM pg_catalog.pg_namespace WHERE oid = target)"
            }
        }
    }

    /// SQL reading the unqualified name of the object with identifier `target`.
    fn name(self) -> &'static str {
        match self {
            Self::Table | Self::View => {
                "(SELECT relname FROM pg_catalog.pg_class WHERE oid = target)"
            }
            Self::Type => "(SELECT typname FROM pg_catalog.pg_type WHERE oid = target)",
            Self::Schema => "(SELECT nspname FROM pg_catalog.pg_namespace WHERE oid = target)",
        }
    }
}

/// One server object by kind and the qualified name the case created it under.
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

/// A recorded creation attempt and the nonce that identifies its object.
struct Attempt {
    object: Object,
    nonce: String,
    state: State,
}

/// What the case has established about an attempt's object.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// An object carrying the nonce existed when last checked.
    Owned,
    /// The outcome was not observed: an object carrying the nonce may exist.
    Unresolved,
}

/// Whether an object carrying a nonce exists.
enum Carrier {
    Exists,
    Absent,
}

impl Attempt {
    /// One transaction that drops the object carrying this attempt's nonce,
    /// wherever it is, and only that object. It renames the carrier to a fresh
    /// name, verifies that the renamed object is the carrier, then drops it
    /// with RESTRICT; anything else rolls the rename back.
    fn removal(&self) -> String {
        let kind = self.object.kind;
        let (keyword, catalog) = (kind.keyword(), kind.catalog());
        let (current, name) = (kind.current(), kind.name());
        let (nonce, fresh) = (&self.nonce, fresh_name());
        format!(
            "DO $removal$
            DECLARE target oid;
            BEGIN
                SELECT d.objoid INTO target FROM pg_catalog.pg_description d
                WHERE d.classoid = 'pg_catalog.{catalog}'::regclass AND d.objsubid = 0
                    AND d.description = '{nonce}';
                IF target IS NULL THEN
                    RETURN;
                END IF;
                EXECUTE format('ALTER {keyword} %s RENAME TO %I', {current}, '{fresh}');
                IF {name} IS DISTINCT FROM '{fresh}'
                    OR obj_description(target, '{catalog}') IS DISTINCT FROM '{nonce}' THEN
                    RAISE EXCEPTION 'the renamed object does not carry the attempt''s nonce';
                END IF;
                EXECUTE format('DROP {keyword} %s RESTRICT', {current});
            END
            $removal$"
        )
    }
}

/// A name no other session knows, for the object being removed.
fn fresh_name() -> String {
    format!("batter_decision_removing_{}", uuid::Uuid::new_v4().simple())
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

    /// The case owns the object it created under `name`.
    pub(super) fn owns(&self, name: &str) -> bool {
        self.recorded(name, State::Owned)
    }

    /// An attempt on `name` is recorded, but its outcome is not yet known.
    pub(super) fn unresolved(&self, name: &str) -> bool {
        self.recorded(name, State::Unresolved)
    }

    fn recorded(&self, name: &str, state: State) -> bool {
        self.attempts
            .iter()
            .any(|attempt| attempt.object.name == name && attempt.state == state)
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
            self.attempts.push(Attempt {
                object,
                nonce,
                state: State::Owned,
            });
            return created;
        }
        // The CREATE may have committed after the bound gave up on it.
        let (state, checked) = match carrier(observer, &nonce).await {
            Ok(Carrier::Exists) => (State::Owned, Ok(())),
            Ok(Carrier::Absent) => return created,
            Err(error) => (State::Unresolved, Err(error)),
        };
        self.attempts.push(Attempt {
            object,
            nonce,
            state,
        });
        combine(created, checked)
    }

    /// Remove every recorded attempt's object in reverse order of creation.
    /// An attempt whose removal fails is checked again by its nonce: it is
    /// forgotten when no carrier is left, stays owned when its carrier exists
    /// and stays unresolved when the check fails, with its errors kept.
    pub(super) async fn remove(&mut self, observer: &mut PgConnection) -> Result {
        let mut outcome = Ok(());
        let mut retained = Vec::new();
        while let Some(mut attempt) = self.attempts.pop() {
            let Err(error) = run(observer, attempt.removal()).await else {
                continue;
            };
            match carrier(observer, &attempt.nonce).await {
                // The removal took effect after the bound gave up on it.
                Ok(Carrier::Absent) => {}
                Ok(Carrier::Exists) => {
                    outcome = combine(outcome, Err(error));
                    attempt.state = State::Owned;
                    retained.push(attempt);
                }
                Err(check) => {
                    outcome = combine(combine(outcome, Err(error)), Err(check));
                    attempt.state = State::Unresolved;
                    retained.push(attempt);
                }
            }
        }
        retained.reverse();
        self.attempts = retained;
        outcome
    }
}

/// Whether any object carries `nonce`, read once every response still pending
/// on the observer has arrived, so an earlier attempt's transaction has ended.
async fn carrier(observer: &mut PgConnection, nonce: &str) -> Result<Carrier> {
    settle(observer).await?;
    let exists: bool = bounded(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_description \
             WHERE objsubid = 0 AND description = $1)",
        )
        .bind(nonce)
        .fetch_one(&mut *observer),
    )
    .await??;
    Ok(if exists {
        Carrier::Exists
    } else {
        Carrier::Absent
    })
}
