//! Embed the lifecycle SQLx bundle.

fn main() {
    let out = std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");
    batter_migrations::Embedder::new(env!("CARGO_MANIFEST_DIR"), out)
        .expect("invalid Cargo build directories")
        .embed("migrations", "lifecycle")
        .expect("invalid lifecycle catalog");
}
