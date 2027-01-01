use super::{HttpClosing, Refused};
use axum::{
    http::{
        HeaderMap, Version,
        header::{CONNECTION, CONTENT_LENGTH},
    },
    response::Response,
};
use batter_core::lifecycle::ShutdownSignal;
use http_body::Body as _;
use std::sync::{Arc, Mutex};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

// Where the connection's latest routed request stands.
#[derive(Clone, Copy, Default, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Handling,
    // An answer exists and is not yet wholly on the transport.
    Sending,
    // The answer is on the transport, and the connection is not idle again.
    Answered,
}

// How much of the latest routed request's body has reached its reader.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Received {
    #[default]
    Whole,
    Arriving,
    // Nothing here will read the rest, which may still be on its way.
    Abandoned,
}

#[derive(Default)]
struct State {
    phase: Phase,
    upload: Received,
    // Tells an upload that outlived its request from the current one.
    request: u64,
    // Hyper has not let go of the answer body.
    answer_held: bool,
    // The connection's one closing answer is chosen: no later request is routed.
    // Set only in retirement or on a refused switch, and never cleared.
    closing: bool,
    // The peer has sent what no route was given, and may send more.
    unrouted: bool,
    // Hyper ends the connection after this exchange without being told to.
    last_anyway: bool,
}

impl State {
    fn peer_may_send(&self) -> bool {
        self.unrouted || self.upload != Received::Whole
    }
}

// What a request asks of the connection that admits it.
pub(super) enum Asked {
    Serve,
    Switch,
}

// What Hyper does with the connection after an exchange, left to itself. Telling
// it to end one it ends anyway, with the answer encoded, stops it reading an
// upload still arriving.
#[derive(Clone, Copy)]
pub(super) enum KeepAlive {
    Kept,
    // HTTP/1.0, which is kept only behind an answer of known length.
    IfSized,
    Ends,
}

impl KeepAlive {
    pub(super) fn asked(version: Version, headers: &HeaderMap) -> Self {
        match version {
            _ if says(headers, "close") => Self::Ends,
            Version::HTTP_10 if says(headers, "keep-alive") => Self::IfSized,
            Version::HTTP_10 => Self::Ends,
            _ => Self::Kept,
        }
    }

    pub(super) fn after(self, answer: &Response) -> Self {
        let headers = answer.headers();
        let sized =
            headers.contains_key(CONTENT_LENGTH) || answer.body().size_hint().exact().is_some();
        match self {
            _ if says(headers, "close") || answer.version() == Version::HTTP_10 => Self::Ends,
            Self::IfSized if !sized => Self::Ends,
            kept => kept,
        }
    }
}

fn says(headers: &HeaderMap, token: &str) -> bool {
    headers.get_all(CONNECTION).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            let mut tokens = value.split(',');
            tokens.any(|found| found.trim().eq_ignore_ascii_case(token))
        })
    })
}

// Decides which requests a connection takes and when it closes, all under one
// lock that no call into Hyper, the router or the transport is made with.
#[derive(Clone)]
pub(super) struct Exchanges {
    notice: HttpClosing,
    // Cancelled when the accept loop stops; `shutdown` shows drain before that.
    stop: CancellationToken,
    shutdown: ShutdownSignal,
    state: Arc<Mutex<State>>,
}

impl Exchanges {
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

    fn retiring(&self) -> bool {
        self.notice.is_closing() || self.draining()
    }

    // Idle again once the answer is away and no upload is arriving. An exchange
    // that retirement finds unsettled is the closing one.
    fn settle(&self, state: &mut State) {
        if state.phase == Phase::Answered {
            state.closing |= self.retiring();
            if !state.closing && state.upload != Received::Arriving {
                state.phase = Phase::Idle;
            }
        }
    }

    // Hyper can parse a request long before it asks for the answer, and reads
    // past one it will not be given.
    pub(super) fn unrouted(&self) {
        crate::lock(&self.state).unrouted = true;
    }

    // Weighed at a request's first poll, when it would reach its route: Hyper
    // can call for one long before. `None` turns it away for good. An idle
    // connection still takes one request after a notice, none in drain.
    pub(super) fn admit(&self, asked: Asked, body: Received) -> Option<u64> {
        let mut state = crate::lock(&self.state);
        let too_late = match state.phase {
            Phase::Idle => self.draining(),
            _ => self.retiring(),
        };
        if state.closing || too_late {
            state.closing = true;
            return None;
        }
        state.unrouted = false;
        state.request += 1;
        state.phase = Phase::Handling;
        state.closing = matches!(asked, Asked::Switch) || self.retiring();
        state.upload = body;
        Some(state.request)
    }

    // Returns whether this answer is the connection's closing one.
    pub(super) fn answered(&self, answer: &Response, keep_alive: KeepAlive) -> bool {
        let refused = answer.extensions().get::<Refused>().is_some();
        let mut state = crate::lock(&self.state);
        state.closing |= refused || self.retiring();
        state.phase = Phase::Sending;
        state.answer_held = true;
        state.last_anyway = matches!(keep_alive, KeepAlive::Ends);
        state.closing
    }

    pub(super) fn answer_dropped(&self) {
        crate::lock(&self.state).answer_held = false;
    }

    // A flush succeeds only once Hyper has written all it encoded, so an answer
    // it has let go of is then wholly on the transport.
    pub(super) fn flushed(&self) {
        let mut state = crate::lock(&self.state);
        if state.phase == Phase::Sending && !state.answer_held {
            state.phase = Phase::Answered;
            self.settle(&mut state);
        }
    }

    pub(super) fn upload_ended(&self, request: u64, received: Received) {
        let mut state = crate::lock(&self.state);
        if state.request == request && state.upload == Received::Arriving {
            state.upload = received;
            self.settle(&mut state);
        }
    }

    // Hyper drops the rest of an answer on seeing the peer's end of file, and no
    // request follows a closing answer: neither is read once one is on its way.
    // An arriving upload is.
    pub(super) fn holds_reads(&self) -> bool {
        let state = crate::lock(&self.state);
        (state.closing || self.retiring())
            && matches!(state.phase, Phase::Sending | Phase::Answered)
            && state.upload != Received::Arriving
    }

    // Once the closing answer is away, all Hyper has left to write is its own
    // reply to bytes it had already read.
    pub(super) fn holds_writes(&self) -> bool {
        let state = crate::lock(&self.state);
        state.phase == Phase::Answered && (state.closing || self.retiring())
    }

    // An answer in flight at retirement after which Hyper means to read on: it
    // was produced before, and neither it nor its request ends the connection.
    pub(super) fn hyper_would_read_on(&self) -> bool {
        let state = crate::lock(&self.state);
        state.phase == Phase::Sending && !state.closing && !state.last_anyway && self.retiring()
    }

    // Some once the connection is to close now, saying whether the peer may
    // still be sending. Drain closes an idle connection; a notice leaves it one
    // answer. An answered one is not kept for an upload still arriving.
    pub(super) fn over(&self) -> Option<bool> {
        let state = crate::lock(&self.state);
        let over = match state.phase {
            // Hyper keeps a connection only with a dropped body read out, so the
            // upload's mark says nothing about what is still to come.
            Phase::Idle => return self.draining().then_some(state.unrouted),
            Phase::Answered => state.closing || self.retiring(),
            Phase::Handling | Phase::Sending => false,
        };
        over.then(|| state.peer_may_send())
    }

    pub(super) fn peer_may_send(&self) -> bool {
        crate::lock(&self.state).peer_may_send()
    }

    // Only a connection this server ends early is read after its close.
    pub(super) fn discards(&self) -> bool {
        self.retiring() || crate::lock(&self.state).closing
    }
}
