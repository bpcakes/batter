use std::{sync::Arc, time::Duration};

#[cfg(any(test, feature = "test-support"))]
use batter_flags_core::low_level::Snapshot;
use batter_flags_core::{
    FlagKey, Freshness, PrePublication, SnapshotView,
    low_level::{Base, Candidate, Disposition, HoldCause, Publisher, Record, ViewError},
};
use tokio::{sync::watch, time::Instant};

type Current = Arc<Record<Instant>>;

enum Mode {
    Declared,
    #[cfg(any(test, feature = "test-support"))]
    Test {
        snapshot: Arc<Snapshot>,
        freshness: Freshness,
    },
    #[cfg_attr(
        not(feature = "postgres"),
        allow(
            dead_code,
            reason = "only the control plane, behind `postgres`, publishes outside tests"
        )
    )]
    Live(Live),
}

struct Live {
    record: LiveRecord,
    pre_publication: PrePublication,
}

#[derive(Clone)]
pub(crate) struct LiveRecord {
    receiver: watch::Receiver<Current>,
    maximum_age: Duration,
}

pub(crate) struct Reader {
    base: Base,
    mode: Mode,
}

#[cfg_attr(
    not(feature = "postgres"),
    allow(
        dead_code,
        reason = "only the control plane, behind `postgres`, publishes outside tests"
    )
)]
pub(crate) struct Writer {
    sender: watch::Sender<Current>,
    publisher: Publisher<Instant>,
}

#[cfg_attr(
    not(feature = "runledger"),
    allow(
        dead_code,
        reason = "only the job surface, behind `runledger`, defers ungated work"
    )
)]
pub(crate) enum WorkCapture {
    Serve(SnapshotView),
    Unready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Late;

impl Reader {
    pub(crate) fn declared(base: Base) -> Self {
        Self {
            base,
            mode: Mode::Declared,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test(base: Base, snapshot: Arc<Snapshot>, freshness: Freshness) -> Self {
        Self {
            base,
            mode: Mode::Test {
                snapshot,
                freshness,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn live(
        base: Base,
        pre_publication: PrePublication,
        maximum_age: Duration,
        registered: Instant,
    ) -> (Writer, Self) {
        let publisher = Publisher::new(&base.validation_scope(), registered);
        let (writer, reader, _) = Self::publishing(base, pre_publication, maximum_age, publisher);
        (writer, reader)
    }

    #[cfg_attr(
        not(feature = "postgres"),
        allow(
            dead_code,
            reason = "only the control plane, behind `postgres`, publishes outside tests"
        )
    )]
    pub(crate) fn publishing(
        base: Base,
        pre_publication: PrePublication,
        maximum_age: Duration,
        publisher: Publisher<Instant>,
    ) -> (Writer, Self, LiveRecord) {
        let (sender, receiver) = watch::channel(Arc::new(publisher.record().clone()));
        let record = LiveRecord {
            receiver,
            maximum_age,
        };
        let reader = Self {
            base,
            mode: Mode::Live(Live {
                record: record.clone(),
                pre_publication,
            }),
        };
        (Writer { sender, publisher }, reader, record)
    }

    pub(crate) fn base(&self) -> &Base {
        &self.base
    }

    #[cfg(test)]
    pub(crate) fn fixture_digest(&self) -> Option<batter_flags_core::SnapshotDigest> {
        match &self.mode {
            Mode::Test { snapshot, .. } => Some(snapshot.digest()),
            Mode::Declared | Mode::Live(_) => None,
        }
    }

    pub(crate) fn capture(&self) -> SnapshotView {
        self.capture_at(Instant::now())
    }

    #[cfg_attr(
        not(feature = "runledger"),
        allow(
            dead_code,
            reason = "only the job surface, behind `runledger`, defers ungated work"
        )
    )]
    pub(crate) fn capture_for_work(&self) -> WorkCapture {
        match &self.mode {
            Mode::Live(live) => {
                let record = live.record.current();
                match (&*record, live.pre_publication) {
                    (Record::Unpublished(_), PrePublication::Unready) => WorkCapture::Unready,
                    (Record::Unpublished(_), PrePublication::ServeDefaults)
                    | (Record::Published(_), _) => {
                        let now = Instant::now();
                        let view = self
                            .base
                            .record_view(&record, live.pre_publication, |origin| {
                                live.record.recent(*origin, now)
                            })
                            .unwrap_or_else(|_: ViewError| {
                                self.base
                                    .not_loaded_view(PrePublication::Unready, Freshness::Stale)
                            });
                        WorkCapture::Serve(view)
                    }
                }
            }
            Mode::Declared => WorkCapture::Serve(self.capture()),
            #[cfg(any(test, feature = "test-support"))]
            Mode::Test { .. } => WorkCapture::Serve(self.capture()),
        }
    }

    pub(crate) fn capture_at(&self, now: Instant) -> SnapshotView {
        let view = match &self.mode {
            Mode::Declared => Ok(self.base.declared_view()),
            #[cfg(any(test, feature = "test-support"))]
            Mode::Test {
                snapshot,
                freshness,
            } => self.base.test_view(snapshot, *freshness),
            Mode::Live(live) => live.capture(&self.base, now),
        };
        view.unwrap_or_else(|_: ViewError| {
            self.base
                .not_loaded_view(PrePublication::Unready, Freshness::Stale)
        })
    }
}

impl Live {
    fn capture(&self, base: &Base, now: Instant) -> Result<SnapshotView, ViewError> {
        // Release the read lock before evaluating the captured view.
        let record = self.record.current();
        base.record_view(&record, self.pre_publication, |origin| {
            self.record.recent(*origin, now)
        })
    }
}

#[cfg_attr(
    not(feature = "postgres"),
    allow(
        dead_code,
        reason = "only the control plane, behind `postgres`, publishes outside tests"
    )
)]
impl LiveRecord {
    pub(crate) fn current(&self) -> Current {
        self.receiver.borrow().clone()
    }

    pub(crate) fn writer_gone(&self) -> bool {
        self.receiver.has_changed().is_err()
    }

    pub(crate) fn freshness(&self, record: &Record<Instant>, now: Instant) -> Freshness {
        record.freshness(|origin| self.recent(*origin, now))
    }

    pub(crate) fn held_at(&self, now: Instant) -> Vec<(FlagKey, HoldCause)> {
        self.held_in(&self.current(), now)
    }

    pub(crate) fn held_in(
        &self,
        record: &Record<Instant>,
        now: Instant,
    ) -> Vec<(FlagKey, HoldCause)> {
        let Some(snapshot) = record.snapshot() else {
            return Vec::new();
        };
        snapshot
            .held(self.freshness(record, now))
            .map(|(key, cause)| (key.clone(), cause))
            .collect()
    }

    fn recent(&self, origin: Instant, now: Instant) -> bool {
        now.saturating_duration_since(origin) <= self.maximum_age
    }
}

#[cfg_attr(
    not(feature = "postgres"),
    allow(
        dead_code,
        reason = "only the control plane, behind `postgres`, publishes outside tests"
    )
)]
impl Writer {
    #[cfg(test)]
    pub(crate) fn read(
        &mut self,
        candidate: Candidate,
        deadline: Instant,
    ) -> Result<Disposition, Late> {
        self.read_guarded(candidate, deadline, || (), |_, result| result)
    }

    // Judge before acquiring the readers’ lock. Only installation and the verdict need to be
    // visible together.
    pub(crate) fn read_guarded<G, R>(
        &mut self,
        candidate: Candidate,
        deadline: Instant,
        guard: impl FnOnce() -> G,
        finish: impl FnOnce(&mut G, Result<Disposition, Late>) -> R,
    ) -> R {
        if Instant::now() >= deadline {
            return finish(&mut guard(), Err(Late));
        }
        let judged = self.publisher.judge(candidate);
        let mut guard = guard();
        let at = Instant::now();
        if at >= deadline {
            return finish(&mut guard, Err(Late));
        }
        let disposition = judged.publish(at);
        let retired = self
            .sender
            .send_replace(Arc::new(self.publisher.record().clone()));
        let result = finish(&mut guard, Ok(disposition));
        drop(guard);
        drop(retired);
        result
    }

    #[cfg(test)]
    pub(crate) fn read_at(&mut self, candidate: Candidate, at: Instant) -> Disposition {
        let disposition = self.publisher.judge(candidate).publish(at);
        self.install();
        disposition
    }

    #[cfg(test)]
    pub(crate) fn published(&self) -> &Record<Instant> {
        self.publisher.record()
    }

    #[cfg(test)]
    fn install(&mut self) {
        // Drop the replaced record after send_replace has released the watch lock.
        let replaced = self
            .sender
            .send_replace(Arc::new(self.publisher.record().clone()));
        drop(replaced);
    }
}

#[cfg(test)]
mod tests;
