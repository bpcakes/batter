// Every shape of exchange, retired with the answer still queued and more bytes
// behind the upload. Whatever Hyper would decide about the connection, nothing of
// the answer is lost and nothing is added to it.
use super::*;
use axum::http::Version;
use std::collections::BTreeMap;

const ANSWER: usize = 8192;

#[derive(Clone, Copy)]
struct Shape {
    version: &'static str,
    asks: &'static str,
    answering: Version,
    says: &'static str,
    sized: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Writes {
    Vectored,
    Plain,
}

// When the rest of the upload arrives.
#[derive(Clone, Copy, PartialEq)]
enum Arrives {
    BeforeRetirement,
    BehindIt,
}

// How one exchange is retired, and what follows its upload.
#[derive(Clone, Copy)]
struct Retiring {
    by: Retired,
    behind: &'static str,
    writes: Writes,
    rest: Arrives,
}

fn shapes() -> Vec<Shape> {
    let mut shapes = Vec::new();
    for (version, asks) in [
        ("1.1", ""),
        ("1.1", "Connection: close\r\n"),
        ("1.0", ""),
        ("1.0", "Connection: keep-alive\r\n"),
    ] {
        for answering in [Version::HTTP_11, Version::HTTP_10] {
            for says in ["", "close", "keep-alive"] {
                for sized in [true, false] {
                    shapes.push(Shape {
                        version,
                        asks,
                        answering,
                        says,
                        sized,
                    });
                }
            }
        }
    }
    shapes
}

impl Shape {
    fn answer(self) -> Response {
        let text = "x".repeat(ANSWER);
        let mut answer = Response::new(if self.sized {
            Body::from(text)
        } else {
            let part = Ok::<_, io::Error>(text);
            Body::from_stream(futures_util::stream::iter([part]))
        });
        *answer.version_mut() = self.answering;
        if !self.says.is_empty() {
            let says = HeaderValue::from_static(self.says);
            answer.headers_mut().insert(CONNECTION, says);
        }
        answer
    }

    fn name(self) -> String {
        format!(
            "request {} {:?}, answer {:?} {:?} sized={}",
            self.version, self.asks, self.answering, self.says, self.sized
        )
    }

    // Whether the answer arrived whole, with nothing behind it, and the
    // transport was shut down.
    async fn keeps_its_answer(self, retiring: Retiring) -> bool {
        let mut served = Served::new(reading_behind(move || self.answer()), 512);
        if retiring.writes == Writes::Plain {
            served.flushes.write_plainly();
        }
        let Shape { version, asks, .. } = self;
        served
            .send(&format!(
                "POST / HTTP/{version}\r\nHost: test\r\n{asks}Content-Length: 2\r\n\r\na"
            ))
            .await;
        let mut wire = served.read_to("xxx").await;
        let (first, then) = match retiring.rest {
            Arrives::BeforeRetirement => ("b", ""),
            Arrives::BehindIt => ("", "b"),
        };
        let _ = served.client.write_all(first.as_bytes()).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        served.retire(retiring.by);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let behind = format!("{then}{}", retiring.behind);
        let _ = served.client.write_all(behind.as_bytes()).await;
        let read = served.client.read_to_string(&mut wire);
        let _ = timeout(Duration::from_secs(30), read).await;
        let body = body_of(&wire);
        let text = "x".repeat(ANSWER);
        // As it is, or in one chunk.
        let whole = body == text || body == format!("{ANSWER:x}\r\n{text}\r\n0\r\n\r\n");
        whole && served.flushes.shut_down()
    }
}

// Gives three bytes of data, which it says up front are all it has, and then
// trailers or an error.
struct Followed {
    step: u8,
    fails: bool,
}

impl http_body::Body for Followed {
    type Data = axum::body::Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, io::Error>>> {
        self.step += 1;
        Poll::Ready(match self.step {
            1 => Some(Ok(http_body::Frame::data("abc".into()))),
            2 if self.fails => Some(Err(io::Error::other("broken"))),
            2 => {
                let mut trailers = axum::http::HeaderMap::new();
                trailers.insert("x-sum", HeaderValue::from_static("9"));
                Some(Ok(http_body::Frame::trailers(trailers)))
            }
            _ => None,
        })
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(if self.step == 0 { 3 } else { 0 })
    }
}

// An answer that names a transfer encoding goes out in chunks, so it ends with
// its body and not with its last byte of data. A route that serves a service of
// its own gets no `Content-Length` added, beside which Hyper would refuse it.
#[tokio::test(start_paused = true)]
async fn chunked_answer_of_a_known_size_ends_with_its_body() {
    for by in [None, Some(Retired::ByNotice)] {
        for fails in [false, true] {
            let service = tower::service_fn(move |_: axum::extract::Request| async move {
                let headers = [("transfer-encoding", "chunked"), ("trailer", "x-sum")];
                let body = Body::new(Followed { step: 0, fails });
                Ok::<_, Infallible>((headers, body).into_response())
            });
            let app = Router::new().route_service("/", service);
            let mut served = Served::new(app, 4096);
            if let Some(by) = by {
                served.retire(by);
            }
            served
                .send("GET / HTTP/1.1\r\nHost: test\r\nTE: trailers\r\nConnection: close\r\n\r\n")
                .await;
            let wire = served.rest().await;
            if fails {
                assert!(
                    !wire.contains("0\r\n\r\n"),
                    "{by:?} ended cleanly: {wire:?}"
                );
            } else {
                let end = "\r\nabc\r\n0\r\nx-sum: 9\r\n\r\n";
                assert!(wire.ends_with(end), "{by:?}: {wire:?}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn every_shape_keeps_its_queued_answer() {
    let (mut runs, mut bad) = (0, BTreeMap::<String, usize>::new());
    for shape in shapes() {
        for by in EITHER {
            for (behind, writes) in [
                ("G\0\0\r\n\r\n", Writes::Vectored),
                ("G\0\0\r\n\r\n", Writes::Plain),
                ("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n", Writes::Vectored),
                (NEXT, Writes::Vectored),
            ] {
                for rest in [Arrives::BehindIt, Arrives::BeforeRetirement] {
                    runs += 1;
                    let retiring = Retiring {
                        by,
                        behind,
                        writes,
                        rest,
                    };
                    if !shape.keeps_its_answer(retiring).await {
                        *bad.entry(shape.name()).or_default() += 1;
                    }
                }
            }
        }
    }
    assert_eq!((shapes().len(), runs), (48, 768));
    assert_eq!(bad, BTreeMap::new(), "runs that lost or added bytes");
}
