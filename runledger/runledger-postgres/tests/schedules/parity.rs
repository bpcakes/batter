use super::*;

#[derive(Debug, Eq, PartialEq, sqlx::FromRow)]
struct PersistedScheduleSqlState {
    id: Uuid,
    job_type: String,
    organization_id: Option<Uuid>,
    payload_template: Value,
    cron_expr: String,
    timezone: String,
    is_active: bool,
    max_jitter_seconds: i32,
    next_fire_at: DateTime<Utc>,
    last_fired_at: Option<DateTime<Utc>>,
}

async fn stored_sql_state(tx: &mut DbTx<'_>, name: &str) -> PersistedScheduleSqlState {
    sqlx::query_as::<_, PersistedScheduleSqlState>(
        "SELECT
            id,
            job_type,
            organization_id,
            payload_template,
            cron_expr,
            timezone,
            is_active,
            max_jitter_seconds,
            next_fire_at,
            last_fired_at
         FROM job_schedules
         WHERE name = $1",
    )
    .bind(name)
    .fetch_one(&mut **tx)
    .await
    .expect("read persisted schedule SQL state")
}

fn assert_same_fields_except_active(preserved: &JobScheduleRecord, applied: &JobScheduleRecord) {
    assert_eq!(preserved.id, applied.id);
    assert_eq!(preserved.name, applied.name);
    assert_eq!(preserved.job_type, applied.job_type);
    assert_eq!(preserved.organization_id, applied.organization_id);
    assert_eq!(preserved.payload_template, applied.payload_template);
    assert_eq!(preserved.cron_expr, applied.cron_expr);
    assert_eq!(preserved.max_jitter_seconds, applied.max_jitter_seconds);
    assert_eq!(preserved.next_fire_at, applied.next_fire_at);
}

#[tokio::test]
async fn schedule_active_state_policy_matrix_preserves_result_and_sql_parity() {
    let (pool, database) = schedule_database("postgres_schedule_active_state_policy").await;
    assert_postgres_18(&pool, "schedule active-state policy").await;
    let seed_payload = json!({ "source": "seed" });
    let requested_payload = json!({ "source": "identical-policy-matrix" });
    let organization_id = Some(Uuid::from_u128(0x6e06_4f73_304f_4fe4_8a09_0d15_2295_14f7));
    for (name, stored, requested) in [
        ("schedule-policy-active-active", true, true),
        ("schedule-policy-active-inactive", true, false),
        ("schedule-policy-inactive-active", false, true),
        ("schedule-policy-inactive-inactive", false, false),
    ] {
        let seed = JobScheduleUpsert {
            organization_id,
            is_active: stored,
            next_fire_at: fixed_utc("2099-05-26T12:00:00Z"),
            max_jitter_seconds: 3,
            ..schedule(name, &seed_payload)
        };
        let seeded = upsert_job_schedule(&pool, &seed)
            .await
            .expect("seed schedule");
        assert_eq!(seeded.is_active, stored, "{name}");
        let request = JobScheduleUpsert {
            cron_expr: "0 15 * * * *",
            is_active: requested,
            next_fire_at: fixed_utc("2099-05-26T13:00:00Z"),
            max_jitter_seconds: 17,
            ..schedule(name, &requested_payload)
        };

        let mut ordinary_tx = pool.begin().await.expect("begin ordinary upsert tx");
        let preserved = upsert_job_schedule_tx(&mut ordinary_tx, &request)
            .await
            .expect("ordinary schedule upsert");
        let preserved_sql = stored_sql_state(&mut ordinary_tx, name).await;
        assert_eq!(preserved.is_active, stored, "ordinary result {name}");
        assert_eq!(preserved_sql.is_active, stored, "ordinary SQL {name}");
        ordinary_tx
            .rollback()
            .await
            .expect("rollback ordinary upsert");

        let mut catalog_tx = pool.begin().await.expect("begin catalog sync tx");
        let report = sync_catalog_job_schedules_tx(
            &mut catalog_tx,
            &[JobScheduleCatalogSyncEntry { upsert: request }],
        )
        .await
        .expect("catalog schedule upsert");
        let applied_sql = stored_sql_state(&mut catalog_tx, name).await;
        assert_eq!(report.synced_schedule_names, [name]);
        assert_eq!(applied_sql.is_active, requested, "catalog SQL {name}");
        catalog_tx.commit().await.expect("commit catalog sync");

        let applied = stored_schedule(&pool, name).await;
        assert_eq!(applied.is_active, requested, "catalog result {name}");
        assert_eq!(applied.organization_id, organization_id, "{name}");
        assert_same_fields_except_active(&preserved, &applied);
        assert_eq!(
            preserved_sql,
            PersistedScheduleSqlState {
                is_active: stored,
                ..applied_sql
            },
            "{name}"
        );
    }
    teardown_ephemeral_pool(pool, database).await;
}
