//! Framework-neutral HTTP response metadata encoders for Runlimit decisions.
//! Serializes caller-selected policy and decision headers for [`draft_12`] (current) and
//! [`draft_11`] (deprecated) without choosing HTTP status codes or response bodies.

mod encoding;
mod state;

pub mod draft_11;
pub mod draft_12;

pub use encoding::{
    EncodingError, HeaderField, MAX_POLICY_NAME_LENGTH, MAX_STRUCTURED_FIELD_INTEGER,
};
