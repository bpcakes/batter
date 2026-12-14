use crate::error::{IoResult, Result};
use crate::{Catalog, Error};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static OUTPUTS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Render a SQLx expression under OUT_DIR. Relative inputs use CARGO_MANIFEST_DIR.
/// Use each lowercase ASCII name (letters, digits and underscores) once per output
/// directory in a build script. Include `<name>.rs` from OUT_DIR.
pub fn embed(root: impl AsRef<Path>, name: &str, out: impl AsRef<Path>) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        return Err(Error::Validation(
            "bundle names must use lowercase ASCII letters, digits and underscores".into(),
        ));
    }
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| Error::Validation("Cargo must set CARGO_MANIFEST_DIR".into()))?;
    let root = manifest.join(root);
    let out = out.as_ref().canonicalize().at(out.as_ref())?;
    let directory = out.join(format!("batter-{name}"));
    println!("cargo:rerun-if-changed={}", root.display());
    let catalog = Catalog::load(root)?;
    let relative = pathdiff::diff_paths(&directory, manifest.canonicalize().at(&manifest)?)
        .ok_or_else(|| {
            Error::Validation(
                "SQLx needs the build output on the same volume as the manifest".into(),
            )
        })?;
    let path = relative
        .to_str()
        .ok_or_else(|| Error::Validation("non-UTF-8 build output path".into()))?;
    // Cargo reuses OUT_DIR between builds, but a second use in this process
    // would replace the first bundle before SQLx expands its macro.
    if !OUTPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(directory.clone())
    {
        return Err(Error::Validation(format!(
            "duplicate build output for bundle {name}"
        )));
    }
    if directory.try_exists().at(&directory)? {
        fs::remove_dir_all(&directory).at(&directory)?;
    }
    catalog.export(&directory)?;
    let expression = out.join(format!("{name}.rs"));
    fs::write(&expression, format!("sqlx::migrate!({path:?})")).at(expression)
}
