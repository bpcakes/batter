# Security and trust boundaries

Batter has not undergone a dedicated security audit. Applications own authentication, authorization, tenant isolation, trusted proxy configuration, CSRF/CORS policy, request and queue limits, secret loading and migration policy. A timeout can leave a remote effect committed. The application owns idempotency and the decision to replay it.

## Network and memory

The OTLP exporter uses bundled WebPKI roots. The standalone outbound HTTP client uses the operating system’s certificate verifier. Applications own the trust store, certificate pinning requirements, permitted destinations and egress policy. The public-destination constructor filters the addresses used for dialing. Routing and third-party TLS logs remain under host and application control. [Outbound transport rustdoc](crates/batter-outbound-http/src/lib.rs) · [OTLP exporter](crates/batter-otlp/src/lib.rs)

Outbound response buffers owned by Batter are wiped on release. Kernel and TLS buffers, headers, request bodies, application copies, crash dumps and swap can retain data. Request deadlines cover response construction. Streaming sessions, socket lifetimes, captured payload sizes and waiting callers require their own limits.

## Diagnostics

Original errors remain accessible to trusted callers. HTTP renderers must map them to public responses and keep headers, URLs and error sources private. Operation names and metric labels must be developer-controlled and bounded. Dependencies can log independently, including certificate names and TLS handshake details.

Panic payloads can escape through the default hook, a replacement hook, a forked child or a formatted join error. Keep secrets out of panic messages. The application owns process-wide hook and subscriber installation. [Panic hook contract](crates/batter-core/src/panic_hook.rs)

## Release

Review dependencies, feature selections, licenses and CI actions for the intended target. Private vulnerability reporting requires an owner-controlled channel before publication.
