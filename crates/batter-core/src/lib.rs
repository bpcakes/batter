//! Operational foundation for Unix backends built on ordinary futures, typed errors, and Tokio.
//! Supervision owns registered tasks, budgets are cooperative, and deadlines drop futures
//! without undoing external effects.
//!
//! ```
//! use batter_core::operation::OperationContext;
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let context = batter_core::operation::OperationOwner::new(Duration::from_secs(2))?.into_context();
//! let value = context.run("example.read", |_scope| async {
//!     Ok::<_, std::io::Error>(42)
//! }).await?;
//! assert_eq!(value, 42);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod admission;
pub mod cleanup;
pub mod command;
pub mod health;
pub mod lifecycle;
pub mod operation;
pub mod periodic;
pub mod readiness;
pub mod registration;
pub mod retry;
pub mod service;
pub mod settings;
pub mod startup;
pub mod telemetry;

mod completion;
mod diagnostic;
mod panic_hook;
mod panic_payload;
mod scoped_dispatch;
mod validation;

pub use diagnostic::{DiagnosticCause, RedactedDiagnostic, SqlState};
pub use panic_hook::redacting_panic_hook;
pub use panic_payload::{PanicPayload, PanicPayloadBusy};
pub use validation::{ConfigurationError, RegistrationError};

/// Type erasure is confined to process and cleanup boundaries.
/// Domain and operation APIs retain their concrete error types.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

#[cfg(test)]
#[path = "../../../test-support/dispatch.rs"]
mod test_dispatch;
