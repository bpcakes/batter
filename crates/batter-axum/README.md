# batter-axum

Axum integration for request admission, browser origins and supervised serving. Run `cargo run -p batter --features axum --example http_service` for a working service. [Crate rustdoc](src/lib.rs)

## Retiring HTTP/1 connections

`AssembledHttp::register_http1_with_connect_info_in` takes an `HttpClosing` notice, for a process that should stop reusing connections before it drains.

- After `HttpClosing::begin` each connection gives exactly one more answer: the one under way, or else that of its next request. The answer arrives whole and the connection closes. It carries `Connection: close` if retirement had begun when the response was produced. No later request is routed. Once Hyper has taken in all of that answer, the server sends what is left of it itself and stops using Hyper for the connection, which copies the unsent bytes once: for an answer built as one block, that can be the whole block.
- Idle connections stay open through the notice. Lifecycle drain closes the ones still idle, including one whose request has arrived but is not yet read; drain without a notice closes them at once. One whose last upload was not read to its end may first be read for up to five seconds, and so may one whose peer sent anything behind its last request, a stray line break included.
- **The guarantee rests on the notice lasting longer than the clients' keep-alive idle time** (behind a load balancer or CDN, the edge's). Otherwise drain can close a connection just as a pooled request is sent on it.
- A client that pipelines is not covered: nothing behind the last answer is routed, and the client retries it on another connection. What Hyper had parsed before the connection saw the retirement is Hyper's ordinary behaviour and outside the guarantee: for malformed bytes it can add its own `400`.
- **A handler that must not lose an upload reads it to the end before it answers.** An upload is over once its reader has taken it to the end or dropped it; a handler still reading has not answered yet and is unaffected. A route may answer earlier and read on, but retirement then stops the upload as soon as Hyper has taken in the whole answer, even while the answer is still being sent and even if every byte of the upload has already arrived, and the connection takes no further request. Its reader gets what the server had already taken in and, unless that was the whole body, an error: never a shortened body as a whole one. A peer that closes its write side before that reader has taken the whole upload can still lose the answer.
- Where the peer may still be sending, the server reads and discards while it sends the answer, then shuts its side down and reads on for at most five seconds and 16 MiB, so that a reset within those bounds cannot cut the answer. A peer that neither takes its answer nor stops sending is held until the forced close, as any stalled peer is. A finished exchange with nothing waiting is closed without a wait; bytes arriving after that are not waited for. A connection that ends with an upload unread outside a retirement, such as one a route refused, is read within the same two bounds once Hyper has sent its answer.
- Once a handler has answered, a retiring connection takes a peer that closes its write side to be reading still, as after a half-close it may be. An answer that is waiting for its next part, such as an event stream, then ends only when that part cannot be written, or at the forced close. While the handler is still running, a half-close does what it does without retirement: it cancels a handler that has its upload, unless something was read behind the request, and one still reading its upload gets an error from that read and can still answer.
- The server speaks no HTTP/2 and grants no upgrade: an HTTP/1.1 request with `Upgrade`, and any `CONNECT`, gets `501` before its route runs.

## Preserving a confirmed write

Use `RouteGroup::with_response_route` when a durable write must survive a deadline or cancellation during the poll that returns its receipt. Every typed admission checks its budget before resuming a pending handler, even if the deadline timer has yet to fire.

| Handler result | Return value |
| --- | --- |
| Ordinary response subject to the deadline | `response.into()` |
| Confirmed write with a complete receipt | `responder.acknowledge_response(response)` |
| Cancellation or deadline to render under this policy | `responder.render_admission_response(reason)` |

Return the typed interruption directly. It takes precedence over a simultaneous timeout in that policy. An enclosing policy still checks its own budget. Use `responder.render(reason)` for ordinary Axum handlers. Passing a raw response to `acknowledge_response` always declares a confirmed write, regardless of its extensions.

The returned `AdmissionResponse` owns the decision. Extracting a plain response with `into_unacknowledged()` relinquishes it. Copying or moving extensions cannot transfer a decision. The observer sees the selected response, including a replacement timeout. Transport delivery remains outside this guarantee.

Register with `observe_admission_response` outside tracing dispatcher callbacks. Registration returns `Err(callback)` if the dispatcher is borrowed or admission has closed. The existing observer stays in place. Retry or release the returned callback after the borrow ends.

Typed routes run the group's admission and browser policy. They are separate from the group's ordinary `GuardedRouter` routes and require distinct paths. Put application checks such as authorization inside the typed handler if they normally run in layers on that router.

For custom composition, `low_level::admit_response` starts a fresh decision. Use `low_level::admit_nested_response` with the enclosing responder to share one observer across policies and forward the owned result unchanged. Each ordinary `request_admission` layer makes its own decision once a result has become an Axum response.
