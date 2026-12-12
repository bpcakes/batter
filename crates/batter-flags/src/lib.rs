//! Typed flags and kill switches from declared settings or an audited PostgreSQL control plane.
//! Each protected HTTP request, job invocation or periodic run evaluates one frozen view.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod declared;
mod flags;
mod gate_error;
pub mod low_level;
pub mod periodic;
mod reader;
mod report;
#[cfg(any(test, feature = "test-support"))]
pub mod test;

pub use flags::Flags;
pub use gate_error::GateError;
pub use report::{ReportEntry, StartupReport, ValueSource};

#[cfg(feature = "postgres")]
pub mod control_plane;
#[cfg(feature = "postgres")]
pub mod grants;
#[cfg(feature = "axum")]
pub mod http;
#[cfg(feature = "runledger")]
pub mod jobs;
#[cfg(feature = "postgres")]
mod last_good;

/// Reexports `batter-flags-core` so handles, decisions and views have the same types through
/// both APIs.
pub use batter_flags_core as core;

/// Native `batter-flags-postgres` store. It provides no background refresh. Use `control_plane`
/// for supervised publication.
#[cfg(feature = "postgres")]
pub use batter_flags_postgres as postgres;
