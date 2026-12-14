use super::{BLOCK, decode, encode};
use std::collections::BTreeMap;

#[test]
fn format_one_writer_matches_the_frozen_tar_streams() -> std::io::Result<()> {
    let mut packs = 0;
    for pack in std::fs::read_dir("tests/fixtures/mixed/history")? {
        let raw = zstd::decode_all(std::fs::File::open(pack?.path())?)?;
        let files = decode(raw.as_slice()).expect("format 1");
        let entries = files
            .iter()
            .map(|(name, sql)| (name.as_str(), sql.as_bytes()))
            .collect();
        assert_eq!(
            encode(entries).expect("write format 1"),
            raw,
            "immutable tar bytes"
        );
        packs += 1;
    }
    assert_eq!(packs, 2, "short, exactly 100-byte and long names");
    Ok(())
}

#[test]
fn long_names_require_exact_headers_nul_padding_and_trailer() {
    let name = format!("101_{}.sql", "b".repeat(110));
    let raw = encode(BTreeMap::from([(name.as_str(), "x".as_bytes())])).unwrap();
    assert_eq!(raw.len(), 6 * BLOCK, "long link, file, two end blocks");
    for index in [
        0,
        108,
        155,
        156,
        BLOCK + name.len(),
        2 * BLOCK - 1,
        2 * BLOCK,
        2 * BLOCK + 156,
        2 * BLOCK + 264,
        3 * BLOCK + 1,
        4 * BLOCK,
        5 * BLOCK,
    ] {
        let mut changed = raw.clone();
        changed[index] ^= 1;
        assert!(decode(changed.as_slice()).is_err(), "changed byte {index}");
    }
    for length in [
        0,
        128,
        BLOCK,
        2 * BLOCK,
        3 * BLOCK,
        4 * BLOCK,
        5 * BLOCK,
        raw.len() - 1,
    ] {
        assert!(decode(&raw[..length]).is_err(), "truncated at {length}");
    }
    let mut extended = raw;
    extended.push(0);
    assert!(decode(extended.as_slice()).is_err(), "extra zero byte");
}

#[test]
fn independent_files_must_be_strictly_sorted() {
    let mut raw = encode(BTreeMap::from([
        ("1_a.sql", b"".as_slice()),
        ("2_b.sql", b"".as_slice()),
    ]))
    .unwrap();
    raw[..2 * BLOCK].rotate_left(BLOCK);
    assert!(decode(raw.as_slice()).is_err(), "out of order");
}

#[test]
fn padding_crossing_the_expanded_limit_reports_expanded_limit() {
    use super::{MAX_BYTES, header};
    use std::io::Read;

    let size = MAX_BYTES as usize - 3 * BLOCK + 1;
    let first = header(b"1_padded.sql", size, 0);
    let stream = first
        .as_slice()
        .chain(std::io::repeat(0).take(MAX_BYTES + 2 * BLOCK as u64));
    let error = decode(stream).expect_err("padded entry plus trailer crosses 64 MiB");
    assert!(
        matches!(error, crate::Error::ExpandedLimit),
        "expected ExpandedLimit, got {error:?}"
    );
}
