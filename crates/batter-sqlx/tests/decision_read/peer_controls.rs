use super::*;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

pub(super) const STARTUP: &[u8] = b"\0\0\0\x17\0\x03\0\0user\0decision\0\0";

#[tokio::test]
async fn startup_requires_version_login_and_complete_parameters() {
    let peer = Peer::start(Script::SilentStartup).await;
    for (index, body) in [
        &b""[..],
        b"\0\x03\0\x01user\0decision\0\0",
        b"\0\x03\0\0database\0decision\0\0",
        b"\0\x03\0\0user\0\0\0",
        b"\0\x03\0\0user\0other\0\0",
        b"\0\x03\0\0user\0decision\0user\0decision\0\0",
        b"\0\x03\0\0user\0decision",
        b"\0\x03\0\0user\0decision\0",
        b"\0\x03\0\0user\0decision\0\0extra",
    ]
    .into_iter()
    .enumerate()
    {
        let mut socket = TcpStream::connect(peer.address).await.unwrap();
        socket
            .write_i32(i32::try_from(body.len() + 4).unwrap())
            .await
            .unwrap();
        socket.write_all(body).await.unwrap();
        let transcript = peer.ended(index).await;
        assert_eq!(transcript.end, End::RejectedFrame);
        assert!(transcript.messages.is_empty());
    }
    let index = peer.accepted();
    let mut socket = TcpStream::connect(peer.address).await.unwrap();
    socket.write_i32(8).await.unwrap();
    socket.write_all(&SSL_REQUEST).await.unwrap();
    let reply = observation::before(tokio::time::Instant::now() + OBSERVE, socket.read_u8())
        .await
        .expect("SSLRequest answered within the observation bound")
        .unwrap();
    assert_eq!(reply, b'N');
    let body = b"\0\x03\0\0database\0decision\0user\0decision\0\0";
    socket
        .write_i32(i32::try_from(body.len() + 4).unwrap())
        .await
        .unwrap();
    socket.write_all(body).await.unwrap();
    socket.shutdown().await.unwrap();
    let transcript = peer.ended(index).await;
    assert_eq!(transcript.messages, [Frontend::Startup]);
    assert_eq!(transcript.end, End::BoundaryEof);
}

/// Accept the greeting bytes (or none), then fail the next write.
struct BreakAfter(usize);

impl AsyncWrite for BreakAfter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.0 == 0 {
            return Poll::Ready(Err(ErrorKind::BrokenPipe.into()));
        }
        let count = self.0.min(bytes.len());
        self.0 -= count;
        Poll::Ready(Ok(count))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn failed_greeting_ordinary_and_held_writes_end_the_transcript() {
    for (script, fail_greeting) in [
        (Script::Row(1), true),
        (Script::Row(1), false),
        (Script::Withheld(1), false),
    ] {
        let peer = Peer::start(script).await;
        let mut bytes = STARTUP.to_vec();
        for (tag, body) in [
            (b'P', &b"\0SELECT 1\0\0\0"[..]),
            (b'B', b"\0\0\0\0\0\0\0\x01\0\x01"),
            (b'E', b"\0\0\0\0\0"),
            (b'S', b""),
            (b'X', b""),
        ] {
            crate::encode::message(&mut bytes, tag, body);
        }
        let allowed = if fail_greeting {
            0
        } else {
            Conversation::start(script).1.len() + 1
        };
        let socket = tokio::io::join(bytes.as_slice(), BreakAfter(allowed));
        peer.release();
        let connection = Connection::open(&peer.transcripts, script, peer.gates.clone());
        observation::before(
            tokio::time::Instant::now() + OBSERVE,
            connection.serve(socket),
        )
        .await
        .expect("failed write ended the conversation within the observation bound");
        let transcript = peer.transcript(0);
        assert_eq!(transcript.end, End::IoError);
        if fail_greeting {
            assert_eq!(transcript.messages, [Frontend::Startup]);
        } else {
            assert_eq!(transcript.messages.last(), Some(&Frontend::Sync));
        }
        if matches!(script, Script::Withheld(_)) {
            assert!(futures_util::poll!(std::pin::pin!(peer.gates.replied.notified())).is_ready());
            assert_eq!(*peer.gates.reply.lock().unwrap(), Reply::Failed);
        }
    }
}
