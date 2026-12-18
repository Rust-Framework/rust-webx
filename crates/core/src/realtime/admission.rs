//! Realtime admission controls (W-10): per-tenant / per-user connection quota
//! and handshake rate limiting.
//!
//! The WebSocket middleware consults a [`RealtimeAdmissionController`] before it
//! commits to an upgrade. Denied handshakes get a `429` (rate limited) or `403`
//! (quota) instead of a session, so a slow consumer or a handshake flood cannot
//! pin writer tasks and queue memory on the node.
//!
//! Defaults are conservative and **opt-in**: every limit is `0` (unlimited) by
//! default, so a host that does not call [`RealtimeAdmissionLimits`] keeps its
//! previous behavior exactly.
//!
//! Bounds and fairness:
//!
//! * active connection counts are held in process-local maps; the critical
//!   section is bookkeeping only (no I/O, no awaits);
//! * the handshake window is a one-second sliding window per peer address;
//! * quota is per tenant claim and per user claim; anonymous connections carry
//!   neither and are counted under the empty key.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One-second window for the handshake limiter.
const HANDSHAKE_WINDOW: Duration = Duration::from_secs(1);

/// Admission limits for realtime connections.
///
/// A limit of `0` means unlimited for that dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealtimeAdmissionLimits {
    /// Maximum live connections per tenant claim (`0` = unlimited).
    pub max_connections_per_tenant: usize,
    /// Maximum live connections per authenticated user (`0` = unlimited).
    pub max_connections_per_user: usize,
    /// Maximum accepted handshakes per second per peer address (`0` = unlimited).
    pub max_handshakes_per_second: u32,
}

impl Default for RealtimeAdmissionLimits {
    /// Unlimited on every dimension: the historical default behavior.
    fn default() -> Self {
        Self {
            max_connections_per_tenant: 0,
            max_connections_per_user: 0,
            max_handshakes_per_second: 0,
        }
    }
}

impl RealtimeAdmissionLimits {
    /// Unlimited limits.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cap live connections per tenant claim.
    pub fn with_max_connections_per_tenant(mut self, max: usize) -> Self {
        self.max_connections_per_tenant = max;
        self
    }

    /// Cap live connections per authenticated user.
    pub fn with_max_connections_per_user(mut self, max: usize) -> Self {
        self.max_connections_per_user = max;
        self
    }

    /// Cap accepted handshakes per second per peer address.
    pub fn with_max_handshakes_per_second(mut self, max: u32) -> Self {
        self.max_handshakes_per_second = max;
        self
    }
}

/// Why a handshake was admitted or rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionOutcome {
    /// The handshake was accepted.
    Allowed,
    /// The tenant connection quota is exhausted.
    TenantQuotaExceeded,
    /// The user connection quota is exhausted.
    UserQuotaExceeded,
    /// The peer exceeded the handshake rate limit.
    HandshakeRateLimited,
}

impl AdmissionOutcome {
    /// Whether the handshake was accepted.
    pub fn allowed(self) -> bool {
        self == Self::Allowed
    }

    /// Stable label for logs/metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::TenantQuotaExceeded => "tenant_quota_exceeded",
            Self::UserQuotaExceeded => "user_quota_exceeded",
            Self::HandshakeRateLimited => "handshake_rate_limited",
        }
    }
}

/// Result of an admission check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionDecision {
    /// Outcome of the check.
    pub outcome: AdmissionOutcome,
}

impl AdmissionDecision {
    /// Whether the handshake may proceed.
    pub fn allowed(&self) -> bool {
        self.outcome.allowed()
    }
}

/// Rejection counters for an admission controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdmissionStats {
    /// Handshakes rejected by the tenant quota.
    pub rejected_tenant: u64,
    /// Handshakes rejected by the user quota.
    pub rejected_user: u64,
    /// Handshakes rejected by the handshake rate limit.
    pub rejected_handshake: u64,
}

struct HandshakeWindow {
    stamps: VecDeque<Instant>,
}

impl HandshakeWindow {
    fn new() -> Self {
        Self {
            stamps: VecDeque::new(),
        }
    }

    /// Prune stamps older than the window and count the current in-window rate.
    fn prune(&mut self, now: Instant) {
        while let Some(front) = self.stamps.front() {
            if now.duration_since(*front) > HANDSHAKE_WINDOW {
                self.stamps.pop_front();
            } else {
                break;
            }
        }
    }
}

/// Process-local admission controller for realtime upgrades.
///
/// Safe to share: it is a `Singleton` resolved by the WebSocket middleware.
/// Counts are released explicitly when a session ends.
pub struct RealtimeAdmissionController {
    limits: RealtimeAdmissionLimits,
    tenants: Mutex<HashMap<String, usize>>,
    users: Mutex<HashMap<String, usize>>,
    handshakes: Mutex<HashMap<String, HandshakeWindow>>,
    rejected_tenant: AtomicU64,
    rejected_user: AtomicU64,
    rejected_handshake: AtomicU64,
}

impl Default for RealtimeAdmissionController {
    fn default() -> Self {
        Self::new(RealtimeAdmissionLimits::default())
    }
}

impl RealtimeAdmissionController {
    /// New controller with explicit limits.
    pub fn new(limits: RealtimeAdmissionLimits) -> Self {
        Self {
            limits,
            tenants: Mutex::new(HashMap::new()),
            users: Mutex::new(HashMap::new()),
            handshakes: Mutex::new(HashMap::new()),
            rejected_tenant: AtomicU64::new(0),
            rejected_user: AtomicU64::new(0),
            rejected_handshake: AtomicU64::new(0),
        }
    }

    /// Limits this controller enforces.
    pub fn limits(&self) -> &RealtimeAdmissionLimits {
        &self.limits
    }

    /// Check a handshake against the handshake rate limit, tenant and user quota.
    ///
    /// On acceptance the connection count is incremented; pair it with
    /// [`Self::release`] when the session ends.
    pub fn admit(&self, tenant: Option<&str>, user: Option<&str>, peer: &str) -> AdmissionDecision {
        let now = Instant::now();
        let tenant_key = normalize(tenant);
        let user_key = normalize(user);
        let peer_key = normalize_peer_host(peer);

        // Handshake limiter first: a flood must not hold quota slots while it is
        // rejected.
        if self.limits.max_handshakes_per_second > 0 {
            let mut windows = self
                .handshakes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let window = windows
                .entry(peer_key.to_string())
                .or_insert_with(HandshakeWindow::new);
            window.prune(now);
            if window.stamps.len() >= self.limits.max_handshakes_per_second as usize {
                self.rejected_handshake.fetch_add(1, Ordering::Relaxed);
                return AdmissionDecision {
                    outcome: AdmissionOutcome::HandshakeRateLimited,
                };
            }
            window.stamps.push_back(now);
        }

        // Tenant quota.
        if self.limits.max_connections_per_tenant > 0 {
            let tenants = self
                .tenants
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = tenants.get(&tenant_key).copied().unwrap_or(0);
            if count >= self.limits.max_connections_per_tenant {
                self.rejected_tenant.fetch_add(1, Ordering::Relaxed);
                return AdmissionDecision {
                    outcome: AdmissionOutcome::TenantQuotaExceeded,
                };
            }
        }

        // User quota.
        if self.limits.max_connections_per_user > 0 {
            let users = self
                .users
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = users.get(&user_key).copied().unwrap_or(0);
            if count >= self.limits.max_connections_per_user {
                self.rejected_user.fetch_add(1, Ordering::Relaxed);
                return AdmissionDecision {
                    outcome: AdmissionOutcome::UserQuotaExceeded,
                };
            }
        }

        // Accept: record the active connection under both keys.
        let mut tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *tenants.entry(tenant_key.clone()).or_insert(0) += 1;
        drop(tenants);
        let mut users = self
            .users
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *users.entry(user_key.clone()).or_insert(0) += 1;

        AdmissionDecision {
            outcome: AdmissionOutcome::Allowed,
        }
    }

    /// Release a connection counted by a previous [`Self::admit`] acceptance.
    ///
    /// Counts never drop below zero; a release for an unknown key is a no-op.
    pub fn release(&self, tenant: Option<&str>, user: Option<&str>) {
        let tenant_key = normalize(tenant);
        let user_key = normalize(user);
        let mut tenants = self
            .tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = tenants.get_mut(&tenant_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                tenants.remove(&tenant_key);
            }
        }
        drop(tenants);
        let mut users = self
            .users
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = users.get_mut(&user_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                users.remove(&user_key);
            }
        }
    }

    /// Rejection counters snapshot.
    pub fn stats(&self) -> AdmissionStats {
        AdmissionStats {
            rejected_tenant: self.rejected_tenant.load(Ordering::Relaxed),
            rejected_user: self.rejected_user.load(Ordering::Relaxed),
            rejected_handshake: self.rejected_handshake.load(Ordering::Relaxed),
        }
    }

    /// Active connections counted under `tenant` (diagnostics/tests).
    pub fn tenant_connection_count(&self, tenant: Option<&str>) -> usize {
        self.tenants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&normalize(tenant))
            .copied()
            .unwrap_or(0)
    }

    /// Active connections counted under `user` (diagnostics/tests).
    pub fn user_connection_count(&self, user: Option<&str>) -> usize {
        self.users
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&normalize(user))
            .copied()
            .unwrap_or(0)
    }
}

fn normalize(key: Option<&str>) -> String {
    key.unwrap_or("").trim().to_string()
}

/// Reduce a peer `host:port` (or `[host]:port`) to the host, so the handshake
/// window is per client address rather than per ephemeral port.
fn normalize_peer_host(addr: &str) -> String {
    let addr = addr.trim();
    if let Some(bracketed) = addr.strip_prefix('[') {
        return bracketed.split(']').next().unwrap_or(addr).to_string();
    }
    match addr.rfind(':') {
        // More than one colon means a bare IPv6 literal without a port.
        Some(_) if addr.matches(':').count() > 1 => addr.to_string(),
        Some(idx) => addr[..idx].to_string(),
        None => addr.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> RealtimeAdmissionLimits {
        RealtimeAdmissionLimits::default()
            .with_max_connections_per_tenant(2)
            .with_max_connections_per_user(2)
            .with_max_handshakes_per_second(3)
    }

    #[test]
    fn unlimited_defaults_accept_everything() {
        let controller = RealtimeAdmissionController::new(RealtimeAdmissionLimits::default());
        for _ in 0..10 {
            assert!(controller
                .admit(Some("t1"), Some("u1"), "10.0.0.1")
                .allowed());
        }
        assert_eq!(controller.stats().rejected_tenant, 0);
    }

    #[test]
    fn tenant_quota_rejects_and_releases() {
        let controller = RealtimeAdmissionController::new(limits());
        assert!(controller
            .admit(Some("t1"), Some("u1"), "10.0.0.1")
            .allowed());
        assert!(controller
            .admit(Some("t1"), Some("u2"), "10.0.0.2")
            .allowed());
        let third = controller.admit(Some("t1"), Some("u3"), "10.0.0.3");
        assert_eq!(third.outcome, AdmissionOutcome::TenantQuotaExceeded);

        controller.release(Some("t1"), Some("u1"));
        assert!(controller
            .admit(Some("t1"), Some("u4"), "10.0.0.4")
            .allowed());
        assert_eq!(controller.stats().rejected_tenant, 1);
    }

    #[test]
    fn user_quota_rejects_independently_of_tenant() {
        let controller = RealtimeAdmissionController::new(limits());
        assert!(controller
            .admit(Some("t1"), Some("u1"), "10.0.0.1")
            .allowed());
        assert!(controller
            .admit(Some("t2"), Some("u1"), "10.0.0.2")
            .allowed());
        let third = controller.admit(Some("t3"), Some("u1"), "10.0.0.3");
        assert_eq!(third.outcome, AdmissionOutcome::UserQuotaExceeded);
        assert_eq!(controller.stats().rejected_user, 1);
    }

    #[test]
    fn handshake_rate_limit_flood_per_peer() {
        let limits = RealtimeAdmissionLimits::default().with_max_handshakes_per_second(3);
        let controller = RealtimeAdmissionController::new(limits);
        for _ in 0..3 {
            assert!(controller
                .admit(Some("t9"), Some("u9"), "10.1.0.1")
                .allowed());
        }
        let flood = controller.admit(Some("t9"), Some("u9"), "10.1.0.1");
        assert_eq!(flood.outcome, AdmissionOutcome::HandshakeRateLimited);
        // A different peer is not throttled by the first peer's window.
        assert!(controller
            .admit(Some("t9"), Some("u9"), "10.1.0.2")
            .allowed());
        assert_eq!(controller.stats().rejected_handshake, 1);
    }

    #[test]
    fn release_unknown_key_is_noop_and_count_does_not_underflow() {
        let controller = RealtimeAdmissionController::new(limits());
        controller.release(Some("nope"), Some("nope"));
        assert_eq!(controller.tenant_connection_count(Some("nope")), 0);
        assert_eq!(controller.user_connection_count(Some("nope")), 0);
    }
}
