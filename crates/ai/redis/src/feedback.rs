//! Provider 429 / `Retry-After` / `x-ratelimit-*` feedback and per-endpoint
//! backoff.
//!
//! The registry tracks a cooldown per (provider, API key, model) endpoint. A
//! 429 with a `Retry-After` header honors that hint; otherwise the cooldown
//! grows exponentially with consecutive 429s up to a cap. A successful call
//! resets the counter. This keeps one throttled endpoint from draining retries
//! onto healthy ones and prevents a retry storm against an overloaded upstream.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use webx_ai::ProviderError;

/// One upstream endpoint the gateway calls: provider + key + model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderEndpoint {
    /// Upstream provider id.
    pub provider: String,
    /// API key id (never the secret itself).
    pub key_id: String,
    /// Public model alias or upstream model name.
    pub model: String,
}

impl ProviderEndpoint {
    /// Build an endpoint identity.
    pub fn new(
        provider: impl Into<String>,
        key_id: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            key_id: key_id.into(),
            model: model.into(),
        }
    }
}

/// Rate-limit feedback reported by an upstream response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RateLimitFeedback {
    /// Hint from `Retry-After` (seconds) or `x-ratelimit-reset-after`.
    pub retry_after: Option<Duration>,
    /// Remaining quota reported by `x-ratelimit-remaining` / `ratelimit-remaining`.
    pub remaining: Option<u32>,
    /// When the quota window resets, as a delta from now.
    pub reset_after: Option<Duration>,
}

/// Parse rate-limit headers from an upstream response.
///
/// Recognizes `retry-after`, `x-ratelimit-remaining`, `x-ratelimit-reset`,
/// `x-ratelimit-reset-after` and the non-prefixed `ratelimit-*` variants.
/// Values that are not numeric are ignored; a malformed header never fails the
/// call.
pub fn parse_ratelimit_headers(headers: &[(String, String)]) -> RateLimitFeedback {
    let mut feedback = RateLimitFeedback::default();
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "retry-after" => {
                if let Ok(secs) = value.parse::<u64>() {
                    feedback.retry_after = Some(Duration::from_secs(secs));
                }
            }
            "x-ratelimit-remaining" | "ratelimit-remaining" => {
                if let Ok(remaining) = value.parse::<u32>() {
                    feedback.remaining = Some(remaining);
                }
            }
            "x-ratelimit-reset-after" | "ratelimit-reset-after" => {
                if let Ok(secs) = value.parse::<u64>() {
                    feedback.reset_after = Some(Duration::from_secs(secs));
                }
            }
            "x-ratelimit-reset" | "ratelimit-reset" => {
                if let Ok(unix_secs) = value.parse::<u64>() {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|elapsed| elapsed.as_secs())
                        .unwrap_or(0);
                    if unix_secs > now {
                        feedback.reset_after = Some(Duration::from_secs(unix_secs - now));
                    }
                }
            }
            _ => {}
        }
    }
    if feedback.retry_after.is_none() {
        feedback.retry_after = feedback.reset_after;
    }
    feedback
}

/// Build feedback from a [`ProviderError::RateLimited`].
pub fn feedback_from_error(error: &ProviderError) -> Option<RateLimitFeedback> {
    match error {
        ProviderError::RateLimited { retry_after } => Some(RateLimitFeedback {
            retry_after: *retry_after,
            remaining: None,
            reset_after: None,
        }),
        _ => None,
    }
}

const DEFAULT_BASE: Duration = Duration::from_secs(1);
const DEFAULT_CAP: Duration = Duration::from_secs(60);

struct BackoffEntry {
    cooldown_until: Instant,
    consecutive: u32,
}

/// Per-endpoint cooldown registry.
pub struct ProviderBackoffRegistry {
    entries: Mutex<HashMap<ProviderEndpoint, BackoffEntry>>,
    base: Duration,
    cap: Duration,
}

impl Default for ProviderBackoffRegistry {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            base: DEFAULT_BASE,
            cap: DEFAULT_CAP,
        }
    }
}

impl ProviderBackoffRegistry {
    /// Empty registry with default base 1s and cap 60s.
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the exponential base and cap.
    pub fn with_backoff(mut self, base: Duration, cap: Duration) -> Self {
        self.base = base;
        self.cap = cap;
        self
    }

    /// Record a 429 for `endpoint`; start or extend the cooldown.
    pub fn record_rate_limited(&self, endpoint: &ProviderEndpoint, feedback: RateLimitFeedback) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.entry(endpoint.clone()).or_insert(BackoffEntry {
            cooldown_until: Instant::now(),
            consecutive: 0,
        });
        entry.consecutive = entry.consecutive.saturating_add(1);
        let exponential = self
            .base
            .saturating_mul(2u32.saturating_pow(entry.consecutive - 1))
            .min(self.cap);
        let cooldown = feedback.retry_after.unwrap_or(exponential);
        entry.cooldown_until = Instant::now() + cooldown;
    }

    /// Record a successful call; the endpoint is immediately available.
    pub fn record_success(&self, endpoint: &ProviderEndpoint) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(endpoint);
    }

    /// Whether the endpoint may be attempted now.
    pub fn available(&self, endpoint: &ProviderEndpoint) -> bool {
        self.retry_after(endpoint).is_none()
    }

    /// Hint for when the endpoint becomes available; `None` when not cooling.
    pub fn retry_after(&self, endpoint: &ProviderEndpoint) -> Option<Duration> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.get(endpoint)?;
        let now = Instant::now();
        if entry.cooldown_until > now {
            Some(entry.cooldown_until - now)
        } else {
            None
        }
    }
}

/// Shared handle for the backoff registry.
pub type SharedBackoffRegistry = Arc<ProviderBackoffRegistry>;

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> ProviderEndpoint {
        ProviderEndpoint::new("openai", "key-1", "fast")
    }

    #[test]
    fn parses_retry_after_and_remaining() {
        let headers = vec![
            ("retry-after".into(), "12".into()),
            ("x-ratelimit-remaining".into(), "0".into()),
        ];
        let feedback = parse_ratelimit_headers(&headers);
        assert_eq!(feedback.retry_after, Some(Duration::from_secs(12)));
        assert_eq!(feedback.remaining, Some(0));
    }

    #[test]
    fn reset_after_fills_retry_after_when_header_missing() {
        let headers = vec![("ratelimit-reset-after".into(), "5".into())];
        let feedback = parse_ratelimit_headers(&headers);
        assert_eq!(feedback.reset_after, Some(Duration::from_secs(5)));
        assert_eq!(feedback.retry_after, Some(Duration::from_secs(5)));
    }

    #[test]
    fn cooldown_honor_retry_after_and_resets_on_success() {
        let registry = ProviderBackoffRegistry::new();
        let endpoint = endpoint();
        registry.record_rate_limited(
            &endpoint,
            RateLimitFeedback {
                retry_after: Some(Duration::from_secs(30)),
                remaining: Some(0),
                reset_after: None,
            },
        );
        assert!(!registry.available(&endpoint));
        assert!(registry.retry_after(&endpoint).unwrap() <= Duration::from_secs(30));

        registry.record_success(&endpoint);
        assert!(registry.available(&endpoint));
    }

    #[test]
    fn consecutive_429s_grow_exponentially_up_to_cap() {
        let registry = ProviderBackoffRegistry::new()
            .with_backoff(Duration::from_secs(1), Duration::from_secs(60));
        let endpoint = endpoint();
        for _ in 0..8 {
            registry.record_rate_limited(&endpoint, RateLimitFeedback::default());
        }
        assert!(!registry.available(&endpoint));
        // 2^7 = 128s capped to 60s; the remaining hint shrinks slightly over time.
        let retry_after = registry.retry_after(&endpoint).unwrap();
        assert!(retry_after <= Duration::from_secs(60));
        assert!(retry_after > Duration::from_secs(59));
    }

    #[test]
    fn feedback_from_rate_limited_error_carries_retry_after() {
        let error = ProviderError::RateLimited {
            retry_after: Some(Duration::from_secs(9)),
        };
        let feedback = feedback_from_error(&error).expect("feedback");
        assert_eq!(feedback.retry_after, Some(Duration::from_secs(9)));
        assert!(feedback_from_error(&ProviderError::Timeout).is_none());
    }
}
