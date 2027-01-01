# batter-axum

Axum integration for request admission, browser origins and supervised serving. Run `cargo run -p batter --features axum --example http_service` for a working service. [Crate rustdoc](src/lib.rs)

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
