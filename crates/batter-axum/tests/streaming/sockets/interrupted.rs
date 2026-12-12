use super::*;

fn served_until_the_idle_bound(capture: &Capture, length: Option<&'static str>) -> String {
    capture.block_on(async {
        let served = serve(GuardedRouter::new().route(
            "/",
            route(move |admitted: AdmittedRequest| async move {
                let budget =
                    BodyBudget::new(Duration::from_secs(600), Duration::from_millis(200)).unwrap();
                admitted.into_streaming_response(budget, move |_scope| {
                    let mut headers = HeaderMap::new();
                    if let Some(length) = length {
                        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static(length));
                    }
                    (headers, stuck())
                })
            }),
        ))
        .await;
        let mut client = served.request().await;
        let mut bytes = Vec::new();
        timeout(WAIT, async {
            while !String::from_utf8_lossy(&bytes).contains("first;") {
                assert_ne!(client.read_buf(&mut bytes).await.unwrap(), 0);
            }
        })
        .await
        .unwrap();
        let _ = timeout(WAIT, client.read_to_end(&mut bytes)).await.unwrap();
        wait_for_finished(capture).await;
        served.shut_down().await;
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

#[test]
fn an_interrupted_chunked_body_reaches_an_http11_peer_without_its_final_chunk() {
    let capture = Capture::new();
    let text = served_until_the_idle_bound(&capture, None);
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 "), "{text}");
    assert!(declares(head, "transfer-encoding: chunked"), "{text}");
    assert_eq!(body, "6\r\nfirst;\r\n", "{text}");
    let event = assert_finished(&capture, "WARN", "idle_timeout");
    assert!(event.contains("bytes=6"), "{event}");
}

#[test]
fn an_interrupted_body_reaches_an_http11_peer_short_of_its_declared_length() {
    let capture = Capture::new();
    let text = served_until_the_idle_bound(&capture, Some("10"));
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 "), "{text}");
    assert!(declares(head, "content-length: 10"), "{text}");
    assert!(!declares(head, "transfer-encoding: chunked"), "{text}");
    assert_eq!(body, "first;", "{text}");
    let event = assert_finished(&capture, "WARN", "idle_timeout");
    assert!(event.contains("bytes=6"), "{event}");
}
