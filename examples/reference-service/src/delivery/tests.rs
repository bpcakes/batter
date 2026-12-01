use super::*;
use serde_json::json;

fn request(key: impl Into<String>, payload: Value) -> SubmitDelivery {
    SubmitDelivery {
        expected_generation: 1,
        idempotency_key: key.into(),
        payload,
    }
}

#[test]
fn validation_rejects_invalid_identity_and_bounds_before_acquisition() {
    assert!(matches!(
        OwnerId::new(Uuid::nil()),
        Err(ValidationError::NilOwner)
    ));
    assert!(matches!(
        request("key", json!({})).validate(Uuid::nil()),
        Err(ValidationError::NilRecord)
    ));
    assert!(matches!(
        request(" key", json!({})).validate(Uuid::now_v7()),
        Err(ValidationError::InvalidIdempotencyKey)
    ));
    assert!(matches!(
        request("x".repeat(IDEMPOTENCY_KEY_MAX_BYTES + 1), json!({})).validate(Uuid::now_v7()),
        Err(ValidationError::IdempotencyKeyTooLarge)
    ));
    assert!(matches!(
        request("key", Value::String("x".repeat(PAYLOAD_MAX_BYTES))).validate(Uuid::now_v7()),
        Err(ValidationError::PayloadTooLarge)
    ));
}

#[test]
fn state_projection_is_closed_over_the_locked_upstream_vocabulary() {
    assert_eq!(
        DeliveryState::from_job_status(JobStatus::Pending),
        DeliveryState::Pending
    );
    assert_eq!(
        DeliveryState::from_job_status(JobStatus::Leased),
        DeliveryState::InFlight
    );
    assert_eq!(
        DeliveryState::from_job_status(JobStatus::Succeeded),
        DeliveryState::Succeeded
    );
    assert_eq!(
        DeliveryState::from_job_status(JobStatus::DeadLettered),
        DeliveryState::DeadLettered
    );
    assert_eq!(
        DeliveryState::from_job_status(JobStatus::Canceled),
        DeliveryState::Cancelled
    );
    assert!(DeliveryState::from_database("NEW_UPSTREAM_STATE").is_err());
}

#[test]
fn provider_effect_projection_matches_the_database_check_vocabulary() {
    let migration = include_str!("../../migrations/202609160001_delivery_effect_outcomes.sql");
    let check = migration
        .split("chk_reference_delivery_effects_state")
        .nth(1)
        .unwrap()
        .split(")),")
        .next()
        .unwrap();
    let database: Vec<_> = check.split('\'').skip(1).step_by(2).collect();
    let projected = [
        ProviderEffectState::AwaitingAttempt,
        ProviderEffectState::RetryableUndispatched,
        ProviderEffectState::ReconcileNeeded,
        ProviderEffectState::Confirmed,
        ProviderEffectState::BusinessDenied,
        ProviderEffectState::ManualResolution,
        ProviderEffectState::Exhausted,
    ]
    .map(ProviderEffectState::database_name);
    assert_eq!(database, projected);
}

#[test]
fn public_provider_outcome_json_preserves_state_and_acceptance_truth() {
    let exhausted = serde_json::to_value(ProviderOutcome {
        state: ProviderEffectState::Exhausted,
        provider_effect_id: Some("provider:retained".to_owned()),
        acceptance_possible: true,
    })
    .unwrap();
    assert_eq!(
        exhausted,
        serde_json::json!({
            "state": "exhausted",
            "provider_effect_id": "provider:retained",
            "acceptance_possible": true,
        })
    );

    let manual = serde_json::to_value(ProviderOutcome {
        state: ProviderEffectState::ManualResolution,
        provider_effect_id: None,
        acceptance_possible: false,
    })
    .unwrap();
    assert_eq!(manual["state"], "manual_resolution");
    assert_ne!(manual["state"], exhausted["state"]);
}

#[test]
fn producer_definition_matches_immutable_enqueue_settings() {
    let spec = delivery_job_spec().unwrap();
    assert_eq!(spec.job_type().as_str(), DELIVERY_JOB_TYPE);
    let settings = spec.settings();
    assert_eq!(settings.version, 1);
    assert_eq!(settings.default_priority, ENQUEUE_PRIORITY);
    assert_eq!(settings.max_attempts, ENQUEUE_MAX_ATTEMPTS);
    assert_eq!(settings.default_timeout_seconds, ENQUEUE_TIMEOUT_SECONDS);
    assert!(settings.is_enabled);
}

#[test]
fn submit_error_formatting_omits_retained_storage_contents() {
    let marker = "storage-detail-marker";
    let error = SubmitError::Storage(StorageError::Sqlx(sqlx::Error::Protocol(marker.into())));
    for rendered in [
        format!("{error:?}"),
        format!("{error:#?}"),
        error.to_string(),
    ] {
        assert!(!rendered.contains(marker), "{rendered}");
    }
    assert_eq!(format!("{error:?}"), "SubmitError::Storage");
    // The native cause stays reachable through the field and source().
    let SubmitError::Storage(StorageError::Sqlx(sqlx::Error::Protocol(retained))) = &error else {
        panic!("the storage cause is retained");
    };
    assert_eq!(retained, marker);
    let source = std::error::Error::source(&error).expect("the native cause is the source");
    assert!(source.to_string().contains(marker));
}
