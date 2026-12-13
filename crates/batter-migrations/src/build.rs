use crate::Catalog;
use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;

/// From build.rs in the manifest directory, render a named SQLx macro expression under OUT_DIR.
/// Use distinct names of lowercase ASCII letters, digits and underscores. Include `<name>.rs` from OUT_DIR.
pub fn embed(root: impl AsRef<Path>, name: &str, out: impl AsRef<Path>) -> Result<()> {
    let root = root.as_ref();
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'),
        "bundle names must use lowercase ASCII letters, digits and underscores"
    );
    let out = out.as_ref();
    println!("cargo:rerun-if-changed={}", root.display());
    let catalog = Catalog::load(root).with_context(|| format!("resolving {}", root.display()))?;
    let directory = out.join(format!("batter-{name}"));
    if directory.try_exists()? {
        fs::remove_dir_all(&directory)?;
    }
    catalog.export(&directory)?;
    // SQLx resolves this literal against CARGO_MANIFEST_DIR, even inside include!.
    let relative = pathdiff::diff_paths(directory.canonicalize()?, Path::new(".").canonicalize()?)
        .context("SQLx needs the build output on the same volume as the manifest")?;
    let path = relative.to_str().context("non-UTF-8 build output path")?;
    fs::write(
        out.join(format!("{name}.rs")),
        format!("sqlx::migrate!({path:?})"),
    )?;
    Ok(())
}
