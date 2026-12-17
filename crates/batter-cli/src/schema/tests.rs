mod bounds;
mod validation;

use super::{Action, Arguments, Details};
use batter_migrations::{Catalog, Direction};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn write_json(path: &Path, value: &Value) {
    fs::write(path, value.to_string()).unwrap();
}

fn minimal_project() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let migrations = root.join("migrations");
    fs::create_dir(&migrations).unwrap();
    fs::write(migrations.join("1_init.sql"), "SELECT 1;").unwrap();
    Catalog::init(&migrations).unwrap();
    let catalog = Catalog::load(&migrations).unwrap();
    let checksum = catalog.get(1, Direction::Up).unwrap().checksum();
    fs::write(root.join("Cargo.lock"), "lock").unwrap();
    fs::write(root.join("runner.rs"), "runner").unwrap();
    fs::create_dir(root.join("objects")).unwrap();
    fs::write(root.join("objects/order.audit.sql"), "trigger").unwrap();
    fs::write(root.join("objects/f(int8).sql"), "routine").unwrap();
    write_json(
        &root.join("batter.json"),
        &json!({
            "schema": {
                "project": "tea",
                "postgres_major": 18,
                "setup": "setup.sh",
                "setup_revision": "v1",
                "inputs": ["runner.rs"],
                "dependencies": ["Cargo.lock"],
                "ledgers": {
                    "public._sqlx_migrations": { "catalogs": ["migrations"] }
                },
                "managed": {
                    "user": { "routines": "objects", "triggers": ["objects"] }
                }
            }
        }),
    );
    write_json(
        &root.join("pg.json"),
        &json!({
            "postgres_major": 18,
            "ledgers": {
                "public._sqlx_migrations": [
                    { "version": 1, "checksum": checksum, "success": true }
                ]
            },
            "tables": {
                "\"user\".\"order\"": {
                    "schema": "user",
                    "name": "order",
                    "kind": "table",
                    "rls": "enabled",
                    "columns": [
                        { "name": "id", "type": "bigint", "not_null": true }
                    ],
                    "primary_key": "PRIMARY KEY (id)",
                    "constraints": [],
                    "references": [],
                    "indexes": [],
                    "triggers": [
                        { "name": "audit", "definition": "CREATE TRIGGER audit", "enabled": "O" }
                    ],
                    "policies": [],
                    "definition": null
                },
                "public.v": {
                    "schema": "public",
                    "name": "v",
                    "kind": "view",
                    "rls": "off",
                    "columns": [
                        { "name": "id", "type": "bigint", "not_null": false }
                    ],
                    "primary_key": null,
                    "constraints": [],
                    "references": [],
                    "indexes": [],
                    "triggers": [],
                    "policies": [],
                    "definition": "SELECT 1 AS id;"
                }
            },
            "routines": {
                "\"user\".f(bigint)": {
                    "schema": "user",
                    "name": "f",
                    "args": ["int8"],
                    "identity": "\"user\".f(int8)",
                    "definition": "CREATE FUNCTION \"user\".f(bigint) RETURNS bigint AS $$SELECT $1$$ LANGUAGE sql"
                }
            }
        }),
    );
    fs::write(root.join("setup.sh"), "#!/bin/sh\n/bin/cat pg.json\n").unwrap();
    #[cfg(unix)]
    fs::set_permissions(root.join("setup.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    temp
}

#[cfg(unix)]
#[test]
fn output_commands_flush_and_reserved_identifiers_link_managed_sources() {
    let temp = minimal_project();
    let root = temp.path();
    let mut out = Vec::new();
    Arguments {
        dir: root.to_path_buf(),
        json: false,
        action: Action::Refresh,
    }
    .execute(std::iter::empty::<(OsString, OsString)>(), &mut out)
    .unwrap();

    let mut table_out = Vec::new();
    Arguments {
        dir: root.to_path_buf(),
        json: false,
        action: Action::Table {
            names: vec!["\"user\".\"order\"".into()],
            details: Details {
                triggers: true,
                ..Details::default()
            },
        },
    }
    .execute(std::iter::empty::<(OsString, OsString)>(), &mut table_out)
    .unwrap();
    let rendered = String::from_utf8(table_out).unwrap();
    assert!(
        rendered.contains("objects/order.audit.sql"),
        "resolve trigger source on reserved-keyword schema and table: {rendered}"
    );

    let mut routine_out = Vec::new();
    Arguments {
        dir: root.to_path_buf(),
        json: false,
        action: Action::Routine {
            signature: "user.f(int8)".into(),
        },
    }
    .execute(std::iter::empty::<(OsString, OsString)>(), &mut routine_out)
    .unwrap();
    let rendered = String::from_utf8(routine_out).unwrap();
    assert!(
        rendered.contains("objects/f(int8).sql"),
        "resolve routine source on reserved-keyword schema: {rendered}"
    );

    let mut partial = Vec::new();
    let error = Arguments {
        dir: root.to_path_buf(),
        json: false,
        action: Action::Table {
            names: vec!["\"user\".\"order\"".into(), "public.missing".into()],
            details: Details::default(),
        },
    }
    .execute(std::iter::empty::<(OsString, OsString)>(), &mut partial)
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unknown relation public.missing"),
        "report missing second relation"
    );
    assert!(
        partial.is_empty(),
        "emit no partial stdout when a later table name is unknown"
    );

    for action in [
        Action::Status,
        Action::Table {
            names: vec!["\"user\".\"order\"".into()],
            details: Details::default(),
        },
        Action::Routine {
            signature: "\"user\".f(bigint)".into(),
        },
        Action::View {
            name: "public.v".into(),
        },
        Action::Search {
            text: "user".into(),
            limit: 10,
        },
    ] {
        let mut destination = [];
        let writer = io::BufWriter::new(&mut destination[..]);
        let error = Arguments {
            dir: root.to_path_buf(),
            json: false,
            action,
        }
        .execute(std::iter::empty::<(OsString, OsString)>(), writer)
        .expect_err("flush to full destination");
        assert_eq!(
            error.downcast_ref::<io::Error>().expect("io error").kind(),
            io::ErrorKind::WriteZero,
            "report failed final flush"
        );
    }
}

#[cfg(unix)]
#[test]
fn refresh_with_empty_env_is_fail_closed_and_sets_sqlx_offline() {
    let temp = minimal_project();
    let root = temp.path();
    fs::write(
        root.join("setup.sh"),
        "#!/bin/sh\nset -e\ntest \"$SQLX_OFFLINE\" = \"true\"\ntest -z \"${HOME:-}${USER:-}${DATABASE_URL:-}${APP_DATABASE_URL:-}${PGHOST:-}${PGPASSWORD:-}\"\n/bin/cat pg.json\n",
    )
    .unwrap();
    fs::set_permissions(root.join("setup.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    Arguments {
        dir: PathBuf::from(root),
        json: false,
        action: Action::Refresh,
    }
    .execute(std::iter::empty::<(OsString, OsString)>(), &mut Vec::new())
    .unwrap();

    fs::write(
        root.join("setup.sh"),
        "#!/bin/sh\nset -e\ntest \"$SAFE_VAR\" = \"kept\"\ntest \"$SQLX_OFFLINE\" = \"true\"\ntest -z \"${DATABASE_URL:-}${APP_DATABASE_URL:-}${PGPASSWORD:-}\"\n/bin/cat pg.json\n",
    )
    .unwrap();
    let env = [
        ("SAFE_VAR", "kept"),
        ("SQLX_OFFLINE", "false"),
        ("DATABASE_URL", "secret"),
        ("APP_DATABASE_URL", "secret"),
        ("PGPASSWORD", "secret"),
    ]
    .into_iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    Arguments {
        dir: PathBuf::from(root),
        json: false,
        action: Action::Refresh,
    }
    .execute(env, &mut Vec::new())
    .unwrap();
}
