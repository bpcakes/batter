//! A response body owned by the library after its handler returned.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]
#[path = "../../../test-support/capture.rs"]
mod capture;

mod streaming {
    mod bounds;
    mod destruction;
    mod endings;
    mod late_admission;
    mod lifetime;
    mod shutdown;
    mod sockets;
    mod subscribers;
    mod support;
    mod unwinding;
    mod yielded;
}
