//! Build output isolation across bundles and build script invocations.

use batter_migrations::{Catalog, Error, embed};
use std::fs;
use std::process::Command;

#[test]
fn outputs_are_unique_per_build_and_relative_to_the_manifest() -> anyhow::Result<()> {
    if let Some(out) = std::env::var_os("BATTER_TEST_EMBED_OUT") {
        embed("../../migrations", "ledger", &out)?;
        let error = embed(
            "../../other",
            "ledger",
            std::path::Path::new(&out).join("."),
        )
        .expect_err("duplicate name");
        assert!(matches!(error, Error::Validation(_)), "{error}");
        return Ok(());
    }
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    let manifest = root.join("crates/consumer");
    let out = root.join("out");
    fs::create_dir_all(&manifest)?;
    fs::create_dir(&out)?;
    for bundle in ["migrations", "other"] {
        let path = root.join(bundle);
        fs::create_dir(&path)?;
        Catalog::init(&path)?;
        fs::write(path.join("1_next.sql"), bundle)?;
    }
    for sql in ["SELECT 1;", "SELECT 2;"] {
        fs::write(root.join("migrations/1_next.sql"), sql)?;
        let result = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "outputs_are_unique_per_build_and_relative_to_the_manifest",
            ])
            .current_dir(root)
            .env("CARGO_MANIFEST_DIR", &manifest)
            .env("BATTER_TEST_EMBED_OUT", &out)
            .output()?;
        assert!(result.status.success(), "{result:?}");
        assert_eq!(
            fs::read_to_string(out.join("batter-ledger/1_next.sql"))?,
            sql,
            "first bundle survives"
        );
        assert_eq!(
            fs::read_to_string(out.join("ledger.rs"))?,
            r#"sqlx::migrate!("../../out/batter-ledger")"#,
            "SQLx resolves from the manifest"
        );
    }
    Ok(())
}
