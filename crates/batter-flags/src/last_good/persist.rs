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

#[derive(Clone)]
enum Written {
    Startup(Arc<SnapshotDirectory>),
    Preserved,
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

enum Queue {
    Empty,
    Settled {
        version: u64,
    },
    Waiting {
        file: Arc<FileSnapshot>,
        failure: Option<PersistFailure>,
    },
    TooLarge {
        version: u64,
    },
}

impl Queue {
    fn version(&self) -> Option<u64> {
        match self {
            Self::Empty => None,
            Self::Waiting { file, .. } => Some(file.version),
            Self::Settled { version } | Self::TooLarge { version } => Some(*version),
        }
    }

    fn admits(&self, version: u64) -> bool {
        self.version().is_none_or(|held| held < version)
    }
}

struct State {
    written: Written,
    queue: Queue,
    phase: Phase,
    selections: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Ready,
    Writing { selection: u64, version: u64 },
}

// A late destructor may release only its own selection. A newer write can already own the slot
// after settlement.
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
            // Rename already replaced the file. A durability failure cannot restore permission
            // to overwrite the startup version.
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

    fn settled(&self) -> Queue {
        Queue::Settled {
            version: self.file.version,
        }
    }

    fn too_large(self) {
        let mut state = lock(&self.state);
        let version = self.file.version;
        self.settle(&mut state, Queue::TooLarge { version });
        self.release(&mut state);
    }

    fn settle(&self, state: &mut State, next: Queue) {
        if let Queue::Waiting { file, .. } = &state.queue
            && file.version == self.file.version
        {
            state.queue = next;
        }
    }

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Persisted {
    Idle,
    Written,
    Preserved,
}

pub(crate) struct Persister {
    path: SnapshotFilePath,
    state: Arc<Mutex<State>>,
    #[cfg(test)]
    hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    #[cfg(test)]
    pause: Mutex<Option<Pause>>,
}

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

    pub(crate) fn offer(&self, file: FileSnapshot) {
        let mut state = lock(&self.state);
        if state.queue.admits(file.version) {
            state.queue = Queue::Waiting {
                file: Arc::new(file),
                failure: None,
            };
        }
    }

    pub(crate) fn wants(&self, version: u64) -> bool {
        lock(&self.state).queue.admits(version)
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> LastGoodStatus {
        status(&lock(&self.state))
    }

    pub(crate) fn reader(&self) -> StatusReader {
        StatusReader(self.state.clone())
    }

    // Select and admit under one lock so a previous write cannot change first-write eligibility
    // between them.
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

    // The blocking writer retains admission and records its outcome even if the async wait
    // times out.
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
            selected.too_large();
            return Err(PersistFailure::TooLarge);
        };
        let task = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(hold) = hold {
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
                    directory
                        .sync_all()
                        .map_err(|_| PersistFailure::NotDurable)?;
                    return Ok(Persisted::Written);
                }
                return Ok(Persisted::Preserved);
            }
        }
    }
    // The directory lock excludes live writers and the temporary name cannot refer to a
    // snapshot.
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
    // Rename has taken effect. Only durability is uncertain, and directory fsync on macOS
    // remains unverified.
    directory
        .sync_all()
        .map_err(|_| PersistFailure::NotDurable)?;
    Ok(Persisted::Written)
}

#[cfg(test)]
mod tests;
