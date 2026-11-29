//! Writing the last-good file: one writer at a time, under a directory lock,
//! through a fixed temporary file and a rename.

use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use batter_flags_core::Version;
use tokio::time::Instant;

use super::{
    LastGoodStatus, PersistFailure, SnapshotDirectory, SnapshotFilePath,
    format::{self, FileSnapshot},
    path::{Initial, read_bounded},
};

/// The special first-write authority is tied to the opened startup file.
#[derive(Clone)]
enum Written {
    Startup(Arc<SnapshotDirectory>),
    /// The first publication preserved another writer's file.
    Preserved,
    /// The last version this process replaced, even if syncing failed.
    At(u64),
}

impl Written {
    fn last(&self) -> Option<u64> {
        match self {
            Self::Startup(_) | Self::Preserved => None,
            Self::At(version) => Some(*version),
        }
    }
}

/// The latest publication offered, and what became of it. Every variant but
/// `Empty` names its version: offering that version again, as each confirming
/// read does, changes nothing, and only a newer publication replaces it.
enum Queue {
    /// Nothing has been offered yet.
    Empty,
    /// The latest publication needs no write: it was written, or the file on
    /// disk was already newer.
    Settled { version: u64 },
    /// The latest publication not yet written, and why the last attempt at it
    /// failed. It is retried every run, whatever that run read, until it is
    /// written or a newer one replaces it.
    Waiting {
        file: Arc<FileSnapshot>,
        failure: Option<PersistFailure>,
    },
    /// The latest publication does not fit the file, so it is never retried;
    /// a newer publication replaces it.
    TooLarge { version: u64 },
}

impl Queue {
    /// The version of the publication this queue holds or has settled.
    fn version(&self) -> Option<u64> {
        match self {
            Self::Empty => None,
            Self::Waiting { file, .. } => Some(file.version),
            Self::Settled { version } | Self::TooLarge { version } => Some(*version),
        }
    }

    /// Whether a publication of `version` replaces this queue's: only a
    /// newer one does.
    fn admits(&self, version: u64) -> bool {
        self.version().is_none_or(|held| held < version)
    }
}

struct State {
    written: Written,
    queue: Queue,
    phase: Phase,
    /// The number the next selection takes.
    selections: u64,
}

/// Whether a write is in flight, which selection owns it and the version it
/// writes.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Ready,
    Writing { selection: u64, version: u64 },
}

/// Exclusive ownership of one selected write. Finishing records the outcome
/// and releases admission in one critical section; destruction releases it
/// only if this selection still holds it, even if encoding, blocking-task
/// delivery or the write itself unwinds.
struct Selected {
    state: Arc<Mutex<State>>,
    file: Arc<FileSnapshot>,
    written: Written,
    selection: u64,
}

impl Selected {
    fn finish(
        self,
        outcome: Result<Persisted, PersistFailure>,
    ) -> Result<Persisted, PersistFailure> {
        let mut state = lock(&self.state);
        match outcome {
            Ok(Persisted::Written) => {
                state.written = Written::At(self.file.version);
                self.settle(&mut state, self.settled());
            }
            Ok(Persisted::Preserved) => {
                if matches!(state.written, Written::Startup(_)) {
                    state.written = Written::Preserved;
                }
                self.settle(&mut state, self.settled());
            }
            // The rename replaced the file and only its durability is in
            // doubt, so the first-write authority is spent: the retry, which
            // stays queued, must not replace a newer file another process
            // writes meanwhile.
            Err(PersistFailure::NotDurable) => {
                state.written = Written::At(self.file.version);
                self.failed(&mut state, PersistFailure::NotDurable);
            }
            Err(failure) => self.failed(&mut state, failure),
            Ok(Persisted::Idle) => {}
        }
        self.release(&mut state);
        drop(state);
        outcome
    }

    /// The queue once this write's publication needs no further write.
    fn settled(&self) -> Queue {
        Queue::Settled {
            version: self.file.version,
        }
    }

    /// Records that this publication can never be written to the file.
    fn too_large(self) {
        let mut state = lock(&self.state);
        let version = self.file.version;
        self.settle(&mut state, Queue::TooLarge { version });
        self.release(&mut state);
    }

    /// Replaces the queue with `next` if it still holds this write's
    /// publication.
    fn settle(&self, state: &mut State, next: Queue) {
        if let Queue::Waiting { file, .. } = &state.queue
            && file.version == self.file.version
        {
            state.queue = next;
        }
    }

    /// Records why this attempt failed, if the queue still holds its
    /// publication.
    fn failed(&self, state: &mut State, failure: PersistFailure) {
        if let Queue::Waiting {
            file,
            failure: last,
        } = &mut state.queue
            && file.version == self.file.version
        {
            *last = Some(failure);
        }
    }

    /// Releases admission if this selection still holds it.
    fn release(&self, state: &mut State) {
        if let Phase::Writing { selection, .. } = state.phase
            && selection == self.selection
        {
            state.phase = Phase::Ready;
        }
    }
}

impl Drop for Selected {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        self.release(&mut state);
    }
}

/// What an attempt did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Persisted {
    /// Nothing was waiting.
    Idle,
    Written,
    /// Another file already holds this version or a newer one.
    Preserved,
}

pub(crate) struct Persister {
    path: SnapshotFilePath,
    /// Shared with the blocking writer, which records its own success, so a
    /// write the deadline abandoned still counts once it completes.
    state: Arc<Mutex<State>>,
    /// Test builds only: holds the next blocking write until the test sends,
    /// so a test can abandon a write through [`Persister::attempt`].
    #[cfg(test)]
    hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// Test builds only: pauses the selected attempt before disk submission, so
    /// a test can show that no in-flight write can change what it selected.
    #[cfg(test)]
    pause: Mutex<Option<Pause>>,
}

/// Signals that an attempt reached the pause, and resumes it.
#[cfg(test)]
type Pause = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Persister {
    pub(crate) fn new(directory: Arc<SnapshotDirectory>) -> Self {
        Self {
            path: directory.path().clone(),
            state: Arc::new(Mutex::new(State {
                written: Written::Startup(directory),
                queue: Queue::Empty,
                phase: Phase::Ready,
                selections: 0,
            })),
            #[cfg(test)]
            hold: Mutex::new(None),
            #[cfg(test)]
            pause: Mutex::new(None),
        }
    }

    /// Pauses the next admitted attempt after encoding: the receiver
    /// completes when it gets there, and sending resumes it.
    #[cfg(test)]
    fn pause_before_submission(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, reached_rx) = tokio::sync::oneshot::channel();
        let (resume, resume_rx) = tokio::sync::oneshot::channel();
        *self.pause.lock().unwrap_or_else(PoisonError::into_inner) = Some((reached, resume_rx));
        (reached_rx, resume)
    }

    /// A persister whose next blocking write waits until the returned sender
    /// sends or is dropped.
    #[cfg(test)]
    fn held(directory: Arc<SnapshotDirectory>) -> (Self, std::sync::mpsc::Sender<()>) {
        let (release, hold) = std::sync::mpsc::channel();
        let persister = Self::new(directory);
        *persister
            .hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(hold);
        (persister, release)
    }

    /// Queues a control-plane publication newer than the one the queue holds
    /// or has settled. A confirming read can offer the version it serves
    /// again, so an equal offer must keep what the queue already knows: a
    /// version written or dropped for a newer file stays settled, one too
    /// large for the file is not retried, and a waiting one keeps its failure.
    pub(crate) fn offer(&self, file: FileSnapshot) {
        let mut state = lock(&self.state);
        if state.queue.admits(file.version) {
            state.queue = Queue::Waiting {
                file: Arc::new(file),
                failure: None,
            };
        }
    }

    /// Whether an [`offer`](Self::offer) of `version` would replace what the
    /// queue holds or has settled. A refresh asks before it copies a fetch's
    /// rows, so a confirming read builds no file; `offer` judges again under
    /// its lock, so an answer gone stale by then only costs a discarded copy.
    pub(crate) fn wants(&self, version: u64) -> bool {
        lock(&self.state).queue.admits(version)
    }

    /// What the persister is doing now, read under its one lock.
    #[cfg(test)]
    pub(crate) fn status(&self) -> LastGoodStatus {
        status(&lock(&self.state))
    }

    /// A reader of [`status`](Self::status) that outlives no write.
    pub(crate) fn reader(&self) -> StatusReader {
        StatusReader(self.state.clone())
    }

    /// Selection and exclusive admission happen under one lock. A completing
    /// abandoned write cannot change the first-write rule between these steps.
    fn select(&self) -> Result<Option<Selected>, PersistFailure> {
        let mut state = lock(&self.state);
        match state.phase {
            Phase::Writing { .. } => return Err(PersistFailure::Busy),
            Phase::Ready => {}
        }
        let file = match &state.queue {
            Queue::Empty | Queue::Settled { .. } | Queue::TooLarge { .. } => return Ok(None),
            Queue::Waiting { file, .. } => file.clone(),
        };
        let selection = state.selections;
        state.selections = selection.wrapping_add(1);
        state.phase = Phase::Writing {
            selection,
            version: file.version,
        };
        Ok(Some(Selected {
            state: self.state.clone(),
            file,
            written: state.written.clone(),
            selection,
        }))
    }

    /// Writes what is waiting, within `deadline`. A write the deadline
    /// abandons finishes in the background, holds the slot until it does and
    /// records its own outcome.
    pub(crate) async fn attempt(&self, deadline: Instant) -> Result<Persisted, PersistFailure> {
        check_deadline(deadline)?;
        let selected = match self.select()? {
            Some(selected) => selected,
            None => return Ok(Persisted::Idle),
        };
        if let Err(error) = check_deadline(deadline) {
            return selected.finish(Err(error));
        }
        let encoded = format::encode(&selected.file);
        let path = self.path.clone();
        #[cfg(test)]
        let hold = self
            .hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        #[cfg(test)]
        {
            let pause = self
                .pause
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((reached, resume)) = pause {
                let _ = reached.send(());
                let _ = resume.await;
            }
        }
        if let Err(error) = check_deadline(deadline) {
            return selected.finish(Err(error));
        }
        let Ok(bytes) = encoded else {
            // It can never fit, so it is not retried; a newer one replaces it.
            selected.too_large();
            return Err(PersistFailure::TooLarge);
        };
        let task = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(hold) = hold {
                // A dropped sender releases the write too.
                let _ = hold.recv();
            }
            let outcome = write(&path, &bytes, &selected.written, selected.file.version);
            selected.finish(outcome)
        });
        match tokio::time::timeout_at(deadline, task).await {
            Err(_) => Err(PersistFailure::Deadline),
            Ok(Err(_)) => Err(PersistFailure::Io),
            Ok(Ok(outcome)) => outcome,
        }
    }
}

fn check_deadline(deadline: Instant) -> Result<(), PersistFailure> {
    if Instant::now() >= deadline {
        Err(PersistFailure::Deadline)
    } else {
        Ok(())
    }
}

/// A shared reader of a persister's status.
#[derive(Clone)]
pub(crate) struct StatusReader(Arc<Mutex<State>>);

impl StatusReader {
    pub(crate) fn status(&self) -> LastGoodStatus {
        status(&lock(&self.0))
    }
}

fn status(state: &State) -> LastGoodStatus {
    let written = state.written.last().map(Version::new);
    match (&state.phase, &state.queue) {
        (Phase::Writing { version, .. }, _) => LastGoodStatus::Writing {
            version: Version::new(*version),
            written,
        },
        (Phase::Ready, Queue::Waiting { file, failure }) => LastGoodStatus::Waiting {
            version: Version::new(file.version),
            written,
            last_failure: *failure,
        },
        (Phase::Ready, Queue::TooLarge { version }) => LastGoodStatus::TooLarge {
            version: Version::new(*version),
            written,
        },
        (Phase::Ready, Queue::Empty | Queue::Settled { .. }) => {
            LastGoodStatus::UpToDate { written }
        }
    }
}

/// The blocking write: lock the directory, compare with the file on disk,
/// then write the temporary file, sync it, rename it and sync the directory.
fn write(
    path: &SnapshotFilePath,
    bytes: &[u8],
    written: &Written,
    version: u64,
) -> Result<Persisted, PersistFailure> {
    let directory = File::open(path.directory()).map_err(|_| PersistFailure::Io)?;
    match directory.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(PersistFailure::Busy),
        Err(std::fs::TryLockError::Error(_)) => return Err(PersistFailure::Io),
    }
    match read_bounded(&path.file()) {
        Initial::Unreadable => return Err(PersistFailure::Io),
        Initial::Absent => {}
        Initial::Read {
            bytes: current,
            file,
        } => {
            let inherited = match written {
                Written::Startup(directory) => directory
                    .initial()
                    .still_names(&file, &current)
                    .map_err(|_| PersistFailure::Io)?,
                Written::Preserved | Written::At(_) => false,
            };
            if !inherited && format::decode(&current).is_ok_and(|f| f.version >= version) {
                if written.last() == Some(version) && current == bytes {
                    // The earlier rename succeeded but syncing the directory failed.
                    directory
                        .sync_all()
                        .map_err(|_| PersistFailure::NotDurable)?;
                    return Ok(Persisted::Written);
                }
                return Ok(Persisted::Preserved);
            }
        }
    }
    // Residue of an abandoned write is ours to remove: only a holder of the
    // directory lock writes the temporary file, and no valid file name is
    // another file's temporary name.
    match std::fs::remove_file(path.temporary()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(PersistFailure::Io),
    }
    let mut temporary = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path.temporary())
        .map_err(|_| PersistFailure::Io)?;
    temporary.write_all(bytes).map_err(|_| PersistFailure::Io)?;
    temporary.sync_all().map_err(|_| PersistFailure::Io)?;
    drop(temporary);
    std::fs::rename(path.temporary(), path.file()).map_err(|_| PersistFailure::Io)?;
    // The file is replaced from here on; only its durability is in doubt.
    // Directory fsync durability on macOS is unverified; see the format doc.
    directory
        .sync_all()
        .map_err(|_| PersistFailure::NotDurable)?;
    Ok(Persisted::Written)
}

#[cfg(test)]
mod tests;
