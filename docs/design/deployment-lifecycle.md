# Deployment topology and lifecycle (W-12, P0-min)

> Status: implemented in this iteration. Additive; default configuration keeps
> the historical standalone single-replica behaviour exactly.
>
> 状态：本迭代已实现。全部加性；默认配置与既有单机单副本行为完全一致。

## 1. Scope

W-12 declares the deployment topology, adds the startup probe, an additive
readiness-contributor port, and an observable graceful-shutdown orchestration.
It deliberately does **not** add a new transport, shared-memory channel, RPC
protocol, new crate, or third-party dependency. Existing engine shutdown
channels and the `Host` lifecycle are reused.

This covers report items §5.11 (single-machine three-process baseline),
§6.1 W-12, §7.4 (coordination ports), and §8.2/§8.4 (lifecycle and shutdown
contracts).

## 2. `DeploymentMode` and `DeploymentSection`

Type: `webx_core::config::{DeploymentMode, DeploymentSection}`.

### 2.1 Mode variants

| Variant | Meaning | Shared adapters required |
| --- | --- | --- |
| `Standalone` (default) | One process, one replica. In-process cache / limiter / publisher are valid. | No |
| `Distributed` | Multi-process / multi-node deployment. | Yes — see §2.4 |
| `Kubernetes` | Distributed on Kubernetes. Same requirements as `Distributed`; reserved for platform-specific probe and lease wiring in later iterations. | Yes — see §2.4 |

`DeploymentMode::is_distributed()` returns `true` for `Distributed` and
`Kubernetes`. `as_str()` returns the stable wire label (`standalone`,
`distributed`, `kubernetes`).

> **For W-04 (audience force-wiring).** The field W-04 must force-wire against
> is `AppOptions::deployment` (`DeploymentSection`), read through
> `Host::options()`. The decision predicate is
> `DeploymentSection::mode.is_distributed()`. `MultiReplica` is the explicit
> replica-count declaration; a distributed declaration that does not set it is
> flagged by the baseline validator (§5) so the topology is confirmed rather
> than implied by a silent default.

### 2.2 Configuration keys

JSON section `Deployment`; environment overrides use the generic config binder
(`APP__Deployment__Mode`, `APP__Deployment__MultiReplica`,
`APP__Deployment__PreStopDelayMs`, `APP__Deployment__ShutdownTimeoutMs`).

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `Mode` | `DeploymentMode` | `Standalone` | Topology declared at startup. |
| `MultiReplica` | `bool` | `false` | Explicit multi-replica declaration. |
| `PreStopDelayMs` | `u64` | `0` | Delay between receiving the shutdown signal and stopping the listener. |
| `ShutdownTimeoutMs` | `u64` | `0` | Hard ceiling for the whole drain + hosted-stop sequence. `0` = legacy: existing engine drain/stream budgets and the hosted-stop timeout remain the only bounds. |

`Debug` for the section carries no secrets; the payload holds only topology and
budget values.

### 2.3 Validation rules

`DeploymentSection::violations()` returns one `(key, message)` per violation:

- `Standalone` + `MultiReplica = true` is a startup conflict: a standalone
  host is a single replica by definition.
- `PreStopDelayMs` must be `<= 60_000` ms.
- `ShutdownTimeoutMs` must be `<= 600_000` ms.
- When `ShutdownTimeoutMs > 0`, `PreStopDelayMs <= ShutdownTimeoutMs`.

The validator is pure and decidable from options alone; the shared-adapter
presence check (§2.4) runs against the built DI container.

### 2.4 Distributed shared-adapter probe

For `Distributed` / `Kubernetes`, `validate_deployment_adapters(provider, options)`
probes the built DI container for the coordination ports that already exist in
`webx_core`:

| Port | Trait |
| --- | --- |
| Shared rate limiter | `IRateLimiter` |
| Event publisher | `IEventPublisher` |
| Distributed cache | `IDistributedCache` |
| Session store | `ISessionStore` |
| Advisory lock | `IAdvisoryLock` |

Every missing port is collected into a single violation; one startup failure
names the whole gap instead of surfacing one missing piece at a time.
`Standalone` returns an empty list. No adapter is invented: the probe only
checks registrations of these existing traits.

## 3. Probe endpoints

Routes are registered alongside the existing health endpoints and reuse the
same `application/health+json` body and status-code convention: `fail` → 503,
otherwise 200.

| Endpoint | Semantics |
| --- | --- |
| `GET /health/live` | Liveness. Unchanged from the existing implementation. |
| `GET /health/ready` | Readiness. Aggregates existing health checks and readiness contributors (§4); returns 503 while draining. |
| `GET /health` | Aggregate. Same aggregation as `/health/ready`. |
| `GET /health/startup` | Startup probe. 503 while host startup is not complete; 200 once hosted services have started and startup is stable. The verdict is independent of liveness and readiness, and once 200 it never reverts for the process life. |

Startup completes after `start_hosted_services` succeeds in `Host::run_on`.
A hosted-service startup failure rolls back and the host remains retryable;
the startup probe stays 503 until a subsequent successful start.

## 4. `IReadinessContributor`

Additive port in `webx_host::health`, complementary to `IHealthCheck`.

```rust
#[async_trait::async_trait]
pub trait IReadinessContributor: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn severity(&self) -> ReadinessSeverity { ReadinessSeverity::Critical }
    fn timeout(&self) -> Duration { DEFAULT_HEALTH_CHECK_TIMEOUT }
    fn version(&self) -> Option<String> { None }
    async fn check(&self) -> ReadinessContribution;
}
```

`ReadinessContribution { ready: bool, detail: Option<String>, version: Option<String> }`.

### 4.1 Severity and aggregation

- `Critical` contributor not ready → overall `fail` → 503.
- `Degraded` contributor not ready → overall `warn` → 200, with the degraded
  detail recorded in the payload.
- Existing health `fail` still dominates; health `warn` still keeps 200.
- Overall precedence: any `fail` → `fail`; else any `warn` → `warn`; else
  `pass`.
- With no contributors and no health checks, behaviour is identical to the
  existing implementation.

### 4.2 Evaluation guarantees

- Every contributor is evaluated concurrently under its own timeout.
- A timeout is treated by the contributor's severity: critical timeout fails
  readiness, degraded timeout only warns.
- `detail` is truncated to a bounded length (512 chars); `version` is
  echoed verbatim. Neither field must carry secrets: the payload is served to
  probes and may be logged.
- The port is compatible with the existing sync/async health checks; they
  share one registry snapshot.

### 4.3 Registration

- `HealthCheckRegistry::register_readiness(contributor)`
- `HealthCheckRegistry::register_readiness_with_timeout(contributor, timeout)`

### 4.4 Startup warmup hook (`IStartupWarmup`)

Additive lifecycle seam in `webx_host::health`:

```rust
#[async_trait::async_trait]
pub trait IStartupWarmup: Send + Sync + 'static {
    fn name(&self) -> &str;
    async fn warmup(&self) -> Result<()>;
}
```

- Registered through `HostBuilder::add_startup_warmup(Arc<dyn IStartupWarmup>)`.
- Hooks run after the hosted services start and **before** the startup probe
  turns 200. An empty list (the default) leaves startup unchanged: no hook is
  spawned, no delay is introduced.
- A hook that returns `Err` aborts host startup: the host rolls back to the
  `Built` state and the `/health/startup` probe stays 503. `Ok` completes startup.
- The hook name is short and diagnostic only; it must never carry a secret.

## 5. Drain orchestration

The shutdown sequence, as implemented in `Host::run_on`:

1. **Signal.** The shutdown watcher / `ServerHandle::shutdown()` / `IHost::stop()`
   sets the host shutdown signal.
2. **Draining.** The registry draining flag is set; `/health/ready` and
   `/health` answer 503 regardless of contributor verdicts. This is the
   refuse-new-traffic phase.
3. **Pre-stop delay.** Honor `PreStopDelayMs` before the listener stops
   (default 0: no extra delay, legacy timing).
4. **Stop listener.** The engine acceptor stops accepting new connections
   through the existing shutdown channel.
5. **HTTP drain.** In-flight requests complete under the existing
   `drain_timeout_seconds` budget; SSE/WS streams finish under the existing
   `stream_drain_timeout_seconds` and WebSocket close semantics (unchanged).
6. **Hosted services stop / lease release.** Hosted services are stopped
   (existing watcher plus the post-drain stop path).
7. **Hard cutoff.** If `ShutdownTimeoutMs > 0`, the whole drain + hosted-stop
   sequence is bounded by that ceiling; on expiry the engine is told to shut
   down immediately and the process releases its resources.

### 5.1 Budget priority and back-compatibility

- Default `ShutdownTimeoutMs = 0`: no additional hard cutoff is introduced.
  The engine drain budget (`drain_timeout_seconds`), stream budget
  (`stream_drain_timeout_seconds`), and hosted-stop timeout remain the only
  bounds, exactly as before.
- A positive `ShutdownTimeoutMs` wraps the listeners phase and the hosted-stop
  phase; it cannot extend a connection beyond its own existing budget.
- The pre-stop delay precedes listener stop; it does not add to the connection
  drain budget.

### 5.2 Observable state

- `Host::is_draining()` reports the draining phase.
- `Host::is_startup_completed()` reports the startup probe verdict.
- The startup summary banner prints deployment mode and single/multi-replica
  semantics (no secrets).
- Readiness 503 during drain is the load-shedding signal for probes/load
  balancers.
- **Draining gauge** `host_draining`: a label-free gauge (0 serving, 1
  draining) resolved from the registered `IMeter`, falling back to the no-op
  meter when none is registered. A single fixed series: no labels, so the
  series count does not grow by tenant / node. The series is not materialized
  at build time (a zero-valued gauge would add a baseline series); it reads 0
  while serving and is set to 1 when the draining flag is raised in the
  shutdown bridge.


## 6. Single-machine three-process baseline

§5.11 baseline: one center process, one IM process, one aggregation process;
workers ≈ vCPU; loopback listener; HTTP/1.1 default; pool/bulkhead/timeout/retry
defaults match the baseline.

`webx_core::config::validate_process_baseline(server, deployment)` checks the
capabilities the existing `ServerSection` exposes:

- `Server.Workers` must be explicit (`> 0`). Auto (`0`) scales each process to
  available parallelism, which amplifies concurrency across center/im/agg and
  is rejected for the three-process profile.
- `RequestTimeoutSeconds` must be in `2..=300` seconds and non-zero.
- A `Distributed`/`Kubernetes` declaration without explicit `MultiReplica` is
  flagged so the replica topology is confirmed.

The existing `ServerSection` has no separate pool/bulkhead/retry fields; those
defaults live in the client call policy and rate-limit sections. The baseline
check therefore validates what `ServerSection` exposes and does not invent
unused fields. Operator-facing guidance for the three-process profile lives in
this document; the check is exercised by the deployment tests.

### 6.1 Which baseline checks are wired into the build path

- `DeploymentSection::violations()` (§2.3) **is** the build-path validator: it
  is collected by `config_validation::collect_deployment` and reported through
  `try_build` / `try_build_async` alongside the other configuration violations.
- `validate_process_baseline` is an **explicit three-process profile validator**,
  not a generic startup guard. It is invoked from deployment tests / operator
  checks that already declare the three-process shape. It is deliberately not
  wired into the generic build path: the default standalone profile keeps
  auto workers (`0`) and a generic guard would reject that legacy default,
  breaking the zero-behaviour-change rule. The `Distributed` without explicit
  `MultiReplica` rule stays in this profile validator as an advisory; the
  build-path distributed guard is the shared-adapter presence probe (§2.4).
- Request-timeout bounds are enforced separately by the engine request-timeout
  validator; worker auto scaling is the documented standalone default.

## 7. Security and operational notes

- No new listen port is added. Existing health paths keep their current
  exposure; the startup probe follows the same path protection as
  `/health/ready`.
- Health payloads carry bounded detail and version labels only; no secrets,
  tokens, or internal addresses are emitted.
- The startup probe never reverts to 503 after passing; it does not reflect
  later dependency degradation (that is readiness' job).

## 8. Tests

- `crates/core/src/config.rs`: DeploymentSection defaults/JSON binding,
  standalone-multi-replica conflict, bound and cross-field violations,
  three-process baseline validator.
- `crates/host/src/deployment.rs`: standalone requires no adapters;
  Distributed/Kubernetes list every missing adapter in one violation.
- `crates/host/src/health.rs`: empty set unchanged; critical fail; degraded
  warn; critical/degraded timeout; detail/version; draining override; mixed
  severity dominance.
- `crates/host/tests/startup_drain_test.rs`: startup probe 200 after start;
  readiness 503 while draining; pre-stop delay honoured; hard cutoff forces a
  stuck stop to release; a warmup hook runs before the startup probe passes; a
  failing warmup aborts startup; the `host_draining` gauge flips 0 → 1 on drain
  and stays a single label-free series.
- `crates/host/tests/deployment_test.rs`: standalone/multi-replica conflict at
  build; distributed missing-adapter gap listed in one failure; default
  standalone builds without adapter requirements; Distributed and Kubernetes
  build through when the five shared adapters are registered with minimal
  in-test fakes.
