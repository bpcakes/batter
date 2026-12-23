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
        .as_ref()
        .expect("application_name-only profile uses single-RT inline reset");
    for sql in [inline.discard.as_ref(), inline.keep.as_ref()] {
        assert!(
            sql.contains(r#"E'svc ''a''\\b'"#),
            "inline literal must escape quotes and backslashes for E'...' safety"
        );
    }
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
    let reset_role = with_custom
        .sql()
        .reset_role_sql
        .as_ref()
        .expect("ASCII profile keeps combined reset_role_sql");
    for sql in [
        with_custom.sql().verify_sql.as_str(),
        with_custom.sql().verify_idle_sql.as_ref(),
        reset_role.discard.as_ref(),
        reset_role.keep.as_ref(),
        reset_role.keep_prepared.as_ref(),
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
    let tz_reset_role = with_tz
        .sql()
        .reset_role_sql
        .as_ref()
        .expect("ASCII profile keeps combined reset_role_sql");
    for sql in [
        with_tz.sql().verify_sql.as_str(),
        with_tz.sql().verify_idle_sql.as_ref(),
        tz_reset_role.discard.as_ref(),
        tz_reset_role.keep.as_ref(),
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
        .as_ref()
        .expect("ASCII profile uses single-RT inline reset");
    assert_eq!(
        ascii.sql().verify_idle_sql.as_ref(),
        ascii.sql().verify_sql.as_str(),
        "profiles without extra settings reuse verify_sql on idle acquire"
    );
    for reset in [
        validation::RESET_STATEMENTS_DISCARD,
        validation::RESET_STATEMENTS_KEEP,
    ] {
        assert!(
            !reset.contains("READ WRITE"),
            "reset transactions must stay standby-compatible without explicit READ WRITE"
        );
    }
    let parameterized_sql = include_str!("apply_and_verify.sql");
    for fragment in [
        "session_user::pg_catalog.text AS login",
        "OPERATOR(pg_catalog.=)",
        "OPERATOR(pg_catalog.>=)",
        "OPERATOR(pg_catalog.*) 1000::pg_catalog.numeric)::pg_catalog.int8",
        "pg_catalog.count(*)",
        "pg_catalog.current_setting('server_version_num') AS server_version_num",
        "pg_catalog.current_setting('server_version') AS server_version",
    ] {
        assert!(
            parameterized_sql.contains(fragment)
                && inline.discard.contains(fragment)
                && inline.keep.contains(fragment),
            "qualified SQL fragment missing from parameterized or inline SQL: {fragment}"
        );
    }
}

#[test]
fn plans_are_kept_only_where_postgresql_follows_role_changes() {
    assert!(validation::RESET_STATEMENTS_DISCARD.contains("; DISCARD PLANS; DISCARD TEMP; "));
    assert_eq!(
        validation::RESET_STATEMENTS_DISCARD.replace("DISCARD PLANS; ", ""),
        validation::RESET_STATEMENTS_KEEP
    );
    assert!(!validation::startup_version_keeps_plans(None));
    for version in [180_000, 180_005, 180_100, 180_300, 190_000] {
        assert!(
            !validation::startup_version_keeps_plans(Some(version)),
            "startup version {version} must discard"
        );
    }
    for version in [180_006, 180_010, 190_001, 200_000] {
        assert!(
            validation::startup_version_keeps_plans(Some(version)),
            "startup version {version} should attempt plan retention"
        );
    }
    for (num, text, expected) in [
        ("", "18.7", false),
        ("180000", "18.0", false),
        ("180000", "18.0.6", false),
        ("180003", "18.3.0", false),
        ("180005", "18.5", false),
        ("180006", "18.6", true),
        ("180007", "18.7 (Homebrew)", true),
        ("190000", "19devel", false),
        ("190000", "19beta1", false),
        ("190000", "19rc1", false),
        ("190000", "19.0beta1", false),
        ("190000", "19.0", true),
        ("190000", "19.0 (Debian 19.0-1)", true),
        ("190001", "19.1", true),
        ("200000", "20devel", false),
        ("200000", "20beta1", false),
        ("200000", "20.0beta1", false),
        ("200000", "20.0", true),
        ("200000", "20.0 (Ubuntu 20.0-1)", true),
        ("200001", "20.1", true),
    ] {
        assert_eq!(
            validation::authoritative_version_keeps_plans(num, text),
            expected,
            "authoritative check mismatch for ({num}, {text})"
        );
    }
}

#[test]
fn kept_statements_skip_only_deallocate_and_capture_temp_and_counts() {
    assert_eq!(
        validation::RESET_STATEMENTS_KEEP
            .matches("DEALLOCATE ALL; ")
            .count(),
        1
    );
    assert!(!validation::RESET_STATEMENTS_KEEP_PREPARED.contains("DEALLOCATE ALL"));
    let silent = "SELECT 1 FROM (SELECT pg_catalog.count(*) AS n FROM _u) AS _c \
                  WHERE _c.n OPERATOR(pg_catalog.<) 0; ";
    let with_temp = "SELECT (pg_catalog.pg_my_temp_schema() OPERATOR(pg_catalog.<>) \
                     0::pg_catalog.oid \
                     AND EXISTS (SELECT 1 FROM pg_catalog.pg_depend AS _d \
                     WHERE _d.refclassid OPERATOR(pg_catalog.=) \
                     'pg_catalog.pg_namespace'::pg_catalog.regclass \
                     AND _d.refobjid OPERATOR(pg_catalog.=) pg_catalog.pg_my_temp_schema())) \
                     AS had_temp \
                     FROM (SELECT pg_catalog.count(*) AS n FROM _u) AS _c \
                     WHERE _c.n OPERATOR(pg_catalog.>=) 0; ";
    assert_eq!(
        validation::RESET_STATEMENTS_KEEP
            .replace("DEALLOCATE ALL; ", "")
            .replace(silent, with_temp),
        validation::RESET_STATEMENTS_KEEP_PREPARED
    );
    let temp_pos = validation::RESET_STATEMENTS_KEEP_PREPARED
        .find("pg_my_temp_schema()")
        .expect("temp schema check present");
    let discard_temp_pos = validation::RESET_STATEMENTS_KEEP_PREPARED
        .find("DISCARD TEMP;")
        .expect("DISCARD TEMP present");
    assert!(
        temp_pos < discard_temp_pos,
        "pg_my_temp_schema() must run before DISCARD TEMP"
    );

    let opts = options("app_login");
    let inline = PgSessionProfile::for_connect_options(
        &opts,
        "app_role",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("valid profile");
    let parameterized = inline
        .clone()
        .with_setting("app.tenant", "secret-tenant")
        .expect("valid setting");
    for kept in [
        inline
            .sql()
            .reset_apply_verify_sql
            .as_ref()
            .expect("inline reset")
            .keep_prepared
            .as_ref(),
        parameterized
            .sql()
            .reset_role_sql
            .as_ref()
            .expect("parameterized reset")
            .keep_prepared
            .as_ref(),
    ] {
        assert!(kept.ends_with("FROM pg_catalog.pg_prepared_statements AS s"));
        assert!(kept.contains("pg_catalog.count(*) AS total"));
        assert!(kept.contains("OPERATOR(pg_catalog.~) '^sqlx_s_[0-9]+$'"));
        assert!(kept.contains("s.generic_plans OPERATOR(pg_catalog.>) 0::pg_catalog.int8"));
        assert!(kept.contains("s.custom_plans OPERATOR(pg_catalog.>) 0::pg_catalog.int8"));
        assert!(!kept.contains("secret-tenant"));
    }
}
