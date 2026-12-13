use super::*;

#[derive(Default)]
struct CountsWakes(AtomicUsize);

impl std::task::Wake for CountsWakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct PendingThenTrailers {
    polled: bool,
    _destroyed: Marker,
    _panics: Option<PanicsWhenDestroyed>,
}

impl HttpBody for PendingThenTrailers {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if std::mem::replace(&mut self.polled, true) {
            Poll::Ready(Some(Ok(Frame::trailers(HeaderMap::new()))))
        } else {
            Poll::Pending
        }
    }
}

fn poll_with(
    body: &mut Body,
    waker: &std::task::Waker,
) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
    Pin::new(body).poll_frame(&mut Context::from_waker(waker))
}

async fn served(source: fn() -> Body) -> (axum::response::Response, Escaped) {
    served_with_budget(source, budget(60, 5)).await
}

async fn served_with_budget(
    source: fn() -> Body,
    limits: batter_axum::BodyBudget,
) -> (axum::response::Response, Escaped) {
    let handle = ready();
    let escaped = Escaped::default();
    let kept = escaped.clone();
    let app = client(
        &handle,
        GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                admitted.into_streaming_response(limits, move |scope| {
                    kept.keep(scope.context());
                    source()
                })
            }),
        ),
    )
    .await;
    (get(&app, "/").await, escaped)
}

fn pending_then_trailers() -> Body {
    Body::new(PendingThenTrailers {
        polled: false,
        _destroyed: Marker,
        _panics: Some(PanicsWhenDestroyed),
    })
}

#[test]
fn a_question_that_unwinds_still_wakes_a_pending_poll() {
    let capture = Capture::new();
    let task = Arc::new(CountsWakes::default());
    let (unwound, woken, next) = paused(&capture, async {
        let (mut response, _escaped) =
            served(|| Body::new(PanicsWhenAsked { pending: true })).await;
        let waker = std::task::Waker::from(task.clone());
        assert!(poll_with(response.body_mut(), &waker).is_pending());
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            poll_with(response.body_mut(), std::task::Waker::noop())
        }))
        .is_err();
        let woken = task.0.load(Ordering::SeqCst);
        let next = match poll_with(response.body_mut(), &waker) {
            Poll::Ready(Some(Err(error))) => std::error::Error::source(&error).unwrap().to_string(),
            _ => String::from("not an error"),
        };
        (unwound, woken, next)
    });
    assert!(unwound);
    assert!(woken >= 1, "{woken}");
    assert_eq!(next, "response body ended: panicked");
    assert_finished(&capture, "WARN", "panicked");
}

#[test]
fn yielding_data_releases_the_previous_poller_before_the_next_frame_wait() {
    let capture = Capture::new();
    paused(&capture, async {
        let (mut response, _escaped) = served(|| {
            let mut polls = 0;
            Body::from_stream(futures_util::stream::poll_fn(move |_| {
                polls += 1;
                if polls == 2 {
                    Poll::Ready(Some(Ok::<_, Infallible>(Bytes::from_static(b"data"))))
                } else {
                    Poll::Pending
                }
            }))
        })
        .await;
        let body = response.body_mut();
        let old = Arc::new(CountsWakes::default());
        assert!(poll_with(body, &old.clone().into()).is_pending());
        let Poll::Ready(Some(Ok(frame))) = poll_with(body, std::task::Waker::noop()) else {
            panic!("expected the data frame");
        };
        assert_eq!(frame.into_data().unwrap(), "data");
        assert_eq!(Arc::strong_count(&old), 1, "old waker still registered");
        let allowance = std::time::Duration::from_secs(6);
        tokio::time::sleep(allowance).await;
        assert_eq!(old.0.load(Ordering::SeqCst), 0);
        let next = Arc::new(CountsWakes::default());
        assert!(poll_with(body, &next.clone().into()).is_pending());
        tokio::time::sleep(allowance).await;
        assert!(
            next.0.load(Ordering::SeqCst) > 0,
            "next wait must wake its poller"
        );
    });
}

struct Quiet;

#[allow(clippy::manual_noop_waker, reason = "its handles are counted")]
impl std::task::Wake for Quiet {
    fn wake(self: Arc<Self>) {}
}

#[test]
fn an_ending_that_unwinds_still_releases_the_polling_tasks_waker() {
    let capture = Capture::new();
    let task = Arc::new(Quiet);
    let (held_while_pending, unwound, held_after) = paused(&capture, async {
        let (mut response, _escaped) = served(pending_then_trailers).await;
        let waker = std::task::Waker::from(task.clone());
        assert!(poll_with(response.body_mut(), &waker).is_pending());
        drop(waker);
        let held_while_pending = Arc::strong_count(&task);
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            poll_with(response.body_mut(), std::task::Waker::noop())
        }))
        .is_err();
        let held_after = Arc::strong_count(&task);
        drop(response);
        (held_while_pending, unwound, held_after)
    });
    assert!(held_while_pending > 1, "{held_while_pending}");
    assert!(unwound);
    assert_eq!(held_after, 1);
}

const WAKER_RELEASED: &str = "polling task's waker released";

struct MarksItsRelease;

#[allow(
    clippy::manual_noop_waker,
    reason = "the waker exists for its destructor"
)]
impl std::task::Wake for MarksItsRelease {
    fn wake(self: Arc<Self>) {}
}

impl Drop for MarksItsRelease {
    fn drop(&mut self) {
        tracing::info!("{WAKER_RELEASED}");
    }
}

#[test]
fn a_pending_bodys_wait_is_released_under_the_hand_over_subscriber() {
    for timer_fired in [false, true] {
        let requests = Capture::new();
        let handed_over = Capture::with_max_level(tracing::Level::TRACE);
        let polling = Capture::with_max_level(tracing::Level::TRACE);
        paused(&requests, async {
            let handle = ready();
            let under = handed_over.dispatch.clone();
            let app = client(
                &handle,
                GuardedRouter::new().route(
                    "/",
                    route(move |admitted: AdmittedRequest| async move {
                        tracing::dispatcher::with_default(&under, || {
                            admitted.into_streaming_response(budget(60, 5), |_scope| {
                                Body::new(PendingThenTrailers {
                                    polled: false,
                                    _destroyed: Marker,
                                    _panics: None,
                                })
                            })
                        })
                    }),
                ),
            )
            .await;
            let mut response = get(&app, "/").await;
            let waker = std::task::Waker::from(Arc::new(MarksItsRelease));
            tracing::dispatcher::with_default(&polling.dispatch, || {
                assert!(poll_with(response.body_mut(), &waker).is_pending());
                drop(waker);
            });
            if timer_fired {
                tokio::time::advance(std::time::Duration::from_secs(6)).await;
                tokio::task::yield_now().await;
            }
            tracing::dispatcher::with_default(&polling.dispatch, || drop(response));
        });
        let text = handed_over.text();
        assert!(text.contains(WAKER_RELEASED), "{text}");
        for elsewhere in [&requests, &polling] {
            let text = elsewhere.text();
            assert!(!text.contains(WAKER_RELEASED), "{text}");
        }
        assert_finished(&requests, "INFO", "dropped");
    }
}

#[test]
fn releasing_the_previous_waker_counts_against_the_current_frame_deadline() {
    assert_slow_release(200, "deadline_exceeded");
}

#[test]
fn releasing_the_previous_waker_counts_against_the_idle_timeout() {
    assert_slow_release(60_000, "idle_timeout");
}

fn assert_slow_release(total: u64, outcome: &str) {
    use std::time::Duration;
    struct SlowRelease;
    #[allow(
        clippy::manual_noop_waker,
        reason = "its destructor models task teardown"
    )]
    impl std::task::Wake for SlowRelease {
        fn wake(self: Arc<Self>) {}
    }
    impl Drop for SlowRelease {
        fn drop(&mut self) {
            std::thread::sleep(crate::streaming::support::SLOW_POLL);
        }
    }
    type SourcePoll = Poll<Option<Result<Frame<Bytes>, std::io::Error>>>;
    enum EndHint {
        Open,
        Ended,
    }
    struct ScriptedAnswer {
        polls: std::array::IntoIter<SourcePoll, 2>,
        hint: EndHint,
    }
    impl ScriptedAnswer {
        fn after_pending(
            answer: Option<Result<Frame<Bytes>, std::io::Error>>,
            hint: EndHint,
        ) -> Body {
            Body::new(Self {
                polls: [Poll::Pending, Poll::Ready(answer)].into_iter(),
                hint,
            })
        }
    }
    impl HttpBody for ScriptedAnswer {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> SourcePoll {
            self.polls.next().unwrap_or(Poll::Ready(None))
        }

        fn is_end_stream(&self) -> bool {
            matches!(self.hint, EndHint::Ended) && self.polls.len() == 0
        }
    }

    let sources: [fn() -> Body; 6] = [
        || {
            ScriptedAnswer::after_pending(
                Some(Ok(Frame::data(Bytes::from_static(b"data")))),
                EndHint::Open,
            )
        },
        || {
            ScriptedAnswer::after_pending(
                Some(Ok(Frame::data(Bytes::from_static(b"data")))),
                EndHint::Ended,
            )
        },
        || {
            ScriptedAnswer::after_pending(
                Some(Ok(Frame::trailers(HeaderMap::new()))),
                EndHint::Ended,
            )
        },
        || ScriptedAnswer::after_pending(Some(Ok(Frame::data(Bytes::new()))), EndHint::Ended),
        || ScriptedAnswer::after_pending(None, EndHint::Ended),
        || {
            ScriptedAnswer::after_pending(
                Some(Err(std::io::Error::other("source failed"))),
                EndHint::Ended,
            )
        },
    ];
    for source in sources {
        let capture = Capture::new();
        capture.block_on(async {
            let limits = batter_axum::BodyBudget::new(
                Duration::from_millis(total),
                Duration::from_millis(150),
            )
            .unwrap();
            let (mut response, _) = served_with_budget(source, limits).await;
            let body = response.body_mut();
            assert!(poll_with(body, &Arc::new(SlowRelease).into()).is_pending());
            let Poll::Ready(Some(Err(error))) = poll_with(body, std::task::Waker::noop()) else {
                panic!("expected {outcome}");
            };
            assert_eq!(error.to_string(), format!("response body ended: {outcome}"));
            assert!(matches!(
                poll_with(body, std::task::Waker::noop()),
                Poll::Ready(None)
            ));
        });
        assert!(assert_finished(&capture, "WARN", outcome).contains("bytes=0"));
    }
}
