//! Checks of the raw TLS records a client sent: whole records only, one
//! ClientHello, after a failed handshake nothing but alerts, and no request
//! marker anywhere.

const HANDSHAKE: u8 = 22;

/// Assert that neither `target` nor an HTTP version appears anywhere in a TLS
/// connection's captured stream, nor in its handshake payload as the peer
/// reassembles it, where a marker split across two records is contiguous.
/// Record framing alone accepts a well-framed handshake that carries them, so
/// every whole-stream TLS check pairs the two.
pub fn assert_no_request_markers(bytes: &[u8], target: &str) {
    for (place, searched) in [
        ("stream", bytes.to_vec()),
        ("handshake payload", handshake_payload(bytes)),
    ] {
        let text = String::from_utf8_lossy(&searched);
        assert!(
            !text.contains("HTTP/1.1") && !text.contains(target),
            "request markers in the TLS {place}"
        );
    }
}

/// The payloads of the handshake records at the start of `bytes`, joined in
/// order. Parsing stops at the first incomplete record, whose bytes the raw
/// search still covers.
fn handshake_payload(bytes: &[u8]) -> Vec<u8> {
    let mut rest = bytes;
    let mut payload = Vec::new();
    while let [kind, _, _, high, low, body @ ..] = rest {
        let length = usize::from(u16::from_be_bytes([*high, *low]));
        let Some(record) = body.get(..length) else {
            break;
        };
        if *kind == HANDSHAKE {
            payload.extend_from_slice(record);
        }
        rest = &body[length..];
    }
    payload
}

const ALERT: u8 = 21;
const CLIENT_HELLO: u8 = 1;

/// Whether `bytes` begins with whole TLS handshake records containing at least
/// one complete ClientHello handshake message.
pub fn has_complete_client_hello(bytes: &[u8]) -> bool {
    let handshake = handshake_payload(bytes);
    let [CLIENT_HELLO, high, middle, low, body @ ..] = handshake.as_slice() else {
        return false;
    };
    let length = (usize::from(*high) << 16) | (usize::from(*middle) << 8) | usize::from(*low);
    body.len() >= length
}

/// Assert that `bytes` is exactly one TLS ClientHello: whole handshake records
/// whose payloads together hold one client_hello message, with no other
/// record, no further message and no partial record after it.
pub fn assert_client_hello_only(bytes: &[u8]) {
    let records = whole_records(bytes);
    for (kind, _) in &records {
        assert_eq!(*kind, HANDSHAKE, "a record that is not a handshake");
    }
    assert_one_client_hello(&records);
}

/// Assert that `bytes` is one TLS ClientHello in whole handshake records,
/// followed only by whole alert records, which a client that fails its
/// handshake may send: no other record, no partial record and no HTTP byte.
pub fn assert_client_hello_then_alerts(bytes: &[u8]) {
    let records = whole_records(bytes);
    let hello = records
        .iter()
        .take_while(|(kind, _)| *kind == HANDSHAKE)
        .count();
    let (hello, after) = records.split_at(hello);
    assert_one_client_hello(hello);
    for (kind, payload) in after {
        assert_eq!(
            *kind, ALERT,
            "a record after the ClientHello that is not an alert"
        );
        assert!(
            matches!(payload, [1 | 2, _]),
            "not an alert's level and description: {payload:?}"
        );
    }
}

/// Split `bytes` into whole TLS records, each its content type and payload,
/// rejecting a partial record or trailing bytes.
fn whole_records(bytes: &[u8]) -> Vec<(u8, &[u8])> {
    let mut rest = bytes;
    let mut records = Vec::new();
    while let [kind, _, _, high, low, payload @ ..] = rest {
        let length = usize::from(u16::from_be_bytes([*high, *low]));
        assert!(payload.len() >= length, "a partial TLS record");
        records.push((*kind, &payload[..length]));
        rest = &payload[length..];
    }
    assert!(
        rest.is_empty(),
        "{} bytes after the last record",
        rest.len()
    );
    records
}

/// Assert that the payloads of `records` together hold exactly one
/// client_hello message and nothing after it.
fn assert_one_client_hello(records: &[(u8, &[u8])]) {
    let handshake: Vec<u8> = records
        .iter()
        .flat_map(|(_, payload)| payload.iter().copied())
        .collect();
    let [message, high, middle, low, body @ ..] = handshake.as_slice() else {
        panic!("no handshake message in {} records", records.len());
    };
    assert_eq!(
        *message, CLIENT_HELLO,
        "the first message is not a ClientHello"
    );
    let length = (usize::from(*high) << 16) | (usize::from(*middle) << 8) | usize::from(*low);
    assert_eq!(
        body.len(),
        length,
        "more than one ClientHello's worth of handshake"
    );
}
