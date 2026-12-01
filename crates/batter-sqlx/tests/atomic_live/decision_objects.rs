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
//! it stays unresolved when even that check fails. When ownership is first
//! observed, the attempt records its drop set: the objects a DROP of the
//! carrier removes without asking, which are the carrier and, recursively, its
//! automatic, internal and partition dependents. RESTRICT refuses only normal
//! dependents, so another session's attachments (an OWNED BY sequence, an
//! index, a trigger, a policy) would otherwise vanish with it.
//!
//! Removal looks only for the object that carries the nonce, wherever it now
//! is. In one transaction it renames that object to a fresh name, verifies
//! that the renamed object is the carrier and that its drop set is still the
//! recorded one, and drops it with RESTRICT, never CASCADE or IF EXISTS. A
//! replacement that merely took a name the case used is never dropped, and any
//! refusal rolls the rename back. A removal's error is always kept. The
//! carrier is then looked up again: an attempt whose carrier is gone is
//! forgotten, one whose carrier still exists stays owned, and one whose check
//! fails stays unresolved.
//!
//! Every statement waits for responses still pending from an earlier one, so a
//! late error is never mistaken for the next statement's.
use super::support::{Result, bounded, combine, require};
use sqlx::{AssertSqlSafe, Connection, PgConnection, Row};
use std::time::Duration;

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
    Sequence,
    Type,
    Schema,
}

impl Kind {
    fn keyword(self) -> &'static str {
        match self {
            Self::Table => "TABLE",
            Self::View => "VIEW",
            Self::Sequence => "SEQUENCE",
            Self::Type => "TYPE",
            Self::Schema => "SCHEMA",
        }
    }

    /// The system catalog that holds this kind's objects and their comments.
    fn catalog(self) -> &'static str {
        match self {
            Self::Table | Self::View | Self::Sequence => "pg_class",
            Self::Type => "pg_type",
            Self::Schema => "pg_namespace",
        }
    }

    /// SQL naming the object with identifier `target` as it is called now.
    fn current(self) -> &'static str {
        match self {
            Self::Table | Self::View | Self::Sequence => "target::regclass::text",
            Self::Type => "target::regtype::text",
            Self::Schema => {
                "(SELECT quote_ident(nspname) FROM pg_catalog.pg_namespace WHERE oid = target)"
            }
        }
    }

    /// SQL reading the unqualified name of the object with identifier `target`.
    fn name(self) -> &'static str {
        match self {
            Self::Table | Self::View | Self::Sequence => {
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
#[derive(Clone, PartialEq, Eq)]
enum State {
    /// An object carrying the nonce existed, and dropping it would remove
    /// exactly these objects, as first observed.
    Owned { removes: Vec<String> },
    /// The outcome was not observed: an object carrying the nonce may exist.
    Unresolved,
}

/// SQL for the object of `catalog` that carries `nonce`, NULL when none does.
fn carrier_of(catalog: &str, nonce: &str) -> String {
    format!(
        "(SELECT d.objoid FROM pg_catalog.pg_description d \
         WHERE d.classoid = 'pg_catalog.{catalog}'::regclass AND d.objsubid = 0 \
         AND d.description = '{nonce}')"
    )
}

/// SQL evaluating to the sorted names of every object that dropping `root`
/// (an object identifier expression in `catalog`) removes without asking: the
/// object itself and, recursively, its automatic, internal and partition
/// dependents in pg_depend. NULL when `root` is NULL.
fn drop_set(catalog: &str, root: &str) -> String {
    format!(
        "(WITH RECURSIVE removed(classid, objid) AS ( \
             SELECT 'pg_catalog.{catalog}'::regclass::oid, {root} \
             UNION \
             SELECT d.classid, d.objid FROM pg_catalog.pg_depend d \
             JOIN removed r ON d.refclassid = r.classid AND d.refobjid = r.objid \
             WHERE d.deptype IN ('a', 'i', 'P', 'S') \
         ) \
         SELECT array_agg(entry ORDER BY entry) FROM ( \
             SELECT classid::regclass::text || ':' || objid AS entry \
             FROM removed WHERE objid IS NOT NULL \
         ) entries)"
    )
}

impl Attempt {
    /// One transaction that drops the object carrying this attempt's nonce,
    /// wherever it is, and only that object. It renames the carrier to a fresh
    /// name, verifies that the renamed object is the carrier and that dropping
    /// it removes exactly `removes`, then drops it with RESTRICT; anything else
    /// rolls the rename back.
    fn removal(&self, removes: &[String]) -> String {
        let kind = self.object.kind;
        let (keyword, catalog) = (kind.keyword(), kind.catalog());
        let (current, name) = (kind.current(), kind.name());
        let (nonce, fresh) = (&self.nonce, fresh_name());
        let carrier = carrier_of(catalog, nonce);
        let present = drop_set(catalog, "target");
        let expected = removes
            .iter()
            .map(|entry| format!("'{entry}'"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "DO $removal$
            DECLARE target oid;
            BEGIN
                target := {carrier};
                IF target IS NULL THEN
                    RETURN;
                END IF;
                EXECUTE format('ALTER {keyword} %s RENAME TO %I', {current}, '{fresh}');
                IF {name} IS DISTINCT FROM '{fresh}'
                    OR obj_description(target, '{catalog}') IS DISTINCT FROM '{nonce}' THEN
                    RAISE EXCEPTION 'the renamed object does not carry the attempt''s nonce';
                END IF;
                IF {present} IS DISTINCT FROM ARRAY[{expected}]::text[] THEN
                    RAISE EXCEPTION 'dropping it would also remove objects the case did not create';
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
        self.attempts.iter().any(|attempt| {
            attempt.object.name == name && matches!(attempt.state, State::Owned { .. })
        })
    }

    /// An attempt on `name` is recorded, but its outcome is not yet known.
    pub(super) fn unresolved(&self, name: &str) -> bool {
        self.attempts
            .iter()
            .any(|attempt| attempt.object.name == name && attempt.state == State::Unresolved)
    }

    /// Run `CREATE <kind> <name> <definition>`, marked with a fresh nonce and
    /// with its drop set recorded in the same implicit transaction, and record
    /// what the attempt proved.
    pub(super) async fn create(
        &mut self,
        observer: &mut PgConnection,
        object: Object,
        definition: &str,
    ) -> Result {
        let nonce = format!("batter-decision-fixture-{}", uuid::Uuid::new_v4());
        let (keyword, name) = (object.kind.keyword(), &object.name);
        let removes = drop_set(
            object.kind.catalog(),
            &carrier_of(object.kind.catalog(), &nonce),
        );
        let marked = format!(
            "CREATE {keyword} {name} {definition}; \
             COMMENT ON {keyword} {name} IS '{nonce}'; SELECT {removes}"
        );
        let created = match fetch_set(observer, marked).await {
            Ok(Some(removes)) => {
                self.attempts.push(Attempt {
                    object,
                    nonce,
                    state: State::Owned { removes },
                });
                return Ok(());
            }
            Ok(None) => Err("the created object does not carry its nonce".into()),
            Err(error) => Err(error),
        };
        // The CREATE may have committed after the bound gave up on it.
        let (state, checked) = match carrier(observer, object.kind, &nonce).await {
            Ok(Some(removes)) => (State::Owned { removes }, Ok(())),
            Ok(None) => return created,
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
    /// An unresolved attempt is first checked by its nonce, which records the
    /// drop set it first observes. A removal's error is always kept; a nonce
    /// check then decides the attempt: forgotten when no carrier is left, owned
    /// when its carrier exists, unresolved when the check fails.
    pub(super) async fn remove(&mut self, observer: &mut PgConnection) -> Result {
        let mut outcome = Ok(());
        let mut retained = Vec::new();
        while let Some(mut attempt) = self.attempts.pop() {
            let kind = attempt.object.kind;
            let removes = match &attempt.state {
                State::Owned { removes } => removes.clone(),
                State::Unresolved => match carrier(observer, kind, &attempt.nonce).await {
                    Ok(Some(removes)) => removes,
                    // Nothing carries the nonce: the CREATE never committed.
                    Ok(None) => continue,
                    Err(error) => {
                        outcome = combine(outcome, Err(error));
                        retained.push(attempt);
                        continue;
                    }
                },
            };
            let Err(error) = run(observer, attempt.removal(&removes)).await else {
                continue;
            };
            outcome = combine(outcome, Err(error));
            match carrier(observer, kind, &attempt.nonce).await {
                // The removal took effect after the bound gave up on it; its
                // error is kept all the same.
                Ok(None) => {}
                Ok(Some(_)) => {
                    attempt.state = State::Owned { removes };
                    retained.push(attempt);
                }
                Err(check) => {
                    outcome = combine(outcome, Err(check));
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

/// The drop set of the object of `kind` that carries `nonce`, or `None` when
/// no object does, read once every response still pending on the observer
/// has arrived, so an earlier attempt's transaction has ended.
async fn carrier(
    observer: &mut PgConnection,
    kind: Kind,
    nonce: &str,
) -> Result<Option<Vec<String>>> {
    let catalog = kind.catalog();
    fetch_set(
        observer,
        format!("SELECT {}", drop_set(catalog, &carrier_of(catalog, nonce))),
    )
    .await
}

/// Run `sql`, whose last statement selects one drop set, on the observer
/// within the shared bound, once nothing an earlier statement left pending
/// remains.
async fn fetch_set(observer: &mut PgConnection, sql: String) -> Result<Option<Vec<String>>> {
    settle(observer).await?;
    let rows = bounded(sqlx::raw_sql(AssertSqlSafe(sql)).fetch_all(&mut *observer)).await??;
    let row = rows.last().ok_or("the drop set query returned no row")?;
    Ok(row.try_get::<Option<Vec<String>>, _>(0)?)
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_keep_the_error_of_a_drop_completed_late() -> Result {
    let mut fixture = super::fixture().await?;
    let held = format!("public.batter_decision_held_{}", fixture.key);
    let mut created = Created::default();
    let body = async {
        let object = Object::new(Kind::Table, &held);
        created
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        // Another session holds a lock on the table past the bound, then
        // releases it: the drop completes late.
        let mut holder = bounded(fixture.pool.acquire()).await??.detach();
        let lock = format!("BEGIN; LOCK TABLE {held} IN ACCESS SHARE MODE");
        bounded(sqlx::raw_sql(AssertSqlSafe(lock)).execute(&mut holder)).await??;
        let release = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            bounded(sqlx::raw_sql("COMMIT").execute(&mut holder)).await
        };
        let (late, released) = tokio::join!(created.remove(&mut fixture.observer), release);
        released??;
        drop(holder);
        let gone: bool = bounded(
            sqlx::query_scalar("SELECT to_regclass($1) IS NULL")
                .bind(&held)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        require!(
            late.is_err() && created.is_empty() && gone,
            "a drop completed after the bound is forgotten and its timeout is kept"
        )?;
        Ok(())
    }
    .await;
    let removed = created.remove(&mut fixture.observer).await;
    fixture.finish(combine(body, removed)).await
}
