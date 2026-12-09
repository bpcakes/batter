//! One provider mutation through the protected outbound exchange, and one
//! attempt whose connection the operating system refuses. Both stay on
//! loopback: a local fixture stands in for the provider and answers one
//! request, and the second client targets the reserved client-side port of an
//! established loopback connection.

use batter::{
    BoxError,
    operation::{OperationContext, OperationError, OperationOwner},
    outbound_http::{
        Body, Client, ConnectTimeout, Exchange, Origin, ResponseLimit,
        http::{HeaderName, HeaderValue, Method, StatusCode},
    },
};
use std::{convert::Infallible, io, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    time::timeout_at,
};

const BUDGET: Duration = Duration::from_secs(5);
const RECORD_RESERVE: Duration = Duration::from_millis(500);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const RESPONSE_LIMIT: usize = 16 * 1024;
const CREDENTIAL: &str = "Bearer example-credential";
const RECEIPT: &[u8] = br#"{"receipt":"example-1"}"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fence {
    Released,
    Held,
    Settled,
}

fn settle(exchange: &Exchange) -> Fence {
    match exchange {
        Exchange::NotStarted(_) | Exchange::NotDispatched(_) => Fence::Released,
        Exchange::Unknown(_) => Fence::Held,
        Exchange::Responded(response) => match (response.status(), response.body()) {
            (StatusCode::CREATED, Body::Complete(_receipt)) => Fence::Settled,
            _ => Fence::Held,
        },
    }
}

async fn mutate(
    client: &Client,
    context: &OperationContext,
) -> Result<(Exchange, Option<Fence>), BoxError> {
    let limit = ResponseLimit::new(RESPONSE_LIMIT)?;
    let request = client
        .request(Method::POST, ["v1", "effects"])
        .header(
            HeaderName::from_static("authorization"),
            HeaderValue::from_static(CREDENTIAL),
        )
        .json(&serde_json::json!({ "effect": "example", "amount": 1 }))
        .prepare()?;
    let phases = context.reserve_finalization(RECORD_RESERVE)?;
    phases
        .work()
        .run("example.fence", |_scope| async { Ok::<_, Infallible>(()) })
        .await?;
    let exchange = request.send_in(phases.work(), limit).await;
    let fence = settle(&exchange);
    let recorded = match phases
        .finalization()
        .run("example.record", |_scope| async move {
            Ok::<_, Infallible>(fence)
        })
        .await
    {
        Ok(fence) => Some(fence),
        Err(OperationError::Interrupted(_)) => None,
        Err(OperationError::Failed(never)) => match never {},
    };
    Ok((exchange, recorded))
}

async fn answer_once(listener: TcpListener, head: String, body: &[u8]) -> io::Result<Vec<u8>> {
    let (mut stream, _) = listener.accept().await?;
    let request = read_request(&mut stream).await?;
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await?;
    Ok(request)
}

fn receipt_head() -> String {
    format!(
        "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n",
        RECEIPT.len()
    )
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    let mut length = None;
    while length.is_none_or(|total| request.len() < total) {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        request.extend_from_slice(&chunk[..read]);
        length = length.or_else(|| request_length(&request));
    }
    Ok(request)
}

fn request_length(request: &[u8]) -> Option<usize> {
    let head = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")?
        + 4;
    let declared = std::str::from_utf8(&request[..head])
        .ok()?
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        });
    Some(head + declared.unwrap_or(0))
}

// Keep both ends open so the port refuses new connections on macOS and Linux;
// do not drop before the exchange completes.
struct RefusingPort {
    connection: (TcpStream, TcpStream),
}

impl RefusingPort {
    fn address(&self) -> io::Result<SocketAddr> {
        self.connection.0.local_addr()
    }
}

async fn refusing_port() -> io::Result<RefusingPort> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let socket = TcpSocket::new_v4()?;
        socket.bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
        let client = socket.connect(listener.local_addr()?).await?;
        let (peer, _) = listener.accept().await?;
        Ok(RefusingPort {
            connection: (client, peer),
        })
    })
    .await?
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), BoxError> {
    std::panic::set_hook(batter::redacting_panic_hook());
    let connect_timeout = ConnectTimeout::new(CONNECT_TIMEOUT)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let client = Client::new(Origin::loopback(listener.local_addr()?)?, connect_timeout)?;
    let context = OperationOwner::new(BUDGET)?.into_context();
    let (received, sent) = tokio::join!(
        timeout_at(
            context.deadline(),
            answer_once(listener, receipt_head(), RECEIPT)
        ),
        mutate(&client, &context),
    );
    let (exchange, _fence) = sent?;
    println!("mutation exchange: {}", exchange.label());
    let _request = received??;

    let refusing = refusing_port().await?;
    let client = Client::new(Origin::loopback(refusing.address()?)?, connect_timeout)?;
    let context = OperationOwner::new(BUDGET)?.into_context();
    let (unreachable, _fence) = mutate(&client, &context).await?;
    println!("closed-port exchange: {}", unreachable.label());
    Ok(())
}

#[cfg(test)]
#[path = "outbound_exchange/tests.rs"]
mod tests;
