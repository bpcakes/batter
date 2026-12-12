#[cfg(feature = "serde")]
mod wire;

use std::{fmt, marker::PhantomData};

use thiserror::Error;

use crate::{
    decision::{Decision, ErrorCause, KillSwitchKey, Source, SourceVersion},
    digest::Revision,
    handle::{Flag, Handle, ModeFlag, ReleaseFlag},
    key::name_or_placeholder,
    value::FlagValue,
    version::Version,
    view::SnapshotView,
};

/// View source stored with a pin. Only a [`Test`](Self::Test) origin restricts replay to a
/// matching source.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PinOrigin {
    /// Taken in declared mode.
    Declared {
        /// The revision of what the process resolved.
        revision: Revision,
    },
    /// Taken before the first publication.
    NotLoaded {
        /// The revision of what the process resolved.
        revision: Revision,
    },
    /// Taken from a control-plane snapshot.
    ControlPlane {
        /// The snapshot's version.
        version: Version,
    },
    /// Taken from a snapshot restored from the last-good file.
    PersistedFile {
        /// The snapshot's version.
        version: Version,
    },
    /// Taken from injected test flags.
    Test {
        /// The injected version.
        version: Version,
    },
}

impl PinOrigin {
    /// The origin's class name, as a stored pin spells it.
    pub fn class(self) -> &'static str {
        match self {
            Self::Declared { .. } => "declared",
            Self::NotLoaded { .. } => "not_loaded",
            Self::ControlPlane { .. } => "control_plane",
            Self::PersistedFile { .. } => "persisted_file",
            Self::Test { .. } => "test",
        }
    }

    pub(crate) fn of(source: Source) -> Self {
        match source {
            Source::Declared { revision } => Self::Declared { revision },
            Source::NotLoaded { revision } => Self::NotLoaded { revision },
            Source::ControlPlane { version, .. } => Self::ControlPlane { version },
            Source::PersistedFile { version } => Self::PersistedFile { version },
            Source::Test { version, .. } => Self::Test { version },
            Source::Pinned { origin } => origin,
        }
    }

    pub(crate) fn version_text(self) -> SourceVersion {
        match self {
            Self::Declared { revision } | Self::NotLoaded { revision } => {
                SourceVersion::Revision(revision)
            }
            Self::ControlPlane { version }
            | Self::PersistedFile { version }
            | Self::Test { version } => SourceVersion::Version(version),
        }
    }
}

/// The view returned an error decision for a foreign or unowned flag, or an unready provider.
/// Pinning would persist a default that no caller chose.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("the flag cannot be pinned: its decision is an error ({})", .cause.error_type())]
pub struct Unpinnable {
    cause: ErrorCause,
}

impl Unpinnable {
    pub(crate) fn new(cause: ErrorCause) -> Self {
        Self { cause }
    }

    /// The decision's error.
    pub fn cause(&self) -> ErrorCause {
        self.cause
    }
}

/// Reason the running declaration refused a pin. Diagnostics omit stored pin text.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum PinRejection {
    /// The flag handle belongs to another catalog.
    #[error("the flag handle belongs to another catalog")]
    ForeignHandle,
    /// This process kind neither owns the flag nor is listed in its `pinned_by`.
    #[error("this process kind neither owns the flag nor may resolve its pins")]
    NotOwned,
    /// The pin's envelope version is not one this build reads.
    #[error("the pin's envelope version {v} is not supported")]
    UnsupportedVersion {
        /// The version the pin carries.
        v: u64,
    },
    /// The pin's shape is invalid, such as an origin whose fields disagree with
    /// its class.
    #[error("the pin is malformed")]
    Malformed,
    /// The pin names another flag.
    #[error("the pin names another flag")]
    KeyMismatch,
    /// The pin was taken for another kind of declaration.
    #[error("the pin was taken for another kind of declaration")]
    KindChanged,
    /// The pin was taken for another value type.
    #[error("the pin was taken for another value type")]
    ValueTypeChanged,
    /// The pin's variant is not declared by the running flag, such as a
    /// variant a newer build added.
    #[error("the pin's variant is not declared by the running flag")]
    UnknownVariant,
    /// A pin taken from test flags met a view that is not a test view.
    #[error("a test pin met a view that is not a test view")]
    TestProvenance,
    /// This process lacks settings required by the pinned variant. See
    /// [`BaseBuilder::settings_absent`](crate::low_level::BaseBuilder::settings_absent).
    #[error("the pin's variant requires settings this process lacks")]
    RequiresSettingsAbsent,
    /// The pinned value differs from the code default outside the flag’s `only_in` class. See
    /// [`BaseBuilder::outside_class`](crate::low_level::BaseBuilder::outside_class).
    #[error("the pin's variant is restricted to another environment class")]
    OutsideClass,
}

impl PinRejection {
    /// The closed cause this rejection's event and count use.
    pub fn cause(self) -> ErrorCause {
        match self {
            Self::ForeignHandle => ErrorCause::ForeignCatalog,
            Self::NotOwned => ErrorCause::NotOwned,
            Self::UnsupportedVersion { .. } => ErrorCause::PinUnsupportedVersion,
            Self::Malformed => ErrorCause::PinMalformed,
            Self::KeyMismatch => ErrorCause::PinKeyMismatch,
            Self::KindChanged => ErrorCause::PinKindChanged,
            Self::ValueTypeChanged => ErrorCause::PinValueTypeChanged,
            Self::UnknownVariant => ErrorCause::PinUnknownVariant,
            Self::TestProvenance => ErrorCause::PinTestProvenance,
            Self::RequiresSettingsAbsent => ErrorCause::PinRequiresSettingsAbsent,
            Self::OutsideClass => ErrorCause::PinOutsideClass,
        }
    }

    /// The semantic-convention `error.type` of the rejection's event.
    pub fn error_type(self) -> &'static str {
        self.cause().error_type()
    }
}

/// Replay checks the handle and stored pin against the running declaration before checking the
/// switch. An invalid pin can never produce [`Overridden`](Self::Overridden).
#[derive(Debug)]
#[must_use = "a pin resolution says whether the pinned decision may run"]
pub enum PinnedResolution<'v, T: FlagValue> {
    /// The pin cannot be replayed. The [`PinRefusal`] is the only way to read
    /// the flag live instead; dropping it defers.
    Incompatible(PinRefusal<'v, T>),
    /// The flag's governing kill switch is engaged in this view, so the
    /// decision is the code default with [`Layer::Override`](crate::Layer).
    Overridden {
        /// The code default, with reason `disabled`.
        decision: Decision<T>,
        /// The engaged governing switch.
        by: KillSwitchKey,
    },
    /// The pinned variant, with source [`Source::Pinned`] and reason `cached`.
    Honoured(Decision<T>),
}

impl<T: FlagValue> PinnedResolution<'_, T> {
    /// Why the pin was refused, if it was.
    pub fn rejection(&self) -> Option<PinRejection> {
        match self {
            Self::Incompatible(refusal) => Some(refusal.rejection()),
            Self::Overridden { .. } | Self::Honoured(_) => None,
        }
    }
}

/// A refused pin bound to the flag and view that rejected it. Consuming the refusal allows one
/// explicit live evaluation of that same flag.
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, CivilDate, Expiry, Pinned, PinnedResolution, PinRejection, SettingsPrefix,
///     Toggle,
///     low_level::BaseBuilder,
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
/// let fast_path = catalog.release_flag("fast_path", Toggle::Off, expiry).declare()?;
/// let new_checkout = catalog.release_flag("new_checkout", Toggle::Off, expiry).declare()?;
/// let base = BaseBuilder::new(catalog.build(), serving)?.finish();
/// let view = base.declared_view();
///
/// let wrong_row: Pinned<Toggle> = view.pin(&fast_path)?;
/// match view.resolve_pinned(&new_checkout, &wrong_row) {
///     PinnedResolution::Incompatible(refusal) => {
///         assert_eq!(refusal.rejection(), PinRejection::KeyMismatch);
///         assert_eq!(refusal.fall_back_to_live().value(), Toggle::Off);
///     }
///     _ => unreachable!("the pin names another flag"),
/// }
/// # Ok(())
/// # }
/// ```
///
/// ```compile_fail,E0451
/// use batter_flags_core::{PinRefusal, PinRejection, Toggle};
///
/// fn forge<'v>() -> PinRefusal<'v, Toggle> {
///     PinRefusal {
///         view: todo!(),
///         handle: todo!(),
///         default: todo!(),
///         rejection: PinRejection::Malformed,
///     }
/// }
/// ```
#[must_use = "a refused pin must be answered: read live or defer"]
pub struct PinRefusal<'v, T: FlagValue> {
    view: &'v SnapshotView,
    handle: Handle,
    default: T,
    rejection: PinRejection,
}

impl<'v, T: FlagValue> PinRefusal<'v, T> {
    pub(crate) fn new(
        view: &'v SnapshotView,
        handle: Handle,
        default: T,
        rejection: PinRejection,
    ) -> Self {
        Self {
            view,
            handle,
            default,
            rejection,
        }
    }

    /// Why the pin was refused.
    pub fn rejection(&self) -> PinRejection {
        self.rejection
    }

    /// Evaluates on the refusing view and emits a separate event. A pin-only reader receives
    /// the `not_owned` error decision.
    pub fn fall_back_to_live(self) -> Decision<T> {
        self.view.evaluate_handle(&self.handle, self.default)
    }
}

impl<T: FlagValue> fmt::Debug for PinRefusal<'_, T> {
    /// Shows the flag's key and the arm, never anything from the stored pin.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PinRefusal")
            .field("flag", &self.handle.key().as_str())
            .field("rejection", &self.rejection)
            .finish()
    }
}

/// A [`ReleaseFlag`] or [`ModeFlag`] whose decision can be pinned. Switches cannot implement
/// this sealed trait.
pub trait Pinnable: Flag {}

impl<T: FlagValue> Pinnable for ReleaseFlag<T> {}
impl<T: FlagValue> Pinnable for ModeFlag<T> {}

/// Versioned decision for replay. Unknown versions and variants produce a typed
/// [`PinRejection`] at replay. The entire envelope, including origin, participates in keyed
/// enqueue identity.
#[derive(Clone, Eq, PartialEq)]
pub struct Pinned<T: FlagValue> {
    repr: Repr,
    flag: PhantomData<fn() -> T>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum Repr {
    V1(V1),
    #[cfg(feature = "serde")]
    Unusable(wire::Unusable),
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct V1 {
    pub(crate) key: Box<str>,
    pub(crate) kind: Box<str>,
    pub(crate) value_type: Box<str>,
    pub(crate) variant: Box<str>,
    pub(crate) origin: PinOrigin,
}

impl<T: FlagValue> Pinned<T> {
    fn from_repr(repr: Repr) -> Self {
        Self {
            repr,
            flag: PhantomData,
        }
    }

    pub(crate) fn taken(
        (key, kind, value_type): (&str, &str, &str),
        variant: &str,
        origin: PinOrigin,
    ) -> Self {
        Self::from_repr(Repr::V1(V1 {
            key: Box::from(key),
            kind: Box::from(kind),
            value_type: Box::from(value_type),
            variant: Box::from(variant),
            origin,
        }))
    }

    pub(crate) fn body(&self) -> Result<&V1, PinRejection> {
        match &self.repr {
            Repr::V1(body) => Ok(body),
            #[cfg(feature = "serde")]
            Repr::Unusable(unusable) => Err(unusable.rejection()),
        }
    }

    /// The pinned flag's key as stored, or `None` for a pin this build cannot
    /// read.
    pub fn key(&self) -> Option<&str> {
        self.body().ok().map(|body| &*body.key)
    }

    /// The pinned variant as stored, or `None` for a pin this build cannot
    /// read.
    pub fn variant(&self) -> Option<&str> {
        self.body().ok().map(|body| &*body.variant)
    }

    /// The pin's origin, or `None` for a pin this build cannot read.
    pub fn origin(&self) -> Option<PinOrigin> {
        self.body().ok().map(|body| body.origin)
    }

    /// Whether two pins record the same decision: the same key and variant,
    /// whatever their origin. A pin this build cannot read records no decision
    /// and equals nothing.
    pub fn same_decision(&self, other: &Self) -> bool {
        match (self.body(), other.body()) {
            (Ok(left), Ok(right)) => left.key == right.key && left.variant == right.variant,
            _ => false,
        }
    }
}

impl<T: FlagValue> fmt::Debug for Pinned<T> {
    /// Shows the stored key and variant only when they are valid names:
    /// stored text is the application's and may be anything.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.body() {
            Ok(body) => formatter
                .debug_struct("Pinned")
                .field("key", &name_or_placeholder(&body.key))
                .field("variant", &name_or_placeholder(&body.variant))
                .field("origin", &body.origin.class())
                .finish(),
            Err(rejection) => formatter
                .debug_struct("Pinned")
                .field("unusable", &rejection)
                .finish(),
        }
    }
}
