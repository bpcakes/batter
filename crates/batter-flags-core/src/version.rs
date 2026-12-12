use std::fmt;

/// Counter for committed control-plane writes, starting at zero. After a restore, a write may
/// advance past reported versions within the jump limit. Use an audit identity to distinguish
/// histories.
///
/// ```
/// use batter_flags_core::Version;
///
/// let version = Version::new(41);
/// assert!(version < Version::new(42));
/// assert_eq!(version.get(), 41);
/// assert_eq!(version.to_string(), "41");
/// ```
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(transparent)
)]
pub struct Version(u64);

impl Version {
    /// A version from its counter value.
    pub const fn new(counter: u64) -> Self {
        Self(counter)
    }

    /// The counter value.
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}
