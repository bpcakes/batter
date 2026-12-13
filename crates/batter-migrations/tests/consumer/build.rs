//! Compile a frozen format-1 pack through the public build helper.

use std::fs;
use std::path::PathBuf;

// Keep the original bytes independent of the current tar and compression writers.
const PACK: &[u8] = &[
    40, 181, 47, 253, 96, 0, 11, 77, 4, 0, 148, 5, 49, 48, 95, 116, 101, 97, 95, 116, 105, 109,
    101, 46, 100, 111, 119, 110, 46, 115, 113, 108, 0, 48, 54, 52, 52, 49, 49, 0, 48, 49, 48, 49,
    51, 51, 0, 117, 115, 116, 97, 114, 32, 32, 0, 83, 69, 76, 69, 67, 84, 32, 50, 59, 0, 117, 112,
    52, 50, 48, 55, 54, 49, 52, 45, 45, 32, 110, 111, 45, 116, 114, 97, 110, 115, 97, 99, 116, 105,
    111, 110, 13, 10, 39, 226, 152, 128, 39, 59, 13, 10, 17, 32, 96, 39, 45, 46, 28, 234, 251, 84,
    192, 93, 138, 183, 192, 13, 98, 213, 167, 107, 70, 178, 1, 232, 197, 1, 184, 48, 79, 69, 244,
    167, 184, 144, 86, 0, 54, 49, 1, 182, 55, 192, 205, 40, 102, 2,
];
const DIGEST: &str = "28e0e30c14590d020e1f7e02dccc5d5645d35a23b8e0049e1ff7bc0adde3677a";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let mixed = out.join("mixed-input");
    let history = mixed.join("history");
    fs::create_dir_all(&history)?;
    fs::write(history.join(format!("{DIGEST}.tar.zst")), PACK)?;
    fs::write(
        mixed.join("history.json"),
        format!(
            r#"{{"format":1,"packs":[{{"revision":"1111111111111111111111111111111111111111","sha256":"{DIGEST}","files":2}}]}}"#
        ),
    )?;
    fs::write(mixed.join("2_late.sql"), "SELECT 1;")?;
    batter_migrations::embed(mixed, "mixed", &out)?;

    let other = out.join("other-input");
    fs::create_dir_all(&other)?;
    fs::write(other.join("history.json"), r#"{"format":1,"packs":[]}"#)?;
    fs::write(other.join("2_other.sql"), "SELECT 42;")?;
    batter_migrations::embed(other, "other", &out)?;
    Ok(())
}
