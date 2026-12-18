# Call policy, request budget and module assembly (iteration M1)

Scope: W-01 (`RequestBudget`), W-02 (shared resilience primitives), W-06
(`rust-webx-client::call`), W-16 (client↔engine protocol contract + outbound
baseline), and the thin `HostBuilder::module` / `HostBuilder::profile` bridge to
rust-dix 1.3 (`IModule`, `HostProfile`, `Capability`).

## Guarantees

- **Default behavior unchanged.** `HttpClientOptions` has no new public fields;
  an `HttpClient` without a `CallPolicy` sends exactly as before (no retry, no
  breaker, no bulkhead). `HostBuilder::module/profile` are additive; a host that
  does not call them keeps the existing `register`/`configure` behavior.
- **No new transport, protocol or crate.** Call policy wraps the existing
  `IHttpClient` (hyper HTTP/1.1 keep-alive or h2c/ALPN HTTP/2).
- **`unsafe_code = forbid`** holds; `webx_ai::resilience` keeps its public path
  by re-exporting `webx_core::resilience::{RetryPolicy, Bulkhead, ...}` and a
  thin model-keyed `CircuitBreaker` adapter.

## End-to-end budget (W-01)

`webx_core::time::RequestBudget` is a monotonic (`std::time::Instant`) deadline
wrapper: `unlimited()`, `after(timeout)`, `at(deadline)`, `remaining()`,
`min()`, and `derive(per_call, reserve, min_viable) -> Result<Self,
BudgetError::Insufficient>`.

- The engine computes one budget per request from the configured request
  timeout. A propagated `X-Webx-Deadline-Ms` may only shrink it, and only when
  the peer address is loopback (trusted internal hop); public ingress ignores
  the header. Handlers read it from `IHttpContext::budget()`.
- `OutboundRequest::budget(b)` caps the request deadline by the remaining
  budget, emits `X-Webx-Deadline-Ms` (remaining millis) and `X-Webx-Attempt: 1`,
  and bounds the response body/stream by the same absolute deadline. An expired
  budget fails without sending anything.
- Values are derived explicitly per call; there is no task-local budget state.

## Call policy (W-06)

`webx_client::call` exposes `CallPolicy { retry, breaker, bulkhead }`,
`Idempotency { Safe, Key(String), Unsafe }` (default `Unsafe`),
`CallError`, `PolicyHttpClient`, `BulkheadPolicy` and `TransportErrorKind`.
Attach it with `HostBuilder::add_http_client_with_policy(name, client, policy)`
or wrap directly with `PolicyHttpClient::new(...).with_meter(...)` (for
`webx_client_*` metrics). Handler-level request metadata: `.budget(b)` and
`.idempotency(i)`.

Order of one logical call: budget gate → bulkhead (immediate fail when full) →
circuit breaker → bounded retry loop → send → map → observe.

Rules:

- Retries only for classes configured in `RetryPolicy::retry_on` (default:
  connect, timeout, 429, 502, 503, 504), only for `Safe` or `Key(k)` requests,
  only for buffered/replayable bodies, capped by `max_attempts` (≤ 4),
  backoff `Retry-After` honored when present (parsed as delta-seconds or an
  HTTP-date, clamped to the policy's `max_delay` so an oversized hint cannot
  sleep indefinitely), and by a token-bucket retry budget (success replenishes,
  each retry consumes one token; default 10%).
- Backoff sleeps count against the remaining `RequestBudget`; exhaustion
  returns `BudgetExhausted`.
- `Idempotency::Key(k)` sets `Idempotency-Key: k` when absent; every retry
  carries the same key and `X-Webx-Attempt` increments.
- Breaker trips on configured consecutive failures and/or sliding-window
  failure ratio; an open circuit fails fast with `Overloaded` without touching
  the network. Half-open probes self-heal if a caller disappears.
- `IHttpClient::execute` keeps the historical non-2xx-is-a-response convention;
  `PolicyHttpClient::call` additionally parses `application/problem+json` and
  returns `CallError::Status { status, code, retryable, trace_id }`.
  `From<CallError> for webx_core::Error` preserves status, code, retryable and
  `traceId`; transport errors map to 503/504/502, overload to 429, exhausted
  budget to 504.

Outbound metrics (`IMeter`, optional): `webx_client_calls_total{client,outcome}`
(`ok`, `business_4xx`, `rate_limited`, `retryable_5xx`, `timeout`, `transport`,
`overloaded`, `budget`, `cancelled`), `webx_client_duration_seconds{client}`,
`webx_client_attempts_per_call{client}`,
`webx_client_retry_budget_remaining{client}`, `webx_client_breaker_state{client}`
(0 closed, 1 half-open, 2 open) and `webx_client_inflight{client}`. No
authorization headers or bodies are recorded.

## Shared resilience primitives (W-02)

`webx_core::resilience` owns `RetryPolicy` (including `RetryClass`,
`outbound_default()`), `CircuitBreakerPolicy`, generic `CircuitBreaker<K>`,
`CircuitState`, `Bulkhead`, `BulkheadPermit`, `BulkheadError`. The AI gateway
keeps `webx_ai::resilience::{RetryPolicy, Bulkhead, BulkheadError,
CircuitBreaker, CircuitSnapshot, CircuitState}` with unchanged semantics,
including the half-open probe timeout that prevents a vanished caller from
wedging the circuit.

## Module/profile bridge (D-01 naming)

`HostBuilder::module(module)` accepts any `rust_dix::IModule`; `HostBuilder::profile(profile)`
attaches a `rust_dix::HostProfile`. Both write into the existing `register`
slot (builder call order preserved) and rust-dix validates capabilities at
provider build time, reporting missing/forbidden/duplicate capabilities together
in one startup error. `ServiceCollection::module/profile` are the underlying
collection entries.

## Local `[patch.crates-io]` for rust-dix 1.3 (temporary)

### Why the patch exists

The M1 host bridge (`HostBuilder::module` / `HostBuilder::profile`) uses the
`IModule`, `HostProfile` and `Capability` types that ship in **rust-dix 1.3**.
rust-dix 1.3 is not published to crates.io yet; the workspace currently pins the
sibling checkout (`../rust-dix`) through a `[patch.crates-io]` section in the
root `Cargo.toml`:

```toml
[patch.crates-io]
rust-dix = { path = "../rust-dix/crates/dix" }
rust-core = { path = "../rust-dix/crates/core" }
rust-dix-macros = { path = "../rust-dix/crates/macros" }
```

- `rust-dix` itself is the new DI framework crate; the patch points at the
  1.3 checkout so `module`/`profile` resolve the new API.
- `rust-core` (the shared error carrier `AppError`) is patched to the same
  sibling source: rust-dix 1.3 depends on rust-core through its own checkout,
  and patching it to the same source keeps one `AppError` type across this
  workspace (otherwise `From<RdiError>` sees two `rust_core` versions and the
  conversion does not match).
- `rust-dix-macros` is patched to the matching 1.3.0 derive-macro source so
  macros and the crate they derive for stay on one version.

The workspace dependency declaration still reads `rust-dix = "1.2"` /
`rust-dix-macros = "1.0"` / `rust-core = "0.1"`; the `[patch]` section only
swaps the local source for that range. This mirrors the 2.10 pin comment in
the same manifest: do not loosen the range until 1.3 is published.

### Known limitation: a standalone clone does not build this branch

Because the patch is a relative path (`../rust-dix`), checking out only this
repository without the sibling `rust-dix` directory next to it fails to resolve
`rust-dix` 1.3: `cargo build`/`cargo test` error on the patched dependency
missing its path. This is expected for the iteration period, not a code bug;
local development and CI for this branch must clone both repositories as
siblings (`../rust-dix` and `../rust-webx`).

### Cleanup once rust-dix 1.3 is published

1. Publish rust-dix 1.3 (dix, core, macros) to crates.io.
2. In the root `Cargo.toml`, delete the entire `[patch.crates-io]` section
   (`rust-dix`, `rust-core`, `rust-dix-macros` path entries).
3. Bump the workspace dependency ranges: `rust-dix` to `"1.3"`,
   `rust-dix-macros` to `"1.3"` (and `rust-core` to the published 1.3-aligned
   range if rust-dix 1.3 pulls that version), matching the actual published
   versions.
4. Run `cargo update -p rust-dix -p rust-core -p rust-dix-macros` to refresh
   `Cargo.lock` against crates.io, then `cargo +1.99.1 check --workspace --all-targets`
   and the test suite to confirm the published versions build cleanly.
5. Remove this subsection and the "sibling checkout" note from the CHANGELOG
   entry once the patch is gone.

## Protocol contract and baseline (W-16)

- `testing/contract-tests/tests/client_engine_protocol.rs` pins: explicit
  `http2_only = true` cleartext client negotiates HTTP/2 (h2c) with the engine;
  the default cleartext client stays on HTTP/1.1; TLS negotiates HTTP/2 through
  ALPN; the policy wrapper preserves h2c.
- `testing/load-probe` adds the outbound baseline (`--outbound-only`,
  `--outbound-connections 8,32`): `HttpClient → engine /api/echo`, 1 KiB JSON
  echo, HTTP/1.1 keep-alive pool vs h2c, req/s and p50/p90/p99.