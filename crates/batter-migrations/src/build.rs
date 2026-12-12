use crate::Catalog;
use anyhow::{Context, Result, ensure};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// In build.rs, render a bundle under OUT_DIR and write a named SQLx macro expression.
/// Use a distinct identifier for each bundle, then include its `<name>.rs` from OUT_DIR.
pub fn embed(root: impl AsRef<Path>, name: &str) -> Result<()> {
    let root = root.as_ref();
    ensure!(
        !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        "invalid bundle identifier"
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").context("missing OUT_DIR")?);
    let manifest =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").context("missing CARGO_MANIFEST_DIR")?);
    println!("cargo:rerun-if-changed={}", root.display());
    let catalog = Catalog::load(root).with_context(|| format!("resolving {}", root.display()))?;
    let directory = out.join(format!("batter-{name}"));
    if directory.try_exists()? {
        fs::remove_dir_all(&directory)?;
    }
    catalog.export(&directory)?;
    // SQLx resolves this literal against CARGO_MANIFEST_DIR, even inside include!.
    let relative = pathdiff::diff_paths(directory.canonicalize()?, manifest.canonicalize()?)
        .context("SQLx needs the build output on the same volume as the manifest")?;
    let path = relative.to_str().context("non-UTF-8 build output path")?;
    fs::write(
        out.join(format!("{name}.rs")),
        format!("sqlx::migrate!({path:?})"),
    )?;
    Ok(())
}
