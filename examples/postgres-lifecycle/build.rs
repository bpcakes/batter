//! Embed the lifecycle SQLx bundle.

fn main() {
    batter_migrations::embed("migrations", "lifecycle").expect("invalid lifecycle catalog");
}
