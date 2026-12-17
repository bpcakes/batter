use super::{fixture, ok, run, write};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[test]
#[ignore = "requires Docker with the postgres:18 image"]
fn postgres_catalog_includes_derived_objects_partitions_reserved_names_and_excludes_extensions() {
    let dir = fixture();
    let root = dir.path();
    let config_file = root.join("batter.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_file).unwrap()).unwrap();
    config["schema"]["ledgers"]
        .as_object_mut()
        .unwrap()
        .remove("jobs.migrations");
    config["schema"]["managed"]["user"] = json!({
        "routines": "objects",
        "triggers": ["objects"]
    });
    write(&config_file, &config);
    fs::write(root.join("objects/order.check_order.sql"), "trigger").unwrap();
    fs::write(root.join("objects/tag_ids(_uuid).sql"), "routine").unwrap();
    fs::remove_file(root.join("migrations/1_init.sql")).unwrap();
    fs::write(
        root.join("migrations/1_parent.sql"),
        "CREATE TABLE parent(id integer PRIMARY KEY);",
    )
    .unwrap();
    fs::write(
        root.join("setup.sh"),
        include_str!("../fixtures/postgres.sh"),
    )
    .unwrap();
    run(root, &["refresh"]).unwrap();
    assert_relations_and_views(root);
    assert_partition_fks_and_not_valid_not_null(root);
    assert_routines_and_extensions(root);
    assert_lists_use_c_collation(root);
}

#[test]
#[ignore = "requires Docker with the postgres:18 image"]
fn postgres_catalog_supports_more_than_fifty_ledgers() {
    let dir = fixture();
    let root = dir.path();
    let config_file = root.join("batter.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_file).unwrap()).unwrap();
    let ledgers = config["schema"]["ledgers"].as_object_mut().unwrap();
    ledgers.clear();
    let mut sql_lines = Vec::new();
    for i in 0..51 {
        let table = format!("ledger_{i}");
        ledgers.insert(
            format!("public.{table}"),
            json!({ "catalogs": [], "includes_dependencies": true }),
        );
        sql_lines.push(format!(
            "CREATE TABLE public.{table}(version bigint, checksum bytea, success boolean); INSERT INTO public.{table} VALUES (1, sha384('x'::bytea), true);"
        ));
    }
    write(&config_file, &config);
    let script = format!(
        "#!/usr/bin/env bash\nset -euo pipefail\ncontainer=$(docker run --pull=never --rm --detach --network none -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18)\ntrap 'docker rm --force --volumes \"$container\" >/dev/null' EXIT\ndeadline=$((SECONDS + 120))\nuntil docker exec \"$container\" pg_isready -qh 127.0.0.1 -U postgres; do ((SECONDS < deadline)) || {{ printf 'PostgreSQL container did not become ready\\n' >&2; exit 1; }}; sleep 0.2; done\npsql=(docker exec -i \"$container\" psql -XAtq -v ON_ERROR_STOP=1 -U postgres)\n\"${{psql[@]}}\" <<'SQL'\n{}\nSQL\n\"${{psql[@]}}\"\n",
        sql_lines.join("\n")
    );
    fs::write(root.join("setup.sh"), script).unwrap();
    fs::set_permissions(root.join("setup.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let summary = ok(root, &["refresh"]);
    assert!(
        summary.contains("51 ledgers"),
        "capture 51 ledgers past PostgreSQL 100-arg limit: {summary}"
    );
}

#[test]
#[ignore = "requires Docker with the postgres:18 image"]
fn postgres_catalog_rejects_rls_filtered_ledger() {
    let dir = fixture();
    let root = dir.path();
    let config_file = root.join("batter.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_file).unwrap()).unwrap();
    config["schema"]["ledgers"]
        .as_object_mut()
        .unwrap()
        .remove("jobs.migrations");
    write(&config_file, &config);
    let script = concat!(
        "#!/usr/bin/env bash\n",
        "set -euo pipefail\n",
        "container=$(docker run --pull=never --rm --detach --network none -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18)\n",
        "trap 'docker rm --force --volumes \"$container\" >/dev/null' EXIT\n",
        "deadline=$((SECONDS + 120))\n",
        "until docker exec \"$container\" pg_isready -qh 127.0.0.1 -U postgres; do ((SECONDS < deadline)) || { printf 'PostgreSQL container did not become ready\\n' >&2; exit 1; }; sleep 0.2; done\n",
        "docker exec -i \"$container\" psql -XAtq -v ON_ERROR_STOP=1 -U postgres <<'SQL'\n",
        "CREATE TABLE public._sqlx_migrations(version bigint, checksum bytea, success boolean);\n",
        "INSERT INTO public._sqlx_migrations VALUES\n",
        "    (1, sha384(convert_to('SELECT 1;', 'UTF8')), true),\n",
        "    (2, sha384(convert_to('SELECT 2;', 'UTF8')), false);\n",
        "ALTER TABLE public._sqlx_migrations ENABLE ROW LEVEL SECURITY;\n",
        "CREATE POLICY only_succeeded ON public._sqlx_migrations FOR SELECT USING (success);\n",
        "CREATE ROLE capture_reader LOGIN;\n",
        "GRANT SELECT ON public._sqlx_migrations TO capture_reader;\n",
        "SQL\n",
        "docker exec -i \"$container\" psql -XAtq -v ON_ERROR_STOP=1 -U capture_reader -d postgres\n",
    );
    fs::write(root.join("setup.sh"), script).unwrap();
    fs::set_permissions(root.join("setup.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let error = run(root, &["refresh"]).unwrap_err();
    assert!(
        error.contains("row-level security policy"),
        "RLS-filtered ledger must fail closed instead of hiding failed migration: {error}"
    );
    assert!(
        !root.join("target/batter/schema.json").exists(),
        "rejected capture must not publish an index"
    );
}

fn assert_relations_and_views(root: &Path) {
    let table = ok(
        root,
        &[
            "table",
            "public.child",
            "--triggers",
            "--indexes",
            "--references",
            "--policies",
            "--constraints",
        ],
    );
    for token in [
        "RLS forced",
        "GENERATED BY DEFAULT AS IDENTITY",
        "GENERATED ALWAYS AS",
        "STORED",
        "VIRTUAL",
        "pending_note text NOT NULL NOT VALID",
        "CONSTRAINT child_pending_note_nn NOT NULL pending_note NOT VALID",
        "CHECK",
        "outgoing",
        "child_parent",
        "POLICY readers",
        "TRIGGER check_child",
    ] {
        assert!(table.contains(token), "missing {token} in {table}");
    }
    assert!(
        !table.contains("NOT NULL parent_id"),
        "validated NOT NULL should stay omitted from --constraints: {table}"
    );
    let parent_refs = ok(root, &["table", "public.parent", "--references"]);
    assert!(
        parent_refs.contains("incoming public.child")
            && parent_refs.contains("incoming public.partitioned_children")
            && !parent_refs.contains("incoming public.partitioned_children_0"),
        "inbound FKs exclude partition clones: {parent_refs}"
    );
    let partitioned = ok(root, &["table", "public.events"]);
    assert!(
        partitioned.contains("partitioned table") && partitioned.contains("PARTITION BY RANGE"),
        "partitioned table metadata: {partitioned}"
    );
    let partition = ok(root, &["table", "public.events_0"]);
    assert!(
        partition.contains("PARTITION OF public.events FOR VALUES FROM (0) TO (100)"),
        "partition bound metadata: {partition}"
    );
    let view = ok(root, &["view", "public.amounts"]);
    assert!(
        view.contains("public.amounts • view") && view.contains("public.child"),
        "view source: {view}"
    );
    let matview = ok(root, &["view", "public.amount_totals"]);
    assert!(
        matview.contains("public.amount_totals • materialized view"),
        "materialized view kind: {matview}"
    );
}

fn assert_partition_fks_and_not_valid_not_null(root: &Path) {
    let link_json: Value = serde_json::from_str(&ok(
        root,
        &[
            "table",
            "public.event_links",
            "--constraints",
            "--references",
            "--json",
        ],
    ))
    .expect("event_links JSON");
    assert_eq!(
        link_json["references"].as_array().expect("refs").len(),
        1,
        "single logical FK to 2-partition table must not duplicate per partition: {link_json}"
    );
    assert_eq!(
        link_json["constraints"]
            .as_array()
            .expect("constraints")
            .len(),
        1,
        "single logical FK constraint must not duplicate per partition: {link_json}"
    );
    let part_refs: Value = serde_json::from_str(&ok(
        root,
        &["table", "public.events_0", "--references", "--json"],
    ))
    .expect("events_0 JSON");
    assert_eq!(
        part_refs["references"].as_array().expect("refs").len(),
        0,
        "child partition must not show internal FK copy: {part_refs}"
    );
    let events_refs: Value = serde_json::from_str(&ok(
        root,
        &["table", "public.events", "--references", "--json"],
    ))
    .expect("events JSON");
    assert_eq!(
        events_refs["references"].as_array().expect("refs").len(),
        1,
        "partitioned parent shows one logical incoming FK: {events_refs}"
    );
}

fn assert_lists_use_c_collation(root: &Path) {
    let lines = |value: &Value, field: &str| -> Vec<String> {
        value[field]
            .as_array()
            .unwrap_or_else(|| panic!("{field} array in {value}"))
            .iter()
            .map(|line| line.as_str().expect("text entry").to_owned())
            .collect()
    };
    // The image's en_US.utf8 default would place "child_Zeta" and "Zed" last and
    // list policy roles in creation order.
    let child: Value = serde_json::from_str(&ok(
        root,
        &["table", "public.child", "--indexes", "--policies", "--json"],
    ))
    .expect("child JSON");
    let indexes = lines(&child, "indexes");
    let names: Vec<_> = ["\"child_Zeta\"", "child_parent", "child_pkey"]
        .iter()
        .map(|name| {
            indexes
                .iter()
                .position(|index| index.contains(&format!(" {name} ON ")))
        })
        .collect();
    assert_eq!(
        names,
        [Some(0), Some(1), Some(2)],
        "C-ordered indexes: {indexes:?}"
    );
    assert!(
        lines(&child, "policies")
            .iter()
            .any(|policy| policy
                .starts_with("POLICY writers AS PERMISSIVE FOR INSERT TO alpha, zeta ")),
        "policy roles ordered by name: {child}"
    );
    let parent: Value = serde_json::from_str(&ok(
        root,
        &["table", "public.parent", "--references", "--json"],
    ))
    .expect("parent JSON");
    let references = lines(&parent, "references");
    let tables: Vec<_> = references
        .iter()
        .map(|reference| reference.split(' ').nth(1).expect("referencing table"))
        .collect();
    assert_eq!(
        tables,
        [
            "public.\"Zed\"",
            "public.child",
            "public.partitioned_children"
        ],
        "C-ordered references: {references:?}"
    );
}

fn assert_routines_and_extensions(root: &Path) {
    assert!(
        ok(root, &["routine", "public.total(int8)"]).contains("RETURNS bigint"),
        "overload by catalog type"
    );
    assert!(
        ok(root, &["routine", "public.total(integer)"]).contains("RETURNS integer"),
        "overload by display type"
    );
    let reserved_table = ok(root, &["table", "\"user\".\"order\"", "--triggers"]);
    assert!(
        reserved_table.contains("objects/order.check_order.sql"),
        "reserved-keyword table trigger links source: {reserved_table}"
    );
    let reserved_routine = ok(root, &["routine", "user.tag_ids(_uuid)"]);
    assert!(
        reserved_routine.contains("objects/tag_ids(_uuid).sql"),
        "reserved-keyword array routine links source: {reserved_routine}"
    );
    let ext_search = ok(root, &["search", "gen_random_bytes"]);
    assert!(
        ext_search.is_empty(),
        "pgcrypto extension functions must be excluded: {ext_search}"
    );
}
