use crate::{Deferral, UnmetInvariant};
use batter_flags_core::Version;
use batter_sqlx::CommitUnconfirmed;
use std::{error::Error, fmt};

/// A declarer's server-clock presence at validation time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    /// Heartbeat has not expired and the process has not stopped.
    Live,
    /// Heartbeat expired, but the process has not stopped or been pruned.
    Silent,
}
/// A blocking build; text is available explicitly, never through Debug.
#[derive(Clone, Eq, PartialEq)]
pub struct BlockingBuild {
    /// Application-provided build label.
    pub build: String,
    /// Server-clock presence class.
    pub presence: Presence,
}
impl fmt::Debug for BlockingBuild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockingBuild")
            .field("presence", &self.presence)
            .finish_non_exhaustive()
    }
}
/// Why no live process declares a successful mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UndeclaredBasis {
    /// A Silent or Stopped process references a declaring catalog.
    NoLiveDeclarer,
    /// Only unreferenced retained catalogs declare the key.
    Orphaned,
    /// No retained catalog declares the key. An older declaration may have
    /// been pruned, including when archiving or restoring a stored row.
    NeverDeclared,
}
/// Certain, non-mutating policy refusal. No arm authorizes replay.
#[derive(Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The stored state cannot be decoded by this writer.
    UnknownRowEncoding,
    /// A switch/flag or explicit type mismatch.
    WrongKind {
        /// Stored kind/type tag.
        stored: String,
        /// Requested kind/type tag.
        requested: String,
    },
    /// The key is a toggle, which takes only `on` or `off`, and the
    /// requested variant is neither. Judged from the stored row or retained
    /// declaration alone, so no Live or Silent declarer is needed to refuse it.
    NotAToggleVariant,
    /// Ordinary writes cannot change an archived key.
    Archived,
    /// Archive requires all declarers to be stopped or pruned.
    StillDeclared {
        /// Live and Silent blocking builds.
        builds: Vec<BlockingBuild>,
    },
    /// A retained declaration is restricted to declared mode.
    EnvironmentRestricted,
    /// No retained catalog declares the key for a changing `set` or `kill`
    /// request. An existing row alone cannot authorize the change.
    Undeclared,
    /// A Live or Silent declaration cannot decode the requested state.
    UndecodableByLiveDeclaration {
        /// Blocking builds, with presence classifications.
        builds: Vec<BlockingBuild>,
    },
    /// The guard's counter was reused by a different event or is absent from
    /// this history. Read the key again before choosing a new mutation.
    /// Migration: exhaustive `Refusal` matches must handle `RevisionHistoryMismatch`.
    RevisionHistoryMismatch,
    /// The caller's CAS revision exceeds the database head.
    RevisionAboveHead {
        /// The key's current revision, 0 for an absent row.
        current: Version,
        /// Actual database head.
        head: Version,
    },
    /// A retained catalog declares the flip coordinated, and the request
    /// refused coordinated flips because processes poll independently.
    CoordinatedFlip,
    /// A Live or Silent declarer's catalog predicts a possible new hold
    /// or a continuing hold on the written flag. A retained switch state
    /// can change the prediction.
    InvariantUnmet {
        /// Sorted, nonempty. Excludes continuing holds on other flags.
        unmet: Vec<UnmetInvariant>,
    },
    /// The request required a judgement for every Live or Silent declarer.
    /// This writer could not decode a manifest or, within a decoded catalog,
    /// the stored rows of more than four governing switches.
    InvariantsUnjudged {
        /// The catalogs that could not be judged, by cause.
        catalogs: crate::UnjudgedCatalogs,
    },
}
/// Commit acknowledgement was not obtained. Reconcile; never blindly replay.
/// Native completion failures retain `batter-sqlx`'s original evidence.
pub enum CommitUncertainty {
    /// Native commit completion failure.
    Native(CommitUnconfirmed),
    /// Budget expired after native COMMIT submission began and before acknowledgement.
    Deadline,
}
impl fmt::Debug for CommitUncertainty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for CommitUncertainty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("flags commit outcome unknown")
    }
}
impl Error for CommitUncertainty {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Native(e) => Some(e),
            Self::Deadline => None,
        }
    }
}
/// An audit event identified across restores. Its text form travels from the
/// acknowledged write report to the operator's rollout query.
///
/// ```
/// use batter_flags_postgres::WriteId;
/// let text = "8/6d76ed65-80cf-4ec2-a203-de11dfa82e89";
/// let write: WriteId = text.parse().unwrap();
/// assert_eq!(write.version().get(), 8);
/// assert_eq!(write.to_string(), text);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriteId {
    pub(crate) version: Version,
    pub(crate) event: uuid::Uuid,
}

impl WriteId {
    pub(crate) async fn present<'e>(
        self,
        executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM flags.flag_audit WHERE version = $1 AND publication_id = $2)")
            .bind(self.version.get() as i64).bind(self.event).fetch_one(executor).await
    }

    /// Counter allocated to this audit event.
    pub fn version(self) -> Version {
        self.version
    }
}

impl std::fmt::Display for WriteId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.version.get(), self.event)
    }
}

impl std::str::FromStr for WriteId {
    type Err = crate::ValidationError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (version, event) = text.split_once('/').ok_or(crate::ValidationError)?;
        let version: i64 = version.parse().map_err(|_| crate::ValidationError)?;
        if version <= 0 {
            return Err(crate::ValidationError);
        }
        Ok(Self {
            version: Version::new(version as u64),
            event: event.parse().map_err(|_| crate::ValidationError)?,
        })
    }
}
/// Exhaustive write/archive/restore result, released only after disposition.
#[derive(Debug)]
#[must_use]
pub enum WriteOutcome {
    /// Acknowledged write with at least one live declaring process.
    Written {
        /// Identity to pass to [`crate::PooledStore::rollout`].
        /// Migration: read the former `version` field with `write_id.version()`.
        write_id: WriteId,
        /// Previous state, available for deliberate inspection.
        previous: Option<StoredState>,
        /// Number of live declaring processes.
        live_declaring: usize,
        /// Possible holds, overrides and rollout delays. A process may
        /// serve the written state even when a deferral is listed.
        deferral: Deferral,
    },
    /// Acknowledged write without a live declaring process.
    WrittenUndeclared {
        /// Identity to pass to [`crate::PooledStore::rollout`].
        /// Migration: read the former `version` field with `write_id.version()`.
        write_id: WriteId,
        /// Why there was no live declaration.
        basis: UndeclaredBasis,
        /// Possible holds, overrides and rollout delays for any Silent
        /// declarer that is still running.
        deferral: Deferral,
    },
    /// Identical state; no counter or audit change.
    Unchanged {
        /// The row's last update (zero when absent).
        version: Version,
    },
    /// The row changed after the requested CAS revision.
    RevisionMismatch {
        /// Row's last update.
        current: Version,
        /// Store head observed under the counter lock.
        head: Version,
    },
    /// Certain, rolled-back policy refusal.
    Refused(Refusal),
    /// The proposed write may have committed. Its version is provisional.
    Uncertain {
        /// Proposed audit identity to compare with the retained history.
        /// Migration: read the former `proposed_version` as `proposed_write_id.version()`.
        proposed_write_id: WriteId,
        /// Native failure or commit-phase deadline.
        cause: CommitUncertainty,
    },
}
/// Retained row state. Formatting never prints the JSON value.
#[derive(Clone, PartialEq)]
pub struct StoredState(pub(crate) serde_json::Value);
impl StoredState {
    pub(crate) fn from_jsonb(text: &str) -> Self {
        // SQLx enables serde_json's raw_value feature. A reserved object member
        // can change the decoded JSON type even when deserialization succeeds.
        if !text.contains("$serde_json::private::")
            && let Ok(value) = serde_json::from_str(text)
            && exact_numbers(&value)
        {
            return Self(value);
        }
        Self(serde_json::Value::String(text.to_owned()))
    }

    /// Returns a JSON object, or the complete PostgreSQL JSONB text as a JSON
    /// string for decimals, integers outside i64 and u64, decoder-reserved
    /// markers or images the decoder cannot read.
    ///
    /// ```
    /// # fn inspect(state: &batter_flags_postgres::StoredState) {
    /// let image = state.value();
    /// if let Some(text) = image.as_str() {
    ///     assert!(!text.is_empty());
    /// } else {
    ///     assert!(image.is_object());
    /// }
    /// # }
    /// ```
    pub fn value(&self) -> &serde_json::Value {
        &self.0
    }
}
fn exact_numbers(image: &serde_json::Value) -> bool {
    use serde_json::Value;
    match image {
        Value::Number(number) => number.is_i64() || number.is_u64(),
        Value::Array(values) => values.iter().all(exact_numbers),
        Value::Object(fields) => fields.values().all(exact_numbers),
        Value::Bool(_) | Value::String(_) | Value::Null => true,
    }
}
impl fmt::Debug for StoredState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoredState([redacted])")
    }
}
