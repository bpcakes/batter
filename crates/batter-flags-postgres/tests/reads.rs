//! Operator reads and store validation on PostgreSQL 18.
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "independent database read assertions"
)]
#[path = "support/fixture.rs"]
mod fixture;
use batter_flags_core::Version;
use batter_flags_postgres::*;
use fixture::*;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn every_read_and_write_refuses_an_unmigrated_store_as_revision_zero() {
    let f = Fixture::new().await;
    let behind = |operation: &str, error: StoreError| {
        assert_eq!(error.class(), ErrorClass::SchemaRevision, "{operation}");
        assert_eq!(error.installed_schema_revision(), Some(0), "{operation}");
    };
    behind(
        "preflight",
        f.store.preflight(deadline()).await.unwrap_err(),
    );
    behind("keys", f.store.keys(deadline()).await.unwrap_err());
    behind(
        "key",
        f.store
            .key(&key("fast_path"), deadline())
            .await
            .unwrap_err(),
    );
    behind(
        "history",
        f.store
            .history(None, Version::new(0), deadline())
            .await
            .unwrap_err(),
    );
    behind(
        "history past the bigint range",
        f.store
            .history(None, Version::new(u64::MAX), deadline())
            .await
            .unwrap_err(),
    );
    behind("fleet", f.store.fleet(deadline()).await.unwrap_err());
    behind(
        "write",
        f.store
            .write(set("fast_path", "on", None), deadline())
            .await
            .unwrap_err(),
    );
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn an_unknown_key_lists_no_kind_or_value_type() {
    let f = Fixture::migrated().await;
    let listing = f.store.key(&key("nowhere"), deadline()).await.unwrap();
    assert_eq!((listing.kind, listing.value_type), (None, None));
    assert_eq!(listing.stored, Stored::Absent);
    assert_eq!(listing.declaration, Declaration::Undeclared);
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn future_row_images_preserve_the_listing_and_both_sides_of_the_audit() {
    let f = Fixture::migrated().await;
    sqlx::raw_sql(
        "SELECT set_config('batter_flags.actor','fixture',true),
                set_config('batter_flags.reason','future format',true),
                set_config('batter_flags.guard','unconditional',true);
         UPDATE flags.flag_control SET version = 1;
         INSERT INTO flags.flag_state(name,kind,value_type,state,created_version,updated_version)
         VALUES ('future','mode','toggle',jsonb_build_object('encoding',2,'payload',
                 (repeat('[',150) || '0' || repeat(']',150))::jsonb),1,1)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let raw: String = sqlx::query_scalar("SELECT state::text FROM flags.flag_state")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(serde_json::from_str::<serde_json::Value>(&raw).is_err());
    let listing = f.store.key(&key("future"), deadline()).await.unwrap();
    let Stored::Active(state) = &listing.stored else {
        panic!("expected an active state");
    };
    assert_eq!(state.value().as_str(), Some(raw.as_str()));
    assert!(!format!("{listing:?}").contains("payload"));
    assert!(matches!(
        f.store
            .write(set("future", "on", None), deadline())
            .await
            .unwrap(),
        WriteOutcome::Refused(Refusal::UnknownRowEncoding)
    ));

    sqlx::raw_sql(
        r#"SELECT set_config('batter_flags.actor','fixture',true),
                  set_config('batter_flags.reason','restore',true),
                  set_config('batter_flags.guard','unconditional',true);
           UPDATE flags.flag_control SET version = 2;
           UPDATE flags.flag_state SET state = '{"encoding":1,"variant":"off"}', updated_version = 2"#,
    ).execute(&f.pool).await.unwrap();
    let image: String =
        sqlx::query_scalar("SELECT after_state::text FROM flags.flag_audit WHERE version = 1")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let page = f
        .store
        .history(None, Version::new(0), deadline())
        .await
        .unwrap();
    assert_eq!(page.next, Continuation::Complete);
    let recent = f
        .store
        .recent_history(&key("future"), deadline())
        .await
        .unwrap();
    for entries in [page.entries, recent.entries] {
        assert_eq!(entries.len(), 2);
        assert_eq!(listing.revision, RevisionGuard::At(entries[0].write_id));
        assert!(entries[0].before.is_none());
        assert_eq!(entries[0].after.value().as_str(), Some(image.as_str()));
        assert_eq!(entries[1].before.as_ref(), Some(&entries[0].after));
        assert_eq!(entries[1].after.value()["state"]["variant"], "off");
    }
    f.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_history_longer_than_a_page_says_where_to_continue() {
    let f = Fixture::migrated().await;
    f.seed("busy_flag", "mode", "toggle", "stopped").await;
    let writes = HISTORY_PAGE + 1;
    for write in 0..writes {
        let variant = if write % 2 == 0 { "on" } else { "off" };
        let outcome = f
            .store
            .write(set("busy_flag", variant, None), deadline())
            .await
            .unwrap();
        assert!(
            matches!(outcome, WriteOutcome::WrittenUndeclared { .. }),
            "{outcome:?}"
        );
    }
    let busy = key("busy_flag");
    let first = f
        .store
        .history(Some(&busy), Version::new(0), deadline())
        .await
        .unwrap();
    assert_eq!(first.entries.len(), HISTORY_PAGE);
    let last = first.entries.last().unwrap().write_id.version();
    assert_eq!(first.next, Continuation::After(last));
    assert!(
        first
            .entries
            .windows(2)
            .all(|pair| pair[0].recorded_at <= pair[1].recorded_at)
    );
    let second = f
        .store
        .history(Some(&busy), last, deadline())
        .await
        .unwrap();
    assert_eq!(second.entries.len(), 1);
    assert_eq!(second.next, Continuation::Complete);
    assert_eq!(
        second.entries[0].write_id.version(),
        Version::new(writes as u64)
    );

    let exact = f
        .store
        .history(Some(&busy), Version::new(1), deadline())
        .await
        .unwrap();
    assert_eq!(exact.entries.len(), HISTORY_PAGE);
    assert_eq!(exact.next, Continuation::Complete);

    let recent = f.store.recent_history(&busy, deadline()).await.unwrap();
    assert_eq!(recent.entries.len(), HISTORY_PAGE);
    assert_eq!(recent.entries[0].write_id.version(), Version::new(2));
    assert_eq!(
        recent.entries.last().unwrap().write_id.version(),
        Version::new(writes as u64)
    );
    assert_eq!(recent.earlier, Earlier::Retained);
    f.seed("quiet_flag", "mode", "toggle", "stopped").await;
    assert!(matches!(
        f.store
            .write(set("quiet_flag", "on", None), deadline())
            .await
            .unwrap(),
        WriteOutcome::WrittenUndeclared { .. }
    ));
    let single = f
        .store
        .recent_history(&key("quiet_flag"), deadline())
        .await
        .unwrap();
    assert_eq!(single.entries.len(), 1);
    assert_eq!(single.earlier, Earlier::None);

    let indexdef: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = 'flags' AND indexname = 'flag_audit_by_flag'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        indexdef,
        "CREATE INDEX flag_audit_by_flag ON flags.flag_audit USING btree (flag_name, version)"
    );
    sqlx::query("ANALYZE flags.flag_audit")
        .execute(&f.pool)
        .await
        .unwrap();
    for keyed in [
        "EXPLAIN SELECT version FROM flags.flag_audit WHERE flag_name = 'quiet_flag' AND version > 0 ORDER BY version LIMIT 1001",
        "EXPLAIN SELECT version FROM flags.flag_audit WHERE flag_name = 'quiet_flag' ORDER BY version DESC LIMIT 1001",
    ] {
        let plan: Vec<String> = sqlx::query_scalar(keyed).fetch_all(&f.pool).await.unwrap();
        assert!(
            plan.iter().any(|line| line.contains("flag_audit_by_flag")),
            "{plan:?}"
        );
    }
    f.close().await;
}
