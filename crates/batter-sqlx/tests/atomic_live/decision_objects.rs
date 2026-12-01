//! Server objects the decision live cases create, and the proof that a case
//! created them.
//!
//! The evidence lives with the object. Each attempt runs `CREATE <kind>
//! <name>`, the case's definition and, in the same implicit transaction, a
//! COMMENT holding a fresh nonce and the object's drop set: the objects a DROP
//! of it removes without asking, which are the object and, recursively, its
//! automatic, internal and partition dependents in pg_depend. The CREATE comes
//! first, so the COMMENT can only mark an object that statement created; a
//! colliding object fails the CREATE and never carries the nonce.
//!
//! An attempt is owned on its acknowledgement. After any error, a late
//! acknowledgement included, it is owned when an object carrying its nonce
//! exists once every response still pending on the observer has arrived, and
//! it stays unresolved when even that check fails. Every decision reads the
//! evidence the CREATE recorded and never adopts a later observation.
//!
//! Removal pins the observer to READ COMMITTED, then looks only for the object
//! that carries the nonce, wherever it now is. In one transaction it renames
//! that object to a fresh name, verifies that the renamed object is the
//! carrier and that its drop set is still the one recorded with it, and drops
//! it with RESTRICT, never CASCADE or IF EXISTS. RESTRICT refuses only normal
//! dependents, so the comparison is what keeps a separately created object
//! attached to the carrier (an OWNED BY sequence, an index, a trigger, a
//! policy) from vanishing with it. A replacement that merely took a name the
//! case used is never dropped either, and any refusal rolls the rename back. A
//! removal's error is always kept; the carrier is then looked up again: an
//! attempt whose carrier is gone is forgotten, one whose carrier still exists
//! stays owned, and one whose check fails stays unresolved.
//!
//! The guarantee covers objects with their own identity. Parts and properties
//! of an object the case created (its columns, enum labels, privileges,
//! comments or options) belong to that object and go with it; the disposable
//! database runs only the live suite, and no case alters another's objects.
//!
//! Every statement waits for responses still pending from an earlier one, so a
//! late error is never mistaken for the next statement's; such an error is
//! kept, with the attempt that gave up on it or with the statement that found
//! it, rather than dropped.
use super::support::{Result, bounded, combine};
use sqlx::{AssertSqlSafe, Connection, PgConnection};

/// Run `sql` on the observer within the shared bound, once nothing an earlier
/// statement left pending remains. A late error found while waiting belongs to
/// that earlier statement; it is kept in this result, and `sql` still runs.
pub(super) async fn run(observer: &mut PgConnection, sql: String) -> Result {
    let drained = settle(observer).await?;
    let ran = bounded(sqlx::raw_sql(AssertSqlSafe(sql)).execute(observer))
        .await
        .and_then(|result| result.map(|_| ()).map_err(Into::into));
    combine(drained.into_result(), ran)
}

/// What waiting for the observer's pending responses found.
enum Drained {
    /// Nothing was pending, or the pending response ended without error.
    Clean,
    /// An earlier statement failed on the server after its caller gave up on
    /// it; this is that statement's own error.
    Failed(sqlx::Error),
}

impl Drained {
    fn into_result(self) -> Result {
        match self {
            Self::Clean => Ok(()),
            Self::Failed(error) => Err(error.into()),
        }
    }
}

/// Wait within the shared bound until every response still pending on the
/// observer has arrived, so an earlier statement's transaction has ended.
/// SQLx's ping sends Sync and drains those responses first, returning a
/// pending ErrorResponse as a database error: that is the earlier statement's
/// own outcome, which the caller keeps.
async fn settle(observer: &mut PgConnection) -> Result<Drained> {
    match bounded(observer.ping()).await? {
        Ok(()) => Ok(Drained::Clean),
        Err(error @ sqlx::Error::Database(_)) => Ok(Drained::Failed(error)),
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

    /// SQL for the identifier of the object of this kind called `name`.
    fn identifier(self, name: &str) -> String {
        match self {
            Self::Table | Self::View | Self::Sequence => format!("'{name}'::regclass::oid"),
            Self::Type => format!("'{name}'::regtype::oid"),
            Self::Schema => format!("'{name}'::regnamespace::oid"),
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

/// What the case has established about an attempt's object. The drop set is
/// not held here: it lives with the object, recorded by its CREATE.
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

/// SQL for the object of `catalog` whose comment starts with `nonce`, NULL
/// when there is none.
fn carrier_of(catalog: &str, nonce: &str) -> String {
    format!(
        "(SELECT d.objoid FROM pg_catalog.pg_description d \
         WHERE d.classoid = 'pg_catalog.{catalog}'::regclass AND d.objsubid = 0 \
         AND split_part(d.description, ' ', 1) = '{nonce}')"
    )
}

/// SQL evaluating to the sorted names of every object that dropping `root`
/// (an object identifier expression in `catalog`) removes without asking: the
/// object itself and, recursively, its automatic, internal and partition
/// dependents in pg_depend.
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
    /// wherever it is, and only that object. It reads the drop set recorded
    /// with the object, renames the carrier to a fresh name, verifies that the
    /// renamed object is the carrier and that its drop set is unchanged, then
    /// drops it with RESTRICT; anything else rolls the rename back.
    fn removal(&self) -> String {
        let kind = self.object.kind;
        let (keyword, catalog) = (kind.keyword(), kind.catalog());
        let (current, name) = (kind.current(), kind.name());
        let (nonce, fresh) = (&self.nonce, fresh_name());
        let carrier = carrier_of(catalog, nonce);
        let present = drop_set(catalog, "target");
        format!(
            "DO $removal$
            DECLARE
                target oid;
                recorded text[];
            BEGIN
                target := {carrier};
                IF target IS NULL THEN
                    RETURN;
                END IF;
                recorded := string_to_array(
                    split_part(obj_description(target, '{catalog}'), ' ', 2), ',');
                EXECUTE format('ALTER {keyword} %s RENAME TO %I', {current}, '{fresh}');
                IF {name} IS DISTINCT FROM '{fresh}'
                    OR split_part(obj_description(target, '{catalog}'), ' ', 1)
                        IS DISTINCT FROM '{nonce}' THEN
                    RAISE EXCEPTION 'the renamed object does not carry the attempt''s nonce';
                END IF;
                IF {present} IS DISTINCT FROM recorded THEN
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

    /// Run `CREATE <kind> <name> <definition>` and, in the same implicit
    /// transaction, record a fresh nonce and the new object's drop set in its
    /// comment; then record what the attempt proved.
    pub(super) async fn create(
        &mut self,
        observer: &mut PgConnection,
        object: Object,
        definition: &str,
    ) -> Result {
        let nonce = format!("batter-decision-fixture-{}", uuid::Uuid::new_v4());
        let kind = object.kind;
        let (keyword, name) = (kind.keyword(), &object.name);
        let removes = drop_set(kind.catalog(), &kind.identifier(name));
        let marked = format!(
            "CREATE {keyword} {name} {definition};
            DO $evidence$
            BEGIN
                EXECUTE format('COMMENT ON {keyword} {name} IS %L',
                    '{nonce} ' || array_to_string({removes}, ','));
            END
            $evidence$"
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
        // The CREATE may have committed, or failed, after the bound gave up
        // on it: wait for its response, whose late error is this attempt's.
        // If even that wait fails, the outcome is unknown.
        let created = match settle(observer).await {
            Ok(drained) => combine(created, drained.into_result()),
            Err(error) => {
                self.attempts.push(Attempt {
                    object,
                    nonce,
                    state: State::Unresolved,
                });
                return combine(created, Err(error));
            }
        };
        let (state, checked) = match carrier(observer, kind, &nonce).await {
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

    /// Remove every recorded attempt's object in reverse order of creation,
    /// each by the evidence recorded with it. A removal's error is always
    /// kept; a nonce check then decides the attempt: forgotten when no carrier
    /// is left, owned when its carrier exists, unresolved when the check fails.
    pub(super) async fn remove(&mut self, observer: &mut PgConnection) -> Result {
        // The drop set is compared after the rename's lock wait; a REPEATABLE
        // READ snapshot taken before that wait could hide an attachment that
        // DROP's own catalog scan would then remove.
        let pinned = "SET default_transaction_isolation TO 'read committed'";
        run(observer, pinned.to_owned()).await?;
        let mut outcome = Ok(());
        let mut retained = Vec::new();
        while let Some(mut attempt) = self.attempts.pop() {
            let Err(error) = run(observer, attempt.removal()).await else {
                continue;
            };
            outcome = combine(outcome, Err(error));
            // A removal that failed on the server after the bound gave up on it
            // reports that late error too. If even the wait fails, the outcome
            // is unknown.
            match settle(observer).await {
                Ok(drained) => outcome = combine(outcome, drained.into_result()),
                Err(wait) => {
                    outcome = combine(outcome, Err(wait));
                    attempt.state = State::Unresolved;
                    retained.push(attempt);
                    continue;
                }
            }
            match carrier(observer, attempt.object.kind, &attempt.nonce).await {
                // Gone: the removal took effect late, or the CREATE never
                // committed. The error is kept all the same.
                Ok(Carrier::Absent) => {}
                Ok(Carrier::Exists) => {
                    attempt.state = State::Owned;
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

/// Whether an object of `kind` carries `nonce`, read once every response still
/// pending on the observer has arrived, so an earlier attempt's transaction
/// has ended.
async fn carrier(observer: &mut PgConnection, kind: Kind, nonce: &str) -> Result<Carrier> {
    // Callers collect the late error first, so nothing should be pending; a
    // late error found anyway fails the check rather than vanish.
    settle(observer).await?.into_result()?;
    let check = format!("SELECT {} IS NOT NULL", carrier_of(kind.catalog(), nonce));
    let exists: bool =
        bounded(sqlx::query_scalar(AssertSqlSafe(check)).fetch_one(&mut *observer)).await??;
    Ok(if exists {
        Carrier::Exists
    } else {
        Carrier::Absent
    })
}
