//! Lower-level caller-owned acquisition glue. Unlike native slot acquisition, the callback
//! owns all resources—including cancellation and panics—until it returns the paired handle
//! and finalizer.
//!
//! ```compile_fail,E0599
//! use batter_core::cleanup::CleanupSlot;
//! async fn invalid(slot: CleanupSlot<'_>) {
//!     slot.acquire(|| async {
//!         Ok::<_, ()>(batter_core::cleanup::low_level::Acquired::new((), || async { Ok(()) }))
//!     }).await;
//! }
//! ```

use super::CleanupSlot;
use crate::BoxError;
use std::{
    future::{Future, poll_fn},
    pin::pin,
};

/// A handle paired with its owned finalizer, constructed at the return of an [`acquire_pair`]
/// factory. The factory remains responsible for partial state before this pair is returned.
///
/// ```compile_fail,E0616
/// use batter_core::cleanup::low_level::Acquired;
/// let acquired = Acquired::new(42, || async { Ok(()) });
/// let handle = acquired.handle;
/// ```
#[must_use = "return the acquired pair to low_level::acquire_pair for registration"]
pub struct Acquired<T, F> {
    handle: T,
    finalizer: F,
}

impl<T, F, Fut> Acquired<T, F>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), BoxError>> + Send + 'static,
{
    /// Pair an acquired handle with its owned finalizer (not run on drop; see [`acquire_pair`]).
    pub fn new(handle: T, finalizer: F) -> Self {
        Self { handle, finalizer }
    }
}

/// Lower-level pair handoff: runs `acquire`, then registers the finalizer and returns the
/// handle in the same poll; prefer [`CleanupSlot::acquire_semaphore`] or
/// [`CleanupSlot::bind_udp`]. Dropping before completion abandons `acquire` to the caller;
/// returns `acquire` errors unchanged without registering cleanup.
///
/// ```
/// use batter_core::cleanup::{low_level::{Acquired, acquire_pair}, CleanupBudget, CleanupStack};
/// use std::{convert::Infallible, sync::Arc, time::Duration};
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), batter_core::RegistrationError> {
/// let mut cleanup = CleanupStack::new();
/// let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
/// let source = semaphore.clone();
/// let handle = acquire_pair(cleanup.reserve("capacity")?, move || async move {
///     let permit = source.acquire_owned().await.expect("semaphore stays open");
///     Ok::<_, Infallible>(Acquired::new(42, move || async move {
///         drop(permit);
///         Ok(())
///     }))
/// }).await.expect("infallible acquisition");
/// assert_eq!(handle, 42);
/// assert_eq!(semaphore.available_permits(), 0);
/// let second = Duration::from_secs(1);
/// let report = cleanup.close(CleanupBudget::new(second, second, second).unwrap()).await;
/// assert!(report.is_success());
/// assert_eq!(semaphore.available_permits(), 1);
/// # Ok(()) }
/// ```
pub async fn acquire_pair<T, E, A, Fut, F, Close>(slot: CleanupSlot<'_>, acquire: A) -> Result<T, E>
where
    A: FnOnce() -> Fut,
    Fut: Future<Output = Result<Acquired<T, F>, E>>,
    F: FnOnce() -> Close + Send + 'static,
    Close: Future<Output = Result<(), BoxError>> + Send + 'static,
{
    let handle;
    {
        let mut acquiring = pin!(acquire());
        let Acquired {
            handle: acquired,
            finalizer,
        } = poll_fn(|cx| acquiring.as_mut().poll(cx)).await?;
        handle = acquired;
        slot.register(finalizer);
    }
    Ok(handle)
}
