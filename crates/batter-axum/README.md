# batter-axum

Axum integration for request admission, browser origins and supervised serving. Run `cargo run -p batter --features axum --example http_service` for a working service. [Crate rustdoc](src/lib.rs)

## Retiring HTTP/1 connections

`AssembledHttp::register_http1_with_connect_info_in` takes an `HttpClosing` notice, for a process that should stop reusing connections before it drains.

- After `HttpClosing::begin` each connection gives exactly one more answer: the one under way, or else that of its next request. The answer arrives whole and the connection closes. It carries `Connection: close` if retirement had begun when the response was produced. No later request is routed.
- Idle connections stay open through the notice. Lifecycle drain closes the ones still idle, including one whose request has arrived but is not yet read; drain without a notice closes them at once.
- **The guarantee rests on the notice lasting longer than the clients' keep-alive idle time** (behind a load balancer or CDN, the edge's). Otherwise drain can close a connection just as a pooled request is sent on it.
- A client that pipelines is not covered: nothing behind the last answer is routed, and the client retries it on another connection.
- **A handler that must not lose an upload reads it to the end before it answers.** An upload is over once its reader has taken it to the end or dropped it; a handler still reading has not answered yet and is unaffected. A route may answer earlier and read on, but retirement then closes the connection as soon as the answer is out, even if every byte of the upload has already arrived, and the connection takes no further request. Its reader gets what the server had already taken in and, unless that was the whole body, an error: never a shortened body as a whole one.
- Where the peer may still be sending, the server shuts its side down first and then reads and discards for at most five seconds and 16 MiB, so that a reset cannot cut the answer. A finished exchange with nothing waiting is closed without a wait; bytes arriving after that are not waited for.
- The server speaks no HTTP/2 and grants no upgrade: an HTTP/1.1 request with `Upgrade`, and any `CONNECT`, gets `501` before its route runs.
