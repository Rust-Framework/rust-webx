//! Stable metric contract: names, labels, outcome values and cardinality for
//! every framework-owned series.
//!
//! This table is the single source of truth for the `/metrics` documentation
//! and the [`crate::metrics::IMeter`] port. It is additive: new metrics append new entries;
//! renaming a series, changing a label or widening a label space is a breaking
//! change. The contract tests in this module lock the names, label keys,
//! bounded outcome enums and cardinality discipline so a later rename or a
//! high-cardinality label cannot land silently.
//!
//! There is no second metrics system: application code records through the
//! [`crate::metrics::IMeter`] port; the built-in RED/connection/event/realtime signals are
//! rendered directly by the host `/metrics` endpoint.

use crate::metrics::MetricKind;

/// Where a series is produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricSource {
    /// Emitted through the [`crate::metrics::IMeter`] port (`MemoryMeter`/exporter implementations).
    IMeter,
    /// Rendered directly by the host `/metrics` Prometheus endpoint.
    MetricsEndpoint,
}

/// Cardinality of a series' label space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cardinality {
    /// Bounded label space (fixed enums, named clients, model/provider names).
    Low,
    /// Bound by an explicit registry or cap (e.g. matched route patterns).
    Bounded,
}

/// A framework-owned metric contract entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetricContract {
    /// Metric name (Prometheus convention: counters end in `_total`).
    pub name: &'static str,
    /// Series kind.
    pub kind: MetricKind,
    /// Producer side.
    pub source: MetricSource,
    /// Label keys declared for this series.
    pub labels: &'static [&'static str],
    /// Allowed fixed values for the bounded `outcome`/`status` label; empty when
    /// there is no such label or its values are not a fixed enum.
    pub outcomes: &'static [&'static str],
    /// Label-space cardinality.
    pub cardinality: Cardinality,
    /// Short human-readable description.
    pub description: &'static str,
}

/// Label keys permitted on framework metrics.
pub const ALLOWED_LABEL_KEYS: &[&str] = &[
    "client",
    "outcome",
    "model",
    "mode",
    "status",
    "kind",
    "provider",
    "retryable",
    "route",
    "transport",
    "code",
    "le",
];

/// Label keys that must never appear: high-cardinality or sensitive values.
pub const BLOCKED_LABEL_KEYS: &[&str] = &[
    "tenant_id",
    "tenant",
    "user_id",
    "subject",
    "request_id",
    "trace_id",
    "key_id",
    "session_id",
    "connection_id",
    "ip",
    "remote_addr",
    "path",
    "url",
    "email",
    "token",
    "secret",
    "authorization",
    "cookie",
];

/// Every framework-owned metric contract.
///
/// `outcomes` enumerates the fixed values of the `outcome`/`status` label for
/// the series it belongs to. Other bounded enums (`mode`, `kind`, `retryable`)
/// are documented per series in `description` and enforced by the owning
/// component's tests.
pub const CONTRACTS: &[MetricContract] = &[
    // --- Outbound HTTP client (W-06 / §5.7) ---
    MetricContract {
        name: "webx_client_calls_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["client", "outcome"],
        outcomes: &[
            "ok",
            "business_4xx",
            "retryable_5xx",
            "rate_limited",
            "timeout",
            "transport",
            "overloaded",
            "budget",
            "cancelled",
        ],
        cardinality: Cardinality::Low,
        description: "Outbound calls by named client and outcome.",
    },
    MetricContract {
        name: "webx_client_duration_seconds",
        kind: MetricKind::Histogram,
        source: MetricSource::IMeter,
        labels: &["client"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Outbound call latency in seconds, by named client.",
    },
    MetricContract {
        name: "webx_client_attempts_per_call",
        kind: MetricKind::Histogram,
        source: MetricSource::IMeter,
        labels: &["client"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Attempts per outbound call, by named client.",
    },
    MetricContract {
        name: "webx_client_retry_budget_remaining",
        kind: MetricKind::Gauge,
        source: MetricSource::IMeter,
        labels: &["client"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Remaining retry budget for the named client.",
    },
    MetricContract {
        name: "webx_client_breaker_state",
        kind: MetricKind::Gauge,
        source: MetricSource::IMeter,
        labels: &["client"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Circuit-breaker state: 0 closed, 1 half-open, 2 open.",
    },
    MetricContract {
        name: "webx_client_inflight",
        kind: MetricKind::Gauge,
        source: MetricSource::IMeter,
        labels: &["client"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Calls currently in flight for the named client.",
    },
    // --- Coordination plane: Redis rate limiter / atomic budget (W-08) ---
    MetricContract {
        name: "webx_ratelimit_checks_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["outcome"],
        outcomes: &["allowed", "denied"],
        cardinality: Cardinality::Low,
        description: "Rate-limit checks by outcome.",
    },
    MetricContract {
        name: "webx_budget_ops_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["outcome"],
        outcomes: &["reserved", "exceeded", "settled", "released"],
        cardinality: Cardinality::Low,
        description: "Atomic budget operations by outcome.",
    },
    // --- External PDP client (W-05) ---
    MetricContract {
        name: "pdp_checks_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["outcome"],
        outcomes: &["allow", "deny", "error", "stale_allow"],
        cardinality: Cardinality::Low,
        description: "Policy decisions by outcome.",
    },
    MetricContract {
        name: "pdp_cache_hits",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "PDP decision cache hits.",
    },
    MetricContract {
        name: "pdp_cache_misses",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "PDP decision cache misses.",
    },
    MetricContract {
        name: "pdp_cache_stale_allows",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "PDP stale-cache allow decisions.",
    },
    MetricContract {
        name: "pdp_breaker_state",
        kind: MetricKind::Gauge,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "PDP circuit-breaker state gauge.",
    },
    // --- AI gateway executor ---
    MetricContract {
        name: "ai_gateway_requests_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["model", "mode", "status"],
        outcomes: &["ok", "error", "client_gone", "upstream_error"],
        cardinality: Cardinality::Low,
        description: "Requests by model, mode (complete/stream) and status.",
    },
    MetricContract {
        name: "ai_gateway_request_duration_ms",
        kind: MetricKind::Histogram,
        source: MetricSource::IMeter,
        labels: &["model", "mode", "status"],
        outcomes: &["ok", "error", "client_gone", "upstream_error"],
        cardinality: Cardinality::Low,
        description: "Request duration in milliseconds.",
    },
    MetricContract {
        name: "ai_gateway_ttft_ms",
        kind: MetricKind::Histogram,
        source: MetricSource::IMeter,
        labels: &["model"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Time to first token in milliseconds.",
    },
    MetricContract {
        name: "ai_gateway_tokens_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["model", "kind"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Tokens by model and kind (prompt/completion/cached/reasoning).",
    },
    MetricContract {
        name: "ai_gateway_cost_micros_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["model"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Accumulated cost in micro-USD.",
    },
    MetricContract {
        name: "ai_gateway_active_streams",
        kind: MetricKind::Gauge,
        source: MetricSource::IMeter,
        labels: &["model"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Active streams by model.",
    },
    MetricContract {
        name: "ai_gateway_upstream_errors_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["provider", "retryable"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Upstream errors by provider and retryable flag.",
    },
    MetricContract {
        name: "ai_gateway_quota_rejections_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["model"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Quota rejections by model.",
    },
    MetricContract {
        name: "ai_gateway_circuit_state",
        kind: MetricKind::Gauge,
        source: MetricSource::IMeter,
        labels: &["provider", "model"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Upstream circuit state: 0 closed, 1 half-open, 2 open.",
    },
    MetricContract {
        name: "ai_gateway_cache_hits_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["model"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Prompt cache hits by model.",
    },
    MetricContract {
        name: "ai_gateway_cache_misses_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["model"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Prompt cache misses by model.",
    },
    // --- Realtime (WebSocket) IMeter bridge ---
    MetricContract {
        name: "realtime_connections_opened_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Realtime sessions opened.",
    },
    MetricContract {
        name: "realtime_connections_closed_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Realtime sessions closed.",
    },
    MetricContract {
        name: "realtime_messages_in_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Inbound messages delivered to handlers.",
    },
    MetricContract {
        name: "realtime_messages_out_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Outbound messages queued.",
    },
    MetricContract {
        name: "realtime_message_bytes_in_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Inbound payload bytes.",
    },
    MetricContract {
        name: "realtime_message_bytes_out_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Outbound payload bytes.",
    },
    MetricContract {
        name: "realtime_messages_dropped_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Outbound messages dropped by backpressure.",
    },
    MetricContract {
        name: "realtime_rate_limited_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Inbound rate-limit violations.",
    },
    // --- Built-in HTTP RED signals (host /metrics endpoint) ---
    MetricContract {
        name: "http_requests_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Total HTTP requests processed.",
    },
    MetricContract {
        name: "http_responses_2xx_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "2xx responses.",
    },
    MetricContract {
        name: "http_responses_4xx_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "4xx responses.",
    },
    MetricContract {
        name: "http_responses_5xx_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "5xx responses.",
    },
    MetricContract {
        name: "http_requests_inflight",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Requests currently inside the pipeline.",
    },
    MetricContract {
        name: "http_request_timeouts_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Requests cancelled by the inbound deadline (504).",
    },
    MetricContract {
        name: "http_route_requests_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &["route", "status"],
        outcomes: &["2xx", "4xx", "5xx"],
        cardinality: Cardinality::Bounded,
        description: "Requests by matched route pattern and status class.",
    },
    MetricContract {
        name: "http_request_duration_seconds",
        kind: MetricKind::Histogram,
        source: MetricSource::MetricsEndpoint,
        labels: &["route"],
        outcomes: &[],
        cardinality: Cardinality::Bounded,
        description: "Request latency in seconds by matched route pattern.",
    },
    MetricContract {
        name: "http_route_label_overflow_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Requests dropped from route labels by the cap.",
    },
    // --- Engine admission / connection signals ---
    MetricContract {
        name: "engine_connections_admitted_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Connections granted an admission permit.",
    },
    MetricContract {
        name: "engine_connections_rejected_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Connections rejected by the admission governor.",
    },
    MetricContract {
        name: "engine_admission_waiting",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Accepted connections waiting for an admission slot.",
    },
    MetricContract {
        name: "engine_connections_active",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Connections holding an admission permit.",
    },
    MetricContract {
        name: "engine_connections_capacity",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Configured admission capacity.",
    },
    MetricContract {
        name: "engine_admission_active_ratio",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Active / capacity ratio.",
    },
    MetricContract {
        name: "engine_admission_invariant_violations",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Currently violated admission invariants.",
    },
    MetricContract {
        name: "engine_admission_invariant_violations_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Cumulative observed admission invariant violations.",
    },
    MetricContract {
        name: "engine_admission_shutting_down",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Whether the engine is draining (0/1).",
    },
    MetricContract {
        name: "engine_transport_connections_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &["transport"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Connections opened per non-hyper transport.",
    },
    MetricContract {
        name: "engine_transport_connections_active",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &["transport"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Active connections per non-hyper transport.",
    },
    MetricContract {
        name: "engine_transport_requests_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &["transport"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Requests dispatched through the neutral transport port.",
    },
    MetricContract {
        name: "engine_transport_connections_rejected_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &["transport"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Transport connections rejected by admission.",
    },
    MetricContract {
        name: "engine_transport_handshake_failures_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &["transport"],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Transport handshake failures.",
    },
    // --- Event transport signals ---
    MetricContract {
        name: "events_published_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Events accepted by the transport.",
    },
    MetricContract {
        name: "events_publish_failed_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Events rejected by encoding or the transport.",
    },
    MetricContract {
        name: "events_dispatch_failed_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Dispatches with at least one failed handler.",
    },
    MetricContract {
        name: "events_dropped_no_handler_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Events dropped because no handler was registered.",
    },
    MetricContract {
        name: "events_dead_lettered_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Events written to a dead-letter destination.",
    },
    MetricContract {
        name: "events_consumer_reconnects_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Broker consumer reconnect attempts.",
    },
    // --- Audit sink (W-14) ---
    MetricContract {
        name: "webx_audit_events_total",
        kind: MetricKind::Counter,
        source: MetricSource::IMeter,
        labels: &["outcome"],
        outcomes: &["accepted", "dropped"],
        cardinality: Cardinality::Low,
        description: "Audit records accepted or dropped by the bounded sink.",
    },
    MetricContract {
        name: "webx_audit_queue_depth",
        kind: MetricKind::Gauge,
        source: MetricSource::IMeter,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Current number of queued audit records.",
    },
    // --- Realtime endpoint signals (direct render) ---
    MetricContract {
        name: "realtime_connections_active",
        kind: MetricKind::Gauge,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Live connections tracked by the registry.",
    },
    MetricContract {
        name: "realtime_connection_closes_total",
        kind: MetricKind::Counter,
        source: MetricSource::MetricsEndpoint,
        labels: &["code"],
        outcomes: &[],
        cardinality: Cardinality::Bounded,
        description: "Sessions closed by close code.",
    },
    MetricContract {
        name: "realtime_message_dispatch_seconds",
        kind: MetricKind::Histogram,
        source: MetricSource::MetricsEndpoint,
        labels: &[],
        outcomes: &[],
        cardinality: Cardinality::Low,
        description: "Message dispatch latency in seconds.",
    },
];

/// Look up a contract by exact metric name.
pub fn contract_by_name(name: &str) -> Option<&'static MetricContract> {
    CONTRACTS.iter().find(|contract| contract.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_snake_case(name: &str) -> bool {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            && name
                .bytes()
                .next()
                .map(|byte| byte.is_ascii_lowercase())
                .unwrap_or(false)
    }

    #[test]
    fn names_are_unique_and_snake_case() {
        let mut seen = std::collections::HashSet::new();
        for contract in CONTRACTS {
            assert!(
                seen.insert(contract.name),
                "duplicate metric name: {}",
                contract.name
            );
            assert!(
                is_snake_case(contract.name),
                "metric name is not snake_case: {}",
                contract.name
            );
        }
    }

    /// Legacy counters that predate the `_total` naming convention. Renaming
    /// them would break existing dashboards; the contract keeps the historical
    /// name and this exception list keeps the suffix invariant honest.
    const LEGACY_COUNTER_NAMES: &[&str] = &[
        "pdp_cache_hits",
        "pdp_cache_misses",
        "pdp_cache_stale_allows",
    ];

    #[test]
    fn counters_end_in_total() {
        for contract in CONTRACTS {
            if contract.kind == MetricKind::Counter
                && !LEGACY_COUNTER_NAMES.contains(&contract.name)
            {
                assert!(
                    contract.name.ends_with("_total"),
                    "counter {} must end in _total",
                    contract.name
                );
            }
        }
    }

    #[test]
    fn labels_are_allowed_and_not_blocked() {
        for contract in CONTRACTS {
            for label in contract.labels {
                assert!(
                    ALLOWED_LABEL_KEYS.contains(label),
                    "label `{label}` on {} is not in the allowed set",
                    contract.name
                );
                assert!(
                    !BLOCKED_LABEL_KEYS.contains(label),
                    "blocked label `{label}` on {}",
                    contract.name
                );
            }
        }
    }

    #[test]
    fn outcome_labels_have_bounded_values() {
        for contract in CONTRACTS {
            if contract.labels.contains(&"outcome") || contract.labels.contains(&"status") {
                assert!(
                    !contract.outcomes.is_empty(),
                    "{} declares an outcome/status label without bounded values",
                    contract.name
                );
            }
            let mut seen = std::collections::HashSet::new();
            for outcome in contract.outcomes {
                assert!(
                    seen.insert(*outcome),
                    "duplicate outcome `{outcome}` on {}",
                    contract.name
                );
                // HTTP status classes (`2xx` / `4xx` / `5xx`) are bounded
                // tokens but not snake_case identifiers; keep the snake_case
                // check for enum-style outcomes only.
                let is_status_class = outcome.ends_with("xx")
                    && outcome.chars().all(|c| c.is_ascii_digit() || c == 'x');
                if !is_status_class {
                    assert!(
                        is_snake_case(outcome),
                        "outcome `{outcome}` on {} is not snake_case",
                        contract.name
                    );
                }
            }
        }
    }

    #[test]
    fn every_declared_label_key_is_known() {
        // Guards against a typo in a contract entry: a label that is neither an
        // allowed low-cardinality key nor a blocked sensitive key fails here.
        for contract in CONTRACTS {
            for label in contract.labels {
                assert!(
                    ALLOWED_LABEL_KEYS.contains(label) || BLOCKED_LABEL_KEYS.contains(label),
                    "unknown label `{label}` on {}",
                    contract.name
                );
            }
        }
    }
}
