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
