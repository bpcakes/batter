# batter-axum

Axum integration for request admission, browser origins and supervised serving. Run `cargo run -p batter --features axum --example http_service` for a working service. [Crate rustdoc](src/lib.rs)

## Preserving a confirmed write

Use `RouteGroup::with_response_route` when a durable write must survive a deadline or cancellation during the poll that returns its receipt. Build the complete response, then return `responder.acknowledge_response(response)`. Return `response.into()` for ordinary results. An explicit `responder.render(reason)` takes precedence. Every typed admission checks its budget before resuming a pending handler, even if the deadline timer has yet to fire.

Admission owns the returned `AdmissionResponse` until selection. Extracting the response with `into_unacknowledged()` relinquishes the acknowledgement. Replacing a body, moving extensions, or querying a body cannot transfer it. The observer sees the selected response, including a replacement timeout. Transport delivery remains outside this guarantee.

Register with `observe_admission_response` outside tracing dispatcher callbacks. Registration returns `Err(callback)` if the dispatcher is borrowed or admission has closed. The existing observer stays in place. Retry or release the returned callback after the borrow ends.

Typed routes run the group's admission and browser policy. They are separate from the group's ordinary `GuardedRouter` routes and require distinct paths. Put application checks such as authorization inside the typed handler if they normally run in layers on that router.

For custom composition, `low_level::admit_response` starts a fresh decision. Use `low_level::admit_nested_response` with the enclosing responder to share one observer across policies and forward the owned result unchanged. Each ordinary `request_admission` layer makes its own decision once a result has become an Axum response.
