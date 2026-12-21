use std::fmt;

use crate::{
    declaration::{Entry, SafeState},
    digest::Revision,
    key::FlagKey,
    pin::PinOrigin,
    version::Version,
};

/// The state a kill switch serves.
///
/// ```
/// use batter_flags_core::{SafeState, SwitchState};
///
/// assert_eq!(SwitchState::from(SafeState::Engaged), SwitchState::Engaged);
/// assert_eq!(SwitchState::Released.as_str(), "released");
/// assert!(SwitchState::Engaged.is_engaged());
/// ```
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum SwitchState {
    /// The switch is tripped: what it gates is disabled.
    Engaged,
    /// The switch is not tripped.
    Released,
}

impl SwitchState {
    /// The state's wire name, as stored rows and decisions spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Engaged => "engaged",
            Self::Released => "released",
        }
    }

    /// Whether the switch is tripped.
    pub fn is_engaged(self) -> bool {
        self == Self::Engaged
    }

    pub(crate) fn safe_for(entry: &Entry) -> Self {
        entry.safe_state.map_or(Self::Released, Self::from)
    }
}

impl From<SafeState> for SwitchState {
    fn from(safe: SafeState) -> Self {
        match safe {
            SafeState::Engaged => Self::Engaged,
            SafeState::Released => Self::Released,
        }
    }
}

/// OpenTelemetry `feature_flag.result.reason` derived from the source, serving layer, freshness
/// and load policy.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Reason {
    /// A published or declared value was served as it stands.
    Static,
    /// No layer supplied a value, so the declared base was served.
    Default,
    /// A governing kill switch is engaged: the flag serves its code default.
    Disabled,
    /// A pinned decision was replayed.
    Cached,
    /// The value is old: the view is stale, the source is a persisted file, or
    /// a held kill switch kept its last published state.
    Stale,
    /// The evaluation could not be answered; the decision carries its
    /// [`ErrorCause`].
    Error,
}

impl Reason {
    /// The semantic-convention value of `feature_flag.result.reason`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Default => "default",
            Self::Disabled => "disabled",
            Self::Cached => "cached",
            Self::Stale => "stale",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Freshness asserted by the publisher at capture. Evaluation reads no clock and applies each
/// switch’s stale rule to a stale view.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Freshness {
    /// A control-plane read confirmed the snapshot within the maximum age.
    Fresh,
    /// No read has confirmed the snapshot within the maximum age.
    Stale,
}

/// How a view captured before the first publication treats its decisions.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PrePublication {
    /// The process serves its declared base until something is published.
    ServeDefaults,
    /// The process is not ready: decisions report `provider_not_ready`.
    Unready,
}

/// The key of a kill switch, as a layer and a pin resolution name it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct KillSwitchKey(FlagKey);

impl KillSwitchKey {
    pub(crate) fn new(key: FlagKey) -> Self {
        Self(key)
    }

    /// The switch's key.
    pub fn as_key(&self) -> &FlagKey {
        &self.0
    }

    /// The switch's key text.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for KillSwitchKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0.as_str())
    }
}

/// Source layer of a decision. A published entry overrides a flag’s base. A switch’s settings
/// floor and stale rule can override its stored state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Layer {
    /// A declared setting or a published entry supplied the value.
    Entry,
    /// The declared base supplied it: the code default, or a setting's
    /// literal while a control plane is the source.
    Base,
    /// A held kill switch kept the state it last published.
    Held {
        /// The version of the snapshot that last served the state as
        /// published, not the version its row was last written at.
        since: Version,
    },
    /// The kill switch's settings floor engaged it.
    Floor,
    /// The view is stale and the switch's rule engaged it.
    StaleRule,
    /// A governing kill switch is engaged, so the flag serves its code default.
    Override {
        /// The engaged governing switch.
        by: KillSwitchKey,
    },
}

/// Origin asserted by the view’s publisher. A loaded view reports its version for every
/// decision, including values supplied by another layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    /// Declared mode: the settings read at startup.
    Declared {
        /// The revision of what the process resolved.
        revision: Revision,
    },
    /// A control plane is configured but nothing is published yet.
    NotLoaded {
        /// The revision of what the process resolved.
        revision: Revision,
    },
    /// A snapshot loaded from the control plane.
    ControlPlane {
        /// The snapshot's version.
        version: Version,
        /// Whether a read confirmed it recently.
        freshness: Freshness,
    },
    /// A snapshot restored from the last-good file.
    PersistedFile {
        /// The snapshot's version.
        version: Version,
    },
    /// A pinned decision, replayed.
    Pinned {
        /// Where the pin was taken. It is data the application stored, never a
        /// control-plane fact.
        origin: PinOrigin,
    },
    /// Injected test flags.
    Test {
        /// The injected version.
        version: Version,
        /// The injected freshness.
        freshness: Freshness,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SourceVersion {
    Version(Version),
    Revision(Revision),
}

impl fmt::Display for SourceVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version(version) => version.fmt(formatter),
            Self::Revision(revision) => revision.fmt(formatter),
        }
    }
}

impl Source {
    pub(crate) fn version_text(&self) -> SourceVersion {
        match *self {
            Self::Declared { revision } | Self::NotLoaded { revision } => {
                SourceVersion::Revision(revision)
            }
            Self::ControlPlane { version, .. }
            | Self::PersistedFile { version }
            | Self::Test { version, .. } => SourceVersion::Version(version),
            Self::Pinned { origin } => origin.version_text(),
        }
    }
}

/// Cause of a [`Reason::Error`] decision or refused pin. Evaluation events and counters share
/// this vocabulary with [`PinRejection`](crate::PinRejection).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ErrorCause {
    /// The handle belongs to another catalog.
    ForeignCatalog,
    /// This process kind does not own the declaration.
    NotOwned,
    /// A control plane is configured, nothing is published and the load policy
    /// withholds readiness.
    ProviderNotReady,
    /// A pin's envelope version is not one this build reads.
    PinUnsupportedVersion,
    /// A pin's shape is invalid.
    PinMalformed,
    /// A pin names another flag.
    PinKeyMismatch,
    /// A pin was taken for another kind of declaration.
    PinKindChanged,
    /// A pin was taken for another value type.
    PinValueTypeChanged,
    /// A pin's variant is not declared by the running flag.
    PinUnknownVariant,
    /// A test pin met a view that is not a test view.
    PinTestProvenance,
    /// A pin's variant requires settings the replaying process lacks.
    PinRequiresSettingsAbsent,
    /// A pin selects a variant other than the code default of a flag
    /// restricted to an environment class the replaying process runs outside.
    PinOutsideClass,
}

impl ErrorCause {
    /// Every cause, in declaration order.
    pub const ALL: [Self; 12] = [
        Self::ForeignCatalog,
        Self::NotOwned,
        Self::ProviderNotReady,
        Self::PinUnsupportedVersion,
        Self::PinMalformed,
        Self::PinKeyMismatch,
        Self::PinKindChanged,
        Self::PinValueTypeChanged,
        Self::PinUnknownVariant,
        Self::PinTestProvenance,
        Self::PinRequiresSettingsAbsent,
        Self::PinOutsideClass,
    ];

    /// The semantic-convention `error.type` of an evaluation with this cause.
    pub fn error_type(self) -> &'static str {
        match self {
            Self::ForeignCatalog | Self::NotOwned => "flag_not_found",
            Self::ProviderNotReady => "provider_not_ready",
            Self::PinKeyMismatch | Self::PinKindChanged | Self::PinValueTypeChanged => {
                "type_mismatch"
            }
            Self::PinUnsupportedVersion | Self::PinMalformed | Self::PinUnknownVariant => {
                "parse_error"
            }
            Self::PinTestProvenance | Self::PinRequiresSettingsAbsent | Self::PinOutsideClass => {
                "general"
            }
        }
    }

    /// The `batter.flags.cause` an event adds beside `flag_not_found`:
    /// `foreign_catalog` or `not_owned`. Other causes add none.
    pub fn handle_cause(self) -> Option<&'static str> {
        match self {
            Self::ForeignCatalog => Some("foreign_catalog"),
            Self::NotOwned => Some("not_owned"),
            _ => None,
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

/// A view’s evaluation result, tying the served value and variant to their reason, layer and
/// source.
///
/// ```compile_fail,E0451
/// use batter_flags_core::{Decision, SwitchState};
///
/// let _decision = Decision::<SwitchState> {
///     value: todo!(),
///     variant: todo!(),
///     reason: todo!(),
///     source: todo!(),
///     layer: todo!(),
///     error: todo!(),
/// };
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decision<T> {
    value: T,
    variant: &'static str,
    reason: Reason,
    source: Source,
    layer: Layer,
    error: Option<ErrorCause>,
}

impl<T> Decision<T> {
    pub(crate) fn served(
        (value, variant): (T, &'static str),
        reason: Reason,
        source: Source,
        layer: Layer,
    ) -> Self {
        debug_assert!(reason != Reason::Error, "an error carries its cause");
        Self {
            value,
            variant,
            reason,
            source,
            layer,
            error: None,
        }
    }

    pub(crate) fn failed(
        (value, variant): (T, &'static str),
        cause: ErrorCause,
        source: Source,
        layer: Layer,
    ) -> Self {
        Self {
            value,
            variant,
            reason: Reason::Error,
            source,
            layer,
            error: Some(cause),
        }
    }

    /// The variant name of the value: a flag value's variant, or `engaged` or
    /// `released`.
    pub fn variant(&self) -> &'static str {
        self.variant
    }

    /// Why the decision has its value.
    pub fn reason(&self) -> Reason {
        self.reason
    }

    /// Where the decision's information came from.
    pub fn source(&self) -> Source {
        self.source
    }

    /// The layer that supplied the value.
    pub fn layer(&self) -> &Layer {
        &self.layer
    }

    /// The cause of an error decision, and only of one: `Some` exactly when
    /// the reason is [`Reason::Error`].
    pub fn error(&self) -> Option<ErrorCause> {
        self.error
    }
}

impl<T: Copy> Decision<T> {
    /// The decided value.
    pub fn value(&self) -> T {
        self.value
    }
}
