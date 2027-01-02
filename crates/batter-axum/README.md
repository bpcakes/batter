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

Ordinary handlers, on a group's ordinary routes or behind `low_level::request_admission`, take one rule from their policy instead. `RequestPolicy::with_acknowledged_responses` installs it. Admission calls the rule with the method, the matched route and the ready response, and `true` has the effect of `acknowledge_response`.

- The rule sees every response that reaches its admission layer, including ones no handler made: a layer's refusal, a method fallback, or an inner layer's interruption, which is an ordinary response by then. Require a status that means the write happened.
- An interruption rendered for this layer keeps precedence, and the rule is not called for it.
- A policy with a rule checks its budget before resuming a pending handler.
- A layer inside admission must not await after the handler has answered. The answer is pending again while it does, and past the budget it is lost.
- Do not acknowledge a route that answers with `into_streaming_response`. No body starts after the budget, so the caller gets an empty HTTP/1.1 reply instead of the 503.
- A panic in the rule is caught, and that response counts as unacknowledged. The rule runs inside the budget on every ordinary response, so keep it cheap and non-blocking.
- Typed handlers decide for themselves. A group whose policy has no rule is unchanged.

Batter reads no response extension to confirm a write. What the rule looks at is its author's choice.

For custom composition, `low_level::admit_response` starts a fresh decision. Use `low_level::admit_nested_response` with the enclosing responder to share one observer across policies and forward the owned result unchanged. Each ordinary `request_admission` layer makes its own decision once a result has become an Axum response.
