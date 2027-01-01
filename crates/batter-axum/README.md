# batter-axum

Axum integration for request admission, browser origins and supervised serving. Run `cargo run -p batter --features axum --example http_service` for a working service. [Crate rustdoc](src/lib.rs)

## Retiring HTTP/1 connections

`AssembledHttp::register_http1_with_connect_info_in` takes an `HttpClosing` notice, for a process that should stop reusing connections before it drains.

- After `HttpClosing::begin` each connection gives exactly one more answer: the one under way, or else that of its next request. The answer arrives whole, carries `Connection: close` unless its headers had already left, and the connection closes. No later request is routed.
- Idle connections stay open through the notice. Lifecycle drain closes the ones still idle, including one whose request has arrived but is not yet read; drain without a notice closes them at once.
- **The guarantee rests on the notice lasting longer than the clients' keep-alive idle time** (behind a load balancer or CDN, the edge's). Otherwise drain can close a connection just as a pooled request is sent on it.
- A client that pipelines is not covered: nothing behind the last answer is routed, and the client retries it on another connection.
- A handler still reading its request body has not answered yet and is unaffected. An answer does not wait for a body that is still arriving: once it is out the connection closes, and whoever still reads that body gets an error. A body already received to its end reads to its end.
- Where the peer may still be sending, the server shuts its side down first and then reads and discards for at most five seconds and 16 MiB, so that a reset cannot cut the answer. A finished exchange with nothing waiting is closed without a wait; bytes arriving after that are not waited for.
- The server speaks no HTTP/2 and grants no upgrade: an HTTP/1.1 request with `Upgrade`, and any `CONNECT`, gets `501` before its route runs.
