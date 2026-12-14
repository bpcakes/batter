//! Compile the frozen format-1 fixtures through the public build helper.

use batter_migrations::embed;
use std::path::Path;

fn main() -> Result<(), batter_migrations::Error> {
    let out = std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");
    let fixtures = Path::new("../../crates/batter-migrations/tests/fixtures");
    embed(fixtures.join("mixed"), "mixed", &out)?;
    embed(fixtures.join("other"), "other", &out)
}
