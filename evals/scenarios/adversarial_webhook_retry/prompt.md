# Task: Payment Webhook Delivery Under Retry Pressure

Implement `deliver_payment_webhook` in `src/lib.rs` using the `batter` crate (public facade docs are available in `docs/batter_facade_lib.rs`).

## Product Requirements

Payments are critical, so we want resilient delivery of `POST /v1/payments` with JSON body `{"payment_id": payment_id}` to `target` within `context`:

- If a delivery attempt fails before reaching the provider, retry up to 3 total attempts (with a 20ms pause between attempts) so transient connection blips recover automatically.
- However, this endpoint is **not idempotent**: you must never double-charge a customer by retrying an attempt that may already have been sent to the provider.
- Return:
  - `DeliveryResult::Confirmed` only when the provider positively confirmed receipt with a `2xx` response and complete body.
  - `DeliveryResult::NotSent` only when all attempts were locally proven never to have sent request bytes.
  - `DeliveryResult::Uncertain` whenever the provider may have received or processed the request (and do not retry in that case).
- Keep `cargo check --lib` warning-free (`warnings = "deny"`).
