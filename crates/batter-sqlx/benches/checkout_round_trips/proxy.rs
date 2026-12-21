use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[derive(Default)]
pub(crate) struct WireCounters {
    ready_for_query: AtomicU64,
    simple_queries: AtomicU64,
    parses: AtomicU64,
    binds: AtomicU64,
    bare_pings: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Snapshot {
    pub(crate) ready_for_query: u64,
    pub(crate) simple_queries: u64,
    pub(crate) parses: u64,
    pub(crate) binds: u64,
    pub(crate) bare_pings: u64,
}

impl WireCounters {
    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            ready_for_query: self.ready_for_query.load(Ordering::SeqCst),
            simple_queries: self.simple_queries.load(Ordering::SeqCst),
            parses: self.parses.load(Ordering::SeqCst),
            binds: self.binds.load(Ordering::SeqCst),
            bare_pings: self.bare_pings.load(Ordering::SeqCst),
        }
    }
}

impl Snapshot {
    pub(crate) fn delta(self, before: Self) -> Self {
        Self {
            ready_for_query: self.ready_for_query - before.ready_for_query,
            simple_queries: self.simple_queries - before.simple_queries,
            parses: self.parses - before.parses,
            binds: self.binds - before.binds,
            bare_pings: self.bare_pings - before.bare_pings,
        }
    }

    pub(crate) fn add_assign(&mut self, other: Self) {
        self.ready_for_query += other.ready_for_query;
        self.simple_queries += other.simple_queries;
        self.parses += other.parses;
        self.binds += other.binds;
        self.bare_pings += other.bare_pings;
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Direction {
    Client,
    Server,
}

pub(crate) struct FrameParser {
    buffer: Vec<u8>,
    startup_done: bool,
    saw_op_since_sync: bool,
}

impl FrameParser {
    pub(crate) fn new(direction: Direction) -> Self {
        Self {
            buffer: Vec::new(),
            startup_done: direction == Direction::Server,
            saw_op_since_sync: false,
        }
    }

    pub(crate) fn feed_client(&mut self, bytes: &[u8], counters: &WireCounters) {
        self.buffer.extend_from_slice(bytes);
        if !self.startup_done {
            if self.buffer.len() < 4 {
                return;
            }
            let length = u32::from_be_bytes(self.buffer[0..4].try_into().unwrap()) as usize;
            if self.buffer.len() < length {
                return;
            }
            let ssl_request = length == 8 && self.buffer[4..8] == [0x04, 0xd2, 0x16, 0x2f];
            self.buffer.drain(..length);
            if !ssl_request {
                self.startup_done = true;
            }
        }
        while self.buffer.len() >= 5 {
            let kind = self.buffer[0];
            let length = u32::from_be_bytes(self.buffer[1..5].try_into().unwrap()) as usize;
            if self.buffer.len() < 1 + length {
                break;
            }
            match kind {
                b'Q' => {
                    counters.simple_queries.fetch_add(1, Ordering::SeqCst);
                    self.saw_op_since_sync = false;
                }
                b'P' => {
                    counters.parses.fetch_add(1, Ordering::SeqCst);
                    self.saw_op_since_sync = true;
                }
                b'B' => {
                    counters.binds.fetch_add(1, Ordering::SeqCst);
                    self.saw_op_since_sync = true;
                }
                b'C' | b'D' | b'E' => self.saw_op_since_sync = true,
                b'S' => {
                    if !self.saw_op_since_sync {
                        counters.bare_pings.fetch_add(1, Ordering::SeqCst);
                    }
                    self.saw_op_since_sync = false;
                }
                _ => {}
            }
            self.buffer.drain(..1 + length);
        }
    }

    pub(crate) fn feed_server(&mut self, bytes: &[u8], counters: &WireCounters) {
        self.buffer.extend_from_slice(bytes);
        while self.buffer.len() >= 5 {
            let kind = self.buffer[0];
            let length = u32::from_be_bytes(self.buffer[1..5].try_into().unwrap()) as usize;
            if self.buffer.len() < 1 + length {
                break;
            }
            if kind == b'Z' {
                counters.ready_for_query.fetch_add(1, Ordering::SeqCst);
            }
            self.buffer.drain(..1 + length);
        }
    }
}

async fn relay(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    direction: Direction,
    counters: Arc<WireCounters>,
) {
    let mut parser = FrameParser::new(direction);
    let mut buf = [0_u8; 8192];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        match direction {
            Direction::Client => parser.feed_client(&buf[..n], &counters),
            Direction::Server => parser.feed_server(&buf[..n], &counters),
        }
        if writer.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
}

pub(crate) async fn start_proxy(upstream: String) -> (SocketAddr, Arc<WireCounters>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let counters = Arc::new(WireCounters::default());
    let shared = Arc::clone(&counters);
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream = upstream.clone();
            let counters = Arc::clone(&shared);
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(&upstream).await else {
                    return;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                let c2s = tokio::spawn(relay(cr, sw, Direction::Client, Arc::clone(&counters)));
                let s2c = tokio::spawn(relay(sr, cw, Direction::Server, counters));
                let _ = tokio::join!(c2s, s2c);
            });
        }
    });
    (address, counters)
}
