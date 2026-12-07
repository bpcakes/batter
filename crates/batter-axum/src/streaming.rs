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
    /// Consume the request's single-use body authority to build a library-owned streaming response
    /// bounded by `budget` after the handler returns. `build` receives a [`BodyScope`] and returns
    /// [`IntoResponse`]; a second call on the same request produces a cancelled body. Poll inside
    /// a Tokio runtime with time enabled (panics otherwise), outside tracing-dispatcher borrows.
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
    /// ```compile_fail,E0382
    /// use batter_axum::{AdmittedRequest, BodyBudget};
    ///
    /// fn twice(admitted: AdmittedRequest, budget: BodyBudget) {
    ///     let _first = admitted.into_streaming_response(budget, |_scope| ());
    ///     let _context = admitted.context();
    /// }
    /// ```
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
        let deadline = started.checked_add(budget.total()).unwrap_or(started);
        let (owner, refused) =
            if let Some(owner) = admission.start_continuation(RootDeadline::at(deadline)) {
                (owner, false)
            } else {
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
    // Spans must close (and release their parent) in the registry that owns them,
    // not necessarily the hand-over dispatcher.
    request_dispatch: Option<tracing::Dispatch>,
    correlation_id: CorrelationId,
    started: Instant,
    idle: Duration,
    wake: Option<Wake>,
    bytes: u64,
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

    fn finish(&mut self, end: BodyEnd) {
        self.finish_destroying(end, std::iter::empty::<()>(), ());
    }

    fn finish_holding<T>(&mut self, end: BodyEnd, value: T) -> T {
        self.finish_destroying(end, std::iter::empty::<()>(), value)
    }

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
    fn yielded_end(&self) -> BodyEnd {
        if self.declared.is_some_and(|length| self.bytes != length) {
            BodyEnd::Failed
        } else {
            BodyEnd::Completed
        }
    }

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

    // Register the poller under the hand-over dispatcher, then check the
    // bounds again since replacing a waker can run its destructor.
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
