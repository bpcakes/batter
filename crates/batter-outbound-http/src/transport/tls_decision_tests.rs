//! The decision phase over real TLS on loopback, through the production
//! transport with only its verifier replaced, as in `tls_tests`. While the
//! decision waits, the peer sends one record after the handshake and keeps TCP
//! open. A session ticket carries no plaintext, so the connection still runs
//! and the allowed request is handed off and answered. A close_notify ends the
//! TLS session, so the allowed request is not handed off, although the socket
//! never saw a FIN. The decision is released only after the exchange has been
//! polled again, which only that record's readiness can cause.

use crate::{
    Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, UnsentReason, Verdict,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch},
    task::JoinHandle,
    time::Instant,
};

use super::{AsyncRead, AsyncWrite, Context, Pin, Poll, ReadBuf};
use std::{future::Future, io, task::ready};

const GRANT: &str = "grant";

type Decided = DecidedExchange<&'static str, &'static str>;

/// The one record the peer sends while the decision waits.
#[derive(Clone, Copy, Debug)]
enum Record {
    /// A TLS 1.3 session ticket: a post-handshake record without plaintext.
    SessionTicket,
    /// A close_notify alert. The peer keeps the TCP connection open.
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

/// How far the server's reads have come.
#[derive(Clone, Copy, Debug)]
enum Reads {
    /// The ClientHello has not been read.
    Hello,
    /// The ClientHello was read; the next read waits for the test.
    Held,
    /// The test resumed the reads.
    Open,
}

/// The server's TCP stream. The ClientHello passes, then reads wait until the
/// test resumes them, so the server reads the client's Finished, and sends its
/// session ticket, only once the client is deciding.
struct HeldAfterHello {
    tcp: TcpStream,
    reads: Reads,
    resume: oneshot::Receiver<()>,
}

impl AsyncRead for HeldAfterHello {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if let Reads::Held = this.reads {
            ready!(Pin::new(&mut this.resume).poll(cx)).expect("the test resumes the reads");
            this.reads = Reads::Open;
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.tcp).poll_read(cx, buf))?;
        if let Reads::Hello = this.reads
            && buf.filled().len() > before
        {
            this.reads = Reads::Held;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for HeldAfterHello {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// A server for `version` and a client of the production profile that trusts
/// only its certificate.
async fn trusted_pair(
    version: &'static rustls::SupportedProtocolVersion,
    tickets: usize,
) -> (TcpListener, tokio_rustls::TlsAcceptor, Client) {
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = Origin::https(&format!("https://localhost:{port}")).unwrap();
    let connect = ConnectTimeout::new(Duration::from_secs(2)).unwrap();
    let mut client = Client::new(origin, connect).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let verifier =
        rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .unwrap();
    let mut config = (*client.tls).clone();
    config.dangerous().set_certificate_verifier(verifier);
    client.tls = Arc::new(config);
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    (listener, acceptor, client)
}

/// Read plaintext until the request head is complete or the client closes.
async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
    let mut head = Vec::new();
    let mut chunk = [0; 1024];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut chunk).await {
            Ok(read @ 1..) => head.extend_from_slice(&chunk[..read]),
            Ok(0) | Err(_) => break,
        }
        assert!(head.len() < 8192, "unbounded fixture request");
    }
    head
}

/// Serve one connection: send `record` once `send` fires, then return every
/// plaintext byte the client sent, answering a complete request head.
fn serve(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    record: Record,
    send: oneshot::Receiver<()>,
) -> JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        match record {
            Record::SessionTicket => {
                // Resuming the reads lets the server finish its handshake,
                // which sends the ticket.
                let held = HeldAfterHello {
                    tcp,
                    reads: Reads::Hello,
                    resume: send,
                };
                let mut stream = acceptor.accept(held).await.unwrap();
                let head = read_head(&mut stream).await;
                if head.ends_with(b"\r\n\r\n") {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello")
                        .await
                        .unwrap();
                    stream.shutdown().await.unwrap();
                }
                head
            }
            Record::CloseNotify => {
                let mut stream = acceptor.accept(tcp).await.unwrap();
                send.await.unwrap();
                stream.get_mut().1.send_close_notify();
                stream.flush().await.unwrap();
                // Everything the client sends until it closes the socket.
                let mut plaintext = Vec::new();
                let mut chunk = [0; 1024];
                while let Ok(read @ 1..) = stream.read(&mut chunk).await {
                    plaintext.extend_from_slice(&chunk[..read]);
                }
                plaintext
            }
        }
    })
}

/// Decide an exchange while the peer sends `record`, allowing only after the
/// exchange has read it. Returns the outcome and the peer's plaintext.
async fn allowed_after(
    record: Record,
    version: &'static rustls::SupportedProtocolVersion,
) -> (Decided, Vec<u8>) {
    let tickets = match record {
        Record::SessionTicket => 1,
        Record::CloseNotify => 0,
    };
    let (listener, acceptor, client) = trusted_pair(version, tickets).await;
    let (send, sent) = oneshot::channel();
    let server = serve(listener, acceptor, record, sent);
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
    asked.wait_for(|polls| *polls >= 1).await.unwrap();
    send.send(()).unwrap();
    // Only the record's readiness wakes the exchange while it decides, and
    // each poll reads the connection before it polls the decision.
    asked.wait_for(|polls| *polls >= 2).await.unwrap();
    allow.send(()).unwrap();
    let outcome = exchange.await.unwrap();
    (outcome, server.await.unwrap())
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_ticket_while_deciding_keeps_the_connection_and_the_request_is_handed_off() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (outcome, plaintext) =
            allowed_after(Record::SessionTicket, &rustls::version::TLS13).await;
        let DecidedExchange::Handed(GRANT, Handed::Responded(response)) = &outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(
            response.body().complete().map(|body| &body[..]),
            Some(&b"hello"[..]),
            "the answer was not read"
        );
        assert!(
            plaintext.starts_with(b"GET /effect HTTP/1.1\r\n") && plaintext.ends_with(b"\r\n\r\n"),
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
            let (outcome, plaintext) = allowed_after(Record::CloseNotify, version).await;
            assert!(
                matches!(&outcome, DecidedExchange::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
                "{version:?}: {outcome:?}"
            );
            assert!(
                plaintext.is_empty(),
                "{version:?}: {} plaintext bytes reached the peer",
                plaintext.len()
            );
        }
    })
    .await
    .expect("bounded TLS decision");
}
