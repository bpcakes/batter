//! Exercise the offline index and the consumer-owned setup boundary.
#![cfg(unix)]

#[path = "schema/git.rs"]
mod git_revision;
#[path = "schema/live.rs"]
mod live;

use batter_migrations::{Catalog, Direction};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tempfile::{TempDir, tempdir};

fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_batter"))
        .current_dir(dir)
        .env("DATABASE_URL", "unused")
        .env("PGHOST", "unused")
        .arg("schema")
        .args(args)
        .output()
        .expect("run batter schema");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("UTF-8 response"))
    } else {
        Err(String::from_utf8(output.stderr).expect("UTF-8 error"))
    }
}

fn write(path: &Path, contents: &Value) {
    fs::write(path, contents.to_string()).expect("write fixture");
}

fn fixture() -> TempDir {
    let temp = tempdir().expect("create project");
    let root = temp.path();
    let dir = root.join("migrations");
    fs::create_dir(&dir).expect("create bundle");
    fs::write(dir.join("1_init.sql"), "SELECT 1;").expect("write SQL");
    Catalog::init(&dir).expect("initialize");
    let catalog = Catalog::load(&dir).expect("open catalog");
    let checksum = catalog.get(1, Direction::Up).expect("version 1").checksum();
    fs::write(root.join("Cargo.lock"), "pin").expect("pin dependencies");
    fs::write(root.join("runner.rs"), "runner").expect("runner");
    fs::create_dir(root.join("objects")).expect("managed source");
    fs::write(root.join("objects/f(int8).sql"), "function").expect("routine");
    fs::write(root.join("objects/t.audit.sql"), "trigger").expect("trigger");
    write(
        &root.join("batter.json"),
        &json!({"schema":{
            "project":"tea","postgres_major":18,"setup":"setup.sh","setup_revision":"v1",
            "inputs":["runner.rs"],"dependencies":["Cargo.lock"],
            "ledgers":{
                "public._sqlx_migrations":{"catalogs":["migrations"]},
                "jobs.migrations":{"catalogs":[],"includes_dependencies":true}
            },
            "managed":{"public":{"routines":"objects","triggers":["objects"]}}
        }}),
    );
    fs::write(
        root.join("setup.sh"),
        "#!/bin/sh\nset -e\ntest -z \"$DATABASE_URL$PGHOST\"\ntest \"$SQLX_OFFLINE\" = \"true\"\ncat > query.sql\ncat pg.json\n",
    )
    .expect("adapter");
    fs::set_permissions(root.join("setup.sh"), fs::Permissions::from_mode(0o755))
        .expect("make executable");
    let column = |name: &str| json!({"name":name,"type":"bigint","not_null":true});
    let table = json!({
        "schema":"public","name":"t","kind":"table","rls":"forced","columns":[
            {"name":"id","type":"bigint","not_null":true,"identity":"BY DEFAULT"},
            {"name":"n","type":"integer","not_null":true,"expression":"1"},
            {"name":"v","type":"integer","not_null":false,"expression":"n + 1","generated":"STORED"},
            column("other")
        ],"primary_key":"PRIMARY KEY (id)","constraints":["CHECK (n > 0)"],
        "references":["incoming other","outgoing target"],"indexes":["CREATE INDEX ix"],
        "triggers":[{"name":"audit","definition":"CREATE TRIGGER audit","enabled":"D"}],
        "policies":["POLICY staff"],"definition":null
    });
    let mut view = table.clone();
    view["name"] = "v".into();
    view["kind"] = "view".into();
    view["rls"] = "off".into();
    view["primary_key"] = Value::Null;
    view["definition"] = "SELECT n FROM public.t".into();
    write(
        &root.join("pg.json"),
        &json!({
            "postgres_major":18,
            "ledgers":{
                "public._sqlx_migrations":[{"version":1,"checksum":checksum,"success":true}],
                "jobs.migrations":[{"version":1,"checksum":"a".repeat(96),"success":true}]
            },
            "tables":{"public.t":table,"public.v":view},
            "routines":{
                "public.f(bigint)":{
                    "schema":"public","name":"f","args":["int8"],
                    "identity":"public.f(int8)","definition":"CREATE FUNCTION f"
                }
            }
        }),
    );
    temp
}

#[test]
fn projects_only_the_requested_data_and_never_implicitly_runs_setup() {
    let temp = fixture();
    let root = temp.path();
    assert!(
        run(root, &["table", "public.t"])
            .unwrap_err()
            .contains("refresh"),
        "guide first use"
    );
    assert!(!root.join("query.sql").exists(), "lookup cannot run setup");
    run(root, &["refresh"]).unwrap();
    let query = fs::read_to_string(root.join("query.sql")).unwrap();
    assert!(
        query.contains("READ ONLY")
            && query.contains("search_path = pg_catalog, pg_temp")
            && query.contains("quote_all_identifiers = off")
            && query.contains("row_security = off")
            && query.contains("json_object_agg(name, rows ORDER BY name) FROM ledgers")
            && query.contains("FROM ONLY \"jobs\".\"migrations\""),
        "read declared ledgers via CTE aggregation with pinned settings"
    );
    fs::remove_file(root.join("pg.json")).unwrap();
    assert_table_projections(root);
    assert_routine_view_and_search(root);
}

fn ok(dir: &Path, args: &[&str]) -> String {
    run(dir, args).unwrap_or_else(|error| panic!("batter schema {args:?} failed: {error}"))
}

fn assert_table_projections(root: &Path) {
    let text = ok(root, &["table", "public.t"]);
    assert!(text.starts_with("tea@worktree-"), "source label");
    assert_eq!(
        text.split_once(" public.t").expect("table header").1,
        " • RLS forced\nid bigint NOT NULL GENERATED BY DEFAULT AS IDENTITY\nn integer NOT NULL DEFAULT 1\nv integer GENERATED ALWAYS AS (n + 1) STORED\nother bigint NOT NULL\nPRIMARY KEY (id)\n",
        "default output omits unrequested details"
    );
    let view_table = ok(root, &["table", "public.v"]);
    assert!(
        view_table.contains("public.v • view\n") && !view_table.contains("RLS"),
        "table lookup on view shows kind without RLS"
    );
    let details = ok(
        root,
        &[
            "table",
            "public.t",
            "--constraints",
            "--indexes",
            "--references",
            "--triggers",
            "--policies",
        ],
    );
    for token in [
        "CHECK",
        "incoming",
        "outgoing",
        "CREATE INDEX",
        "audit [DISABLED]",
        "objects/t.audit.sql",
        "POLICY",
    ] {
        assert!(details.contains(token), "missing {token}");
    }
    let json: Value =
        serde_json::from_str(&ok(root, &["table", "public.t", "--triggers", "--json"]))
            .expect("table JSON");
    assert_eq!(
        json["triggers"][0]["path"], "objects/t.audit.sql",
        "managed path"
    );
    assert!(
        json.get("indexes").is_none(),
        "JSON also respects projection"
    );
}

fn assert_routine_view_and_search(root: &Path) {
    for signature in ["public.f(int8)", "public.f(bigint)", "public.f( bigint )"] {
        let body = ok(root, &["routine", signature]);
        assert!(
            body.contains("objects/f(int8).sql\nCREATE FUNCTION f"),
            "resolve exact signature {signature}"
        );
    }
    assert!(
        run(root, &["routine", "public.f"]).is_err(),
        "never guess overloads"
    );
    let view_text = ok(root, &["view", "public.v"]);
    assert!(
        view_text.contains("public.v • view\nSELECT n"),
        "view SQL includes kind"
    );
    let view_json: Value =
        serde_json::from_str(&ok(root, &["view", "public.v", "--json"])).expect("view JSON");
    assert_eq!(view_json["kind"], "view", "view JSON includes kind");
    assert!(
        run(root, &["view", "public.t"]).is_err(),
        "reject table on view command"
    );
    assert_eq!(
        ok(root, &["search", "public", "--limit", "1"]),
        "table public.t\n... (2 more; shown 1)\n",
        "bounded search reports kind and truncation"
    );
    assert_eq!(
        ok(root, &["search", "int8", "--limit", "5"]),
        "routine public.f(bigint)\n",
        "search matches routine catalog identity"
    );
    let search_json: Value =
        serde_json::from_str(&ok(root, &["search", "int8", "--json"])).expect("search JSON");
    assert_eq!(search_json["kind"], "routine", "search JSON kind");
    assert_eq!(
        search_json["identity"], "public.f(int8)",
        "search JSON identity"
    );
}

#[test]
fn dirty_inputs_and_incomplete_replays_cannot_replace_the_last_good_index() {
    let temp = fixture();
    let root = temp.path();
    run(root, &["refresh"]).unwrap();
    for file in [
        "Cargo.lock",
        "runner.rs",
        "objects/f(int8).sql",
        "migrations/1_init.sql",
        "setup.sh",
    ] {
        let path = root.join(file);
        let before = fs::read(&path).unwrap();
        fs::write(&path, "edited").unwrap();
        assert!(
            run(root, &["status"]).unwrap_err().contains("stale"),
            "reject {file}"
        );
        fs::write(path, before).unwrap();
    }
    let response = root.join("pg.json");
    let original: Value = serde_json::from_slice(&fs::read(&response).unwrap()).unwrap();
    for (pointer, value) in [
        ("/postgres_major", json!(17)),
        (
            "/ledgers/public._sqlx_migrations/0/checksum",
            json!("b".repeat(96)),
        ),
        (
            "/ledgers/public._sqlx_migrations/0/checksum",
            json!("A".repeat(96)),
        ),
        ("/ledgers/public._sqlx_migrations/0/success", json!(false)),
        ("/ledgers/public._sqlx_migrations", json!([])),
        ("/ledgers/jobs.migrations", json!([])),
        ("/tables/public.t/definition", json!("SELECT 1")),
        ("/tables/public.v/definition", Value::Null),
    ] {
        let mut bad = original.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        write(&response, &bad);
        assert!(run(root, &["refresh"]).is_err(), "reject {pointer}");
        run(root, &["status"]).unwrap();
    }
    write(&response, &original);
    fs::write(
        root.join("setup.sh"),
        "#!/bin/sh\ncat pg.json\necho changed > Cargo.lock\n",
    )
    .unwrap();
    assert!(
        run(root, &["refresh"])
            .unwrap_err()
            .contains("changed during refresh"),
        "reject races"
    );
}
