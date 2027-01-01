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
        let end = if body.contains("2000\r\n") {
            "0\r\n\r\n"
        } else {
            "x"
        };
        body.matches('x').count() == ANSWER && body.ends_with(end) && served.flushes.shut_down()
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
