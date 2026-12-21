mod decide;
mod gate;
mod replay;

use std::{fmt, sync::Arc};

pub use self::gate::{GateReading, gate_switch};
use self::replay::Replay;
use crate::{
    base::{Base, BaseInner},
    decision::{Decision, Freshness, PrePublication, Reason, Source, SwitchState},
    events::{self, Evaluation, EventContext, Surface},
    handle::{Flag, Handle, KillSwitch},
    pin::{PinOrigin, PinRefusal, PinRejection, Pinnable, Pinned, PinnedResolution, Unpinnable},
    snapshot::{Provenance, Snapshot},
    value::FlagValue,
};

/// Why a view could not be built from a record or snapshot.
#[derive(Clone, Copy, Debug, Eq, thiserror::Error, PartialEq)]
pub enum ViewError {
    /// The record or snapshot belongs to another base.
    #[error("the snapshot was validated for another base")]
    ForeignSnapshot,
    /// The snapshot was read from the other source: a view names the source of
    /// its snapshot, so a file snapshot cannot back a control-plane view or the
    /// reverse.
    #[error("a {view} view cannot be built from a snapshot read from the {}", .found.as_str())]
    WrongProvenance {
        /// The view's source: `control_plane` or `persisted_file`.
        view: &'static str,
        /// Where the snapshot was read from.
        found: Provenance,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Loaded {
    ControlPlane,
    PersistedFile,
    Test,
}

enum Control {
    NotLoaded(PrePublication),
    Loaded {
        snapshot: Arc<Snapshot>,
        kind: Loaded,
    },
}

enum Mode {
    Declared,
    Control(Control),
}

/// Frozen evaluation context for a request, job or periodic run. The publisher asserts source
/// and freshness at capture. Evaluations use that same evidence throughout the view’s lifetime.
///
/// ```compile_fail,E0451
/// use batter_flags_core::SnapshotView;
///
/// fn forge() -> SnapshotView {
///     SnapshotView {
///         base: todo!(),
///         mode: todo!(),
///         freshness: todo!(),
///         context: todo!(),
///     }
/// }
/// ```
///
/// ```
/// use batter_flags_core::{
///     CatalogBuilder, CivilDate, Expiry, Flag, Layer, Reason, SettingsPrefix, Toggle,
///     low_level::BaseBuilder,
/// };
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut catalog, serving, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
/// let new_checkout = catalog.release_flag("new_checkout", Toggle::Off, expiry).declare()?;
///
/// let mut base = BaseBuilder::new(catalog.build(), serving)?;
/// base.flag(new_checkout.key(), "on")?;
/// let base = base.finish();
///
/// let decision = base.declared_view().evaluate(&new_checkout);
/// assert_eq!(decision.value(), Toggle::On);
/// assert_eq!(decision.reason(), Reason::Static);
/// assert_eq!(decision.layer(), &Layer::Entry);
/// # Ok(())
/// # }
/// ```
pub struct SnapshotView {
    base: Arc<BaseInner>,
    mode: Mode,
    freshness: Freshness,
    context: EventContext,
}

impl SnapshotView {
    fn new(base: &Base, mode: Mode, freshness: Freshness) -> Self {
        Self {
            base: Arc::clone(&base.inner),
            mode,
            freshness,
            context: EventContext::capture(),
        }
    }

    /// Where this view's decisions get their information.
    pub fn source(&self) -> Source {
        match &self.mode {
            Mode::Declared => Source::Declared {
                revision: self.base.revision,
            },
            Mode::Control(Control::NotLoaded(_)) => Source::NotLoaded {
                revision: self.base.revision,
            },
            Mode::Control(Control::Loaded { snapshot, kind }) => match kind {
                Loaded::ControlPlane => Source::ControlPlane {
                    version: snapshot.version,
                    freshness: self.freshness,
                },
                Loaded::PersistedFile => Source::PersistedFile {
                    version: snapshot.version,
                },
                Loaded::Test => Source::Test {
                    version: snapshot.version,
                    freshness: self.freshness,
                },
            },
        }
    }

    /// The freshness the publisher asserted at capture. Declared mode has no
    /// control plane and is always fresh.
    pub fn freshness(&self) -> Freshness {
        self.freshness
    }

    /// Evaluates one flag and emits one event. An unowned or foreign handle returns its code
    /// default with reason `error`.
    pub fn evaluate<F: Flag>(&self, flag: &F) -> Decision<F::Value> {
        self.evaluate_handle(flag.handle(), flag.code_default())
    }

    pub(crate) fn evaluate_handle<T: FlagValue>(&self, handle: &Handle, default: T) -> Decision<T> {
        let decision = self.flag_decision(handle, default, decide::Use::Evaluate);
        self.report(handle, &decision, Surface::Ordinary);
        decision
    }

    /// Reads a kill switch, and emits one evaluation event.
    pub fn switch(&self, switch: &KillSwitch) -> Decision<SwitchState> {
        let decision = self.switch_decision(switch);
        self.report(switch.handle(), &decision, Surface::Ordinary);
        decision
    }

    /// Pins the effective variant and its origin, including a code default forced by a
    /// governing switch. Replay checks the switch again.
    ///
    /// # Errors
    /// Returns [`Unpinnable`] for an error decision.
    pub fn pin<F: Pinnable>(&self, flag: &F) -> Result<Pinned<F::Value>, Unpinnable> {
        let handle = flag.handle();
        let default = flag.code_default();
        let decision = self.flag_decision(handle, default, decide::Use::Pin);
        self.report(handle, &decision, Surface::Ordinary);
        if let Some(cause) = decision.error() {
            return Err(Unpinnable::new(cause));
        }
        Ok(Pinned::taken(
            (
                flag.key().as_str(),
                handle.kind().as_str(),
                handle.value_type().as_str(),
            ),
            decision.variant(),
            PinOrigin::of(self.source()),
        ))
    }

    /// Replays a pin for an owner or authorized pin reader and emits one event. The handle,
    /// declaration and required settings must pass validation before a governing switch can
    /// override the pin.
    pub fn resolve_pinned<'v, F: Pinnable>(
        &'v self,
        flag: &F,
        pin: &Pinned<F::Value>,
    ) -> PinnedResolution<'v, F::Value> {
        let handle = flag.handle();
        match self.replay(flag, pin) {
            Replay::Rejected(rejection) => {
                self.report_rejection(handle, rejection);
                PinnedResolution::Incompatible(PinRefusal::new(
                    self,
                    handle.clone(),
                    flag.code_default(),
                    rejection,
                ))
            }
            Replay::Overridden { decision, by } => {
                self.report(handle, &decision, Surface::Ordinary);
                PinnedResolution::Overridden { decision, by }
            }
            Replay::Honoured(decision) => {
                self.report(handle, &decision, Surface::Ordinary);
                PinnedResolution::Honoured(decision)
            }
        }
    }

    fn report<T>(&self, handle: &Handle, decision: &Decision<T>, surface: Surface) {
        events::emit(
            &self.context,
            &self.base.tally,
            &self.base.catalog.digest,
            &Evaluation {
                key: handle.key().as_str(),
                variant: Some(decision.variant()),
                reason: decision.reason(),
                version: decision.source().version_text(),
                error: decision
                    .error()
                    .map(|cause| (cause, (handle.catalog(), handle.index()))),
                surface,
            },
        );
    }

    fn report_rejection(&self, handle: &Handle, rejection: PinRejection) {
        events::emit(
            &self.context,
            &self.base.tally,
            &self.base.catalog.digest,
            &Evaluation {
                key: handle.key().as_str(),
                variant: None,
                reason: Reason::Error,
                version: self.source().version_text(),
                error: Some((rejection.cause(), (handle.catalog(), handle.index()))),
                surface: Surface::Ordinary,
            },
        );
    }
}

impl fmt::Debug for SnapshotView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SnapshotView")
            .field("source", &self.source())
            .field("freshness", &self.freshness)
            .finish_non_exhaustive()
    }
}

impl Base {
    /// A view of declared mode: the settings read at startup, as
    /// [`Source::Declared`].
    pub fn declared_view(&self) -> SnapshotView {
        SnapshotView::new(self, Mode::Declared, Freshness::Fresh)
    }

    /// Captures [`Source::NotLoaded`] under `pre_publication`. The caller supplies freshness
    /// from registration so stale switch rules can apply before the first publication.
    pub fn not_loaded_view(
        &self,
        pre_publication: PrePublication,
        freshness: Freshness,
    ) -> SnapshotView {
        SnapshotView::new(
            self,
            Mode::Control(Control::NotLoaded(pre_publication)),
            freshness,
        )
    }

    /// Builds a [`Source::ControlPlane`] view with caller-supplied freshness.
    ///
    /// # Errors
    /// Rejects snapshots from another base or a persisted file.
    pub fn control_plane_view(
        &self,
        snapshot: &Arc<Snapshot>,
        freshness: Freshness,
    ) -> Result<SnapshotView, ViewError> {
        self.loaded_view(snapshot, Loaded::ControlPlane, freshness)
    }

    /// Builds a [`Source::PersistedFile`] view. Entries report `stale` because the file carries
    /// no clock.
    ///
    /// # Errors
    /// Rejects snapshots from another base or the control plane.
    pub fn persisted_file_view(
        &self,
        snapshot: &Arc<Snapshot>,
        freshness: Freshness,
    ) -> Result<SnapshotView, ViewError> {
        self.loaded_view(snapshot, Loaded::PersistedFile, freshness)
    }

    /// Builds a [`Source::Test`] view from either provenance. Only test views replay test pins.
    ///
    /// # Errors
    /// Returns [`ViewError::ForeignSnapshot`] for another base’s snapshot.
    pub fn test_view(
        &self,
        snapshot: &Arc<Snapshot>,
        freshness: Freshness,
    ) -> Result<SnapshotView, ViewError> {
        self.loaded_view(snapshot, Loaded::Test, freshness)
    }

    fn loaded_view(
        &self,
        snapshot: &Arc<Snapshot>,
        kind: Loaded,
        freshness: Freshness,
    ) -> Result<SnapshotView, ViewError> {
        if !Arc::ptr_eq(&self.inner, &snapshot.base) {
            return Err(ViewError::ForeignSnapshot);
        }
        let required = match kind {
            Loaded::ControlPlane => Some(("control_plane", Provenance::ControlPlane)),
            Loaded::PersistedFile => Some(("persisted_file", Provenance::LastGoodFile)),
            Loaded::Test => None,
        };
        if let Some((view, required)) = required
            && snapshot.provenance() != required
        {
            return Err(ViewError::WrongProvenance {
                view,
                found: snapshot.provenance(),
            });
        }
        Ok(SnapshotView::new(
            self,
            Mode::Control(Control::Loaded {
                snapshot: Arc::clone(snapshot),
                kind,
            }),
            freshness,
        ))
    }
}
