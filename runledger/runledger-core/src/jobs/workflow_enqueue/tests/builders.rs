use std::sync::LazyLock;

use serde_json::{Value, json};
use uuid::Uuid;

use super::super::{
    WorkflowBuildError, WorkflowDagBuilder,
    WorkflowDependencyReleaseMode::{self, OnSuccess, OnTerminal},
    WorkflowRunEnqueueBuilder, WorkflowStepDependencySpec, WorkflowStepEnqueue,
    WorkflowStepEnqueueBuilder, WorkflowStepExecution, WorkflowStepExecutionKind,
};
use crate::jobs::{JobType, StepKey, WorkflowType};

static PAYLOAD: LazyLock<Value> = LazyLock::new(|| json!({"test": true}));
static RUN_METADATA: LazyLock<Value> = LazyLock::new(|| json!({"source": "builder-test"}));
static DAG_METADATA: LazyLock<Value> = LazyLock::new(|| json!({"source": "dag-builder-test"}));

fn run_builder() -> WorkflowRunEnqueueBuilder<'static> {
    WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test"), &RUN_METADATA)
}

fn step_a() -> WorkflowStepEnqueueBuilder<'static> {
    WorkflowStepEnqueueBuilder::new(
        StepKey::new("step.a"),
        JobType::new("jobs.test.a"),
        &PAYLOAD,
    )
}

fn built_step_a() -> WorkflowStepEnqueue<'static> {
    step_a().try_build().expect("valid job step")
}

fn three_steps() -> [WorkflowStepEnqueue<'static>; 3] {
    [
        ("step.a", "jobs.test.a"),
        ("step.b", "jobs.test.b"),
        ("step.c", "jobs.test.c"),
    ]
    .map(|(key, job_type)| {
        WorkflowStepEnqueueBuilder::new(StepKey::new(key), JobType::new(job_type), &PAYLOAD)
            .try_build()
            .expect("valid job step")
    })
}

fn external_step() -> WorkflowStepEnqueueBuilder<'static> {
    WorkflowStepEnqueueBuilder::new_external(StepKey::new("step.external"), &PAYLOAD)
}

#[track_caller]
fn assert_rejected_external_setting(builder: WorkflowStepEnqueueBuilder<'_>) {
    assert_eq!(
        builder
            .try_build()
            .expect_err("external steps disallow queue settings"),
        WorkflowBuildError::ExternalStepQueueSettingsNotAllowed {
            step_key: "step.external".to_owned(),
        }
    );
}

#[track_caller]
fn assert_dependencies(
    step: &WorkflowStepEnqueue<'_>,
    expected: &[(&str, WorkflowDependencyReleaseMode)],
) {
    assert_eq!(step.dependencies().len(), expected.len());
    for (edge, &(key, mode)) in step.dependencies().iter().zip(expected) {
        assert_eq!(edge.prerequisite_step_key, StepKey::new(key));
        assert_eq!(edge.release_mode, Some(mode), "prerequisite {key}");
    }
}

fn dag() -> WorkflowDagBuilder<'static> {
    WorkflowDagBuilder::new("workflow.test", &DAG_METADATA)
}

fn dag_with_step_a() -> WorkflowDagBuilder<'static> {
    dag()
        .job("step.a", "jobs.test.a", &PAYLOAD)
        .expect("valid step.a")
}

fn dag_with_two_steps() -> WorkflowDagBuilder<'static> {
    dag_with_step_a()
        .job("step.b", "jobs.test.b", &PAYLOAD)
        .expect("valid step.b")
}

fn dag_with_crawl() -> WorkflowDagBuilder<'static> {
    dag()
        .job("crawl", "jobs.test.crawl", &PAYLOAD)
        .expect("valid crawl step")
}

#[test]
fn parse_workflow_dependency_release_mode_from_str_rejects_invalid_value() {
    assert!(
        "NOT_A_REAL_MODE"
            .parse::<WorkflowDependencyReleaseMode>()
            .is_err()
    );
}

#[test]
fn workflow_run_enqueue_builder_sets_scope_and_idempotency() {
    let organization_id = Uuid::now_v7();
    let enqueue = run_builder()
        .organization_id(organization_id)
        .idempotency_key("idempotency-key")
        .step(built_step_a())
        .try_build()
        .expect("workflow payload should be valid");

    assert_eq!(enqueue.workflow_type(), WorkflowType::new("workflow.test"));
    assert_eq!(enqueue.organization_id(), Some(organization_id));
    assert_eq!(enqueue.idempotency_key(), Some("idempotency-key"));
    assert_eq!(enqueue.steps().len(), 1);
}

#[test]
fn workflow_run_enqueue_builder_rejects_blank_idempotency_key() {
    let error = run_builder()
        .idempotency_key("   ")
        .step(built_step_a())
        .try_build()
        .expect_err("blank idempotency key should be rejected before storage");

    assert_eq!(error, WorkflowBuildError::BlankIdempotencyKey);
}

#[test]
fn workflow_run_enqueue_builder_sets_and_validates_active_key() {
    let enqueue = run_builder()
        .active_key("daily-cycle")
        .step(built_step_a())
        .try_build()
        .expect("build active-key workflow");
    assert_eq!(enqueue.active_key(), Some("daily-cycle"));

    let error = run_builder()
        .active_key("  ")
        .step(built_step_a())
        .try_build()
        .expect_err("blank active key should be rejected");
    assert_eq!(error, WorkflowBuildError::BlankActiveKey);

    let oversized_active_key = "x".repeat(513);
    let error = run_builder()
        .active_key(&oversized_active_key)
        .step(built_step_a())
        .try_build()
        .expect_err("oversized active key should be rejected");
    assert_eq!(error, WorkflowBuildError::ActiveKeyTooLong);
}

#[test]
fn workflow_step_enqueue_builder_defaults_stage_to_queued() {
    let step = built_step_a();

    assert_eq!(step.stage(), Some(crate::jobs::JobStage::Queued));
    assert_eq!(step.execution_kind(), WorkflowStepExecutionKind::Job);
    assert_eq!(step.job_type(), Some(JobType::new("jobs.test.a")));
    assert!(!step.allows_handler_continuation());
    assert_eq!(step.execution_resource_key(), None);
}

#[test]
fn workflow_step_enqueue_builder_exposes_validated_execution_variants() {
    let job = WorkflowStepEnqueueBuilder::new(
        StepKey::new("step.job"),
        JobType::new("jobs.test.job"),
        &PAYLOAD,
    )
    .priority(10)
    .max_attempts(3)
    .timeout_seconds(30)
    .stage(crate::jobs::JobStage::Scheduled)
    .allow_handler_continuation()
    .execution_resource("provider-account:job")
    .try_build()
    .expect("job step should build");

    match job.execution() {
        WorkflowStepExecution::Job(execution) => {
            assert_eq!(execution.job_type(), JobType::new("jobs.test.job"));
            assert_eq!(execution.priority(), Some(10));
            assert_eq!(execution.max_attempts(), Some(3));
            assert_eq!(execution.timeout_seconds(), Some(30));
            assert_eq!(execution.stage(), Some(crate::jobs::JobStage::Scheduled));
            assert!(execution.allows_handler_continuation());
            assert_eq!(
                execution.execution_resource_key(),
                Some("provider-account:job")
            );
        }
        WorkflowStepExecution::External => panic!("job builder must produce a job execution"),
    }

    let external = external_step()
        .try_build()
        .expect("external step should build");
    assert!(matches!(
        external.execution(),
        WorkflowStepExecution::External
    ));
    assert_eq!(external.job_type(), None);
    assert_eq!(external.priority(), None);
    assert_eq!(external.max_attempts(), None);
    assert_eq!(external.timeout_seconds(), None);
    assert_eq!(external.stage(), None);
    assert!(!external.allows_handler_continuation());
    assert_eq!(external.execution_resource_key(), None);
}

#[test]
fn workflow_step_enqueue_builder_preserves_raw_validation_precedence() {
    assert_eq!(
        WorkflowStepEnqueueBuilder::new(StepKey::new(" "), JobType::new(" "), &PAYLOAD,)
            .max_attempts(0)
            .try_build()
            .expect_err("blank step key must win over other invalid job fields"),
        WorkflowBuildError::BlankStepKey { step_index: None }
    );
    assert_eq!(
        WorkflowStepEnqueueBuilder::new(StepKey::new("step.invalid"), JobType::new(" "), &PAYLOAD,)
            .max_attempts(0)
            .try_build()
            .expect_err("blank job type must win over an invalid retry limit"),
        WorkflowBuildError::BlankStepJobType {
            step_key: "step.invalid".to_owned(),
        }
    );
    assert_eq!(
        WorkflowStepEnqueueBuilder::new(
            StepKey::new("step.dependency"),
            JobType::new("jobs.test.dependency"),
            &PAYLOAD,
        )
        .dependency(WorkflowStepDependencySpec {
            prerequisite_step_key: StepKey::new(" "),
            release_mode: None,
        })
        .try_build()
        .expect_err("invalid dependencies must fail before a step is constructed"),
        WorkflowBuildError::BlankDependencyStepKey {
            step_key: "step.dependency".to_owned(),
        }
    );
}

#[test]
fn workflow_step_enqueue_debug_preserves_legacy_field_shape() {
    let step = WorkflowStepEnqueueBuilder::new(
        StepKey::new("step.debug"),
        JobType::new("jobs.test.debug"),
        &PAYLOAD,
    )
    .try_build()
    .expect("step should build");

    assert_eq!(
        format!("{step:?}"),
        "WorkflowStepEnqueue { step_key: StepKey(\"step.debug\"), execution_kind: Job, job_type: Some(JobType(\"jobs.test.debug\")), organization_id: None, payload: Object {\"test\": Bool(true)}, priority: None, max_attempts: None, timeout_seconds: None, stage: Some(Queued), allow_handler_continuation: false, execution_resource_key: None, dependencies: [] }"
    );
}

#[test]
fn workflow_step_enqueue_builder_explicitly_opts_job_step_into_handler_continuation() {
    let step = step_a()
        .allow_handler_continuation()
        .try_build()
        .expect("continuation-enabled job step should be valid");

    assert!(step.allows_handler_continuation());
}

#[test]
fn workflow_step_enqueue_builder_sets_and_validates_execution_resource() {
    let step = step_a()
        .execution_resource("provider-account:123")
        .try_build()
        .expect("resource-constrained job step should be valid");
    assert_eq!(step.execution_resource_key(), Some("provider-account:123"));

    for key in [" ", &"x".repeat(513)] {
        assert_eq!(
            step_a()
                .execution_resource(key)
                .try_build()
                .expect_err("blank or oversized execution resource should be rejected"),
            WorkflowBuildError::InvalidStepExecutionResourceKey {
                step_key: "step.a".to_owned(),
            },
            "execution resource length {}",
            key.len()
        );
    }
}

#[test]
fn workflow_step_enqueue_builder_sets_organization_override() {
    let organization_id = Uuid::now_v7();
    let step = step_a()
        .organization_id(organization_id)
        .try_build()
        .expect("step payload should be valid");

    assert_eq!(step.organization_id(), Some(organization_id));
}

#[test]
fn workflow_step_enqueue_builder_defaults_organization_scope_to_none() {
    let step = built_step_a();

    assert_eq!(step.organization_id(), None);
}

#[test]
fn workflow_run_enqueue_builder_rejects_empty_steps() {
    let error = run_builder()
        .try_build()
        .expect_err("empty workflow should be rejected");

    assert_eq!(error, WorkflowBuildError::EmptySteps);
}

#[test]
fn workflow_step_enqueue_builder_try_new_rejects_blank_step_key() {
    let error = WorkflowStepEnqueueBuilder::try_new("", "jobs.test.a", &PAYLOAD)
        .expect_err("blank step key should be rejected");

    assert_eq!(error, WorkflowBuildError::BlankStepKey { step_index: None });
}

#[test]
fn workflow_step_enqueue_builder_try_new_rejects_blank_job_type() {
    let error = WorkflowStepEnqueueBuilder::try_new("step.a", "   ", &PAYLOAD)
        .expect_err("blank job type should be rejected");

    assert_eq!(
        error,
        WorkflowBuildError::BlankStepJobType {
            step_key: "step.a".to_owned(),
        }
    );
}

#[test]
fn workflow_run_enqueue_builder_try_new_rejects_blank_workflow_type() {
    let error = WorkflowRunEnqueueBuilder::try_new(" ", &RUN_METADATA)
        .expect_err("blank workflow type should be rejected");

    assert_eq!(error, WorkflowBuildError::BlankWorkflowType);
}

#[test]
fn workflow_builders_try_new_accept_valid_identifiers() {
    let step = WorkflowStepEnqueueBuilder::try_new("step.a", "jobs.test.a", &PAYLOAD)
        .expect("valid step identifiers should build")
        .try_build()
        .expect("valid step payload should build");

    let enqueue = WorkflowRunEnqueueBuilder::try_new("workflow.test", &RUN_METADATA)
        .expect("valid workflow identifier should build")
        .step(step)
        .try_build()
        .expect("workflow payload should be valid");

    assert_eq!(enqueue.workflow_type(), WorkflowType::new("workflow.test"));
    assert_eq!(enqueue.steps()[0].step_key(), StepKey::new("step.a"));
}

#[test]
fn workflow_step_enqueue_builder_supports_external_steps() {
    let step = WorkflowStepEnqueueBuilder::try_new_external("step.external", &PAYLOAD)
        .expect("valid external step identifier should build")
        .try_build()
        .expect("external step payload should be valid");

    assert_eq!(step.execution_kind(), WorkflowStepExecutionKind::External);
    assert_eq!(step.job_type(), None);
    assert_eq!(step.stage(), None);
}

#[test]
fn workflow_step_enqueue_builder_rejects_queue_settings_on_external_steps() {
    assert_rejected_external_setting(external_step().priority(10));
}

#[test]
fn workflow_step_enqueue_builder_rejects_execution_resources_on_external_steps() {
    assert_rejected_external_setting(external_step().execution_resource("provider-account:123"));
}

#[test]
fn workflow_step_enqueue_builder_rejects_handler_continuation_on_external_steps() {
    assert_rejected_external_setting(external_step().allow_handler_continuation());
}

#[test]
fn workflow_step_enqueue_builder_rejects_non_positive_execution_limits() {
    for limit in [0, -1] {
        assert_eq!(
            step_a()
                .max_attempts(limit)
                .try_build()
                .expect_err("non-positive max attempts"),
            WorkflowBuildError::NonPositiveStepMaxAttempts {
                step_key: "step.a".to_owned(),
                max_attempts: limit,
            }
        );
        assert_eq!(
            step_a()
                .timeout_seconds(limit)
                .try_build()
                .expect_err("non-positive timeout"),
            WorkflowBuildError::NonPositiveStepTimeoutSeconds {
                step_key: "step.a".to_owned(),
                timeout_seconds: limit,
            }
        );
    }
}

#[test]
fn workflow_step_enqueue_builder_rejects_self_dependency() {
    let error = step_a()
        .depends_on_terminal(&[StepKey::new("step.a")])
        .try_build()
        .expect_err("self dependency should be rejected");

    assert_eq!(
        error,
        WorkflowBuildError::SelfDependency {
            step_key: "step.a".to_owned(),
        }
    );
}

#[test]
fn workflow_step_enqueue_builder_wires_dependency_release_modes() {
    let step = step_a()
        .depends_on_terminal(&[StepKey::new("step.b")])
        .depends_on_success(&[StepKey::new("step.c")])
        .try_build()
        .expect("step payload should be valid");

    assert_dependencies(&step, &[("step.b", OnTerminal), ("step.c", OnSuccess)]);
}

#[test]
fn workflow_dependency_effective_release_mode_defaults_only_when_omitted() {
    for (release_mode, expected) in [
        (None, OnTerminal),
        (Some(OnTerminal), OnTerminal),
        (Some(OnSuccess), OnSuccess),
    ] {
        let edge = WorkflowStepDependencySpec {
            prerequisite_step_key: StepKey::new("step.a"),
            release_mode,
        };
        assert_eq!(edge.effective_release_mode(), expected, "{release_mode:?}");
    }
}

#[test]
fn workflow_step_enqueue_builder_preserves_dependency_append_order() {
    let step = step_a()
        .depends_on_terminal(&[StepKey::new("step.b"), StepKey::new("step.c")])
        .depends_on_success(&[StepKey::new("step.d")])
        .depends_on_terminal(&[StepKey::new("step.e")])
        .try_build()
        .expect("step payload should be valid");

    assert_dependencies(
        &step,
        &[
            ("step.b", OnTerminal),
            ("step.c", OnTerminal),
            ("step.d", OnSuccess),
            ("step.e", OnTerminal),
        ],
    );
}

#[test]
fn workflow_run_enqueue_builder_set_steps_replaces_existing_steps() {
    let [step_a, step_b, step_c] = three_steps();

    let enqueue = run_builder()
        .step(step_a)
        .set_steps(vec![step_b, step_c])
        .try_build()
        .expect("workflow payload should be valid");

    assert_eq!(enqueue.steps().len(), 2);
    assert_eq!(enqueue.steps()[0].step_key(), StepKey::new("step.b"));
    assert_eq!(enqueue.steps()[1].step_key(), StepKey::new("step.c"));
}

#[test]
fn workflow_run_enqueue_builder_extend_steps_appends_steps() {
    let [step_a, step_b, step_c] = three_steps();

    let enqueue = run_builder()
        .step(step_a)
        .extend_steps(vec![step_b, step_c])
        .try_build()
        .expect("workflow payload should be valid");

    assert_eq!(enqueue.steps().len(), 3);
    assert_eq!(enqueue.steps()[0].step_key(), StepKey::new("step.a"));
    assert_eq!(enqueue.steps()[1].step_key(), StepKey::new("step.b"));
    assert_eq!(enqueue.steps()[2].step_key(), StepKey::new("step.c"));
}

#[test]
fn workflow_dag_builder_try_new_rejects_blank_workflow_type() {
    let error = WorkflowDagBuilder::try_new("   ", &DAG_METADATA)
        .expect_err("blank workflow type should be rejected");

    assert_eq!(error, WorkflowBuildError::BlankWorkflowType);
}

#[test]
fn workflow_dag_builder_job_rejects_blank_step_key() {
    let error = dag()
        .job("   ", "jobs.test.a", &PAYLOAD)
        .expect_err("blank step key should be rejected");

    assert_eq!(error, WorkflowBuildError::BlankStepKey { step_index: None });
}

#[test]
fn workflow_dag_builder_job_rejects_blank_job_type() {
    let error = dag()
        .job("step.a", "   ", &PAYLOAD)
        .expect_err("blank job type should be rejected");

    assert_eq!(
        error,
        WorkflowBuildError::BlankStepJobType {
            step_key: "step.a".to_owned(),
        }
    );
}

#[test]
fn workflow_dag_builder_try_build_rejects_empty_steps() {
    let error = dag()
        .try_build()
        .expect_err("empty workflow should be rejected at build");

    assert_eq!(error, WorkflowBuildError::EmptySteps);
}

#[test]
fn workflow_dag_builder_try_build_rejects_blank_workflow_type_from_new() {
    let error = WorkflowDagBuilder::new("   ", &DAG_METADATA)
        .job("step.a", "jobs.test.a", &PAYLOAD)
        .expect("step.a should be added")
        .try_build()
        .expect_err("blank workflow type should be rejected at build");

    assert_eq!(error, WorkflowBuildError::BlankWorkflowType);
}

#[test]
fn workflow_dag_builder_try_build_rejects_blank_idempotency_key() {
    let error = dag()
        .idempotency_key("   ")
        .job("step.a", "jobs.test.a", &PAYLOAD)
        .expect("step.a should be added")
        .try_build()
        .expect_err("blank idempotency key should be rejected at build");

    assert_eq!(error, WorkflowBuildError::BlankIdempotencyKey);
}

#[test]
fn workflow_dag_builder_try_build_rejects_self_dependency() {
    let error = dag_with_step_a()
        .after_success("step.a", ["step.a"])
        .expect("self dependency should attach before build validation")
        .try_build()
        .expect_err("self dependency should be rejected at build");

    assert_eq!(
        error,
        WorkflowBuildError::SelfDependency {
            step_key: "step.a".to_owned(),
        }
    );
}

#[test]
fn workflow_dag_builder_try_build_rejects_duplicate_dependency() {
    let error = dag_with_two_steps()
        .after_success("step.b", ["step.a", "step.a"])
        .expect("duplicate dependency should attach before build validation")
        .try_build()
        .expect_err("duplicate dependency should be rejected at build");

    assert_eq!(
        error,
        WorkflowBuildError::DuplicateDependency {
            step_key: "step.b".to_owned(),
            prerequisite_step_key: "step.a".to_owned(),
        }
    );
}

#[test]
fn workflow_dag_builder_builds_success_dependency() {
    let run = dag_with_crawl()
        .job("classify", "jobs.test.classify", &PAYLOAD)
        .expect("classify step should be added")
        .after_success("classify", ["crawl"])
        .expect("success dependency should attach")
        .try_build()
        .expect("workflow payload should be valid");

    assert_eq!(run.workflow_type(), WorkflowType::new("workflow.test"));
    assert_eq!(run.steps().len(), 2);
    assert_eq!(run.steps()[1].step_key(), StepKey::new("classify"));
    assert_dependencies(&run.steps()[1], &[("crawl", OnSuccess)]);
}

#[test]
fn workflow_dag_builder_builds_terminal_dependency() {
    let run = dag_with_two_steps()
        .after_terminal("step.b", ["step.a"])
        .expect("terminal dependency should attach")
        .try_build()
        .expect("workflow payload should be valid");

    assert_eq!(run.steps().len(), 2);
    assert_eq!(run.steps()[1].step_key(), StepKey::new("step.b"));
    assert_dependencies(&run.steps()[1], &[("step.a", OnTerminal)]);
}

#[test]
fn workflow_dag_builder_preserves_scope_and_idempotency() {
    let organization_id = Uuid::now_v7();

    let run = dag()
        .organization_id(organization_id)
        .idempotency_key("idempotency-key")
        .job("step.a", "jobs.test.a", &PAYLOAD)
        .expect("step.a should be added")
        .try_build()
        .expect("workflow payload should be valid");

    assert_eq!(run.organization_id(), Some(organization_id));
    assert_eq!(run.idempotency_key(), Some("idempotency-key"));
}

#[test]
fn workflow_dag_builder_rejects_duplicate_step_keys() {
    let error = dag_with_step_a()
        .job("step.a", "jobs.test.b", &PAYLOAD)
        .expect_err("duplicate step key should be rejected");

    assert_eq!(
        error,
        WorkflowBuildError::DuplicateStepKey {
            step_key: "step.a".to_owned(),
        }
    );
}

#[test]
fn workflow_dag_builder_rejects_unknown_dependency_target() {
    let error = dag_with_crawl()
        .after_success("classify", ["crawl"])
        .expect_err("unknown target step should be rejected");

    assert_eq!(
        error,
        WorkflowBuildError::UnknownStepKey {
            step_key: "classify".to_owned(),
        }
    );
}

#[test]
fn workflow_dag_builder_rejects_blank_target_step_key() {
    let error = dag_with_crawl()
        .after_success("   ", ["crawl"])
        .expect_err("blank target step key should be rejected");

    assert_eq!(error, WorkflowBuildError::BlankStepKey { step_index: None });
}

#[test]
fn workflow_dag_builder_rejects_blank_prerequisite_step_key() {
    let error = dag()
        .job("classify", "jobs.test.classify", &PAYLOAD)
        .expect("classify step should be added")
        .after_success("classify", ["   "])
        .expect_err("blank prerequisite step key should be rejected");

    assert_eq!(
        error,
        WorkflowBuildError::BlankDependencyStepKey {
            step_key: "classify".to_owned(),
        }
    );
}

#[test]
fn workflow_dag_builder_rejects_missing_prerequisite_on_build() {
    let error = dag()
        .job("step.b", "jobs.test.b", &PAYLOAD)
        .expect("step.b should be added")
        .after_success("step.b", ["missing"])
        .expect("dependency edge should attach")
        .try_build()
        .expect_err("missing prerequisite should be rejected at build");

    assert_eq!(
        error,
        WorkflowBuildError::MissingDependency {
            step_key: "step.b".to_owned(),
            prerequisite_step_key: "missing".to_owned(),
        }
    );
}

#[test]
fn workflow_dag_builder_detects_cycles_on_build() {
    let error = dag()
        .job("a", "jobs.test.a", &PAYLOAD)
        .expect("step a should be added")
        .job("b", "jobs.test.b", &PAYLOAD)
        .expect("step b should be added")
        .job("c", "jobs.test.c", &PAYLOAD)
        .expect("step c should be added")
        .after_success("a", ["c"])
        .expect("a -> c dependency should attach")
        .after_success("b", ["a"])
        .expect("b -> a dependency should attach")
        .after_success("c", ["b"])
        .expect("c -> b dependency should attach")
        .try_build()
        .expect_err("cycle should be rejected at build");

    assert_eq!(error, WorkflowBuildError::CycleDetected);
}
