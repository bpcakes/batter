//! Compile a frozen format-1 pack through the public build helper.

// The committed pack keeps its bytes independent of the current tar and zstd writers.
// embed() watches its inputs, so they must exist before the build rather than be generated here.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");
    batter_migrations::embed("fixtures/mixed", "mixed", &out)?;
    batter_migrations::embed("fixtures/other", "other", &out)?;
    Ok(())
}
