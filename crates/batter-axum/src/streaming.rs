//! A library-owned lifetime for a response whose body outlives its handler.
//!
//! Admission's boundary ends when a response is constructed: the request
//! context is cancelled, the completion event is emitted and Hyper polls the
//! body on its own connection task. [`AdmittedRequest::into_streaming_response`]
//! gives that body an owner of its own instead.

mod budget;
mod end;
mod poll;
mod scope;
mod start;
mod yielded;

pub use budget::BodyBudget;
pub use scope::BodyScope;
pub(crate) use start::BodyStart;

use crate::{
    AdmittedRequest, CorrelationId, admitted::Admission, observation::ObservationState, unwind,
};
use axum::{
    body::{Body, Bytes, HttpBody},
    response::{IntoResponse, Response},
};
use batter_core::operation::{OperationOwner, RootDeadline};
use end::{BodyEnd, BodyInterrupted, WaitingFor, Wake};
use http_body::{Frame, SizeHint};
use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::time::Instant;

impl AdmittedRequest {
    /// Build a response whose body the library owns after the handler returns.
    ///
    /// Use this for every body that is still being produced when the handler
    /// returns: server-sent events, a chunked export, a proxied download. The
    /// request's own context is cancelled at that moment, so a stream that
    /// kept [`Self::context`] would find its first step already interrupted.
    /// `build` instead receives a [`BodyScope`] and returns anything that is
    /// [`IntoResponse`]; the body of that response is then owned:
    ///
    /// - Its context lives until the body ends, `budget`'s total bound passes
    ///   or the process forces cancellation. It starts from this request's
    ///   admission, so a body that begins during drain is not refused.
    /// - Poll the body inside a Tokio runtime with time enabled. This applies
    ///   to in-process consumers as well as native servers. A pending source
    ///   or a nonterminal empty frame needs a timer. Without an entered
    ///   time-enabled runtime, creating that timer panics, the body cancels
    ///   its scope, and the poll resumes the panic.
    /// - A wait for the next frame longer than `budget`'s idle bound, the total
    ///   bound and forced cancellation each end the body with an error. Both
    ///   bounds are checked before and after each poll of the source, so a frame
    ///   ready or returned only after its wait expired is never accepted, and
    ///   an error returned then is reported as that bound; such a rejected
    ///   answer is destroyed like the body, below. A wait starts with the poll
    ///   that first asks for the next frame, so synchronous work the source
    ///   does inside that poll counts; a poll that never returns cannot be
    ///   ended. A ready source answer (data, trailers, EOF or error) must
    ///   finish preparation and release the previous pending wait within both
    ///   bounds. Once a terminal answer is accepted, the completion event and
    ///   source teardown follow.
    ///   An empty data frame is no progress: it does not restart the
    ///   idle wait. The first empty frame schedules an immediate retry. Further
    ///   empty frames in that same wait schedule a retry after one millisecond, bounded by the
    ///   existing deadlines. A final one ends the message only if destroying it
    ///   and asking the source for its end stayed inside both bounds. Each
    ///   of these ends the body with an error at a poll: the library wakes
    ///   a poll it left pending. If another Tokio runtime polls the body, its
    ///   timers move to that runtime with their original absolute deadlines.
    ///   A holder not waiting on a poll meets the bound
    ///   at its next poll, and a body that is not polled again ends only
    ///   when it is destroyed, by the outcome rule below, which reads
    ///   cancellation and the total bound, not the idle bound. What the peer
    ///   sees after such an error is the transport's to decide. In the
    ///   HTTP/1.1 cases exercised, a response sent chunked and one framed
    ///   by a `Content-Length` its body had not yet produced, Hyper ended
    ///   the connection without completing the message. Over HTTP/1.0,
    ///   which Hyper answers an HTTP/1.0 request in, a response sent
    ///   without a `Content-Length` ends when the connection closes, so
    ///   that peer cannot tell the truncation from the message's end: make
    ///   sure the response carries a `Content-Length` where an HTTP/1.0
    ///   peer must detect it.
    /// - The application source is polled, queried and destroyed under
    ///   the dispatcher and span current at hand-over, on whichever task the
    ///   transport uses. When no span is current, the adapter creates a root
    ///   `batter.http.body` span carrying the request ID. Subscriber filters
    ///   determine whether it is recorded. Uniquely mutable data passes through
    ///   directly. Other data and all trailer values are copied within the frame
    ///   budget. Classify source errors in the producer. The transport receives
    ///   `response body ended: failed`. The completion event and the
    ///   request span itself stay with the request's subscriber even if the
    ///   handler switched subscribers before this call: the subscriber that
    ///   owns the span the request's observer published, which is its
    ///   `batter.http` span or, where that was filtered out, the span
    ///   current when the observer began. Where there is no such span, or
    ///   the observer has already finished, it is the subscriber the request
    ///   was admitted under while that still exists, and the one current at
    ///   this call otherwise. Once the request's observer has finished,
    ///   the library's own request records hold no subscriber strongly, and
    ///   a body that has ended, which is when its event is emitted, holds
    ///   none. A layer that copies another live
    ///   request's records into this one's extensions gives the body that
    ///   request's span and subscriber, which is not supported.
    /// - Exactly one `HTTP response body finished` event carries the request
    ///   id, the source data bytes accepted, the duration and a `body_outcome`.
    ///   Accepted bytes include final data held for return while the event is
    ///   emitted. A source destructor that subsequently panics can prevent
    ///   that frame from reaching the holder.
    ///   `completed` and `dropped` emit INFO, every other outcome WARN. The
    ///   holder sees a true end hint only after a pull commits EOF. Once
    ///   true, the next poll returns `None` even if a deadline has passed.
    ///   The outcome follows from the length declared by `build`, the data
    ///   bytes accepted within the pull budget and how the body ended.
    ///   - `deadline_exceeded`, `idle_timeout`, `cancelled`: the library
    ///     ended it, at a bound or at forced cancellation, or refused its
    ///     start; or its holder destroyed it, before its source's end and
    ///     before it had yielded a declared length, if it declared one,
    ///     after its scope was cancelled or its total bound had passed.
    ///   - `panicked`: the builder never returned; a poll of the body, the
    ///     destruction of a frame it yielded, the size query at hand-over,
    ///     or the end query during a pull unwound. The same outcome applies
    ///     when the holder destroys the body during an unwind,
    ///     such as a handler panicking after this call. No panic payload is
    ///     carried. A call that unwinds cancels the scope at once. A holder
    ///     that catches the unwind and polls on gets an error, and the
    ///     source is not entered again; the same holds, once, after an
    ///     ending that unwound with another outcome already reported.
    ///   - `failed`: the source returned an error, reached its end with a
    ///     different byte count than declared, or was dropped after yielding
    ///     more than declared. The byte count includes all accepted data.
    ///   - `completed`: the source reached its end otherwise, or the body was
    ///     destroyed having yielded its declared length, because Hyper's
    ///     HTTP/1 connection, in the cases exercised, stops polling there
    ///     without asking for the end. A source reaches
    ///     its end by yielding it; by trailers, which end the body as it
    ///     yields them, so a holder that polls on finds the end without the
    ///     source being asked again; or by reporting its end after a data
    ///     frame during that pull. Reaching a declared byte count alone keeps
    ///     the source live for any subsequent trailers, error or EOF.
    ///   - `dropped`: its holder destroyed it before any of those, its
    ///     scope still live. Release never queries the source. An unpolled
    ///     empty body with no declared length therefore counts as dropped.
    ///
    ///   The declared length is that response's `Content-Length`, counted
    ///   only as plain digits, repeated only with one value, else its body's
    ///   exact size; a response that carries no content (answering HEAD, a
    ///   2xx answer to CONNECT, or a 1xx, 204 or 304 status) declares none.
    /// - The outcome describes the body, not the message: nothing in it says
    ///   what a transport wrote or a peer received, and it does not detect a
    ///   response head a transport refused to write, whose body is judged by
    ///   the same rule as any other. The rule is the same in-process and on
    ///   any server; the outcome is not, because whether and when a holder
    ///   stops polling and destroys the body is the holder's choice. In the
    ///   HTTP/1 cases exercised, Hyper destroyed a body once it had taken
    ///   from it the length it framed the message by; a holder that collects the
    ///   body, such as a test reading the in-process response, polls on
    ///   into the source's end or a bound. So
    ///   an in-process outcome is not evidence of a served one. `dropped` is
    ///   what several different events leave behind: a peer that went away,
    ///   a body not yet at its end that Axum strips from a HEAD response, a
    ///   body still pending and
    ///   short of any declared length under a head the transport refused, a
    ///   transport that stopped at a length this call never saw, or a
    ///   response discarded because response construction ended without it.
    ///   The request's own completion event, with its method and status,
    ///   tells some of these apart, such as a HEAD request or a refused
    ///   status, but not a transport that stopped at such a length from a
    ///   peer that went away after the same bytes: both events read alike
    ///   for the two. That event is unchanged and still describes response
    ///   construction only.
    /// - Declare a length inside `build`, on the response it returns, for
    ///   the outcome to follow it. A `Content-Length` that a handler's tuple
    ///   or a layer adds afterwards can still change transport framing. On an
    ///   admitted start, hand-over calls the source's `size_hint()` at most
    ///   once, before this method returns. A response that carries content
    ///   needs that hint when its headers supply no valid declared length.
    ///   Axum also uses the hint for a HEAD response other than 1xx or 204,
    ///   or a GET 304, when both framing headers are absent. For a successful
    ///   CONNECT with neither `Content-Length` nor `Transfer-Encoding`, Axum
    ///   uses the lower bound to strip a nonempty body. These transport queries
    ///   leave the body's declared length unset. Later holder queries use the
    ///   captured hint reduced by accepted bytes, or an unknown live size if
    ///   hand-over skipped the source query. With a malformed or conflicting
    ///   explicit length, body accounting uses the exact source size if known,
    ///   and the transport receives an unknown hint so it can validate the header.
    ///   Explicit `Transfer-Encoding` also leaves the transport hint unknown.
    ///
    /// This consumes the admitted request: the handler's authority ends where
    /// the body's begins. The authority to start a body belongs to the
    /// request, not to one extracted value: it is single-use across every
    /// extraction and valid only while the request's response is being
    /// constructed. A second call, or a call on a request kept after its
    /// response was returned, still builds the response, but its scope is
    /// already cancelled: even an empty body reports a pending error until
    /// its first poll yields cancellation. Every refused start that does not panic is reported
    /// `cancelled`, including an empty body the transport never polls. After
    /// the request's observer finished that report carries no span and goes
    /// to the subscriber the request was admitted under while it still
    /// exists, else to the one current at this call. Limits: the bounds are observed only when the
    /// transport polls the body, so a peer that stops reading is ended by the
    /// registered server's forced connection close at shutdown, not by them;
    /// an upgraded connection is not a body; admission permits such as a
    /// bulkhead's are not held for the body's lifetime; and what is said
    /// above about unwinding covers the application's code for the body:
    /// the builder, the source and what it yields. A tracing subscriber or
    /// a task waker that panics is outside it, as neither `tracing` nor
    /// Tokio restores its own state after one. The adapter destroys original
    /// trailer values individually. If disposing of a superseded panic payload
    /// itself panics, an opaque replacement payload is leaked so its destructor
    /// cannot unwind through the remaining values. When the holder is already
    /// unwinding, teardown discards any secondary destruction panic under the
    /// captured dispatcher, preserving the holder's original panic.
    ///
    /// If the builder, response conversion or hand-over size query unwinds,
    /// the scope is cancelled before releasing the admission or any
    /// response metadata the builder returned. Cleanup preserves the query panic when
    /// a header value or the extension collection unwinds. HTTP exposes
    /// extensions as one collection, so independent recovery from multiple
    /// panicking destructors inside that collection is outside this guarantee.
    /// Retained admission metadata is released under the admission dispatcher
    /// while it still exists, falling back to the hand-over dispatcher.
    ///
    /// Call this method outside callbacks that borrow the tracing dispatcher,
    /// including scoped `tracing::dispatcher::get_default`. A nested lookup
    /// can capture an empty dispatcher, and the initial body query can panic
    /// while trying to install it. Return any inputs from the callback before
    /// constructing or polling the response. Holder end and size queries only
    /// read recorded state. Dropping inside a borrowed callback still cancels
    /// the scope and releases its source under the same unwind protection.
    /// Tracing suppresses nested events there and can prevent restoring the
    /// request and hand-over dispatchers. A tracing registry closing a child
    /// there can retain its parent for the subscriber’s lifetime. Return the
    /// live response from the callback and drop it after the borrow ends to
    /// guarantee parent-span release under the captured dispatcher.
    ///
    /// ```
    /// use axum::{body::{Body, Bytes}, http::header, response::Response, routing::get};
    /// use batter_axum::{AdmittedRequest, BodyBudget, GuardedRouter};
    /// use batter_core::operation::OperationError;
    /// use futures_util::stream;
    /// use std::{convert::Infallible, time::Duration};
    ///
    /// async fn export(admitted: AdmittedRequest) -> Response {
    ///     let budget = BodyBudget::new(Duration::from_secs(600), Duration::from_secs(30))
    ///         .expect("a positive total longer than the idle bound");
    ///     admitted.into_streaming_response(budget, |scope| {
    ///         let chunks = stream::unfold((scope, 0_u32), |(scope, index)| async move {
    ///             if index == 3 {
    ///                 return None;
    ///             }
    ///             // Each step is bounded and cancelled by the body's context.
    ///             let chunk = scope
    ///                 .context()
    ///                 .run("export.chunk", |_step| async move {
    ///                     Ok::<_, Infallible>(Bytes::from(format!("chunk {index}\n")))
    ///                 })
    ///                 .await;
    ///             match chunk {
    ///                 Ok(chunk) => Some((Ok(chunk), (scope, index + 1))),
    ///                 // An error truncates the message, visibly over HTTP/1.1.
    ///                 Err(OperationError::Interrupted(reason)) => {
    ///                     Some((Err(std::io::Error::other(reason.to_string())), (scope, 3)))
    ///                 }
    ///                 Err(OperationError::Failed(never)) => match never {},
    ///             }
    ///         });
    ///         ([(header::CONTENT_TYPE, "text/plain")], Body::from_stream(chunks))
    ///     })
    /// }
    ///
    /// let guarded: GuardedRouter = GuardedRouter::new().route("/export", get(export));
    /// # let _ = guarded;
    /// ```
    ///
    /// The admitted request cannot be used again afterwards:
    ///
    /// ```compile_fail,E0382
    /// use batter_axum::{AdmittedRequest, BodyBudget};
    ///
    /// fn twice(admitted: AdmittedRequest, budget: BodyBudget) {
    ///     let _first = admitted.into_streaming_response(budget, |_scope| ());
    ///     let _context = admitted.context();
    /// }
    /// ```
    ///
    /// Raw durations are not a budget:
    ///
    /// ```compile_fail,E0308
    /// use batter_axum::AdmittedRequest;
    /// use std::time::Duration;
    ///
    /// fn unbounded(admitted: AdmittedRequest) {
    ///     let _ = admitted.into_streaming_response(Duration::MAX, |_scope| ());
    /// }
    /// ```
    pub fn into_streaming_response<R, F>(self, budget: BodyBudget, build: F) -> Response
    where
        F: FnOnce(BodyScope) -> R,
        R: IntoResponse,
    {
        let admission = self.into_admission();
        let started = Instant::now();
        // The budget was representable when validated; an unrepresentable
        // deadline now yields an already expired body rather than a panic.
        let deadline = started.checked_add(budget.total()).unwrap_or(started);
        let (owner, refused) =
            if let Some(owner) = admission.start_continuation(RootDeadline::at(deadline)) {
                (owner, false)
            } else {
                // A second call for this request, or one after its response was
                // constructed: admission's decision no longer covers new work, so
                // a body with content ends at its first poll, truncated.
                let refused = OperationOwner::at(RootDeadline::at(started));
                refused.cancel();
                (refused, true)
            };
        let scope = BodyScope {
            context: owner.context().clone(),
            shutdown: admission.shutdown.clone(),
            correlation_id: admission.correlation_id().clone(),
        };
        // The handler may have switched subscribers since the request
        // began. The span its observer published names the dispatcher that
        // owns it, so the event and the span can never belong to different
        // subscribers. Where there is no such span, because that subscriber
        // enabled none or the observer finished before a start refused above,
        // the dispatcher this request was admitted under is the request's,
        // if it still exists; request metadata does not keep it alive.
        let observation = admission.observation.as_ref();
        let context = observation.and_then(ObservationState::span);
        let request_dispatch = context
            .as_ref()
            .and_then(|span| span.with_subscriber(|(_, owner)| owner.clone()))
            .or_else(|| admission.dispatch.upgrade());
        let source_span = tracing::Span::current();
        let source_span = if source_span.is_none() {
            tracing::info_span!(target: "batter", parent: None, "batter.http.body", request_id = admission.correlation_id().as_str())
        } else {
            source_span
        };
        // Owned before the application builds anything, so a panicking builder
        // still cancels the scope it was given and is still observed.
        let mut owned = OwnedBody {
            phase: BodyPhase::Live(LiveBody {
                source: Source::Building,
                owner,
                dispatch: tracing::dispatcher::get_default(Clone::clone),
                source_span,
                context,
                request_dispatch,
                correlation_id: admission.correlation_id().clone(),
                started,
                idle: budget.idle(),
                wake: None,
                bytes: 0,
                declared: None,
                initial_size: SizeHint::default(),
            }),
        };
        let live = owned.live_mut();
        let (parts, body) = match catch_unwind(AssertUnwindSafe(|| build(scope).into_response())) {
            Ok(response) => response.into_parts(),
            Err(primary) => {
                live.cancel_and_release_admission(admission);
                resume_unwind(primary)
            }
        };
        // Owned before it is asked anything, so a query that unwinds still
        // ends the body under protection before the application's body is
        // destroyed.
        live.source = if refused {
            Source::Refused(body)
        } else {
            Source::Streaming(body)
        };
        let sized = catch_unwind(AssertUnwindSafe(|| {
            if !refused {
                let sized = admission
                    .start
                    .hand_over_size(&parts, || live.query_source(HttpBody::size_hint));
                live.declared = sized.declared;
                live.initial_size = sized.transport_hint;
            }
        }));
        // Admission can own request extension captures with application
        // destructors. Release it before transferring the built response.
        let prepared = match sized {
            Ok(()) => catch_unwind(AssertUnwindSafe(|| live.release_admission(admission, drop))),
            Err(primary) => {
                live.cancel_and_release_admission(admission);
                Err(primary)
            }
        };
        if let Err(primary) = prepared {
            live.cancel();
            live.in_span(|| {
                for (_, header) in parts.headers {
                    unwind::discard_after_panic(header);
                }
                unwind::discard_after_panic(parts.extensions);
            });
            resume_unwind(primary);
        }
        Response::from_parts(parts, Body::new(owned))
    }
}

enum Source {
    Building,
    Streaming(Body),
    Refused(Body),
}

// Axum boxes this body on hand-over. Keep its live resources in that allocation.
#[allow(
    clippy::large_enum_variant,
    reason = "the transport already boxes the owned body"
)]
enum BodyPhase {
    Live(LiveBody),
    PanicErrorOwed,
    Exhausted,
}

struct OwnedBody {
    phase: BodyPhase,
}

struct LiveBody {
    source: Source,
    owner: OperationOwner,
    dispatch: tracing::Dispatch,
    source_span: tracing::Span,
    context: Option<tracing::Span>,
    /// The request's dispatcher, which the completion event and the span's
    /// release belong to: the one that owns `context` where there is such a
    /// span, since a span must close, and release its parent, in the
    /// registry that owns it, and otherwise the one the request was admitted
    /// under, if it still existed at the hand-over. When neither exists,
    /// the hand-over dispatcher owns the completion event.
    request_dispatch: Option<tracing::Dispatch>,
    correlation_id: CorrelationId,
    started: Instant,
    idle: Duration,
    wake: Option<Wake>,
    bytes: u64,
    /// The length the built response declared at the hand-over: its
    /// `Content-Length`, else its body's exact size. A transport stops polling
    /// once it has written a declared length, without asking for the end.
    declared: Option<u64>,
    initial_size: SizeHint,
}

impl OwnedBody {
    fn live_mut(&mut self) -> &mut LiveBody {
        match &mut self.phase {
            BodyPhase::Live(live) => live,
            BodyPhase::PanicErrorOwed | BodyPhase::Exhausted => {
                unreachable!("body already released")
            }
        }
    }

    /// Record the end once: cancel the scope, emit the event, then destroy the
    /// application's body inside its hand-over span. The event and the request span's
    /// release run under the request's dispatcher, the application's body is
    /// destroyed under the one current at the hand-over; they differ only when
    /// the handler switched subscribers.
    fn finish(&mut self, end: BodyEnd) {
        self.finish_destroying(end, std::iter::empty::<()>(), ());
    }

    /// End the body for `end` and hand back `value`, which the source
    /// produced and the poll has yet to return. Until then it stays the
    /// application's: if the ending unwinds, it is destroyed like the
    /// source, under the hand-over dispatcher and span.
    fn finish_holding<T>(&mut self, end: BodyEnd, value: T) -> T {
        self.finish_destroying(end, std::iter::empty::<()>(), value)
    }

    /// End the body for `end`, destroying `rejected`, an answer the source
    /// gave too late, together with the source: after the event, under the
    /// hand-over dispatcher and span. `kept` is handed
    /// back if all of that returned, and destroyed the same way if not.
    fn finish_destroying<T: IntoIterator, K>(&mut self, end: BodyEnd, rejected: T, kept: K) -> K {
        self.end_body(end, rejected, kept, end::propagate)
    }

    fn end_body<T: IntoIterator, K>(
        &mut self,
        end: BodyEnd,
        rejected: T,
        kept: K,
        on_unwind: impl FnOnce(unwind::Unwound) -> K,
    ) -> K {
        let BodyPhase::Live(live) = std::mem::replace(&mut self.phase, BodyPhase::Exhausted) else {
            unreachable!("body already released");
        };
        live.cancel();
        let source = match live.source {
            Source::Streaming(source) | Source::Refused(source) => Some(source),
            Source::Building => None,
        };
        let duration_ms = live.started.elapsed().as_secs_f64() * 1_000.0;
        let context = live.context;
        let parent = context.as_ref().and_then(tracing::Span::id);
        let handed_over = live.dispatch;
        let request = live.request_dispatch.unwrap_or_else(|| handed_over.clone());
        let _request_dispatch = unwind::teardown_dispatch(&request);
        // The request's span stays entered through the event and the
        // entire teardown, and closes here under its own dispatcher.
        let _entered = context.map(tracing::Span::entered);
        let request_id = live.correlation_id.as_str();
        // The event precedes application destructors, which may panic.
        if matches!(end, BodyEnd::Completed | BodyEnd::Dropped) {
            tracing::event!(
                target: "batter",
                parent: parent,
                tracing::Level::INFO,
                request_id,
                body_outcome = end.label(),
                bytes = live.bytes,
                duration_ms,
                "HTTP response body finished"
            );
        } else {
            tracing::event!(
                target: "batter",
                parent: parent,
                tracing::Level::WARN,
                request_id,
                body_outcome = end.label(),
                bytes = live.bytes,
                duration_ms,
                "HTTP response body finished"
            );
        }
        let _hand_over_dispatch = unwind::teardown_dispatch(&handed_over);
        let _source_span = live.source_span.entered();
        end::destroy_values(source, rejected, kept, live.wake, on_unwind)
    }

    fn interrupt(&mut self, end: BodyEnd) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        self.reject(end, std::iter::empty::<()>())
    }

    /// End the body for `end` instead of passing on `rejected`, which the
    /// library, not the transport, then destroys under protection.
    fn reject<T: IntoIterator>(
        &mut self,
        end: BodyEnd,
        rejected: T,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        self.finish_destroying(end, rejected, ());
        Poll::Ready(Some(Err(axum::Error::new(BodyInterrupted(end)))))
    }
}

impl LiveBody {
    /// A declaration is fulfilled only at its exact byte count.
    fn yielded_end(&self) -> BodyEnd {
        if self.declared.is_some_and(|length| self.bytes != length) {
            BodyEnd::Failed
        } else {
            BodyEnd::Completed
        }
    }

    /// Run application code for this body under the captured dispatcher,
    /// which is held until the body has ended.
    fn application<T>(&self, application: impl FnOnce() -> T) -> T {
        tracing::dispatcher::with_default(&self.dispatch, application)
    }

    fn in_span<T>(&self, application: impl FnOnce() -> T) -> T {
        self.application(|| {
            let _entered = self.source_span.enter();
            application()
        })
    }

    fn query_source<T>(&self, query: impl FnOnce(&Body) -> T) -> T {
        let Source::Streaming(source) = &self.source else {
            unreachable!("only a streaming source can be queried");
        };
        self.in_span(|| query(source))
    }

    fn discard<T>(&self, answer: T) {
        self.in_span(|| drop(answer));
    }

    fn cancel(&self) {
        let _guard = unwind::teardown_dispatch(&self.dispatch);
        self.owner.cancel();
    }

    fn release_admission(&self, admission: Admission, release: impl FnOnce(Admission)) {
        let request = admission.dispatch.upgrade();
        tracing::dispatcher::with_default(request.as_ref().unwrap_or(&self.dispatch), || {
            release(admission);
        });
    }

    fn cancel_and_release_admission(&self, admission: Admission) {
        self.cancel();
        self.release_admission(admission, unwind::discard_after_panic);
    }

    /// One absolute idle deadline covers polling, releasing the previous
    /// wait and preparing the frame. Only a new frame gets a fresh deadline.
    fn idle_deadline(&self) -> Instant {
        self.wake.as_ref().map_or_else(
            || {
                Instant::now()
                    .checked_add(self.idle)
                    .unwrap_or(self.owner.context().deadline())
            },
            |wake| wake.idle_deadline,
        )
    }

    fn overdue(&self, idle_deadline: Instant) -> Option<BodyEnd> {
        // Check the higher-priority bounds last. An idle expiry observed
        // here can only win if the total deadline is still in the future.
        let idle_due = Instant::now() >= idle_deadline;
        match self.owner.context().check() {
            Err(reason) => Some(BodyEnd::interrupted(reason)),
            Ok(()) => idle_due.then_some(BodyEnd::IdleTimeout),
        }
    }

    /// Register the poller under the hand-over dispatcher, then check the
    /// bounds again since replacing a waker can run its destructor.
    fn wait(
        &mut self,
        cx: &mut Context<'_>,
        idle_deadline: Instant,
        waiting_for: WaitingFor,
    ) -> Option<BodyEnd> {
        let Self {
            dispatch,
            owner,
            wake,
            ..
        } = self;
        let context = owner.context();
        let arm = || {
            let wake = wake.get_or_insert_with(|| {
                let cancellation = context.clone();
                let total = context.deadline();
                Wake::new(idle_deadline, total, async move {
                    cancellation.cancelled().await
                })
            });
            if let Some(end) = wake.interruption(cx) {
                return Some(end);
            }
            wake.schedule(cx, waiting_for);
            None
        };
        // A timer can carry tracing state of its own, as Tokio's does when
        // built with it, and that state belongs to the subscriber current
        // where the timer was created. Different tasks, under different
        // subscribers, may poll and destroy this body, so the wait is
        // created, armed, polled and destroyed under one dispatcher only:
        // the one the body was handed over under.
        let ready = tracing::dispatcher::with_default(dispatch, arm);
        self.overdue(idle_deadline).or(ready)
    }
}

impl HttpBody for OwnedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        match this.phase {
            BodyPhase::PanicErrorOwed => {
                this.phase = BodyPhase::Exhausted;
                return Poll::Ready(Some(Err(axum::Error::new(BodyInterrupted(
                    BodyEnd::Panicked,
                )))));
            }
            BodyPhase::Exhausted => return Poll::Ready(None),
            BodyPhase::Live(_) => {}
        }
        // A poll that unwinds was the body's last poll of its source: the
        // scope is cancelled at once and the unwind remembered, whoever
        // catches it.
        match catch_unwind(AssertUnwindSafe(|| this.poll_source(cx))) {
            Ok(polled) => polled,
            Err(panic) => {
                // Settle all live resources while the primary panic is caught.
                // The recovery poll then has no application destructor to run.
                if matches!(this.phase, BodyPhase::Live(_)) {
                    this.end_body(
                        BodyEnd::Panicked,
                        std::iter::empty::<()>(),
                        (),
                        unwind::discard_superseded,
                    );
                }
                this.phase = BodyPhase::PanicErrorOwed;
                resume_unwind(panic)
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.phase, BodyPhase::Exhausted)
    }

    fn size_hint(&self) -> SizeHint {
        match &self.phase {
            BodyPhase::Exhausted => SizeHint::with_exact(0),
            BodyPhase::Live(live) if matches!(live.source, Source::Streaming(_)) => {
                let mut hint = SizeHint::new();
                hint.set_lower(live.initial_size.lower().saturating_sub(live.bytes));
                if let Some(upper) = live.initial_size.upper() {
                    hint.set_upper(upper.saturating_sub(live.bytes));
                }
                hint
            }
            BodyPhase::Live(_) | BodyPhase::PanicErrorOwed => SizeHint::default(),
        }
    }
}

impl Drop for OwnedBody {
    fn drop(&mut self) {
        let BodyPhase::Live(live) = &self.phase else {
            return;
        };
        if std::thread::panicking() {
            self.end_body(
                BodyEnd::Panicked,
                std::iter::empty::<()>(),
                (),
                unwind::discard_superseded,
            );
            return;
        }
        let end = match live.source {
            Source::Building => BodyEnd::Panicked,
            Source::Refused(_) => BodyEnd::Cancelled,
            Source::Streaming(_) if live.declared.is_some_and(|length| live.bytes >= length) => {
                live.yielded_end()
            }
            Source::Streaming(_) => match live.owner.context().check() {
                Err(reason) => BodyEnd::interrupted(reason),
                Ok(()) => BodyEnd::Dropped,
            },
        };
        self.finish(end);
    }
}
