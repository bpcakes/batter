//! Move only transport-owned storage across the application's tracing boundary.
use super::{BodyEnd, LiveBody, OwnedBody};
use axum::{
    body::{Bytes, HttpBody},
    http::{HeaderMap, HeaderValue},
};
use http_body::Frame;
use std::task::Poll;
use tokio::time::Instant;

impl OwnedBody {
    pub(super) fn yield_frame(
        &mut self,
        frame: Frame<Bytes>,
        idle_deadline: Instant,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let live = self.live_mut();
        let mut frame = match frame.into_trailers() {
            Ok(mut trailers) => {
                let mut originals = Vec::new();
                if let Err(end) = detach_trailers(&mut trailers, &mut originals, || {
                    live.overdue(idle_deadline)
                }) {
                    return self.reject_trailers(end, trailers, originals);
                }
                if let Some(end) = live.finish_frame_wait(idle_deadline) {
                    return self.reject_trailers(end, trailers, originals);
                }
                let detached = Frame::trailers(trailers);
                let end = live.yielded_end();
                let answer = self.finish_destroying(end, originals, detached);
                return Poll::Ready(Some(Ok(answer)));
            }
            Err(frame) => frame,
        };
        if let Some(data) = frame.data_mut() {
            // bytes reports custom owners as non-unique. Only native uniquely
            // mutable storage can pass through without retaining a destructor.
            if !data.is_unique() {
                let detached = Bytes::copy_from_slice(data);
                if let Some(end) = live.overdue(idle_deadline) {
                    return self.reject(end, [frame]);
                }
                live.discard(std::mem::replace(data, detached));
            }
            if let Some(end) = live.overdue(idle_deadline) {
                return self.reject(end, [frame]);
            }
            let ended = live.query_source(HttpBody::is_end_stream);
            if let Some(end) = live.finish_frame_wait(idle_deadline) {
                return self.reject(end, [frame]);
            }
            live.bytes = live.bytes.saturating_add(data.len() as u64);
            if ended {
                let end = live.yielded_end();
                let answer = self.finish_holding(end, frame);
                return Poll::Ready(Some(Ok(answer)));
            }
        }
        Poll::Ready(Some(Ok(frame)))
    }

    /// Late frames can contain original trailers even before detachment begins.
    pub(super) fn reject_frame(
        &mut self,
        end: BodyEnd,
        frame: Frame<Bytes>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        match frame.into_trailers() {
            Ok(trailers) => self.reject_trailers(end, trailers, Vec::new()),
            Err(frame) => self.reject(end, [frame]),
        }
    }

    fn reject_trailers(
        &mut self,
        end: BodyEnd,
        trailers: HeaderMap,
        originals: Vec<HeaderValue>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        // Both the replaced values and the unprocessed entries can own
        // destructors. Give the ending each handle independently.
        self.reject(end, original_values(trailers, originals))
    }
}

impl LiveBody {
    /// Keep the previous poller registered through frame preparation so
    /// cancellation can wake it if a source query unwinds. Releasing it can
    /// run a task destructor, which counts against this frame's deadline.
    fn finish_frame_wait(&mut self, idle_deadline: Instant) -> Option<BodyEnd> {
        if let Some(end) = self.overdue(idle_deadline) {
            return Some(end);
        }
        let wait = self.wake.take()?;
        self.in_span(|| drop(wait));
        self.overdue(idle_deadline)
    }
}

fn original_values(
    trailers: HeaderMap,
    originals: Vec<HeaderValue>,
) -> impl Iterator<Item = HeaderValue> {
    originals
        .into_iter()
        .chain(trailers.into_iter().map(|(_, value)| value))
}

/// A value scan and copy are synchronous. Check before starting each one.
/// Keep replaced values for protected destruction, including on interruption.
fn detach_trailers(
    trailers: &mut HeaderMap,
    originals: &mut Vec<HeaderValue>,
    mut overdue: impl FnMut() -> Option<BodyEnd>,
) -> Result<(), BodyEnd> {
    for value in trailers.values_mut() {
        if let Some(end) = overdue() {
            return Err(end);
        }
        let mut copy = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| overdue().unwrap_or(BodyEnd::Failed))?;
        copy.set_sensitive(value.is_sensitive());
        originals.push(std::mem::replace(value, copy));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_stops_trailer_preparation_between_values() {
        use std::{
            panic::{AssertUnwindSafe, catch_unwind},
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };
        struct Owner(Arc<AtomicUsize>);
        impl AsRef<[u8]> for Owner {
            fn as_ref(&self) -> &[u8] {
                b"value"
            }
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("original trailer destroyed");
            }
        }
        let count = Arc::new(AtomicUsize::new(0));
        let mut trailers = HeaderMap::new();
        for _ in 0..3 {
            let bytes = Bytes::from_owner(Owner(count.clone()));
            trailers.append("x-trailer", HeaderValue::from_maybe_shared(bytes).unwrap());
        }
        let mut checks = 0;
        let mut originals = Vec::new();
        let result = detach_trailers(&mut trailers, &mut originals, || {
            checks += 1;
            (checks == 2).then_some(BodyEnd::Cancelled)
        });
        assert_eq!(result, Err(BodyEnd::Cancelled));
        assert_eq!(checks, 2);
        assert_eq!(originals.len(), 1);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                super::super::end::destroy_values(
                    &tracing::Dispatch::none(),
                    (),
                    original_values(trailers, originals),
                    (),
                    None,
                    super::super::end::propagate,
                );
            }))
            .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }
}
