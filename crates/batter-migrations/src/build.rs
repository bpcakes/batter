use crate::error::{IoResult, Result};
use crate::{Catalog, Error};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Render validated SQLx migration expressions under Cargo's `OUT_DIR`.
/// Create one per build script with `env!("CARGO_MANIFEST_DIR")` and `OUT_DIR`.
#[derive(Debug)]
pub struct Embedder {
    manifest_dir: PathBuf,
    out_dir: PathBuf,
    outputs: BTreeSet<PathBuf>,
}

impl Embedder {
    /// Prepare an embedder for a Cargo build script's manifest and output directories.
    pub fn new(manifest_dir: impl AsRef<Path>, out_dir: impl AsRef<Path>) -> Result<Self> {
        let manifest_dir = manifest_dir
            .as_ref()
            .canonicalize()
            .at(manifest_dir.as_ref())?;
        if !manifest_dir.is_dir() {
            return Err(Error::Validation(
                "manifest path must be a directory".into(),
            ));
        }
        let out_dir = out_dir.as_ref().canonicalize().at(out_dir.as_ref())?;
        if !out_dir.is_dir() {
            return Err(Error::Validation(
                "build output path must be a directory".into(),
            ));
        }
        Ok(Self {
            manifest_dir,
            out_dir,
            outputs: BTreeSet::new(),
        })
    }

    /// Resolve one adopted bundle, emit `cargo::rerun-if-changed`, and write `<name>.rs` under `OUT_DIR`.
    /// Relative paths use `manifest_dir`. Use each lowercase ASCII name (letters, digits, underscores) once.
    pub fn embed(&mut self, root: impl AsRef<Path>, name: &str) -> Result<()> {
        self.embed_with(root.as_ref(), name, io::stdout().lock())
    }

    fn embed_with(&mut self, root: &Path, name: &str, mut directives: impl Write) -> Result<()> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        {
            return Err(Error::Validation(
                "bundle names must use lowercase ASCII letters, digits and underscores".into(),
            ));
        }
        let root = self.manifest_dir.join(root);
        let root_str = root
            .to_str()
            .ok_or_else(|| Error::Validation("non-UTF-8 migration directory path".into()))?;
        if root_str.contains(['\n', '\r']) {
            return Err(Error::Validation(
                "migration directory path cannot contain line breaks".into(),
            ));
        }
        let catalog = Catalog::load(&root)?;
        let directory = self.out_dir.join(format!("batter-{name}"));
        let relative = pathdiff::diff_paths(&directory, &self.manifest_dir).ok_or_else(|| {
            Error::Validation(
                "SQLx needs the build output on the same volume as the manifest".into(),
            )
        })?;
        let path = relative
            .to_str()
            .ok_or_else(|| Error::Validation("non-UTF-8 build output path".into()))?;
        // Cargo reuses OUT_DIR between builds, but a second use in one build script
        // would replace the first bundle before SQLx expands its macro.
        if !self.outputs.insert(directory.clone()) {
            return Err(Error::Validation(format!(
                "duplicate build output for bundle {name}"
            )));
        }
        writeln!(directives, "cargo::rerun-if-changed={root_str}").map_err(Error::BuildScript)?;
        if directory.try_exists().at(&directory)? {
            fs::remove_dir_all(&directory).at(&directory)?;
        }
        catalog.export(&directory)?;
        let expression = self.out_dir.join(format!("{name}.rs"));
        fs::write(&expression, format!("sqlx::migrate!({path:?})")).at(expression)
    }
}

#[cfg(test)]
mod tests {
    use super::Embedder;
    use crate::{Catalog, Error};
    use std::fs;

    #[test]
    fn emits_cargo_directive_only_after_validation() -> anyhow::Result<()> {
        let workspace = tempfile::tempdir()?;
        let root = workspace.path();
        let manifest = root.join("crates/app");
        let out = root.join("out");
        let bundle = root.join("migrations");
        fs::create_dir_all(&manifest)?;
        fs::create_dir(&out)?;
        fs::create_dir(&bundle)?;
        fs::write(bundle.join("1_init.sql"), "SELECT 1;")?;

        let mut embedder = Embedder::new(&manifest, &out)?;
        let mut directives = Vec::new();
        let err = embedder
            .embed_with(
                std::path::Path::new("../../migrations"),
                "app",
                &mut directives,
            )
            .expect_err("unadopted bundle");
        assert!(matches!(err, Error::Validation(_)), "{err}");
        assert!(
            directives.is_empty(),
            "failed embed must not emit rerun-if-changed"
        );

        Catalog::init(&bundle)?;
        embedder.embed_with(
            std::path::Path::new("../../migrations"),
            "app",
            &mut directives,
        )?;
        let expected = format!(
            "cargo::rerun-if-changed={}\n",
            manifest.canonicalize()?.join("../../migrations").display()
        );
        assert_eq!(
            String::from_utf8(directives)?,
            expected,
            "emit modern cargo directive after validation"
        );

        let mut full = [];
        let write_err = embedder
            .embed_with(
                std::path::Path::new("../../migrations"),
                "app_second",
                &mut full[..],
            )
            .expect_err("failed directive output");
        assert!(
            matches!(write_err, Error::BuildScript(_)),
            "report directive write failures separately from filesystem access: {write_err}"
        );
        Ok(())
    }
}
