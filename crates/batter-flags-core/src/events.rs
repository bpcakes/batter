use std::{collections::HashSet, sync::Mutex};

use tracing::{Dispatch, Span, span::Id};

use crate::{
    decision::{ErrorCause, Reason, SourceVersion},
    digest::CatalogDigest,
    vocabulary::CatalogId,
};

pub(crate) const TARGET: &str = "batter::flags";

pub(crate) const PROVIDER: &str = "batter-flags";

// An explicit absent parent keeps root captures at the root even when evaluation runs inside
// another span.
pub(crate) struct EventContext {
    dispatch: Dispatch,
    parent: Span,
}

impl EventContext {
    pub(crate) fn capture() -> Self {
        Self {
            dispatch: tracing::dispatcher::get_default(Dispatch::clone),
            parent: Span::current(),
        }
    }

    fn scope<R>(&self, emit: impl FnOnce(Option<Id>) -> R) -> R {
        tracing::dispatcher::with_default(&self.dispatch, || emit(self.parent.id()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Surface {
    Ordinary,
    GateReleased,
    GateEngaged,
}

pub(crate) type HandleId = (CatalogId, usize);

pub(crate) struct Evaluation<'a> {
    pub(crate) key: &'a str,
    pub(crate) variant: Option<&'a str>,
    pub(crate) reason: Reason,
    pub(crate) version: SourceVersion,
    pub(crate) error: Option<(ErrorCause, HandleId)>,
    pub(crate) surface: Surface,
}

#[derive(Clone, Copy)]
enum Severity {
    Warn,
    Info,
    Debug,
}

enum Occurrence {
    First,
    Repeat,
}

#[derive(Default)]
pub(crate) struct ErrorTally {
    state: Mutex<TallyState>,
}

#[derive(Default)]
struct TallyState {
    reported: HashSet<(HandleId, ErrorCause)>,
    counts: [u64; ErrorCause::ALL.len()],
}

impl ErrorTally {
    fn record(&self, handle: HandleId, cause: ErrorCause) -> Occurrence {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.counts[cause.index()] += 1;
        if state.reported.insert((handle, cause)) {
            Occurrence::First
        } else {
            Occurrence::Repeat
        }
    }

    pub(crate) fn count(&self, cause: ErrorCause) -> u64 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.counts[cause.index()]
    }
}

pub(crate) fn emit(
    context: &EventContext,
    tally: &ErrorTally,
    set: &CatalogDigest,
    evaluation: &Evaluation<'_>,
) {
    let severity = match evaluation.error {
        Some((cause, handle)) => match tally.record(handle, cause) {
            Occurrence::First => Severity::Warn,
            Occurrence::Repeat => Severity::Debug,
        },
        None => match evaluation.surface {
            Surface::GateEngaged => Severity::Info,
            Surface::Ordinary | Surface::GateReleased => Severity::Debug,
        },
    };
    context.scope(|parent| fire(severity, parent, set, evaluation));
}

macro_rules! evaluation_event {
    ($level:expr, $parent:expr, $set:expr, $evaluation:expr) => {
        tracing::event!(
            name: "feature_flag.evaluation",
            target: TARGET,
            parent: $parent,
            $level,
            feature_flag.key = $evaluation.key,
            feature_flag.result.variant = $evaluation.variant,
            feature_flag.result.reason = $evaluation.reason.as_str(),
            feature_flag.version = tracing::field::display(&$evaluation.version),
            feature_flag.set.id = tracing::field::display($set),
            feature_flag.provider.name = PROVIDER,
            error.r#type = $evaluation.error.map(|(cause, _)| cause.error_type()),
            batter.flags.cause = $evaluation.error.and_then(|(cause, _)| cause.handle_cause()),
        )
    };
}

fn fire(severity: Severity, parent: Option<Id>, set: &CatalogDigest, evaluation: &Evaluation<'_>) {
    match severity {
        Severity::Warn => at_warn(parent, set, evaluation),
        Severity::Info => at_info(parent, set, evaluation),
        Severity::Debug => at_debug(parent, set, evaluation),
    }
}

// Keep one event expansion per function. Unified tracing features can push a combined expansion
// past the workspace lint limit.
fn at_warn(parent: Option<Id>, set: &CatalogDigest, evaluation: &Evaluation<'_>) {
    evaluation_event!(tracing::Level::WARN, parent, set, evaluation);
}

fn at_info(parent: Option<Id>, set: &CatalogDigest, evaluation: &Evaluation<'_>) {
    evaluation_event!(tracing::Level::INFO, parent, set, evaluation);
}

fn at_debug(parent: Option<Id>, set: &CatalogDigest, evaluation: &Evaluation<'_>) {
    evaluation_event!(tracing::Level::DEBUG, parent, set, evaluation);
}
