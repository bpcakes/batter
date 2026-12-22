use super::*;
use batter_core::RedactedDiagnostic;
use sqlx::postgres::PgConnectOptions;

fn options(username: &str) -> PgConnectOptions {
    PgConnectOptions::new_without_pgpass().username(username)
}

#[test]
fn for_connect_options_snapshots_login_and_records_application_name() {
    let opts = options("app_login");
    let profile = PgSessionProfile::for_connect_options(
        &opts,
        "app_role",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid profile")
    .with_application_name("eval-service 1.0")
    .expect("valid application_name");
    assert_eq!(
        profile.login_role, "app_login",
        "login comes from connect options"
    );
    assert_eq!(
        profile.effective_role, "app_role",
        "effective role preserved"
    );
    assert_eq!(
        profile.settings.get("application_name").map(String::as_str),
        Some("eval-service 1.0"),
        "application_name recorded as a setting"
    );
}

#[test]
fn for_connect_options_rejects_invalid_usernames_with_redacted_error() {
    let overlong = format!("secret-{}", "x".repeat(60));
    for bad in ["", overlong.as_str(), "secret\0login"] {
        let error = PgSessionProfile::for_connect_options(
            &options(bad),
            "app_role",
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )
        .expect_err("invalid connect username must fail closed");
        assert!(
            !format!("{error} {error:?}").contains("secret"),
            "invalid username error disclosed input"
        );
        assert_eq!(
            error.diagnostic_cause().code,
            "sqlx.profile_error",
            "profile error must carry redacted diagnostic code"
        );
    }
}

#[test]
fn application_name_enforces_printable_ascii_63_byte_limit_and_uniqueness() {
    let base = || {
        PgSessionProfile::for_connect_options(
            &options("app_login"),
            "app_role",
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )
        .expect("valid profile")
    };

    for valid in ["", "svc", "a ~!@#", &"a".repeat(63)] {
        let via_helper = base()
            .with_application_name(valid)
            .expect("valid printable ASCII application_name");
        assert_eq!(
            via_helper
                .settings
                .get("application_name")
                .map(String::as_str),
            Some(valid),
            "helper must store exact application_name"
        );
        let via_setting = base()
            .with_setting("APPLICATION_NAME", valid)
            .expect("with_setting must accept same valid application_name");
        assert_eq!(
            via_setting
                .settings
                .get("application_name")
                .map(String::as_str),
            Some(valid),
            "with_setting must normalize key case"
        );
    }

    let overlong = format!("secret-{}", "x".repeat(57));
    for invalid in [
        overlong.as_str(),
        "secret\0svc",
        "secret\tsvc",
        "secret\nsvc",
        "secret\rsvc",
        "secret\x1fsvc",
        "secret\x7fsvc",
        "secret-café",
    ] {
        for error in [
            base()
                .with_application_name(invalid)
                .expect_err("invalid application_name must fail via helper"),
            base()
                .with_setting("application_name", invalid)
                .expect_err("invalid application_name must fail via with_setting"),
            base()
                .with_setting("APPLICATION_NAME", invalid)
                .expect_err("invalid application_name must fail via uppercase key"),
        ] {
            assert!(
                !format!("{error} {error:?}").contains("secret"),
                "application_name rejection disclosed input"
            );
            assert_eq!(
                error.diagnostic_cause().code,
                "sqlx.profile_error",
                "application_name rejection must carry redacted diagnostic code"
            );
        }
    }

    let duplicate = base()
        .with_application_name("first")
        .expect("first application_name")
        .with_application_name("second")
        .expect_err("duplicate with_application_name must fail");
    assert_eq!(duplicate.diagnostic_cause().code, "sqlx.profile_error");

    let cross_case = base()
        .with_setting("APPLICATION_NAME", "first")
        .expect("initial uppercase application_name")
        .with_application_name("second")
        .expect_err("case-variant collision must fail");
    assert_eq!(cross_case.diagnostic_cause().code, "sqlx.profile_error");
}

#[test]
fn sensitive_setting_values_never_appear_in_inline_profile_sql() {
    let opts = options("app_login");
    let app_only = PgSessionProfile::for_connect_options(
        &opts,
        "app_role",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid profile")
    .with_application_name(r#"svc 'a'\b"#)
    .expect("valid application_name");
    let inline = app_only
        .sql()
        .reset_apply_verify_sql
        .as_deref()
        .expect("application_name-only profile uses single-RT inline reset");
    assert!(
        inline.contains(r#"E'svc ''a''\\b'"#),
        "inline literal must escape quotes and backslashes for E'...' safety"
    );
    assert!(
        app_only
            .sql()
            .verify_idle_sql
            .contains("revalidated AS MATERIALIZED"),
        "declared built-in settings revalidate via set_config without extra function grants"
    );
    assert!(
        !app_only
            .sql()
            .verify_idle_sql
            .contains("has_function_privilege"),
        "idle verification must not require EXECUTE on has_function_privilege"
    );

    let with_custom = app_only
        .clone()
        .with_setting("app.tenant", "secret-tenant-token")
        .expect("valid custom setting");
    assert!(
        with_custom.sql().reset_apply_verify_sql.is_none(),
        "custom settings must keep values in bound parameters"
    );
    for sql in [
        with_custom.sql().verify_sql.as_str(),
        with_custom.sql().verify_idle_sql.as_str(),
        with_custom
            .sql()
            .reset_role_sql
            .as_deref()
            .expect("ASCII profile keeps combined reset_role_sql"),
    ] {
        assert!(
            !sql.contains("secret-tenant-token"),
            "custom setting value leaked into raw SQL"
        );
    }
    assert!(
        with_custom
            .sql()
            .verify_idle_sql
            .contains("revalidated AS MATERIALIZED"),
        "custom dotted settings must revalidate on idle acquire"
    );

    let with_tz = app_only
        .clone()
        .with_setting("timezone", "Secret/Timezone-Marker")
        .expect("valid timezone");
    assert!(
        with_tz.sql().reset_apply_verify_sql.is_none(),
        "timezone must keep values in bound parameters"
    );
    for sql in [
        with_tz.sql().verify_sql.as_str(),
        with_tz.sql().verify_idle_sql.as_str(),
        with_tz
            .sql()
            .reset_role_sql
            .as_deref()
            .expect("ASCII profile keeps combined reset_role_sql"),
    ] {
        assert!(
            !sql.contains("Secret/Timezone-Marker"),
            "timezone value leaked into raw SQL"
        );
    }
}

#[test]
fn non_ascii_profiles_split_reset_and_keep_qualified_sql() {
    let opts = options("app_login");
    let non_ascii = PgSessionProfile::for_connect_options(
        &opts,
        "rôle_é",
        vec!["schéma_é".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid non-ASCII profile");
    assert!(
        non_ascii.sql().reset_role_sql.is_none()
            && non_ascii.sql().reset_apply_verify_sql.is_none(),
        "non-ASCII identifiers must split pure-ASCII reset before transmitting UTF-8"
    );

    let ascii = PgSessionProfile::for_connect_options(
        &opts,
        "app_role",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid profile");
    let inline = ascii
        .sql()
        .reset_apply_verify_sql
        .as_deref()
        .expect("ASCII profile uses single-RT inline reset");
    assert_eq!(
        ascii.sql().verify_idle_sql,
        ascii.sql().verify_sql,
        "profiles without extra settings reuse verify_sql on idle acquire"
    );
    assert!(
        !validation::reset_statements(None).contains("READ WRITE"),
        "reset transactions must stay standby-compatible without explicit READ WRITE"
    );
    let parameterized_sql = include_str!("apply_and_verify.sql");
    for fragment in [
        "session_user::pg_catalog.text AS login",
        "OPERATOR(pg_catalog.=)",
        "OPERATOR(pg_catalog.>=)",
        "OPERATOR(pg_catalog.*) 1000::pg_catalog.numeric)::pg_catalog.int8",
        "pg_catalog.count(*)",
    ] {
        assert!(
            parameterized_sql.contains(fragment) && inline.contains(fragment),
            "qualified SQL fragment missing from parameterized or inline SQL: {fragment}"
        );
    }
}

#[test]
fn plans_are_kept_only_where_postgresql_follows_role_changes() {
    let discarding = validation::reset_statements(None);
    assert!(discarding.contains("; DISCARD PLANS; DISCARD TEMP; "));
    for version in [180_000, 180_005, 180_100, 180_300, 190_000] {
        assert_eq!(validation::reset_statements(Some(version)), discarding);
    }
    let keeping = discarding.replace("DISCARD PLANS; ", "");
    for version in [180_006, 180_010, 190_001, 200_000] {
        assert_eq!(validation::reset_statements(Some(version)), keeping);
    }
}

#[test]
fn kept_statements_skip_only_deallocate_and_need_the_same_servers() {
    for version in [None, Some(180_005), Some(180_300), Some(190_000)] {
        assert_eq!(validation::reset_keeping_statements(version), None);
    }
    for version in [180_006, 190_001] {
        let clearing = validation::reset_statements(Some(version));
        assert_eq!(clearing.matches("DEALLOCATE ALL; ").count(), 1);
        assert_eq!(
            validation::reset_keeping_statements(Some(version)),
            Some(clearing.replace("DEALLOCATE ALL; ", "").as_str())
        );
    }
}
