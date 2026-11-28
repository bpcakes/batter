//! Database-free checks of the closed statement set.

use std::{collections::BTreeSet, fs, path::Path};

use super::all;

// A statement may include only a `.sql` file directly in `src`, so a published
// migration, which lives in its migrator's directory, cannot become one; and
// every such file is a statement, so none is left unchecked.
#[test]
fn included_statements_are_exactly_the_sql_files_in_src() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let on_disk: BTreeSet<String> = fs::read_dir(&source)
        .expect("src is readable")
        .map(|entry| entry.expect("src entry is readable").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "sql"))
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    let mut included = BTreeSet::new();
    let mut problems = Vec::new();
    for (name, statement) in all() {
        let Some(file) = statement.file() else {
            continue;
        };
        // Relative to src/statements/<family>.rs.
        match file.strip_prefix("../") {
            Some(sql)
                if !sql.contains('/')
                    && Path::new(sql)
                        .extension()
                        .is_some_and(|extension| extension == "sql") =>
            {
                if !included.insert(sql.to_owned()) {
                    problems.push(format!(
                        "{name} includes {sql}, which another statement includes"
                    ));
                }
            }
            _ => problems.push(format!("{name} includes {file}, not a .sql file in src")),
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    assert_eq!(
        included, on_disk,
        "every .sql file in src is exactly one statement"
    );
}

/// The SQL text with `--` comments removed, lowercased, since unquoted
/// names are case-insensitive.
fn code(sql: &str) -> String {
    sql.lines()
        .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase()
}

const fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Every catalog function and non-keyword type the statements name, each
/// as `pg_catalog.<name>`. A statement that names another one adds it here
/// and to the hostile fixture in `tests/search_path.rs`.
const CATALOG_NAMES: [&str; 16] = [
    "bytea",
    "cardinality",
    "clock_timestamp",
    "count",
    "floor",
    "gen_random_uuid",
    "generate_series",
    "has_schema_privilege",
    "min",
    "pg_advisory_xact_lock",
    "pg_current_xact_id",
    "set_config",
    "text",
    "timestamptz",
    "to_regnamespace",
    "unnest",
];

const QUALIFIER: &str = "pg_catalog.";

/// The names the statements write as `pg_catalog.<name>`.
fn qualified_names(statements: &[(String, String)]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (_, sql) in statements {
        for (start, _) in sql.match_indices(QUALIFIER) {
            let rest = &sql[start + QUALIFIER.len()..];
            let length = rest.bytes().take_while(|byte| is_name_byte(*byte)).count();
            names.insert(rest[..length].to_owned());
        }
    }
    names
}

/// Each `(statement, name)` where one of `names` is called or cast to
/// without its qualifier, so a caller's `search_path` would resolve it.
fn unqualified_uses(statements: &[(String, String)], names: &[&str]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (statement, sql) in statements {
        let bytes = sql.as_bytes();
        for name in names {
            for (start, _) in sql.match_indices(name) {
                let end = start + name.len();
                if (start > 0 && is_name_byte(bytes[start - 1]))
                    || bytes.get(end).is_some_and(|byte| is_name_byte(*byte))
                    || sql[..start].ends_with(QUALIFIER)
                {
                    continue;
                }
                let called = sql[end..].trim_start().starts_with('(');
                let cast = sql[..start].trim_end().ends_with("::");
                if called || cast {
                    found.push((statement.clone(), (*name).to_owned()));
                }
            }
        }
    }
    found
}

// Every inventoried catalog name is qualified wherever a statement calls or
// casts to it, so dropping one prefix cannot let a caller's `search_path`
// resolve it. The inventory is independent of the statements: a name whose
// only qualified use loses its prefix leaves the qualified set, and the
// comparison fails. The pin is the first defence for the limiter's own
// transactions; this keeps the second from eroding unnoticed.
/// Every statement's name and code.
fn statement_code() -> Vec<(String, String)> {
    all()
        .into_iter()
        .map(|(name, statement)| (name, code(statement.sql())))
        .collect()
}

#[test]
fn catalog_names_are_qualified_wherever_they_are_used() {
    let statements = statement_code();
    let inventory: BTreeSet<String> = CATALOG_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(
        qualified_names(&statements),
        inventory,
        "the statements qualify exactly the inventoried catalog names"
    );
    let unqualified = unqualified_uses(&statements, &CATALOG_NAMES);
    assert!(
        unqualified.is_empty(),
        "catalog names resolved through search_path: {unqualified:#?}"
    );
}

#[test]
fn a_dropped_prefix_is_caught_even_on_a_name_used_once() {
    let statements = [(
        "probe".to_owned(),
        code("SELECT pg_catalog.count(*), MIN (slot), $1::text -- min(x) in a comment"),
    )];
    assert_eq!(
        qualified_names(&statements),
        BTreeSet::from(["count".to_owned()]),
        "min and text, used once each, are no longer qualified anywhere"
    );
    assert_eq!(
        unqualified_uses(&statements, &["count", "min", "text"]),
        [
            ("probe".to_owned(), "min".to_owned()),
            ("probe".to_owned(), "text".to_owned()),
        ]
    );
}

/// How many `extract(...)` results the statements multiply, and each one
/// multiplied by anything but `1000::numeric`.
fn uncast_epoch_multipliers(statements: &[(String, String)]) -> (usize, Vec<String>) {
    let mut multiplied = 0;
    let mut uncast = Vec::new();
    for (statement, sql) in statements {
        let bytes = sql.as_bytes();
        for (start, _) in sql.match_indices("extract(") {
            if start > 0 && is_name_byte(bytes[start - 1]) {
                continue;
            }
            let open = start + "extract".len();
            let mut depth = 0_usize;
            let close = bytes[open..].iter().enumerate().find_map(|(offset, byte)| {
                match byte {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(open + offset);
                        }
                    }
                    _ => {}
                }
                None
            });
            let Some(close) = close else {
                uncast.push(format!("{statement}: an unbalanced extract"));
                continue;
            };
            if let Some(product) = sql[close + 1..].trim_start().strip_prefix('*') {
                multiplied += 1;
                if !product.trim_start().starts_with("1000::numeric") {
                    uncast.push(format!(
                        "{statement}: extract(...) * {}",
                        product.trim_start()
                    ));
                }
            }
        }
    }
    (multiplied, uncast)
}

// `extract` returns numeric, and multiplying it by a bare integer literal
// resolves `*(numeric, integer)` through `search_path`, which another schema
// can overload with a better match than the catalog's. Each epoch multiplier
// therefore casts its literal, `1000::numeric`, so only the catalog's
// `*(numeric, numeric)` matches exactly.
#[test]
fn epoch_multipliers_keep_their_numeric_cast() {
    let (multiplied, uncast) = uncast_epoch_multipliers(&statement_code());
    assert!(multiplied > 0, "the statements multiply epoch values");
    assert!(
        uncast.is_empty(),
        "epoch multipliers without ::numeric: {uncast:#?}"
    );
}

#[test]
fn an_uncast_epoch_multiplier_is_caught() {
    let statements = [
        (
            "cast".to_owned(),
            code(
                "SELECT pg_catalog.floor(extract(epoch FROM pg_catalog.clock_timestamp()) * 1000::numeric)",
            ),
        ),
        (
            "bare".to_owned(),
            code(
                "SELECT pg_catalog.floor(extract(EPOCH FROM pg_catalog.clock_timestamp()) * 1000)",
            ),
        ),
    ];
    let (multiplied, uncast) = uncast_epoch_multipliers(&statements);
    assert_eq!(multiplied, 2);
    assert_eq!(uncast, ["bare: extract(...) * 1000)"]);
}
