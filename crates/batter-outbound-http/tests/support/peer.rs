//! Scripted loopback HTTP/1.1 fault peer.
//!
//! Every accepted connection runs the same [`Step`] script and then closes
//! normally. The peer keeps every byte it reads from each accepted connection
//! and the raw bytes of every complete request, so a test can assert that
//! exactly one request, or not one byte, reached it, or that a stalled TLS
//! connection carried nothing but its ClientHello, and a failed one nothing
//! but its ClientHello and TLS alerts. It parses only what this
//! package sends: a request head and an optional `Content-Length` body.
//!
//! Each peer and each [`RefusingPort`] holds its port for the whole test, so
//! a client can reach only the peer it was built for, even when many test
//! processes bind ports at once.

use batter_outbound_http::{Client, ConnectTimeout, Origin, RESERVE, ResponseLimit};
use std::{fmt, io, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::Instant,
};

/// How long a test waits for the peer to observe a connection event.
const OBSERVE: Duration = Duration::from_secs(5);

/// One action on an accepted connection.
#[derive(Clone, Debug)]
pub enum Step {
    /// Read one complete request. The script ends if the client closes first.
    Read,
    /// Read whatever arrives first without expecting HTTP, such as a TLS
    /// `ClientHello`.
    Sniff,
    /// Write these bytes.
    Write(Vec<u8>),
    /// Wait before the next step.
    Pause(Duration),
    /// Keep the connection open until the client closes it.
    Hold,
    /// End the sending side (FIN) and keep reading in the next steps.
    Shutdown,
    /// Close abortively: a zero linger turns the close into a TCP reset.
    Reset,
}

/// A write step from a byte string.
pub fn write(bytes: impl AsRef<[u8]>) -> Step {
    Step::Write(bytes.as_ref().to_vec())
}

#[derive(Default)]
struct State {
    /// Every byte read from each accepted connection, in accept order, kept
    /// as each read returns.
    streams: Vec<Vec<u8>>,
    /// Connections whose script ended and whose stream the peer has dropped.
    closed: usize,
    requests: Vec<Recorded>,
    /// Bytes of a request the client began and then abandoned by closing.
    partial: Vec<Vec<u8>>,
    sniffed: Vec<Vec<u8>>,
    writes: usize,
}

/// A running peer. Dropping it stops accepting and closes its connections.
pub struct Peer {
    address: SocketAddr,
    state: watch::Sender<State>,
    task: JoinHandle<()>,
}

impl Peer {
    pub async fn start(script: impl Into<Vec<Step>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("peer binds");
        let address = listener.local_addr().expect("peer address");
        let state = watch::Sender::new(State::default());
        let task = tokio::spawn(accept(listener, script.into(), state.clone()));
        Self {
            address,
            state,
            task,
        }
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// A plain HTTP client for this peer's loopback origin.
    pub fn client(&self) -> Client {
        loopback_client(self.address)
    }

    /// An HTTPS client for this peer's address, which speaks no TLS.
    pub fn tls_client(&self, connect: Duration) -> Client {
        let origin = Origin::https(&format!("https://{}", self.address)).expect("https origin");
        Client::new(origin, connect_timeout(connect)).expect("client builds")
    }

    pub fn connections(&self) -> usize {
        self.state.borrow().streams.len()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.borrow().requests.clone()
    }

    /// Request bytes that arrived without completing a request before the
    /// client closed.
    pub fn partial(&self) -> Vec<Vec<u8>> {
        self.state.borrow().partial.clone()
    }

    pub fn sniffed(&self) -> Vec<Vec<u8>> {
        self.state.borrow().sniffed.clone()
    }

    /// How many bytes the peer has read so far, from every connection,
    /// whether or not they completed a request.
    pub fn received(&self) -> usize {
        self.state.borrow().streams.iter().map(Vec::len).sum()
    }

    /// Every byte the peer has read from its `connection`-th accepted
    /// connection, counting from zero.
    pub fn stream(&self, connection: usize) -> Vec<u8> {
        self.state.borrow().streams[connection].clone()
    }

    /// The only request this peer received. It waits for the first request,
    /// because an exchange can stop before the peer task records what it read.
    pub async fn single_request(&self) -> Recorded {
        self.wait_requests(1).await;
        let requests = self.requests();
        assert_eq!(requests.len(), 1, "requests: {requests:?}");
        assert_eq!(self.connections(), 1);
        requests.into_iter().next().expect("one request")
    }

    /// Wait until at least `count` complete requests arrived.
    pub async fn wait_requests(&self, count: usize) {
        self.wait(|state| state.requests.len() >= count).await;
    }

    /// Wait until at least `count` sniff steps completed.
    pub async fn wait_sniffed(&self, count: usize) {
        self.wait(|state| state.sniffed.len() >= count).await;
    }

    /// Wait until at least `count` write steps completed. A `Shutdown` step,
    /// which sends a FIN, counts as one.
    pub async fn wait_writes(&self, count: usize) {
        self.wait(|state| state.writes >= count).await;
    }

    /// Wait until at least `count` connections were accepted.
    pub async fn wait_connections(&self, count: usize) {
        self.wait(|state| state.streams.len() >= count).await;
    }

    /// Wait until the peer has closed at least `count` connections at the end
    /// of their scripts.
    pub async fn wait_closed(&self, count: usize) {
        self.wait(|state| state.closed >= count).await;
    }

    /// Give a wrongly started background request time to connect, then
    /// assert that nothing did.
    pub async fn assert_untouched(&self) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(self.connections(), 0, "a refused exchange connected");
    }

    async fn wait(&self, ready: impl FnMut(&State) -> bool) {
        let mut state = self.state.subscribe();
        tokio::time::timeout(OBSERVE, state.wait_for(ready))
            .await
            .expect("the peer observed the event in time")
            .expect("the peer state is open");
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn accept(listener: TcpListener, script: Vec<Step>, state: watch::Sender<State>) {
    // Dropping the set when the accept task is aborted aborts every connection.
    let mut connections = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        let connection = state.borrow().streams.len();
        state.send_modify(|state| state.streams.push(Vec::new()));
        let reads = Reads {
            state: state.clone(),
            connection,
        };
        connections.spawn(serve(stream, script.clone(), reads));
    }
}

/// Where one connection keeps the bytes it reads.
struct Reads {
    state: watch::Sender<State>,
    connection: usize,
}

impl Reads {
    fn keep(&self, bytes: &[u8]) {
        self.state
            .send_modify(|state| state.streams[self.connection].extend_from_slice(bytes));
    }
}

async fn serve(stream: TcpStream, script: Vec<Step>, reads: Reads) {
    // The script owns the stream, so it is closed before this is counted.
    run_script(stream, script, &reads).await;
    reads.state.send_modify(|state| state.closed += 1);
}

async fn run_script(mut stream: TcpStream, script: Vec<Step>, reads: &Reads) {
    let state = &reads.state;
    let mut received = Vec::new();
    for step in script {
        match step {
            Step::Read => match read_request(&mut stream, &mut received, reads).await {
                Some(request) => state.send_modify(|state| state.requests.push(request)),
                None => {
                    if !received.is_empty() {
                        state.send_modify(|state| state.partial.push(received.clone()));
                    }
                    return;
                }
            },
            Step::Sniff => {
                let mut first = vec![0; 16 * 1024];
                let read = stream.read(&mut first).await.unwrap_or(0);
                first.truncate(read);
                reads.keep(&first);
                state.send_modify(|state| state.sniffed.push(first));
            }
            Step::Write(bytes) => {
                if stream.write_all(&bytes).await.is_err() {
                    return;
                }
                state.send_modify(|state| state.writes += 1);
            }
            Step::Pause(duration) => tokio::time::sleep(duration).await,
            Step::Hold => {
                let mut sink = [0; 1024];
                while let Ok(read @ 1..) = stream.read(&mut sink).await {
                    reads.keep(&sink[..read]);
                }
                return;
            }
            Step::Shutdown => {
                if stream.shutdown().await.is_err() {
                    return;
                }
                state.send_modify(|state| state.writes += 1);
            }
            Step::Reset => {
                stream.set_zero_linger().expect("zero linger");
                return;
            }
        }
    }
}

/// Read one request: its head and its `Content-Length` body. `None` when the
/// client closed or failed before the request was complete. Every read is
/// kept in `reads` as it returns.
async fn read_request(
    stream: &mut TcpStream,
    received: &mut Vec<u8>,
    reads: &Reads,
) -> Option<Recorded> {
    let mut chunk = [0; 4096];
    loop {
        if let Some(head) = find(received, b"\r\n\r\n") {
            let length = head + 4 + content_length(&received[..head]);
            if received.len() >= length {
                let rest = received.split_off(length);
                return Some(Recorded(std::mem::replace(received, rest)));
            }
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => {
                received.extend_from_slice(&chunk[..read]);
                reads.keep(&chunk[..read]);
            }
        }
    }
}

const HANDSHAKE: u8 = 22;
const ALERT: u8 = 21;
const CLIENT_HELLO: u8 = 1;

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

fn content_length(head: &[u8]) -> usize {
    String::from_utf8_lossy(head)
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, value)| {
            value.trim().parse().expect("numeric content-length")
        })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// One complete request exactly as the peer received it.
#[derive(Clone)]
pub struct Recorded(Vec<u8>);

impl Recorded {
    /// The request line, such as `GET /v1 HTTP/1.1`.
    pub fn request_line(&self) -> &str {
        self.head().split("\r\n").next().unwrap_or_default()
    }

    /// Every value of header `name`, compared case-insensitively, in order.
    pub fn header(&self, name: &str) -> Vec<&str> {
        self.head()
            .split("\r\n")
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .filter(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
            .collect()
    }

    pub fn body(&self) -> &[u8] {
        &self.0[self.head_len() + 4..]
    }

    /// Whether `needle` occurs anywhere in the raw request.
    pub fn contains(&self, needle: &str) -> bool {
        find(&self.0, needle.as_bytes()).is_some()
    }

    fn head(&self) -> &str {
        std::str::from_utf8(&self.0[..self.head_len()]).expect("an ASCII request head")
    }

    fn head_len(&self) -> usize {
        find(&self.0, b"\r\n\r\n").expect("a recorded request has a head")
    }
}

impl fmt::Debug for Recorded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}", String::from_utf8_lossy(&self.0))
    }
}

/// A client-side port held by an established loopback connection. Keeping
/// both ends alive prevents ephemeral port reassignment, while new connects
/// are refused on both Linux and macOS. A merely bound socket stalls on macOS.
pub struct RefusingPort {
    address: SocketAddr,
    connection: (TcpStream, TcpStream),
}

impl RefusingPort {
    pub async fn bind() -> Self {
        tokio::time::timeout(Duration::from_secs(2), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            let socket = TcpSocket::new_v4().expect("socket");
            socket
                .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
                .expect("bind");
            let client = socket
                .connect(listener.local_addr().unwrap())
                .await
                .expect("connect");
            let address = client.local_addr().expect("address");
            let (peer, _) = listener.accept().await.expect("accept");
            Self {
                address,
                connection: (client, peer),
            }
        })
        .await
        .expect("bounded reservation setup")
    }

    /// The reservation remains allocated and carries no bytes from the exchange.
    pub async fn assert_reserved(&mut self) {
        let contender = TcpSocket::new_v4().unwrap();
        assert_eq!(
            contender.bind(self.address).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            self.connection.0.write_all(b"reservation").await.unwrap();
            let mut received = [0; 11];
            self.connection.1.read_exact(&mut received).await.unwrap();
            assert_eq!(&received, b"reservation");
        })
        .await
        .expect("reservation still connected");
    }

    /// A plain HTTP client for this refusing port.
    pub fn client(&self) -> Client {
        loopback_client(self.address)
    }
}

/// A plain HTTP client for a loopback `address`, with a two-second connect
/// timeout.
pub fn loopback_client(address: SocketAddr) -> Client {
    let origin = Origin::loopback(address).expect("loopback origin");
    Client::new(origin, connect_timeout(Duration::from_secs(2))).expect("client builds")
}

pub fn connect_timeout(timeout: Duration) -> ConnectTimeout {
    ConnectTimeout::new(timeout).expect("valid connect timeout")
}

pub fn limit(bytes: usize) -> ResponseLimit {
    ResponseLimit::new(bytes).expect("valid response limit")
}

pub fn millis(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

/// The caller's deadline `budget` from now.
pub fn after(budget: Duration) -> Instant {
    Instant::now() + budget
}

/// The exchange stopped at its own deadline, `RESERVE` before the caller's,
/// and returned before the caller's deadline passed: the remaining slack is
/// all scheduling delay, and it stays below `RESERVE`.
pub fn assert_within_reserve(deadline: Instant, returned: Instant) {
    assert!(
        returned >= deadline - RESERVE,
        "returned {:?} before the exchange deadline",
        (deadline - RESERVE) - returned
    );
    assert!(
        returned < deadline,
        "returned {:?} after the caller's deadline",
        returned - deadline
    );
}
