//! Embed the lifecycle SQLx bundle.

fn main() {
    let out = std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");
    batter_migrations::embed("migrations", "lifecycle", out).expect("invalid lifecycle catalog");
}
