use super::{Catalog, Consistency, Directory, Layout, archived::load_packs};
use std::fs;

fn pre_loose_snapshot(root: &std::path::Path) -> crate::error::Result<Catalog> {
    let dir = Directory::reader(root)?;
    let (inventory, files) = load_packs(&dir, None)?;
    Ok(Catalog {
        inventory: Some(inventory),
        files,
    })
}

#[test]
fn pack_finishing_between_inventory_and_loose_scan_cannot_hide_sql() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    Catalog::init(root)?;
    let loose = root.join("1_initial.sql");
    fs::write(&loose, "SELECT 1;")?;
    let before = Catalog::load(root)?;
    let change = before.prepare_pack(&before, &"1".repeat(40))?;
    let mut reader = pre_loose_snapshot(root)?;
    let mut interrupted = pre_loose_snapshot(root)?;

    change.publish(root)?;

    let live = Directory::reader(root)?;
    let error = reader
        .read_loose(&live, Layout::Adopted, Consistency::RecheckInventory)
        .expect_err("stale inventory");
    assert!(matches!(error, crate::Error::InventoryChanged), "{error}");
    drop(live);
    Catalog::load(root)?.verify_repack(&before)?;
    fs::write(root.join("invalid.sql"), "")?;
    let live = Directory::reader(root)?;
    let error = interrupted
        .read_loose(&live, Layout::Adopted, Consistency::RecheckInventory)
        .expect_err("stale inventory during a failed scan");
    assert!(matches!(error, crate::Error::InventoryChanged), "{error}");
    Ok(())
}
