# batter

Batter adds deadlines, process supervision and optional adapters to Rust services that run on Tokio. Start with the operation or resource your code already owns. The core needs no Cargo features.

| I need to | Cargo feature | Public entry point |
| --- | --- | --- |
| Bound one operation | None | `batter::operation::OperationOwner` and `OperationContext::run` |
| Retry a call under one deadline | None | `batter::retry::execute_with_options`, `RetryOptions` and `ReplaySafety` |
| Supervise a process and close resources | None | `batter::lifecycle::Supervisor` and `Supervisor::on_cleanup` |
| Roll back partial startup | None | `batter::startup::Startup::protected` |
| Serve Axum routes | `axum` | `batter::axum::HttpBoundary` and `AssembledHttp::register_in` |
| Bound a streaming response | `axum` | `AdmittedRequest::into_streaming_response` and `BodyBudget` in `batter::axum` |
| Send one HTTP request to a provider | `outbound-http` | `batter::outbound_http::Client` and `PreparedRequest::send_in` |
| Decide whether to send after connecting | `outbound-http` | `PreparedRequest::send_decided_in` and `DecidedExchange` in `batter::outbound_http` |
| Run a transaction with a session profile | `sqlx` | `batter::sqlx::PgProfiledPool::run_atomic_in` |
| Limit work per caller | `runlimit` | `batter::runlimit::Quota` and `RunResult` |

## What the application still decides

* **Retries.** Use `ReplaySafety::Never` unless your operation or provider gives a stronger guarantee. Set `RetryOptions::with_attempt_maximum` to cap each attempt within the shared deadline. Remote changes can survive a timeout. [Operation example](examples/operation_budget.rs)
* **HTTP.** Set `ResponseLimit` to the largest body you will accept. A partial response can still have a success status. Match `Responded` before using a body. Your code decides how to recover from partial or unknown outcomes. [Exchange example](examples/outbound_exchange.rs)
* **Resources.** Register work that depends on a resource with the supervisor. Inspect the shutdown report for failed tasks and skipped cleanup. An in-process caller owns its outstanding requests and bodies. [Service example](examples/http_service.rs)

See the [facade documentation](src/lib.rs) for imports and full examples. Enable the adapter features you use on the `batter` dependency.
