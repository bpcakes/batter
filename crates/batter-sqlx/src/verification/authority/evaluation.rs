use super::super::CapacityUse;
use super::super::report::{Finding, VerificationError};
use std::task::Poll;

pub(crate) struct Evaluation {
    visits: usize,
    observed_findings: usize,
    finding_bytes: usize,
    expansion_bytes: usize,
}

const MAX_FINDINGS: usize = 100_000;
const MAX_FINDING_BYTES: usize = 16 * 1024 * 1024;
// Memory for the signatures of discovered routines. It grows with the catalog,
// so `Evaluation::expansion_capacity` reports it from half on.
const MAX_EXPANSION_BYTES: usize = 256 * 1024 * 1024;
// The operation's deadline bounds the visits: it can interrupt at each yield.
const VISITS_PER_POLL: usize = 64;

impl Evaluation {
    pub(crate) fn new() -> Self {
        Self {
            visits: 0,
            observed_findings: 0,
            finding_bytes: 0,
            expansion_bytes: 0,
        }
    }

    pub(crate) fn expansion_capacity(&self) -> Option<CapacityUse> {
        CapacityUse::at_half(
            "bytes of discovered routine signatures",
            self.expansion_bytes,
            MAX_EXPANSION_BYTES,
        )
    }

    pub(super) fn charge_expansion_bytes(&mut self, bytes: usize) -> Result<(), VerificationError> {
        self.expansion_bytes = self.expansion_bytes.saturating_add(bytes);
        if self.expansion_bytes > MAX_EXPANSION_BYTES {
            return Err(VerificationError::EvaluationCapacity);
        }
        Ok(())
    }

    pub(super) async fn checkpoint(
        &mut self,
        findings: &[Finding],
    ) -> Result<(), VerificationError> {
        self.checkpoint_many(1, findings).await
    }

    pub(crate) async fn checkpoint_many(
        &mut self,
        visits: usize,
        findings: &[Finding],
    ) -> Result<(), VerificationError> {
        let previous_visits = self.visits;
        self.visits = self.visits.saturating_add(visits.max(1));
        // Expansion has no findings argument, so an empty slice does not reset
        // the accounting for the shared report assembled by other phases.
        for finding in findings.iter().skip(self.observed_findings) {
            self.finding_bytes = self
                .finding_bytes
                .saturating_add(std::mem::size_of::<Finding>())
                .saturating_add(finding.object.as_ref().map_or(0, String::len))
                .saturating_add(finding.subject.as_ref().map_or(0, String::len));
        }
        self.observed_findings = self.observed_findings.max(findings.len());
        if findings.len() > MAX_FINDINGS || self.finding_bytes > MAX_FINDING_BYTES {
            return Err(VerificationError::EvaluationCapacity);
        }
        let yields = self.visits / VISITS_PER_POLL - previous_visits / VISITS_PER_POLL;
        for _ in 0..yields {
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if yielded {
                    Poll::Ready(())
                } else {
                    yielded = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests;
