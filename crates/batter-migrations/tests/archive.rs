//! Validate malformed packs even when the enclosing inventory is self-consistent.

use batter_migrations::{Catalog, Error};
use sha2::{Digest, Sha256};
use std::fs;

fn corrupt(names: &[&str], trailing: &[u8]) -> anyhow::Result<Error> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut tar = tar::Builder::new(Vec::new());
    for name in names {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(1);
        header.set_mtime(0);
        tar.append_data(&mut header, name, &b"x"[..])?;
    }
    let mut tar = tar.into_inner()?;
    tar.extend_from_slice(trailing);
    let bytes = zstd::bulk::compress(&tar, 1)?;
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    fs::create_dir(root.join("history"))?;
    fs::write(root.join(format!("history/{hash}.tar.zst")), bytes)?;
    let inventory = serde_json::json!({"format":1, "packs":[{
        "revision": "b".repeat(40), "sha256":hash, "files":names.len()
    }]});
    fs::write(root.join("history.json"), inventory.to_string())?;
    Ok(Catalog::load(root).expect_err("malformed history"))
}

#[test]
fn rejects_aliases_hidden_data_and_duplicates() {
    for names in [
        vec!["1_nested/file.sql"],
        vec!["01_b.up.sql", "1_a.sql"],
        vec!["1_a.down.sql"],
    ] {
        let error = corrupt(&names, &[]).expect("make invalid migrations");
        assert!(matches!(error, Error::Validation(_)), "{names:?}: {error}");
    }
    for (names, trailing) in [
        (vec!["1_a.sql", "1_a.sql"], &b""[..]),
        (vec!["1_a.sql"], &b"hidden"[..]),
    ] {
        let error = corrupt(&names, trailing).expect("make invalid tar");
        assert!(matches!(error, Error::Integrity(_)), "{names:?}: {error}");
    }
}

const MAX_BYTES: u64 = 64 * 1024 * 1024;

#[test]
fn rejects_oversized_compressed_pack() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let hash = "a".repeat(64);
    fs::create_dir(root.join("history"))?;
    fs::File::create(root.join(format!("history/{hash}.tar.zst")))?.set_len(MAX_BYTES + 1)?;
    let inventory = serde_json::json!({
        "format": 1,
        "packs": [{"revision": "b".repeat(40), "sha256": hash, "files": 1}]
    });
    fs::write(root.join("history.json"), inventory.to_string())?;
    let error = Catalog::load(root).expect_err("oversized compressed pack");
    assert!(
        matches!(error, Error::CompressedLimit),
        "expected oversized pack, got {error}"
    );
    Ok(())
}

#[test]
fn rejects_oversized_expanded_pack() -> anyhow::Result<()> {
    use std::io::Read;

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_path("1_large.sql")?;
    header.set_size(MAX_BYTES);
    header.set_mtime(0);
    header.set_cksum();
    let tar = header
        .as_bytes()
        .as_slice()
        .chain(std::io::repeat(0).take(MAX_BYTES + 1024));
    let bytes = zstd::stream::encode_all(tar, 1)?;
    assert!(
        (bytes.len() as u64) < MAX_BYTES,
        "compressed fixture must stay under compressed limit"
    );
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    fs::create_dir(root.join("history"))?;
    fs::write(root.join(format!("history/{hash}.tar.zst")), bytes)?;
    let inventory = serde_json::json!({
        "format": 1,
        "packs": [{"revision": "b".repeat(40), "sha256": hash, "files": 1}]
    });
    fs::write(root.join("history.json"), inventory.to_string())?;
    let error = Catalog::load(root).expect_err("oversized expanded pack");
    assert!(
        matches!(error, Error::ExpandedLimit),
        "expected expanded pack limit, got {error}"
    );
    Ok(())
}
