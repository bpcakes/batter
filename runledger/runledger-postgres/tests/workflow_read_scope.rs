use runledger_core::jobs::{
    StepKey, WorkflowRunEnqueueBuilder, WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    WorkflowRunCountFilter, WorkflowRunDbRecord, WorkflowRunListFilter, WorkflowRunReadCountFilter,
    WorkflowRunReadListFilter, WorkflowRunReadScope, count_workflow_runs,
    count_workflow_runs_with_scope, count_workflow_step_dependencies_with_scope,
    count_workflow_steps_with_scope, enqueue_workflow_run,
    get_latest_workflow_run_by_type_with_scope, get_workflow_run_by_id_with_scope,
    list_workflow_runs, list_workflow_runs_with_scope,
    list_workflow_step_dependencies_page_with_scope, list_workflow_step_dependencies_with_scope,
    list_workflow_steps_page_with_scope, list_workflow_steps_with_scope,
};
use runledger_test_support::{assert_postgres_18, setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::json;
use sqlx::types::Uuid;
use std::collections::BTreeSet;

const WORKFLOW_TYPE: &str = "workflow.test.read_scope";

async fn enqueue_scoped_workflow(
    pool: &DbPool,
    organization_id: Option<Uuid>,
    label: &str,
) -> WorkflowRunDbRecord {
    let data = json!({"scope": label});
    let root = WorkflowStepEnqueueBuilder::new_external(StepKey::new("root"), &data)
        .try_build()
        .expect("build root external step");
    let dependent = WorkflowStepEnqueueBuilder::new_external(StepKey::new("dependent"), &data)
        .depends_on_terminal(&[StepKey::new("root")])
        .try_build()
        .expect("build dependent external step");
    let builder = WorkflowRunEnqueueBuilder::new(WorkflowType::new(WORKFLOW_TYPE), &data);
    let builder = match organization_id {
        Some(organization_id) => builder.organization_id(organization_id),
        None => builder,
    };
    let workflow = builder
        .step(root)
        .step(dependent)
        .try_build()
        .expect("build scoped workflow");

    enqueue_workflow_run(pool, &workflow)
        .await
        .expect("enqueue scoped workflow")
}

async fn assert_run_reads(pool: &DbPool, scope: WorkflowRunReadScope, expected: &[Uuid]) {
    let filter = WorkflowRunReadListFilter {
        scope,
        status: None,
        workflow_type: Some(WORKFLOW_TYPE),
        limit: 10,
        offset: 0,
    };
    let runs = list_workflow_runs_with_scope(pool, &filter)
        .await
        .expect("list runs");
    let ids = runs.iter().map(|run| run.id).collect::<BTreeSet<_>>();
    assert_eq!(ids, expected.iter().copied().collect(), "list {scope:?}");
    assert_eq!(runs.len(), expected.len(), "list length {scope:?}");
    let count = count_workflow_runs_with_scope(
        pool,
        &WorkflowRunReadCountFilter {
            scope,
            status: filter.status,
            workflow_type: filter.workflow_type,
        },
    )
    .await
    .expect("count runs");
    assert_eq!(count, expected.len() as i64, "count {scope:?}");
    let latest =
        get_latest_workflow_run_by_type_with_scope(pool, scope, WorkflowType::new(WORKFLOW_TYPE))
            .await
            .expect("latest run");
    assert_eq!(
        latest.map(|run| run.id),
        runs.first().map(|run| run.id),
        "latest {scope:?}"
    );
}

async fn assert_run_contents(pool: &DbPool, scope: WorkflowRunReadScope, id: Uuid, visible: bool) {
    let context = format!("{scope:?} reading {id}");
    let found = get_workflow_run_by_id_with_scope(pool, scope, id)
        .await
        .expect("load run");
    assert_eq!(found.map(|run| run.id), visible.then_some(id), "{context}");

    let steps = list_workflow_steps_with_scope(pool, scope, id)
        .await
        .expect("list steps");
    let count = count_workflow_steps_with_scope(pool, scope, id)
        .await
        .expect("count steps");
    assert_eq!(steps.len(), if visible { 2 } else { 0 }, "steps {context}");
    assert_eq!(count, steps.len() as i64, "step count {context}");
    assert!(
        steps.iter().all(|step| step.workflow_run_id == id),
        "{context}"
    );

    let dependencies = list_workflow_step_dependencies_with_scope(pool, scope, id)
        .await
        .expect("list dependencies");
    let count = count_workflow_step_dependencies_with_scope(pool, scope, id)
        .await
        .expect("count dependencies");
    assert_eq!(
        dependencies.len(),
        usize::from(visible),
        "dependencies {context}"
    );
    assert_eq!(
        count,
        dependencies.len() as i64,
        "dependency count {context}"
    );
    assert!(
        dependencies.iter().all(|dep| dep.workflow_run_id == id),
        "{context}"
    );

    for (limit, offset) in [(10, 0), (1, 0), (1, 1), (1, 2)] {
        let page = list_workflow_steps_page_with_scope(pool, scope, id, limit, offset)
            .await
            .expect("page steps");
        assert_eq!(
            page.iter().map(|step| step.id).collect::<Vec<_>>(),
            steps
                .iter()
                .skip(offset as usize)
                .take(limit as usize)
                .map(|step| step.id)
                .collect::<Vec<_>>(),
            "step page {limit}/{offset} for {context}"
        );
        let page = list_workflow_step_dependencies_page_with_scope(pool, scope, id, limit, offset)
            .await
            .expect("page dependencies");
        let edge = |dep: &runledger_postgres::jobs::WorkflowStepDependencyDbRecord| {
            (
                dep.workflow_run_id,
                dep.prerequisite_step_id,
                dep.dependent_step_id,
            )
        };
        assert_eq!(
            page.iter().map(edge).collect::<Vec<_>>(),
            dependencies
                .iter()
                .skip(offset as usize)
                .take(limit as usize)
                .map(edge)
                .collect::<Vec<_>>(),
            "dependency page {limit}/{offset} for {context}"
        );
    }
}

async fn assert_legacy_workflow_scope_wildcards(pool: &DbPool, expected: [Uuid; 3]) {
    let runs = list_workflow_runs(
        pool,
        &WorkflowRunListFilter {
            organization_id: None,
            status: None,
            workflow_type: Some(WORKFLOW_TYPE),
            limit: 10,
            offset: 0,
        },
    )
    .await
    .expect("legacy list workflow runs");
    assert_eq!(
        runs.into_iter().map(|run| run.id).collect::<BTreeSet<_>>(),
        BTreeSet::from(expected),
        "legacy None list remains an admin wildcard"
    );
    let count = count_workflow_runs(
        pool,
        &WorkflowRunCountFilter {
            organization_id: None,
            status: None,
            workflow_type: Some(WORKFLOW_TYPE),
        },
    )
    .await
    .expect("legacy count workflow runs");
    assert_eq!(count, 3, "legacy None count remains an admin wildcard");
}

#[tokio::test]
async fn workflow_read_scope_is_exact_for_get_list_and_count_apis() {
    let (pool, database) = setup_ephemeral_pool("postgres_workflow_read_scope", 4).await;
    assert_postgres_18(&pool, "workflow read-scope regression").await;
    let org = Uuid::from_u128(22_001);
    let other = Uuid::from_u128(22_002);
    let global = enqueue_scoped_workflow(&pool, None, "global").await.id;
    let first = enqueue_scoped_workflow(&pool, Some(org), "organization")
        .await
        .id;
    let second = enqueue_scoped_workflow(&pool, Some(other), "other-organization")
        .await
        .id;
    let all = [global, first, second];
    for (scope, expected) in [
        (WorkflowRunReadScope::Global, &[global][..]),
        (WorkflowRunReadScope::Organization(org), &[first]),
        (WorkflowRunReadScope::Organization(other), &[second]),
        (
            WorkflowRunReadScope::Organization(Uuid::from_u128(22_003)),
            &[],
        ),
        (WorkflowRunReadScope::Admin, &all),
    ] {
        assert_run_reads(&pool, scope, expected).await;
        for id in all {
            assert_run_contents(&pool, scope, id, expected.contains(&id)).await;
        }
    }
    assert_legacy_workflow_scope_wildcards(&pool, all).await;
    teardown_ephemeral_pool(pool, database).await;
}
