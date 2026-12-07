//! The decision phase over real TLS on loopback, composed from the production
//! pieces: the TLS assembly with both write guards (`secure`), hyper's HTTP/1
//! handshake and the decision phase, with the production client profile whose
//! verifier and session store alone are replaced. The client's raw reads below
//! TLS and its plaintext reads above it are observed. The peer is a rustls
//! server driven by hand: it reads the ClientHello in small chunks, so the
//! hello always arrives split, completes the handshake, and then, while the
//! decision waits, sends one record in two fragments, each only after the
//! client has consumed everything sent before. The decision is released only
//! once the client shows that it processed the whole record: the session store
//! holds the ticket, or the plaintext read returned the end. A session ticket
//! carries no plaintext, so the allowed request is handed off and answered. A
//! close_notify ends the TLS session although TCP stays open, so the allowed
//! request is not handed off.

use super::{
    decision_tests::handoffs,
    secure,
    socket_decision_tests::{
        Asked, Decided, GRANT, Seen, limit, observed, observing, open_gate, released, request,
    },
};
use crate::{
    Client, ConnectTimeout, DecidedExchange, Handed, Origin, UnsentReason, send::decided::decide_on,
};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::{
    NamedGroup, ServerConnection,
    client::{
        ClientSessionMemoryCache, ClientSessionStore, Resumption, Tls12ClientSessionValue,
        Tls13ClientSessionValue,
    },
    pki_types::ServerName,
};
use std::{io::Read, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    time::sleep_until,
};

/// The server reads at most this much at a time while it handshakes, so the
/// ClientHello always arrives across several reads.
const HANDSHAKE_CHUNK: usize = 64;

/// The one record the server sends while the decision waits.
#[derive(Clone, Copy, Debug)]
enum Record {
    /// A TLS 1.3 session ticket: a post-handshake record without plaintext.
    SessionTicket,
    /// A close_notify alert. The server keeps the TCP connection open.
    CloseNotify,
}

/// The client's session store, which also counts the TLS 1.3 tickets the
/// client stores: the client-side sign that a ticket record was processed.
#[derive(Debug)]
struct ReportingStore {
    inner: ClientSessionMemoryCache,
    tickets: watch::Sender<usize>,
}

impl ClientSessionStore for ReportingStore {
    fn set_kx_hint(&self, server_name: ServerName<'static>, group: NamedGroup) {
        self.inner.set_kx_hint(server_name, group);
    }

    fn kx_hint(&self, server_name: &ServerName<'_>) -> Option<NamedGroup> {
        self.inner.kx_hint(server_name)
    }

    fn set_tls12_session(&self, server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
        self.inner.set_tls12_session(server_name, value);
    }

    fn tls12_session(&self, server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.inner.tls12_session(server_name)
    }

    fn remove_tls12_session(&self, server_name: &ServerName<'static>) {
        self.inner.remove_tls12_session(server_name);
    }

    fn insert_tls13_ticket(
        &self,
        server_name: ServerName<'static>,
        value: Tls13ClientSessionValue,
    ) {
        self.inner.insert_tls13_ticket(server_name, value);
        self.tickets.send_modify(|tickets| *tickets += 1);
    }

    fn take_tls13_ticket(
        &self,
        server_name: &ServerName<'static>,
    ) -> Option<Tls13ClientSessionValue> {
        self.inner.take_tls13_ticket(server_name)
    }
}

/// A rustls server driven by hand over one accepted connection, counting the
/// bytes it has sent.
struct Server {
    tcp: TcpStream,
    tls: ServerConnection,
    sent: usize,
}

impl Server {
    /// Accept one client and complete the handshake on both sides, reading at
    /// most `chunk` bytes at a time. This is the only way to get a `Server`,
    /// so nothing can answer or drain before the handshake. Records queued
    /// once it is complete, such as TLS 1.3 session tickets, stay unsent.
    async fn accept(
        listener: &TcpListener,
        config: Arc<rustls::ServerConfig>,
        chunk: usize,
    ) -> Self {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = ServerConnection::new(config).unwrap();
        let mut server = Self { tcp, tls, sent: 0 };
        while server.tls.is_handshaking() {
            if server.tls.wants_write() {
                let flight = server.take_records();
                server.send(&flight).await;
            } else {
                assert!(server.receive(chunk).await > 0, "the client closed");
            }
        }
        // TLS 1.2 completes the server's side as it queues its own Finished,
        // which the client needs before it can decide; TLS 1.3 queues only
        // session tickets there.
        if server.tls.protocol_version() == Some(rustls::ProtocolVersion::TLSv1_2) {
            let finished = server.take_records();
            server.send(&finished).await;
        }
        server
    }

    async fn send(&mut self, bytes: &[u8]) {
        self.tcp.write_all(bytes).await.unwrap();
        self.sent += bytes.len();
    }

    /// Read once, at most `limit` bytes, and process them. Zero once the client
    /// has closed the connection.
    async fn receive(&mut self, limit: usize) -> usize {
        let mut chunk = vec![0; limit];
        let read = self.tcp.read(&mut chunk).await.unwrap_or(0);
        let mut rest = &chunk[..read];
        while !rest.is_empty() {
            let consumed = self.tls.read_tls(&mut rest).unwrap();
            assert!(
                consumed > 0,
                "server TLS read made no progress with {} bytes remaining",
                rest.len()
            );
            self.tls.process_new_packets().unwrap();
        }
        read
    }

    /// Every TLS record the server has queued.
    fn take_records(&mut self) -> Vec<u8> {
        let mut records = Vec::new();
        while self.tls.wants_write() {
            self.tls.write_tls(&mut records).unwrap();
        }
        records
    }

    /// How many decrypted plaintext bytes wait to be read, without reading
    /// them.
    fn buffered(&mut self) -> usize {
        self.tls
            .process_new_packets()
            .unwrap()
            .plaintext_bytes_to_read()
    }

    /// The plaintext the client has sent so far.
    fn plaintext(&mut self) -> Vec<u8> {
        let mut plaintext = Vec::new();
        // Ends with WouldBlock once no more plaintext is buffered.
        let _ = self.tls.reader().read_to_end(&mut plaintext);
        plaintext
    }

    /// Send `record` in two fragments, each once the client's raw reads have
    /// consumed every byte sent before it, and return when they have consumed
    /// the second.
    async fn send_in_two_fragments(&mut self, record: &[u8], raw: &mut watch::Receiver<Seen>) {
        let (first, second) = record.split_at(record.len() / 2);
        for fragment in [first, second] {
            self.send(fragment).await;
            let sent = self.sent;
            raw.wait_for(|seen| seen.bytes() >= sent).await.unwrap();
        }
    }

    /// Read a request head and answer it, then return the plaintext received,
    /// starting from any the handshake reads already decrypted.
    async fn answer(&mut self) -> Vec<u8> {
        let mut received = self.plaintext();
        while !received.ends_with(b"\r\n\r\n") {
            let read = self.receive(4096).await;
            received.extend(self.plaintext());
            assert!(
                read > 0,
                "the client closed before its request was complete"
            );
            assert!(received.len() < 8192, "unbounded fixture request");
        }
        let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello";
        std::io::Write::write_all(&mut self.tls.writer(), answer).unwrap();
        let reply = self.take_records();
        self.send(&reply).await;
        received
    }

    /// Every plaintext byte the client sends until it closes the connection,
    /// starting from any that earlier reads, the handshake's included, already
    /// decrypted.
    async fn drain(&mut self) -> Vec<u8> {
        let mut received = self.plaintext();
        while self.receive(4096).await > 0 {
            received.extend(self.plaintext());
        }
        received
    }
}

/// A server config for `version` sending `tickets` TLS 1.3 tickets, and the
/// production client profile trusting only its certificate, with a store that
/// reports the tickets it holds.
fn trusted_pair(
    version: &'static rustls::SupportedProtocolVersion,
    tickets: usize,
) -> (
    Arc<rustls::ServerConfig>,
    Arc<rustls::ClientConfig>,
    watch::Receiver<usize>,
) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )
        .unwrap();
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    server.send_tls13_tickets = tickets;
    let origin = Origin::https("https://localhost:1").unwrap();
    let client = Client::new(origin, ConnectTimeout::new(Duration::from_secs(2)).unwrap()).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let verifier =
        rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .unwrap();
    let (reported, stored) = watch::channel(0);
    let store = ReportingStore {
        inner: ClientSessionMemoryCache::new(8),
        tickets: reported,
    };
    let mut config = (*client.tls).clone();
    config.dangerous().set_certificate_verifier(verifier);
    config.resumption = Resumption::store(Arc::new(store));
    (Arc::new(server), Arc::new(config), stored)
}

/// Decide an exchange over TLS `version` while the server sends `record`,
/// releasing the decision only once the client shows that it processed the
/// whole record. Returns the outcome and the plaintext the server received.
async fn allowed_after(
    record: Record,
    version: &'static rustls::SupportedProtocolVersion,
) -> (Decided, Vec<u8>) {
    let tickets = match record {
        Record::SessionTicket => 1,
        Record::CloseNotify => 0,
    };
    let (server_config, client_config, mut stored) = trusted_pair(version, tickets);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let gate = open_gate();
    let (decision, mut asked, allow) = released();
    let (raw_io, mut raw) = observed(TcpStream::connect(address).await.unwrap());
    let (plain_seen, mut plain) = watch::channel(Seen::Bytes(0));
    let client = async {
        let name = ServerName::try_from("localhost").unwrap();
        let secured = secure(raw_io, client_config, name, &gate).await.unwrap();
        let plain_io = observing(secured, plain_seen);
        let connected = http1::handshake(TokioIo::new(plain_io)).await.unwrap();
        let timer = sleep_until(gate.deadline);
        let cancelled = std::future::pending::<()>();
        tokio::pin!(timer, cancelled);
        decide_on(
            connected,
            request(),
            &gate,
            limit(),
            timer,
            cancelled,
            |_| Ok(((), decision)),
        )
        .await
    };
    let server = async {
        let mut server = Server::accept(&listener, server_config, HANDSHAKE_CHUNK).await;
        asked
            .wait_for(|asked| *asked == Asked::Asked)
            .await
            .unwrap();
        let pending = match record {
            Record::SessionTicket => server.take_records(),
            Record::CloseNotify => {
                server.tls.send_close_notify();
                server.take_records()
            }
        };
        assert!(!pending.is_empty(), "{record:?}: nothing to send");
        server.send_in_two_fragments(&pending, &mut raw).await;
        // The client-side sign that it processed the whole record.
        match record {
            Record::SessionTicket => {
                stored.wait_for(|tickets| *tickets >= 1).await.unwrap();
            }
            Record::CloseNotify => {
                plain
                    .wait_for(|seen| matches!(seen, Seen::Ended(_)))
                    .await
                    .unwrap();
            }
        }
        allow.send(()).unwrap();
        match record {
            Record::SessionTicket => server.answer().await,
            Record::CloseNotify => server.drain().await,
        }
    };
    tokio::join!(client, server)
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_ticket_while_deciding_keeps_the_connection_and_the_request_is_handed_off() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let before = handoffs();
        let (outcome, plaintext) =
            allowed_after(Record::SessionTicket, &rustls::version::TLS13).await;
        let DecidedExchange::Handed(GRANT, Handed::Responded(response)) = &outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(handoffs(), before + 1, "not one send_request call");
        assert_eq!(
            response.body().complete().map(|body| &body[..]),
            Some(&b"hello"[..]),
            "the answer was not read"
        );
        assert!(
            plaintext.starts_with(b"GET /effect HTTP/1.1\r\n"),
            "not one request: {:?}",
            String::from_utf8_lossy(&plaintext)
        );
    })
    .await
    .expect("bounded TLS decision");
}

#[tokio::test(flavor = "current_thread")]
async fn a_close_notify_while_deciding_ends_the_connection_and_the_request_is_unsent() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let before = handoffs();
            let (outcome, plaintext) = allowed_after(Record::CloseNotify, version).await;
            assert!(
                matches!(&outcome, DecidedExchange::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
                "{version:?}: {outcome:?}"
            );
            assert_eq!(
                handoffs(),
                before,
                "{version:?}: an unsent exchange called send_request"
            );
            assert!(
                plaintext.is_empty(),
                "{version:?}: {} plaintext bytes reached the server",
                plaintext.len()
            );
        }
    })
    .await
    .expect("bounded TLS decision");
}

/// The fixture control behind "no plaintext reached the server": the drain
/// counts plaintext that earlier reads already decrypted. A client driven by
/// hand sends its Finished and a short application record in one write and
/// closes. However TCP splits that write, the server reads until rustls holds
/// the record's three plaintext bytes, so the drain always starts with them
/// buffered and must still report them.
#[tokio::test(flavor = "current_thread")]
async fn the_drain_counts_plaintext_decrypted_before_it_starts() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (server_config, client_config, _stored) = trusted_pair(&rustls::version::TLS13, 0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let client = async move {
            let name = ServerName::try_from("localhost").unwrap();
            let mut tls = rustls::ClientConnection::new(client_config, name).unwrap();
            while tls.is_handshaking() {
                if tls.wants_write() {
                    let mut flight = Vec::new();
                    while tls.wants_write() {
                        tls.write_tls(&mut flight).unwrap();
                    }
                    tcp.write_all(&flight).await.unwrap();
                } else {
                    let mut chunk = vec![0; 4096];
                    let read = tcp.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "the server closed during the handshake");
                    let mut rest = &chunk[..read];
                    while !rest.is_empty() {
                        let consumed = tls.read_tls(&mut rest).unwrap();
                        assert!(
                            consumed > 0,
                            "client TLS read made no progress with {} bytes remaining",
                            rest.len()
                        );
                        tls.process_new_packets().unwrap();
                    }
                }
            }
            // The client's Finished is queued; the fragment follows it in the
            // same write.
            std::io::Write::write_all(&mut tls.writer(), b"GET").unwrap();
            let mut last = Vec::new();
            while tls.wants_write() {
                tls.write_tls(&mut last).unwrap();
            }
            tcp.write_all(&last).await.unwrap();
            tcp.shutdown().await.unwrap();
        };
        let server = async {
            let mut server = Server::accept(&listener, server_config, 4096).await;
            // The precondition: the record is decrypted and buffered before
            // the drain starts.
            while server.buffered() < 3 {
                assert!(
                    server.receive(4096).await > 0,
                    "the client closed before its record arrived"
                );
            }
            assert_eq!(server.buffered(), 3, "more plaintext than the record");
            server.drain().await
        };
        let ((), plaintext) = tokio::join!(client, server);
        assert_eq!(plaintext, b"GET", "the drain lost decrypted plaintext");
    })
    .await
    .expect("bounded TLS fixture control");
}
