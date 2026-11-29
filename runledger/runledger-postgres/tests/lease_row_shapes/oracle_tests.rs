//! Cases where a generic success or rejection would conceal the wrong write.

use runledger_core::jobs::JobStatus;
use runledger_postgres::{Error, JobLeaseDecodeError, QueryError, QueryErrorCategory};
use sqlx::types::Uuid;

use super::cells::{BatchLimit, EntryPoint, Factor, base_spec};
use super::controls;
use super::domain::{AttemptRowClass, StatusClass, TimestampClass};
use super::invoke::{
    CallOutcome, DeferralCause, DeferredRow, Invocation, ReapSummary, ReapedDisposition,
};
use super::observe::{ChangedPart, ReadBack, RowDelta, Snapshot, error_detail};
use super::oracle::{Clause, Evidence, Verdict, evaluate};
use super::report::{CellOutcome, CellRecord, CellRole, Summary};
use super::seed::CellRows;

fn leased() -> ReadBack {
    ReadBack::Decodes {
        status: JobStatus::Leased,
        attempt: 1,
        max_attempts: 3,
    }
}

fn assert_rejected(evidence: &Evidence<'_>, expected: Clause) {
    let (verdict, _) = evaluate(evidence);
    assert!(
        matches!(&verdict, Verdict::Violation(clauses) if clauses.contains(&expected)),
        "{verdict:?}"
    );
}

#[test]
fn deferral_of_decodable_queue_row_cannot_renew_lease() {
    let entry = EntryPoint::Reaper(BatchLimit::Sixteen);
    let spec = Factor::AttemptRow(AttemptRowClass::Absent).apply(base_spec(entry));
    let (odd, healthy) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let call = Invocation::Reaper(vec![CallOutcome::Returned(ReapSummary {
        reaped: vec![(healthy, ReapedDisposition::RetryScheduled)],
        deferred: vec![DeferredRow {
            job_id: odd,
            code: "job.invalid_persisted_lease_state".into(),
            cause: DeferralCause::LeaseDecode(JobLeaseDecodeError::MissingAttemptRow),
        }],
    })]);
    let evidence = Evidence {
        entry,
        spec: &spec,
        rows: CellRows::Batch { odd, healthy },
        invocation: &call,
        pre: &leased(),
        post: &leased(),
        delta: &RowDelta::Changed(vec![ChangedPart::QueueColumn("lease_expires_at".into())]),
    };
    assert_rejected(&evidence, Clause::ForbiddenDeferralWrite);
}

#[test]
fn reaping_a_live_lease_fails_even_if_pending_decodes() {
    let entry = EntryPoint::Reaper(BatchLimit::Sixteen);
    let mut spec = base_spec(entry);
    spec.lease_expires_at = TimestampClass::Future;
    let (odd, healthy) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let call = Invocation::Reaper(vec![CallOutcome::Returned(ReapSummary {
        reaped: vec![
            (odd, ReapedDisposition::RetryScheduled),
            (healthy, ReapedDisposition::RetryScheduled),
        ],
        deferred: vec![],
    })]);
    assert_rejected(
        &Evidence {
            entry,
            spec: &spec,
            rows: CellRows::Batch { odd, healthy },
            invocation: &call,
            pre: &leased(),
            post: &ReadBack::Decodes {
                status: JobStatus::Pending,
                attempt: 1,
                max_attempts: 3,
            },
            delta: &RowDelta::Changed(vec![ChangedPart::QueueColumn("status".into())]),
        },
        Clause::MutatedNotEligible,
    );
}

#[test]
fn unchanged_malformed_release_needs_its_typed_cause_and_two_panic_free_reads() {
    let entry = EntryPoint::ReleaseUnstarted;
    let spec = Factor::AttemptRow(AttemptRowClass::Absent).apply(base_spec(entry));
    let failure = error_detail(&Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.unstarted_claim_release_not_applicable",
        "",
        "",
    )));
    let evidence = Evidence {
        entry,
        spec: &spec,
        rows: CellRows::for_cell(entry, 1),
        invocation: &Invocation::Single(CallOutcome::Failed(failure)),
        pre: &leased(),
        post: &leased(),
        delta: &RowDelta::Unchanged,
    };
    assert_rejected(&evidence, Clause::WrongRejection);
    let panic = ReadBack::Panicked("decoder".into());
    assert_rejected(
        &Evidence {
            pre: &panic,
            ..evidence
        },
        Clause::ReadPathPanicked,
    );
    assert_rejected(
        &Evidence {
            post: &panic,
            ..evidence
        },
        Clause::ReadPathPanicked,
    );
}

#[test]
fn valid_release_requires_a_successful_transition_even_with_a_report() {
    let entry = EntryPoint::ReleaseUnstarted;
    let failure = error_detail(&Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.unstarted_claim_release_not_applicable",
        "",
        "",
    )));
    let evidence = Evidence {
        entry,
        spec: &base_spec(entry),
        rows: CellRows::for_cell(entry, 1),
        invocation: &Invocation::Single(CallOutcome::Failed(failure)),
        pre: &leased(),
        post: &leased(),
        delta: &RowDelta::Unchanged,
    };
    let (verdict, _) = evaluate(&evidence);
    let after = Snapshot::Present {
        queue: serde_json::json!({"status": "LEASED"}),
        attempts: r#"[{"claim_origin":"WORKER_PRESTART"}]"#.into(),
        events: 0,
    };
    assert!(
        matches!(controls::check(verdict, &evidence, &after), Verdict::Violation(clauses)
        if clauses.contains(&Clause::WrongControlTransition))
    );
}

#[test]
fn schema_rejection_fails_a_valid_control() {
    let mut summary = Summary::default();
    summary.record(CellRecord {
        entry: EntryPoint::ReleaseUnstarted,
        role: CellRole::Control,
        factor: Factor::Status(StatusClass::Leased),
        outcome: CellOutcome::Unrepresentable {
            sqlstate: "23514".into(),
            constraint: "fixture".into(),
        },
    });
    assert_eq!(summary.failed_controls.len(), 1);
}
