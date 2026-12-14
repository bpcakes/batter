//! Compile the frozen format-1 fixtures through the public build helper.

use batter_migrations::Embedder;
use std::path::Path;

fn main() -> Result<(), batter_migrations::Error> {
    let out = std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");
    let mut embedder = Embedder::new(env!("CARGO_MANIFEST_DIR"), out)?;
    let fixtures = Path::new("../../crates/batter-migrations/tests/fixtures");
    embedder.embed(fixtures.join("mixed"), "mixed")?;
    embedder.embed(fixtures.join("other"), "other")
}
