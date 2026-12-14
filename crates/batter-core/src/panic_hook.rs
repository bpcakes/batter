mod standard;

/// Wrapping the hook, reading the payload or calling the default hook can expose secrets.
/// Panicking in the hook aborts the process.
///
/// ```no_run
/// #[tokio::main]
/// async fn main() {
///     std::panic::set_hook(batter_core::redacting_panic_hook());
/// }
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// fn main() {
///     batter_core::redacting_panic_hook();
/// }
/// ```
///
/// ```text
/// a thread panicked at src/main.rs:12:5; panic payload redacted
/// ```
pub use standard::redacting_panic_hook;
