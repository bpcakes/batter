//! Capture both jobs at every committed call boundary, including between two
//! limit-one calls. The same observations support per-call and whole-cell checks.
use sqlx::types::Uuid;

use super::cells::{BatchLimit, EntryPoint, RowSpec, companion_spec};
use super::describe::{describe_invocation, describe_reporting};
use super::invoke::{self, AttemptKey, CallOutcome, ClaimRejection, Invocation};
use super::observe::{Observation, Observer, RowDelta, delta};
use super::oracle::{Clause, Evidence, Verdict, evaluate};
use super::report::{CellOutcome, CellRole};
use super::seed::CellRows;

#[derive(Clone, Copy)]
pub struct Cell {
    pub entry: EntryPoint,
    pub spec: RowSpec,
    pub rows: CellRows,
    pub role: CellRole,
}

struct Change<'a> {
    before: &'a Observation,
    after: &'a Observation,
    delta: RowDelta,
}

impl<'a> Change<'a> {
    fn between(before: &'a Observation, after: &'a Observation) -> Self {
        Self {
            before,
            after,
            delta: delta(&before.snapshot, &after.snapshot),
        }
    }

    fn evidence(&'a self, cell: &'a Cell, call: &'a Invocation) -> Evidence<'a> {
        Evidence {
            entry: cell.entry,
            spec: &cell.spec,
            rows: cell.rows,
            invocation: call,
            before: &self.before.snapshot,
            pre: &self.before.read,
            after: &self.after.snapshot,
            post: &self.after.read,
            delta: &self.delta,
        }
    }
}

pub struct Pair {
    pub odd: Observation,
    pub healthy: Observation,
}
impl Pair {
    pub async fn read(observer: &Observer<'_>, odd: Uuid, healthy: Uuid) -> Self {
        Self {
            odd: observer.read(odd).await,
            healthy: observer.read(healthy).await,
        }
    }
}

impl Cell {
    pub async fn run(self, observer: &Observer<'_>) -> CellOutcome {
        let pool = observer.pool;
        match (self.entry, self.rows) {
            (
                EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat,
                CellRows::Single { odd, caller },
            ) => {
                let before = observer.read(odd).await;
                let call =
                    invoke::single_call(pool, self.entry, caller.identity(odd, &self.spec)).await;
                let after = observer.read(odd).await;
                let change = Change::between(&before, &after);
                self.finish(&change.evidence(&self, &call), None, vec![])
            }
            (EntryPoint::Claim(origin, limit), CellRows::Batch { odd, healthy }) => {
                let key = AttemptKey::new(odd, &self.spec);
                let expected = ClaimRejection::expected(&self.spec);
                self.batch(
                    observer,
                    limit,
                    || invoke::claim_once(pool, origin, limit),
                    Invocation::Claim,
                    |call| {
                        let CallOutcome::Returned(rows) = &call.outcome else {
                            return false;
                        };
                        let returned = |id| rows.iter().any(|row| row.id == id);
                        let rejected = call
                            .warnings
                            .iter()
                            .any(|w| w.matches_rejection(key, &expected));
                        !returned(healthy) || (!returned(odd) && !rejected)
                    },
                )
                .await
            }
            (EntryPoint::Reaper(limit), CellRows::Batch { .. }) => {
                self.batch(
                    observer,
                    limit,
                    || invoke::reap_once(pool, limit, invoke::REAPER_RETRY_DELAY_MS),
                    |calls| Invocation::Reaper {
                        calls,
                        retry_delay_ms: invoke::REAPER_RETRY_DELAY_MS,
                    },
                    |call| matches!(call, CallOutcome::Returned(_)),
                )
                .await
            }
            _ => unreachable!("fixture row count must match entry point"),
        }
    }

    fn companion(self) -> Self {
        let CellRows::Batch { odd, healthy } = self.rows else {
            unreachable!("batch fixture")
        };
        Self {
            spec: companion_spec(self.entry),
            rows: CellRows::Batch {
                odd: healthy,
                healthy: odd,
            },
            ..self
        }
    }

    /// Check both durable transitions and the diagnostics emitted by this one call.
    pub fn check_pass(
        self,
        start: &Pair,
        end: &Pair,
        call: &Invocation,
        violations: &mut Vec<Clause>,
    ) {
        let odd = Change::between(&start.odd, &end.odd);
        let evidence = odd.evidence(&self, call);
        super::batch::check_pass_warnings(&evidence, violations);
        super::batch::check_pass_row(&evidence, violations);
        let companion = self.companion();
        let healthy = Change::between(&start.healthy, &end.healthy);
        super::batch::check_pass_row(&healthy.evidence(&companion, call), violations);
    }

    async fn batch<T: Clone, F: Future<Output = T>>(
        self,
        observer: &Observer<'_>,
        limit: BatchLimit,
        invoke: impl Fn() -> F,
        group: fn(Vec<T>) -> Invocation,
        needs_second: impl Fn(&T) -> bool,
    ) -> CellOutcome {
        let CellRows::Batch { odd, healthy } = self.rows else {
            unreachable!("batch fixture")
        };
        let companion = self.companion();
        let read = || Pair::read(observer, odd, healthy);
        let before = read().await;
        let first = invoke().await;
        let next = read().await;
        let mut clauses = Vec::new();
        let (calls, after) = if limit == BatchLimit::One && needs_second(&first) {
            self.check_pass(&before, &next, &group(vec![first.clone()]), &mut clauses);
            let second = invoke().await;
            let last = read().await;
            self.check_pass(&next, &last, &group(vec![second.clone()]), &mut clauses);
            (group(vec![first, second]), last)
        } else {
            let call = group(vec![first]);
            self.check_pass(&before, &next, &call, &mut clauses);
            (call, next)
        };
        let odd = Change::between(&before.odd, &after.odd);
        let healthy = Change::between(&before.healthy, &after.healthy);
        self.finish(
            &odd.evidence(&self, &calls),
            Some(&healthy.evidence(&companion, &calls)),
            clauses,
        )
    }

    fn finish(
        self,
        e: &Evidence<'_>,
        companion: Option<&Evidence<'_>>,
        extra: Vec<Clause>,
    ) -> CellOutcome {
        let (mut verdict, reporting) = evaluate(e, companion);
        for clause in extra {
            match &mut verdict {
                Verdict::Violation(clauses) if !clauses.contains(&clause) => clauses.push(clause),
                Verdict::Pass(_) => verdict = Verdict::Violation(vec![clause]),
                Verdict::Violation(_) => {}
            }
        }
        if self.role == CellRole::Control {
            verdict = super::controls::check(verdict, e);
        }
        let observed = format!(
            "pre={} | {} | {} | {} | post={}",
            e.pre.describe(),
            describe_invocation(e.invocation, self.rows),
            describe_reporting(&reporting),
            e.delta.describe(),
            e.post.describe()
        );
        CellOutcome::Evaluated { verdict, observed }
    }
}
