//! Cases where a generic success or rejection would conceal the wrong write.

use runledger_core::jobs::{JobStage, JobStatus};
use runledger_postgres::jobs::JobLeaseState;
use runledger_postgres::{Error, JobLeaseDecodeError, QueryError, QueryErrorCategory};
use sqlx::types::Uuid;

use super::cells::{BatchLimit, ClaimEntry, EntryPoint, Factor, base_spec};
use super::controls;
use super::domain::{
    AttemptRowClass, AttemptValue, OwnerClass, StartTime, StatusClass, TimestampClass,
    TimestampField,
};
use super::invoke::{
    CallOutcome, ClaimCall, DeferralCause, DeferredRow, Invocation, ReapReceipt, ReapSummary,
    ReapedDisposition,
};
use super::observe::{ChangedPart, ReadBack, RowDelta, Snapshot, delta, error_detail};
use super::oracle::{Clause, Evidence, PassClause, Verdict, evaluate};
use super::report::{CellOutcome, CellRecord, CellRole, Summary};
use super::seed::CellRows;

#[path = "oracle_tests/fixtures.rs"]
mod fixtures;
use fixtures::{leased, pending, receipt, retry_scheduled, snapshot};

fn assert_rejected(evidence: &Evidence<'_>, expected: Clause) {
    let (verdict, _) = evaluate(evidence, None);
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
    let call = Invocation::Reaper {
        retry_delay_ms: super::invoke::REAPER_RETRY_DELAY_MS,
        calls: vec![CallOutcome::Returned(ReapSummary {
            terminal: vec![],
            cleanup_errors: 0,
            processed: 1,
            deferred_count: 1,
            reaped: vec![retry_scheduled(healthy, super::domain::HEALTHY_OWNER)],
            deferred: vec![DeferredRow {
                sqlstate: None,
                run: 1,
                attempt: 1,
                job_id: odd,
                code: "job.invalid_persisted_lease_state".into(),
                cause: DeferralCause::LeaseDecode(JobLeaseDecodeError::MissingAttemptRow),
            }],
        })],
    };
    let evidence = Evidence {
        entry,
        spec: &spec,
        rows: CellRows::Batch { odd, healthy },
        invocation: &call,
        pre: &leased(1),
        post: &leased(1),
        before: &Snapshot::Missing,
        after: &Snapshot::Missing,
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
    let call = Invocation::Reaper {
        retry_delay_ms: super::invoke::REAPER_RETRY_DELAY_MS,
        calls: vec![CallOutcome::Returned(ReapSummary {
            terminal: vec![],
            cleanup_errors: 0,
            processed: 2,
            deferred_count: 0,
            reaped: vec![
                retry_scheduled(odd, super::domain::CALLER),
                retry_scheduled(healthy, super::domain::HEALTHY_OWNER),
            ],
            deferred: vec![],
        })],
    };
    assert_rejected(
        &Evidence {
            entry,
            spec: &spec,
            rows: CellRows::Batch { odd, healthy },
            invocation: &call,
            pre: &leased(1),
            post: &pending(1),
            before: &Snapshot::Missing,
            after: &Snapshot::Missing,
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
        pre: &leased(1),
        post: &leased(1),
        before: &Snapshot::Missing,
        after: &Snapshot::Missing,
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
        pre: &leased(1),
        post: &leased(1),
        before: &Snapshot::Missing,
        after: &Snapshot::Missing,
        delta: &RowDelta::Unchanged,
    };
    let (verdict, _) = evaluate(&evidence, None);
    assert!(
        matches!(controls::check(verdict, &evidence), Verdict::Violation(clauses)
        if clauses.contains(&Clause::WrongRejection))
    );
}

#[test]
fn a_budget_refusal_is_valid_only_above_the_heartbeat_budget() {
    let entry = EntryPoint::Heartbeat;
    let error = Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.attempt_budget_exceeded",
        "",
        "",
    ));
    for (attempt, eligible) in [(AttemptValue::Max, true), (AttemptValue::MaxPlusOne, false)] {
        let spec = Factor::Attempt(attempt).apply(base_spec(entry));
        let lease = ReadBack::Decodes {
            stage: JobStage::Queued,
            status: JobStatus::Leased,
            run_number: 1,
            attempt: spec.attempt,
            max_attempts: spec.max_attempts,
            owner: Some(super::domain::CALLER.into()),
        };
        let evidence = Evidence {
            entry,
            spec: &spec,
            rows: CellRows::for_cell(entry, 1),
            invocation: &Invocation::Single(CallOutcome::Failed(error_detail(&error))),
            pre: &lease,
            post: &lease,
            before: &Snapshot::Missing,
            after: &Snapshot::Missing,
            delta: &RowDelta::Unchanged,
        };
        if eligible {
            assert_rejected(&evidence, Clause::WrongRejection);
        } else {
            assert!(matches!(
                evaluate(&evidence, None).0,
                Verdict::Pass(PassClause::UnchangedAndReported)
            ));
        }
    }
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

#[test]
fn claim_cannot_repair_a_malformed_candidate_or_consume_its_slot() {
    let entry = EntryPoint::Claim(ClaimEntry::Direct, BatchLimit::One);
    let (odd, healthy) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let spec = Factor::WorkerId(OwnerClass::Other).apply(base_spec(entry));
    let pre = ReadBack::Rejected(error_detail(&Error::QueryError(
        QueryError::from_classified(
            QueryErrorCategory::Validation,
            "job.invalid_persisted_lease_state",
            "",
            "",
        ),
    )));
    let claim = |ids: Vec<Uuid>| ClaimCall {
        outcome: CallOutcome::Returned(ids.into_iter().map(|id| receipt(id, 1, 8)).collect()),
        warnings: vec![],
    };
    let evidence = Evidence {
        entry,
        spec: &spec,
        rows: CellRows::Batch { odd, healthy },
        pre: &pre,
        post: &leased(1),
        before: &Snapshot::Missing,
        after: &Snapshot::Missing,
        delta: &RowDelta::Changed(vec![ChangedPart::QueueColumn("status".into())]),
        invocation: &Invocation::Claim(vec![claim(vec![odd]), claim(vec![healthy])]),
    };
    assert_rejected(&evidence, Clause::ClaimedMalformed);
    assert_rejected(
        &Evidence {
            invocation: &Invocation::Claim(vec![claim(vec![]), claim(vec![healthy])]),
            post: &pre,
            delta: &RowDelta::Unchanged,
            ..evidence
        },
        Clause::MalformedClaimConsumedSlot,
    );
}

#[test]
fn single_row_success_cannot_override_owner_or_release_eligibility() {
    for (entry, factor, status, attempt) in [
        (
            EntryPoint::Heartbeat,
            Factor::WorkerId(OwnerClass::Other),
            JobStatus::Leased,
            1,
        ),
        (
            EntryPoint::ReleaseUnstarted,
            Factor::Timestamp(TimestampField::LeaseExpiresAt, TimestampClass::Past),
            JobStatus::Pending,
            0,
        ),
        (
            EntryPoint::ReleaseUnstarted,
            Factor::AttemptRow(AttemptRowClass::PrestartStarted(StartTime::Past)),
            JobStatus::Pending,
            0,
        ),
        (
            EntryPoint::ReleaseUnstarted,
            Factor::AttemptRow(AttemptRowClass::DirectUnstarted),
            JobStatus::Pending,
            0,
        ),
    ] {
        assert_rejected(
            &Evidence {
                entry,
                spec: &factor.apply(base_spec(entry)),
                rows: CellRows::for_cell(entry, 1),
                invocation: &Invocation::Single(CallOutcome::Returned(())),
                pre: &leased(1),
                post: &ReadBack::Decodes {
                    stage: JobStage::Queued,
                    status,
                    run_number: 1,
                    owner: None,
                    attempt,
                    max_attempts: 3,
                },
                before: &Snapshot::Missing,
                after: &Snapshot::Missing,
                delta: &RowDelta::Changed(vec![ChangedPart::QueueColumn(
                    "lease_expires_at".into(),
                )]),
            },
            Clause::MutatedNotEligible,
        );
    }
}

#[test]
fn unchanged_row_cannot_be_reported_as_reaped() {
    let entry = EntryPoint::Reaper(BatchLimit::Sixteen);
    let (odd, healthy) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let call = Invocation::Reaper {
        retry_delay_ms: super::invoke::REAPER_RETRY_DELAY_MS,
        calls: vec![CallOutcome::Returned(ReapSummary {
            terminal: vec![],
            cleanup_errors: 0,
            processed: 2,
            deferred_count: 0,
            reaped: vec![
                retry_scheduled(odd, super::domain::CALLER),
                retry_scheduled(healthy, super::domain::HEALTHY_OWNER),
            ],
            deferred: vec![],
        })],
    };
    let evidence = Evidence {
        entry,
        spec: &base_spec(entry),
        rows: CellRows::Batch { odd, healthy },
        invocation: &call,
        pre: &leased(1),
        post: &leased(1),
        before: &Snapshot::Missing,
        after: &Snapshot::Missing,
        delta: &RowDelta::Unchanged,
    };
    assert_rejected(&evidence, Clause::WrongReapTransition);
}

#[test]
fn deferral_requires_a_finite_deadline_one_delay_after_the_deferral_statement() {
    let entry = EntryPoint::Reaper(BatchLimit::Sixteen);
    let (odd, healthy) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let call = Invocation::Reaper {
        retry_delay_ms: super::invoke::REAPER_RETRY_DELAY_MS,
        calls: vec![CallOutcome::Returned(ReapSummary {
            terminal: vec![],
            cleanup_errors: 0,
            processed: 1,
            deferred_count: 1,
            reaped: vec![retry_scheduled(healthy, super::domain::HEALTHY_OWNER)],
            deferred: vec![DeferredRow {
                sqlstate: None,
                run: 1,
                attempt: 1,
                job_id: odd,
                code: "job.invalid_persisted_lease_state".into(),
                cause: DeferralCause::LeaseDecode(JobLeaseDecodeError::MissingAttemptRow),
            }],
        })],
    };
    let before = snapshot(serde_json::json!({}), "[]", "2026-01-01T00:00:00Z");
    let after = |updated: &str, due: &str| {
        let mut observed = snapshot(
            serde_json::json!({"updated_at":updated,"reap_deferred_until":due}),
            "[]",
            "2026-01-01T00:00:02Z",
        );
        if let Snapshot::Present {
            deferral_statement_at,
            ..
        } = &mut observed
        {
            *deferral_statement_at =
                Some("2026-01-01T00:00:01.5Z".parse().expect("deferral clock"));
        }
        observed
    };
    let evidence = Evidence {
        entry,
        spec: &Factor::AttemptRow(AttemptRowClass::Absent).apply(base_spec(entry)),
        rows: CellRows::Batch { odd, healthy },
        invocation: &call,
        pre: &leased(1),
        post: &leased(1),
        before: &before,
        after: &after("2026-01-01T00:00:01Z", "2026-01-01T00:01:01.5Z"),
        delta: &RowDelta::Changed(vec![ChangedPart::QueueColumn("reap_deferred_until".into())]),
    };
    let attempt = serde_json::json!({"job_id":healthy, "run_number":1, "attempt":1});
    let mut companion_before = before.clone();
    let Snapshot::Present {
        attempts, queue, ..
    } = &mut companion_before
    else {
        unreachable!()
    };
    queue["job_type"] = super::seed::JOB_TYPE.into();
    attempts.push(attempt.clone());
    let mut reaped = snapshot(
        serde_json::json!({"job_type":super::seed::JOB_TYPE, "status_reason":"LEASE_EXPIRED", "last_error_code":"job.lease_expired", "last_error_message":"Job lease expired before completion.","updated_at":"2026-01-01T00:00:01Z","next_run_at":"2026-01-01T00:01:01Z"}),
        &serde_json::json!([
           {"job_id":healthy,"run_number":1,"attempt":1,"occurred_at":"2026-01-01T00:00:01Z","payload":{"kind":"LEASE_EXPIRED","error_message":super::artifacts::EXPIRY_MESSAGE,"error_code":super::artifacts::EXPIRY_CODE,"started_without_renewal_heartbeat":false},"event_type":"FAILED"},
           {"job_id":healthy,"run_number":1,"attempt":1,"occurred_at":"2026-01-01T00:00:01Z","payload":{"kind":"LEASE_EXPIRED","retry_delay_ms":60000,"next_run_at":"2026-01-01T00:01:01Z","started_without_renewal_heartbeat":false},"event_type":"RETRY_SCHEDULED"}
        ])
        .to_string(),
        "2026-01-01T00:00:02Z",
    );
    let Snapshot::Present { attempts, .. } = &mut reaped else {
        unreachable!()
    };
    let mut finished = attempt;
    finished["finished_at"] = "2026-01-01T00:00:01Z".into();
    finished["outcome"] = "LEASE_EXPIRED".into();
    finished["error_code"] = "job.lease_expired".into();
    finished["error_message"] = "Job lease expired before completion.".into();
    finished["retry_delay_ms"] = super::invoke::REAPER_RETRY_DELAY_MS.into();
    attempts.push(finished);
    let mut healthy_lease = leased(1);
    let ReadBack::Decodes { owner, .. } = &mut healthy_lease else {
        unreachable!()
    };
    *owner = Some(super::domain::HEALTHY_OWNER.into());
    let companion = Evidence {
        pre: &healthy_lease,
        before: &companion_before,
        spec: &super::cells::companion_spec(entry),
        rows: CellRows::Batch {
            odd: healthy,
            healthy: odd,
        },
        post: &pending(1),
        after: &reaped,
        delta: &delta(&companion_before, &reaped),
        ..evidence
    };
    assert!(matches!(
        evaluate(&evidence, Some(&companion)).0,
        Verdict::Pass(PassClause::ReportedDeferral)
    ));
    for (base, due) in [
        ("2026-01-01T00:00:01Z", "2026-01-01T00:01:01Z"),
        ("2026-01-01T00:00:01Z", "infinity"),
        ("2026-01-01T00:00:01Z", "2026-01-01T00:00:02Z"),
        ("2000-01-01T00:00:00Z", "2000-01-01T00:01:00Z"),
    ] {
        assert_rejected(
            &Evidence {
                after: &after(base, due),
                ..evidence
            },
            Clause::InvalidDeferralDeadline,
        );
    }
}

#[test]
fn heartbeat_control_requires_the_requested_duration() {
    let entry = EntryPoint::Heartbeat;
    let before = snapshot(
        serde_json::json!({"worker_id":super::domain::CALLER}),
        "[]",
        "2026-01-01T00:00:00Z",
    );
    let rows = CellRows::for_cell(entry, 1);
    for (expiry, expected) in [
        ("2026-01-01T00:00:31Z", Ok(PassClause::ControlTransition)),
        (
            "2026-01-01T00:00:01Z",
            Err(Clause::WrongHeartbeatTransition),
        ),
    ] {
        let after = snapshot(
            serde_json::json!({"worker_id":super::domain::CALLER,
            "updated_at":"2026-01-01T00:00:01Z","last_heartbeat_at":"2026-01-01T00:00:01Z","lease_expires_at":expiry}),
            &serde_json::json!([{"job_id":rows.odd(),"run_number":1,"attempt":1,"occurred_at":"2026-01-01T00:00:01Z","payload":{"worker_id":super::domain::CALLER},"event_type":"HEARTBEAT"}]).to_string(),
            "2026-01-01T00:00:02Z",
        );
        let evidence = Evidence {
            entry,
            spec: &base_spec(entry),
            rows,
            invocation: &Invocation::Single(CallOutcome::Returned(())),
            pre: &leased(1),
            post: &leased(1),
            before: &before,
            after: &after,
            delta: &delta(&before, &after),
        };
        match controls::check(evaluate(&evidence, None).0, &evidence) {
            Verdict::Pass(pass) => assert_eq!(Ok(pass), expected),
            Verdict::Violation(failures) => {
                assert_eq!(failures, vec![expected.expect_err("expected rejection")])
            }
        }
    }
}

#[test]
fn rewriting_an_existing_audit_event_is_a_mutation() {
    let row = |events| snapshot(serde_json::json!({}), events, "2026-01-01T00:00:00Z");
    let change = delta(
        &row(r#"[{"id":1,"stage":"running"}]"#),
        &row(r#"[{"id":1,"stage":"queued"}]"#),
    );
    assert_eq!(change, RowDelta::Changed(vec![ChangedPart::EventRows]));
    assert!(!change.only_deferral_columns());
}

#[test]
fn retry_claim_must_return_the_persisted_lease_and_increment_its_attempt() {
    let entry = EntryPoint::Claim(ClaimEntry::Direct, BatchLimit::Sixteen);
    let (odd, healthy) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let spec = Factor::RetryShapedAttempt(AttemptValue::One).apply(base_spec(entry));
    let claimed = |rows| {
        Invocation::Claim(vec![ClaimCall {
            outcome: CallOutcome::Returned(rows),
            warnings: vec![],
        }])
    };
    let companion_claim = receipt(healthy, 1, 1);

    let claimed_snapshot = |id: Uuid, attempt| Snapshot::Present {
        dead_letter: None,
        queue: fixtures::claim_queue(
            serde_json::json!({"id":id, "updated_at":"2026-01-01T00:00:01Z", "started_at":if attempt == 1 {"2026-01-01T00:00:01Z"} else {"2001-02-03T04:05:06Z"}, "finished_at":null, "stage":"queued", "status":"LEASED", "max_attempts":3, "worker_id": super::domain::CALLER, "run_number":1, "attempt":attempt, "claim_generation":if id == odd {8} else {1},
            "last_heartbeat_at":"2026-01-01T00:00:01Z","lease_expires_at":"2026-01-01T00:00:31Z"}),
        ),
        attempts: vec![
            serde_json::json!({"job_id":id, "run_number":1, "attempt":attempt,"worker_id":super::domain::CALLER,"claim_origin":"DIRECT","created_at":"2026-01-01T00:00:01Z","leased_at":"2026-01-01T00:00:01Z","started_at":"2026-01-01T00:00:01Z","execution_started_persisted_at":null}),
        ],
        events: vec![
            serde_json::json!({"job_id":id,"run_number":1,"attempt":attempt,"occurred_at":"2026-01-01T00:00:01Z","stage":"queued","payload":{"worker_id":super::domain::CALLER,"lease_duration_seconds":30},"event_type":"LEASED"}),
        ],
        deferral_statement_at: None,
        sampled_at: "2026-01-01T00:00:02Z".parse().expect("snapshot sample"),
    };
    let unclaimed = |id: Uuid, attempt| {
        snapshot(
            fixtures::claim_queue(
                serde_json::json!({"id":id, "run_number":1, "stage":"queued", "finished_at":null,
            "status":"PENDING","worker_id":null,"attempt":attempt, "max_attempts":3, "claim_generation":if id == odd {7} else {0},
            "started_at":if attempt == 0 { None } else { Some("2001-02-03T04:05:06Z") }}),
            ),
            "[]",
            "2026-01-01T00:00:00Z",
        )
    };
    let before = unclaimed(odd, 1);
    let healthy_before = unclaimed(healthy, 0);
    let after = claimed_snapshot(odd, 2);
    let evidence = Evidence {
        entry,
        spec: &spec,
        rows: CellRows::Batch { odd, healthy },
        invocation: &claimed(vec![receipt(odd, 2, 8), companion_claim.clone()]),
        before: &before,
        after: &after,
        pre: &pending(1),
        post: &leased(2),
        delta: &delta(&before, &after),
    };
    let mut unexpected_output = receipt(odd, 2, 8).into_record();
    unexpected_output.output = Some(serde_json::Value::Null);
    assert!(!after.matches_record(&unexpected_output));
    let healthy_after = claimed_snapshot(healthy, 1);
    let companion = Evidence {
        spec: &super::cells::companion_spec(entry),
        rows: CellRows::Batch {
            odd: healthy,
            healthy: odd,
        },
        pre: &pending(0),
        post: &leased(1),
        before: &healthy_before,
        after: &healthy_after,
        delta: &delta(&healthy_before, &healthy_after),
        ..evidence
    };
    assert!(matches!(
        evaluate(&evidence, Some(&companion)).0,
        Verdict::Pass(PassClause::MovedAndDecodes)
    ));
    // An unchanged generation repeats an identity; a jump was not one claim.
    for generation in [7, 9] {
        let mut after = claimed_snapshot(odd, 2);
        let Snapshot::Present { queue, .. } = &mut after else {
            unreachable!("the claimed fixture is present")
        };
        queue["claim_generation"] = generation.into();
        let wrong = Evidence {
            after: &after,
            delta: &delta(&before, &after),
            ..evidence
        };
        assert_rejected(&wrong, Clause::WrongClaimTransition);
    }
    let swapped = claimed(vec![receipt(odd, 2, 1), receipt(healthy, 1, 8)]);
    let swapped_evidence = Evidence {
        invocation: &swapped,
        ..evidence
    };
    assert!(matches!(evaluate(&swapped_evidence, Some(&companion)).0,
        Verdict::Violation(clauses) if clauses.contains(&Clause::WrongClaimTransition) && clauses.contains(&Clause::CompanionTransitionMissing)));
    let wrong_expiry =
        runledger_postgres::jobs::test_support::edit_claimed_job(receipt(odd, 2, 8), |record| {
            let JobLeaseState::Leased {
                expiry, heartbeat, ..
            } = &mut record.lease
            else {
                unreachable!()
            };
            *expiry = *heartbeat;
        });
    assert_rejected(
        &Evidence {
            invocation: &claimed(vec![wrong_expiry, companion_claim.clone()]),
            ..evidence
        },
        Clause::WrongClaimTransition,
    );
    for bad in [
        Evidence {
            invocation: &claimed(vec![companion_claim.clone()]),
            ..evidence
        },
        Evidence {
            post: &leased(1),
            ..evidence
        },
        Evidence {
            post: &pending(2),
            ..evidence
        },
    ] {
        assert_rejected(&bad, Clause::WrongClaimTransition);
    }
    // The probe exceeded its budget and the companion was returned without
    // a durable claim. Both must appear in the same baseline entry.
    let exhausted = Factor::RetryShapedAttempt(AttemptValue::Max).apply(base_spec(entry));
    let over_budget = Evidence {
        spec: &exhausted,
        after: &claimed_snapshot(odd, 4),
        invocation: &claimed(vec![receipt(odd, 4, 8), companion_claim]),
        pre: &pending(3),
        post: &leased(4),
        ..evidence
    };
    assert!(
        matches!(evaluate(&over_budget, Some(&Evidence {post:&pending(0), ..companion})).0, Verdict::Violation(clauses)
        if clauses == [Clause::CompanionTransitionMissing, Clause::LeasedAttemptAboveMax])
    );
}

#[test]
fn worker_release_control_requires_its_requested_retry_delay() {
    let entry = EntryPoint::ReleaseUnstarted;
    let rows = CellRows::for_cell(entry, 1);
    let odd = rows.odd();
    let before = Snapshot::Present {
        dead_letter: None,
        queue: serde_json::json!({}),
        attempts: vec![serde_json::json!({"job_id":odd, "run_number":1, "attempt":1})],
        events: vec![],
        deferral_statement_at: None,
        sampled_at: "2026-01-01T00:00:00Z".parse().expect("fixture timestamp"),
    };
    for (due, expected) in [
        ("2026-01-01T00:00:02Z", true),
        ("2026-01-01T00:00:01Z", false),
    ] {
        let after = snapshot(
            serde_json::json!({"updated_at": "2026-01-01T00:00:01Z", "next_run_at": due}),
            &serde_json::json!([{"job_id":odd,"run_number":1,"attempt":1,"occurred_at":"2026-01-01T00:00:01Z","payload":{"reason":super::invoke::RELEASE_REASON, "requeue_kind":"BASIC"},"event_type":"REQUEUED"}])
                .to_string(),
            "2026-01-01T00:00:03Z",
        );
        let evidence = Evidence {
            entry,
            spec: &base_spec(entry),
            rows: CellRows::for_cell(entry, 1),
            invocation: &Invocation::Single(CallOutcome::Returned(())),
            before: &before,
            after: &after,
            pre: &leased(1),
            post: &pending(0),
            delta: &delta(&before, &after),
        };
        let verdict = controls::check(evaluate(&evidence, None).0, &evidence);
        assert_eq!(
            matches!(verdict, Verdict::Pass(PassClause::ControlTransition)),
            expected,
            "{verdict:?}"
        );
    }
}

#[test]
fn a_shared_wrong_decode_cause_fails_the_read_and_release_independently() {
    let entry = EntryPoint::ReleaseUnstarted;
    let spec = Factor::Timestamp(TimestampField::LastHeartbeatAt, TimestampClass::Null)
        .apply(base_spec(entry));
    for (category, cause, correct) in [
        (
            QueryErrorCategory::Internal,
            JobLeaseDecodeError::LeasedMissingHeartbeat,
            true,
        ),
        (
            QueryErrorCategory::Internal,
            JobLeaseDecodeError::LeasedMissingExpiry,
            false,
        ),
        (
            QueryErrorCategory::Validation,
            JobLeaseDecodeError::LeasedMissingHeartbeat,
            false,
        ),
    ] {
        let mut error = error_detail(&Error::QueryError(QueryError::from_classified(
            category,
            super::oracle::LEASE_DECODE_CODE,
            "",
            "",
        )));
        let super::observe::ObservedError::Query(query) = &mut error else {
            unreachable!()
        };
        query.decode = Some(cause);
        let read = ReadBack::Rejected(error.clone());
        let evidence = Evidence {
            entry,
            spec: &spec,
            rows: CellRows::for_cell(entry, 1),
            invocation: &Invocation::Single(CallOutcome::Failed(error)),
            pre: &read,
            post: &read,
            before: &Snapshot::Missing,
            after: &Snapshot::Missing,
            delta: &RowDelta::Unchanged,
        };
        let (verdict, _) = evaluate(&evidence, None);
        if correct {
            assert!(matches!(
                verdict,
                Verdict::Pass(PassClause::UnchangedAndReported)
            ));
        } else {
            assert!(
                matches!(verdict, Verdict::Violation(clauses) if clauses.contains(&Clause::WrongSeedRead) && clauses.contains(&Clause::WrongRejection))
            );
        }
    }
}

#[test]
fn an_expired_release_cannot_hide_a_durable_write_behind_a_refusal() {
    let entry = EntryPoint::ReleaseUnstarted;
    let spec = Factor::Timestamp(TimestampField::LeaseExpiresAt, TimestampClass::Past)
        .apply(base_spec(entry));
    let refusal = error_detail(&Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Forbidden,
        "job.lease_owner_mismatch",
        "",
        "",
    )));
    let evidence = Evidence {
        entry,
        spec: &spec,
        rows: CellRows::for_cell(entry, 1),
        invocation: &Invocation::Single(CallOutcome::Failed(refusal)),
        pre: &leased(1),
        post: &pending(0),
        before: &Snapshot::Missing,
        after: &Snapshot::Missing,
        delta: &RowDelta::Changed(vec![ChangedPart::QueueColumn("status".into())]),
    };
    let (verdict, _) = evaluate(&evidence, None);
    assert!(matches!(verdict, Verdict::Violation(clauses)
        if clauses.contains(&Clause::MutatedNotEligible) && clauses.contains(&Clause::MutatedThenErr)));
}
