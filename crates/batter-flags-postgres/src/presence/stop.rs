use super::ProcessPresence;
use crate::{ErrorClass, StoreError};
use tokio::time::Instant;

/// Why a stop was not recorded, and whether the process may still be Live.
#[derive(Debug)]
pub enum StopFailure {
    /// The stop certainly did not commit. The presence is handed back, so the
    /// process can keep sending heartbeats or try to stop again.
    NotRecorded {
        /// Why it failed.
        error: StoreError,
        /// The unchanged capability.
        presence: Box<ProcessPresence>,
    },
    /// The stop may have committed. Consuming the presence prevents a heartbeat from recreating
    /// a pruned row. An unstopped row expires normally.
    Unknown {
        /// What made the outcome unknown.
        error: StoreError,
    },
}

impl std::fmt::Display for StopFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRecorded { .. } => f.write_str("flags process stop was not recorded"),
            Self::Unknown { .. } => f.write_str("flags process stop outcome is unknown"),
        }
    }
}

impl std::error::Error for StopFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotRecorded { error, .. } | Self::Unknown { error } => Some(error),
        }
    }
}

/// What recording a stop did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopOutcome {
    /// The process is now Stopped.
    Stopped,
    /// The process's row was already stopped, by something other than this
    /// presence, which is consumed by the stop it records.
    AlreadyStopped,
    /// No row exists: no heartbeat of the process committed, or prune removed
    /// its row. A heartbeat still committing when the stop began has settled
    /// without committing.
    NotRegistered,
}

impl ProcessPresence {
    /// Consumes the presence and marks the row stopped without changing expiry. Waits for any
    /// outstanding heartbeat commit before deciding whether the row exists.
    pub async fn stop(self, deadline: Instant) -> Result<StopOutcome, StopFailure> {
        let presence = self;
        let process = presence.process.as_uuid();
        let store = presence.store.clone();
        let marked = store
            .atomically(deadline, async |sql| {
                // A dropped heartbeat may still be committing. Its transaction releases this
                // lock before the next statement takes the snapshot that must see its row.
                super::identity_lock(sql, presence.process).await?;
                let stopped: Option<bool> = sqlx::query_scalar("WITH target AS (SELECT process_id, stopped_at IS NOT NULL AS stopped FROM flags.flag_processes WHERE process_id = $1 FOR UPDATE), \
                    marked AS (UPDATE flags.flag_processes p SET stopped_at = clock_timestamp() FROM target WHERE p.process_id = target.process_id AND NOT target.stopped RETURNING p.process_id) \
                    SELECT stopped FROM target")
                    .bind(process).fetch_optional(sql.executor()).await?;
                Ok(match stopped {
                    None => StopOutcome::NotRegistered,
                    Some(false) => StopOutcome::Stopped,
                    Some(true) => StopOutcome::AlreadyStopped,
                })
            })
            .await;
        match marked {
            Ok(outcome) => Ok(outcome),
            Err(error) if error.class() == ErrorClass::CommitUnknown => {
                Err(StopFailure::Unknown { error })
            }
            Err(error) => Err(StopFailure::NotRecorded {
                error,
                presence: Box::new(presence),
            }),
        }
    }
}
