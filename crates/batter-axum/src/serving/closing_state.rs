use super::{HttpClosing, body::Mark};
use batter_core::lifecycle::ShutdownSignal;
use std::sync::{Arc, Mutex};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

// How far the connection's latest request has got.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Phase {
    #[default]
    Idle,
    // Routed, without an answer yet.
    Open,
    // Has an answer that Hyper has not been given.
    Answered,
    // Hyper takes the answer's body.
    Answering,
    // Hyper has the whole answer and may not have written all of it.
    Encoded,
    // All of the last answer has left Hyper.
    Out,
}

// What the connection does with Hyper next.
#[derive(PartialEq)]
pub(super) enum Turn {
    Poll,
    // Hyper is told that the exchange in flight is its last, and then polled.
    Tell,
    // The connection is over.
    Over,
}

#[derive(Default)]
struct State {
    phase: Phase,
    // No request is routed after this one. Never cleared.
    last: bool,
    // Hyper has been told so.
    told: bool,
    // The peer has sent what no route was given: a request Hyper parsed, or
    // bytes kept from it.
    unrouted: bool,
    upload: Arc<Mark>,
}

#[derive(Clone)]
pub(super) struct Exchange {
    notice: HttpClosing,
    stop: CancellationToken,
    shutdown: ShutdownSignal,
    state: Arc<Mutex<State>>,
}

impl Exchange {
    pub(super) fn new(
        notice: HttpClosing,
        stop: CancellationToken,
        shutdown: ShutdownSignal,
    ) -> Self {
        Self {
            notice,
            stop,
            shutdown,
            state: Arc::default(),
        }
    }

    pub(super) fn noticed(&self) -> WaitForCancellationFuture<'_> {
        self.notice.0.cancelled()
    }

    pub(super) fn stopped(&self) -> WaitForCancellationFuture<'_> {
        self.stop.cancelled()
    }

    fn draining(&self) -> bool {
        self.shutdown.is_draining() || self.stop.is_cancelled()
    }

    pub(super) fn retiring(&self) -> bool {
        self.notice.is_closing() || self.draining()
    }

    // Before each turn of Hyper: what a retirement means for where it stands.
    pub(super) fn turn(&self) -> Turn {
        let mut state = crate::lock(&self.state);
        // An answered connection is not kept for an upload still arriving.
        let idle = state.phase == Phase::Idle;
        let over = idle && (self.draining() || self.retiring() && state.upload.is_arriving());
        if over || state.phase == Phase::Out {
            return Turn::Over;
        }
        state.last |= !idle && self.retiring();
        // Before Hyper is given the answer, or once it has the whole of it. Not
        // in between: told then, it can stop reading the upload, which a peer may
        // have to finish before it takes the answer.
        let tells = matches!(state.phase, Phase::Answered | Phase::Encoded);
        if !tells || !state.last || state.told {
            return Turn::Poll;
        }
        state.told = true;
        Turn::Tell
    }

    pub(super) fn is_told(&self) -> bool {
        crate::lock(&self.state).told
    }

    pub(super) fn is_out(&self) -> bool {
        crate::lock(&self.state).phase == Phase::Out
    }

    pub(super) fn unrouted(&self) {
        crate::lock(&self.state).unrouted = true;
    }

    // At a request's first poll. An idle connection takes one more request after
    // a notice and none in drain.
    pub(super) fn admit(&self, upload: Arc<Mark>) -> bool {
        let mut state = crate::lock(&self.state);
        let too_late = match state.phase {
            Phase::Idle => self.draining(),
            _ => self.retiring(),
        };
        if state.last || too_late {
            state.last = true;
            return false;
        }
        state.phase = Phase::Open;
        state.unrouted = false;
        state.upload = upload;
        true
    }

    pub(super) fn end_here(&self) {
        crate::lock(&self.state).last = true;
    }

    pub(super) fn is_last(&self) -> bool {
        crate::lock(&self.state).last
    }

    pub(super) fn answered(&self) {
        crate::lock(&self.state).phase = Phase::Answered;
    }

    pub(super) fn answering(&self) {
        crate::lock(&self.state).phase = Phase::Answering;
    }

    pub(super) fn encoded(&self) {
        let mut state = crate::lock(&self.state);
        if state.phase == Phase::Answering {
            state.phase = Phase::Encoded;
        }
    }

    // Hyper flushes its transport only with nothing left to write itself.
    pub(super) fn flushed(&self) {
        let mut state = crate::lock(&self.state);
        if state.phase == Phase::Encoded {
            state.last |= self.retiring();
            state.phase = if state.last { Phase::Out } else { Phase::Idle };
        }
    }

    // The last answer is whole inside Hyper: it is taken from it at once.
    pub(super) fn hands_over(&self) -> bool {
        let mut state = crate::lock(&self.state);
        state.last |= state.phase == Phase::Encoded && self.retiring();
        state.last && matches!(state.phase, Phase::Encoded | Phase::Out)
    }

    // Hyper drops the rest of an answer at the peer's end of file. Only an upload
    // still arriving has to hear of it.
    pub(super) fn hides_end(&self) -> bool {
        let state = crate::lock(&self.state);
        matches!(state.phase, Phase::Answered | Phase::Answering)
            && (state.last || self.retiring())
            && !state.upload.is_arriving()
    }

    // The peer may still be sending what nobody here has read.
    pub(super) fn unread(&self) -> bool {
        let state = crate::lock(&self.state);
        state.unrouted || !state.upload.is_whole()
    }
}
