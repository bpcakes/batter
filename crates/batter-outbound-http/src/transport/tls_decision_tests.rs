//! The decision phase over real TLS on loopback, through the production
//! transport with only its verifier and session store replaced. The peer is a
//! rustls server driven by hand: it reads the ClientHello in small chunks, so
//! the hello always arrives split, completes the handshake, and then, while the
//! decision waits, sends one record in two fragments, each only after the
//! exchange has been polled for the one before. Nothing else wakes the exchange
//! while it decides, and each poll reads the connection before the decision,
//! so the whole record has been read when the decision is released. A session
//! ticket carries no plaintext: the client stores it, and the allowed request
//! is handed off and answered. A close_notify ends the TLS session although
//! TCP stays open: the allowed request is not handed off.

use crate::{
    Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, UnsentReason, Verdict,
};
use rustls::{
    NamedGroup, ServerConnection,
    client::{
        ClientSessionMemoryCache, ClientSessionStore, Resumption, Tls12ClientSessionValue,
        Tls13ClientSessionValue,
    },
    pki_types::ServerName,
};
use std::{
    future::Future,
    io::Read,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch},
    time::Instant,
};

const GRANT: &str = "grant";

/// The server reads at most this much at a time while it handshakes, so the
/// ClientHello always arrives across several reads.
const HANDSHAKE_CHUNK: usize = 64;

type Decided = DecidedExchange<&'static str, &'static str>;

/// The one record the server sends while the decision waits.
#[derive(Clone, Copy, Debug)]
enum Record {
    /// A TLS 1.3 session ticket: a post-handshake record without plaintext.
    SessionTicket,
    /// A close_notify alert. The server keeps the TCP connection open.
    CloseNotify,
}

/// A decision that counts its polls and allows once released.
struct Released {
    polls: watch::Sender<usize>,
    release: oneshot::Receiver<()>,
}

impl Future for Released {
    type Output = Verdict<&'static str, &'static str>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.polls.send_modify(|polls| *polls += 1);
        Pin::new(&mut self.release)
            .poll(cx)
            .map(|_| Verdict::Allow(GRANT))
    }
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

/// A rustls server driven by hand over one accepted connection.
struct Server {
    tcp: TcpStream,
    tls: ServerConnection,
}

impl Server {
    async fn accept(listener: &TcpListener, config: Arc<rustls::ServerConfig>) -> Self {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = ServerConnection::new(config).unwrap();
        Self { tcp, tls }
    }

    /// Complete the handshake on both sides, reading in small chunks. Records
    /// queued once it is complete, such as TLS 1.3 session tickets, stay
    /// unsent.
    async fn handshake(&mut self) {
        while self.tls.is_handshaking() {
            if self.tls.wants_write() {
                let flight = self.take_records();
                self.tcp.write_all(&flight).await.unwrap();
            } else {
                assert!(self.receive(HANDSHAKE_CHUNK).await > 0, "the client closed");
            }
        }
        // TLS 1.2 completes the server's side as it queues its own Finished,
        // which the client needs before it can decide; TLS 1.3 queues only
        // session tickets there.
        if self.tls.protocol_version() == Some(rustls::ProtocolVersion::TLSv1_2) {
            let finished = self.take_records();
            self.tcp.write_all(&finished).await.unwrap();
        }
    }

    /// Read once, at most `limit` bytes, and process them. Zero once the client
    /// has closed the connection.
    async fn receive(&mut self, limit: usize) -> usize {
        let mut chunk = vec![0; limit];
        let read = self.tcp.read(&mut chunk).await.unwrap_or(0);
        let mut rest = &chunk[..read];
        while !rest.is_empty() {
            self.tls.read_tls(&mut rest).unwrap();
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

    /// The plaintext the client has sent so far.
    fn plaintext(&mut self) -> Vec<u8> {
        let mut plaintext = Vec::new();
        // Ends with WouldBlock once no more plaintext is buffered.
        let _ = self.tls.reader().read_to_end(&mut plaintext);
        plaintext
    }

    /// Send `record` in two fragments, each only after the exchange has been
    /// polled for what came before, and return once it has been polled for the
    /// second, when the whole record has been read.
    async fn send_in_two_fragments(&mut self, record: &[u8], polls: &mut watch::Receiver<usize>) {
        let (first, second) = record.split_at(record.len() / 2);
        for fragment in [first, second] {
            let before = *polls.borrow_and_update();
            self.tcp.write_all(fragment).await.unwrap();
            polls.wait_for(|polls| *polls > before).await.unwrap();
        }
    }

    /// Read a request head and answer it, then return the plaintext received.
    async fn answer(&mut self) -> Vec<u8> {
        let mut received = Vec::new();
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
        self.tcp.write_all(&reply).await.unwrap();
        received
    }

    /// Every plaintext byte the client sends until it closes the connection.
    async fn drain(&mut self) -> Vec<u8> {
        let mut received = Vec::new();
        while self.receive(4096).await > 0 {
            received.extend(self.plaintext());
        }
        received
    }
}

/// A server config for `version` sending `tickets` TLS 1.3 tickets, and a
/// client of the production profile that trusts only its certificate and
/// reports the tickets it stores.
fn trusted_pair(
    version: &'static rustls::SupportedProtocolVersion,
    tickets: usize,
    port: u16,
) -> (Arc<rustls::ServerConfig>, Client, watch::Receiver<usize>) {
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
    let origin = Origin::https(&format!("https://localhost:{port}")).unwrap();
    let connect = ConnectTimeout::new(Duration::from_secs(2)).unwrap();
    let mut client = Client::new(origin, connect).unwrap();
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
    client.tls = Arc::new(config);
    (Arc::new(server), client, stored)
}

/// What one decided exchange saw while the server sent `record`.
struct Seen {
    outcome: Decided,
    /// The plaintext the server received.
    plaintext: Vec<u8>,
    /// TLS 1.3 tickets the client had stored when the decision was released.
    tickets_stored: usize,
}

/// Decide an exchange while the server sends `record` over `version`,
/// releasing the decision only once the exchange has read the whole record.
async fn allowed_after(record: Record, version: &'static rustls::SupportedProtocolVersion) -> Seen {
    let tickets = match record {
        Record::SessionTicket => 1,
        Record::CloseNotify => 0,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (config, client, stored) = trusted_pair(version, tickets, port);
    let (polls, mut asked) = watch::channel(0);
    let (allow, release) = oneshot::channel();
    let decide = async move |_: Instant| Released { polls, release }.await;
    let request = client
        .request(http::Method::GET, ["effect"])
        .prepare()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let limit = ResponseLimit::new(1024).unwrap();
    let exchange = tokio::spawn(request.send_decided(deadline, limit, decide));
    let mut server = Server::accept(&listener, config).await;
    server.handshake().await;
    asked.wait_for(|polls| *polls >= 1).await.unwrap();
    let pending = match record {
        Record::SessionTicket => server.take_records(),
        Record::CloseNotify => {
            server.tls.send_close_notify();
            server.take_records()
        }
    };
    assert!(!pending.is_empty(), "{record:?}: nothing to send");
    server.send_in_two_fragments(&pending, &mut asked).await;
    let tickets_stored = *stored.borrow();
    allow.send(()).unwrap();
    let plaintext = match record {
        Record::SessionTicket => server.answer().await,
        Record::CloseNotify => server.drain().await,
    };
    Seen {
        outcome: exchange.await.unwrap(),
        plaintext,
        tickets_stored,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_ticket_while_deciding_keeps_the_connection_and_the_request_is_handed_off() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let seen = allowed_after(Record::SessionTicket, &rustls::version::TLS13).await;
        assert_eq!(
            seen.tickets_stored, 1,
            "the client had not stored the ticket"
        );
        let DecidedExchange::Handed(GRANT, Handed::Responded(response)) = &seen.outcome else {
            panic!("{:?}", seen.outcome);
        };
        assert_eq!(
            response.body().complete().map(|body| &body[..]),
            Some(&b"hello"[..]),
            "the answer was not read"
        );
        assert!(
            seen.plaintext.starts_with(b"GET /effect HTTP/1.1\r\n"),
            "not one request: {:?}",
            String::from_utf8_lossy(&seen.plaintext)
        );
    })
    .await
    .expect("bounded TLS decision");
}

#[tokio::test(flavor = "current_thread")]
async fn a_close_notify_while_deciding_ends_the_connection_and_the_request_is_unsent() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let seen = allowed_after(Record::CloseNotify, version).await;
            assert!(
                matches!(&seen.outcome, DecidedExchange::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
                "{version:?}: {:?}",
                seen.outcome
            );
            assert!(
                seen.plaintext.is_empty(),
                "{version:?}: {} plaintext bytes reached the server",
                seen.plaintext.len()
            );
        }
    })
    .await
    .expect("bounded TLS decision");
}
