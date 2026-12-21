use crate::BoxError;
use std::{error::Error, fmt};

/// Dynamic error for protected initializers combining unrelated error types with `?`.
/// Retains any `Into<BoxError>` unchanged for [`Self::downcast_ref`] and
/// [`Self::into_inner`]. Formatting is fixed redacted text; `std::error::Error` is
/// implemented on [`super::InitializationError`]`<ApplicationError>` instead.
///
/// ```
/// use batter_core::startup::{ApplicationError, InitializationError};
///
/// fn parse(value: &str) -> Result<u16, ApplicationError> {
///     Ok(value.parse::<u16>()?)
/// }
///
/// let error = parse("not-a-port").unwrap_err();
/// assert!(error.downcast_ref::<std::num::ParseIntError>().is_some());
/// assert_eq!(error.to_string(), "application initialization failed");
/// let failure = InitializationError::Application(error);
/// let source = std::error::Error::source(&failure).unwrap();
/// assert!(source.is::<std::num::ParseIntError>());
/// ```
pub struct ApplicationError(BoxError);

impl<E: Into<BoxError>> From<E> for ApplicationError {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}

impl ApplicationError {
    /// Borrow the retained cause for trusted inspection.
    pub fn get_ref(&self) -> &(dyn Error + Send + Sync + 'static) {
        &*self.0
    }

    /// Borrow the retained cause as `C` if that is its concrete type.
    pub fn downcast_ref<C: Error + 'static>(&self) -> Option<&C> {
        self.0.downcast_ref()
    }

    /// Recover the retained cause.
    pub fn into_inner(self) -> BoxError {
        self.0
    }
}

impl fmt::Display for ApplicationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("application initialization failed")
    }
}

impl fmt::Debug for ApplicationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
