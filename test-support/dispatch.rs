// Reuse the private dispatch fixture that ships with batter-core's tests.
#[path = "../crates/batter-core/tests/support/dispatch.rs"]
mod bootstrap;
pub use bootstrap::new;
