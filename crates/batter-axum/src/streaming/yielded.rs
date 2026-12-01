//! Move only transport-owned storage across the application's tracing boundary.
use super::{BodyEnd, OwnedBody};
use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderValue},
};
use http_body::Frame;
use std::task::Poll;
use tokio::time::Instant;

impl OwnedBody {
    pub(super) fn yield_frame(
        &mut self,
        mut frame: Frame<Bytes>,
        asked: Option<Instant>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if let Some(trailers) = frame.trailers_mut() {
            // Keep the original values beside the source until the completion
            // event. The transport receives the same map with independent values.
            let mut originals = Vec::new();
            if let Err(end) = detach_trailers(trailers, &mut originals, || self.overdue(asked)) {
                return self.reject(end, (frame, originals));
            }
            let answer = self.finish_destroying(self.yielded_end(), originals, frame);
            return Poll::Ready(answer.map(Ok));
        }
        if let Some(data) = frame.data_mut() {
            // bytes reports custom owners as non-unique. Only native uniquely
            // mutable storage can pass through without retaining a destructor.
            if !data.is_unique() {
                let detached = Bytes::copy_from_slice(data);
                if let Some(end) = self.overdue(asked) {
                    return self.reject(end, frame);
                }
                self.discard(std::mem::replace(data, detached));
            }
            if let Some(end) = self.overdue(asked) {
                return self.reject(end, frame);
            }
            self.bytes = self.bytes.saturating_add(data.len() as u64);
        }
        if let Some(wait) = self.wake.take() {
            self.application(|| drop(wait));
        }
        Poll::Ready(Some(Ok(frame)))
    }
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
    overdue().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_stops_trailer_preparation_between_values() {
        let mut trailers = HeaderMap::new();
        for _ in 0..3 {
            trailers.append("x-trailer", HeaderValue::from_static("value"));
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
    }
}
