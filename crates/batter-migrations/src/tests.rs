use super::{Catalog, Layout};
use std::fs;

#[test]
fn pack_finishing_between_inventory_and_loose_scan_cannot_hide_sql() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    Catalog::init(root)?;
    let loose = root.join("1_initial.sql");
    fs::write(&loose, "SELECT 1;")?;
    let before = Catalog::load(root)?;
    let change = before.prepare_pack(&before, &"1".repeat(40))?;
    let mut reader = Catalog::archived(root)?;
    let mut interrupted = Catalog::archived(root)?;

    fs::create_dir(root.join("history"))?;
    fs::write(
        root.join("history").join(change.pack.filename()),
        change.bytes,
    )?;
    fs::write(root.join("history.json"), change.inventory)?;
    fs::remove_file(loose)?;

    let error = reader
        .read_loose(root, Layout::Adopted)
        .expect_err("stale inventory");
    assert!(matches!(error, crate::Error::InventoryChanged), "{error}");
    Catalog::load(root)?.verify_repack(&before)?;
    fs::write(root.join("invalid.sql"), "")?;
    let error = interrupted
        .read_loose(root, Layout::Adopted)
        .expect_err("stale inventory during a failed scan");
    assert!(matches!(error, crate::Error::InventoryChanged), "{error}");
    Ok(())
}
