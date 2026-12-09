use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

enum Location {
    Default,
    Path(String),
    Unknown,
}

struct Declaration {
    name: String,
    gated: bool,
    location: Location,
    inline: bool,
    enclosing: Vec<(String, bool)>,
}

enum Item<'a> {
    Module(&'a str, bool),
    Unreadable(bool),
}

fn module_item(line: &str) -> Option<Item<'_>> {
    let mut rest = line.trim_start();
    if let Some(after) = rest.strip_prefix("pub") {
        rest = match after.strip_prefix('(') {
            Some(group) => &group[group.find(')')? + 1..],
            None if after.starts_with(char::is_whitespace) => after,
            None => return None,
        }
        .trim_start();
    }
    let rest = rest.strip_prefix("mod ")?.trim_start();
    let rest = rest.strip_prefix("r#").unwrap_or(rest);
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let (name, tail) = rest.split_at(end);
    Some(match (name.is_empty(), tail.trim_start().chars().next()) {
        (false, Some(';')) => Item::Module(name, false),
        (false, Some('{')) => Item::Module(name, true),
        _ => Item::Unreadable(line.trim_end().ends_with('{')),
    })
}

fn closed(attribute: &str) -> bool {
    let (mut depth, mut in_string, mut escaped) = (0_i32, false, false);
    for character in attribute.chars() {
        match (in_string, character) {
            (true, _) if escaped => escaped = false,
            (true, '\\') => escaped = true,
            (_, '"') => in_string = !in_string,
            (false, '[') => depth += 1,
            (false, ']') => depth -= 1,
            _ => {}
        }
    }
    depth <= 0
}

fn declarations(source: &str) -> Vec<Declaration> {
    let mut found = Vec::new();
    let mut attributes: Vec<String> = Vec::new();
    let mut wrapped: Option<String> = None;
    let mut open: Vec<(usize, String, bool, bool)> = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        let attribute = match wrapped.take() {
            Some(start) => Some(format!("{start} {trimmed}")),
            None => trimmed.starts_with("#[").then(|| trimmed.to_owned()),
        };
        if let Some(attribute) = attribute {
            if closed(&attribute) {
                attributes.push(attribute);
            } else {
                wrapped = Some(attribute);
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if trimmed.starts_with('}') && open.last().is_some_and(|(depth, ..)| *depth == indent) {
            open.pop();
        } else if let Some(item) = module_item(line) {
            open.retain(|(depth, ..)| *depth < indent);
            let (name, inline, readable) = match item {
                Item::Module(name, inline) => (name, inline, true),
                Item::Unreadable(inline) => ("", inline, false),
            };
            let gated = attributes
                .iter()
                .any(|attribute| attribute == "#[cfg(test)]");
            let path = attributes
                .iter()
                .find_map(|attribute| attribute.strip_prefix("#[path = \"")?.strip_suffix("\"]"));
            let location = if !readable || open.iter().any(|(.., relocated)| *relocated) {
                Location::Unknown
            } else if let Some(path) = path {
                Location::Path(path.to_owned())
            } else if attributes
                .iter()
                .any(|attribute| attribute.contains("path"))
            {
                Location::Unknown
            } else {
                Location::Default
            };
            let relocated = !matches!(location, Location::Default);
            found.push(Declaration {
                name: name.to_owned(),
                gated,
                location,
                inline,
                enclosing: open
                    .iter()
                    .map(|(_, name, gated, _)| (name.clone(), *gated))
                    .collect(),
            });
            if inline {
                open.push((indent, name.to_owned(), gated, relocated));
            }
        }
        attributes.clear();
    }
    found
}

fn module_directory(file: &Path) -> PathBuf {
    match file.file_name().and_then(|name| name.to_str()) {
        Some("lib.rs" | "main.rs" | "mod.rs") => file.parent().unwrap().to_path_buf(),
        _ => file.with_extension(""),
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    normalized
}

fn path_target(file: &Path, declaration: &Declaration) -> Option<PathBuf> {
    let Location::Path(path) = &declaration.location else {
        return None;
    };
    (!declaration.inline && declaration.enclosing.is_empty())
        .then(|| normalize(&file.parent().unwrap().join(path)))
}

fn targets(
    file: &Path,
    declaration: &Declaration,
    path_loaded: &BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    match &declaration.location {
        Location::Path(_) => path_target(file, declaration).into_iter().collect(),
        Location::Default if !declaration.inline && !path_loaded.contains(file) => {
            let mut base = module_directory(file);
            base.extend(declaration.enclosing.iter().map(|(name, _)| name));
            vec![
                base.join(format!("{}.rs", declaration.name)),
                base.join(&declaration.name).join("mod.rs"),
            ]
        }
        _ => Vec::new(),
    }
}

pub(crate) fn test_only(sources: &[(PathBuf, String)]) -> BTreeSet<PathBuf> {
    let parsed: Vec<_> = sources
        .iter()
        .map(|(file, source)| (file.as_path(), declarations(source)))
        .collect();
    let path_loaded: BTreeSet<PathBuf> = parsed
        .iter()
        .flat_map(|(file, declarations)| {
            declarations
                .iter()
                .filter_map(|declaration| path_target(file, declaration))
        })
        .collect();
    let edges: Vec<_> = parsed
        .iter()
        .flat_map(|(file, declarations)| {
            declarations.iter().map(|declaration| {
                let gated =
                    declaration.gated || declaration.enclosing.iter().any(|(_, gated)| *gated);
                let files = targets(file, declaration, &path_loaded);
                let unplaced = !declaration.inline && files.is_empty();
                (*file, gated, files, unplaced)
            })
        })
        .collect();
    let resolved: BTreeSet<&PathBuf> = edges.iter().flat_map(|(_, _, files, _)| files).collect();
    let mut production: BTreeSet<PathBuf> = sources
        .iter()
        .map(|(file, _)| file)
        .filter(|file| !resolved.contains(file))
        .cloned()
        .collect();
    let mut test = BTreeSet::new();
    loop {
        let size = (production.len(), test.len());
        for (file, gated, files, _) in &edges {
            if !*gated && production.contains(*file) {
                production.extend(files.iter().cloned());
            }
            if *gated || test.contains(*file) {
                test.extend(files.iter().cloned());
            }
        }
        if size == (production.len(), test.len()) {
            let unplaced = edges.iter().any(|(file, gated, _, unplaced)| {
                *unplaced && !*gated && production.contains(*file)
            });
            return if unplaced {
                BTreeSet::new()
            } else {
                &test - &production
            };
        }
    }
}

#[test]
fn only_files_of_cfg_test_modules_are_test_only() {
    let file = |path: &str, source: &str| (PathBuf::from(path), source.to_owned());
    let sources = [
        file(
            "/src/lib.rs",
            "mod helpers;\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\n#[path = \"pipeline/checks.rs\"]\n\
             mod checks;\n#[path = \"pipeline/guard.rs\"]\nmod guard;\nmod startup;\n\
             #[path = \"tests/helper.rs\"]\nmod helper;\n#[cfg(test)]\nmod fixtures;\n\
             #[path = \"fixtures.rs\"]\nmod shared;\n#[cfg(test)]\n#[path = \"moved\"]\n\
             mod relocated {\n    mod inner;\n}\n#[cfg(test)]\n\
             #[cfg_attr(test, path = \"elsewhere.rs\")]\nmod configured;\n",
        ),
        file("/src/helpers.rs", "pub(super) mod tests;\n"),
        file("/src/helpers/tests.rs", "fn untested() {}\n"),
        file("/src/tests.rs", "mod nested;\n"),
        file("/src/tests/nested.rs", ""),
        file("/src/tests/helper.rs", ""),
        file("/src/fixtures.rs", ""),
        file("/src/relocated/inner.rs", ""),
        file("/src/configured.rs", ""),
        file(
            "/src/pipeline/checks.rs",
            "#[path = \"checks/extra.rs\"]\nmod extra;\n",
        ),
        file("/src/pipeline/checks/extra.rs", ""),
        file("/src/pipeline/guard.rs", ""),
        file(
            "/src/startup.rs",
            "fn run() {}\n\n#[cfg(test)]\nmod tests {\n    mod supervisor;\n}\n\nmod after;\n",
        ),
        file("/src/startup/tests/supervisor.rs", ""),
        file("/src/startup/after.rs", ""),
        file("/src/x/main.rs", ""),
    ];
    let test_only = test_only(&sources);
    for path in [
        "/src/tests.rs",
        "/src/tests/nested.rs",
        "/src/pipeline/checks.rs",
        "/src/pipeline/checks/extra.rs",
        "/src/startup/tests/supervisor.rs",
    ] {
        assert!(
            test_only.contains(Path::new(path)),
            "{path} is not test-only"
        );
    }
    for path in [
        "/src/lib.rs",
        "/src/helpers.rs",
        "/src/helpers/tests.rs",
        "/src/pipeline/guard.rs",
        "/src/tests/helper.rs",
        "/src/fixtures.rs",
        "/src/startup.rs",
        "/src/startup/after.rs",
        "/src/relocated/inner.rs",
        "/src/configured.rs",
        "/src/x/main.rs",
    ] {
        assert!(!test_only.contains(Path::new(path)), "{path} is test-only");
    }
}

#[test]
fn production_modules_the_reader_cannot_place_exempt_nothing() {
    let file = |path: &str, source: &str| (PathBuf::from(path), source.to_owned());
    let library = |declarations: &str| {
        [
            file(
                "/src/lib.rs",
                &format!(
                    "#[cfg(test)]\nmod shared;\n#[cfg(test)]\n#[allow(\n    dead_code,\n    \
                     reason = \"fixture\"\n)]\nmod tests;\n{declarations}"
                ),
            ),
            file("/src/shared.rs", ""),
            file("/src/loader.rs", "mod shared;\n"),
            file(
                "/src/tests.rs",
                "#[cfg_attr(unix, path = \"data.rs\")]\nmod data;\n",
            ),
        ]
    };
    let control = test_only(&library(""));
    for path in ["/src/shared.rs", "/src/tests.rs"] {
        assert!(control.contains(Path::new(path)), "{path} is not test-only");
    }
    for production in [
        "#[cfg_attr(unix, path = \"shared.rs\")]\nmod platform;\n",
        "#[cfg_attr(\n    target_os = \"linux\",\n    path = \"shared.rs\"\n)]\nmod platform;\n",
        "mod outer {\n    #[path = \"../shared.rs\"]\n    mod platform;\n}\n",
        "#[path = \"loader.rs\"]\nmod loader;\n",
        "macro_rules! declare {\n    ($name:ident) => {\n        mod $name;\n    };\n}\n",
    ] {
        let test_only = test_only(&library(production));
        assert!(
            test_only.is_empty(),
            "{production:?} left {test_only:?} test-only"
        );
    }
    let test_only = test_only(&[
        file(
            "/src/lib.rs",
            "#[cfg(test)]\n#[path = \"type.rs\"]\nmod type_tests;\n#[cfg(test)]\nmod tests;\nmod r#type;\n",
        ),
        file("/src/type.rs", ""),
        file("/src/tests.rs", ""),
    ]);
    assert!(!test_only.contains(Path::new("/src/type.rs")));
    assert!(test_only.contains(Path::new("/src/tests.rs")));
}
