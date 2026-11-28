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

// Every catalog function or type some statement names as `pg_catalog.<name>`
// must be named that way wherever it is called or cast to, so dropping one
// prefix cannot let a caller's `search_path` resolve it. The pin is the first
// defence for the limiter's own transactions; this keeps the second from
// eroding unnoticed.
#[test]
fn catalog_names_are_qualified_wherever_they_are_used() {
    const QUALIFIER: &str = "pg_catalog.";
    let statements: Vec<(String, String)> = all()
        .into_iter()
        .map(|(name, statement)| (name, code(statement.sql())))
        .collect();
    let mut catalog = BTreeSet::new();
    for (_, sql) in &statements {
        for (start, _) in sql.match_indices(QUALIFIER) {
            let rest = &sql[start + QUALIFIER.len()..];
            let length = rest.bytes().take_while(|byte| is_name_byte(*byte)).count();
            catalog.insert(rest[..length].to_owned());
        }
    }
    assert!(
        catalog.contains("clock_timestamp") && catalog.contains("set_config"),
        "the statements name their catalog functions: {catalog:?}"
    );
    let mut unqualified = Vec::new();
    for (statement, sql) in &statements {
        let bytes = sql.as_bytes();
        for name in &catalog {
            for (start, _) in sql.match_indices(name.as_str()) {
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
                    unqualified.push(format!("{statement}: {name} at byte {start}"));
                }
            }
        }
    }
    assert!(
        unqualified.is_empty(),
        "catalog names resolved through search_path: {unqualified:#?}"
    );
}
