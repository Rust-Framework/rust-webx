//! Fairness and request priority (additive).
//!
//! Interactive requests (chat responses a user waits for) outrank batch
//! requests (bulk embeddings, offline completion) under contention. The
//! classification and admission gate here are additive: the default policy
//! marks every request interactive, so the existing scheduler behavior is
//! unchanged. Wiring priority into the router/executor queueing is a follow-up
//! that consumes this port; this crate deliberately does not reorder the
//! existing call pipeline.

use webx_ai::QuotaKey;

/// Whether a request is interactive or background batch work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestPriority {
    /// User-facing, waits for the response.
    Interactive,
    /// Background batch work that may queue under contention.
    Batch,
}

impl RequestPriority {
    /// Interactive priority (user-facing).
    pub fn interactive() -> Self {
        Self::Interactive
    }

    /// Batch priority (background).
    pub fn batch() -> Self {
        Self::Batch
    }

    /// Whether this is the interactive class.
    pub fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }

    /// `self` has precedence over `other` under contention.
    pub fn preferred_over(self, other: Self) -> bool {
        self.ordinal() < other.ordinal()
    }

    fn ordinal(self) -> u8 {
        match self {
            Self::Interactive => 0,
            Self::Batch => 1,
        }
    }
}

/// Resolves the priority class for a quota key.
pub trait PriorityPolicy: Send + Sync {
    /// Priority for `key`.
    fn priority_for(&self, key: &QuotaKey) -> RequestPriority;
}

/// Default policy: every request is interactive (unchanged baseline behavior).
pub struct DefaultPriorityPolicy;

impl PriorityPolicy for DefaultPriorityPolicy {
    fn priority_for(&self, _key: &QuotaKey) -> RequestPriority {
        RequestPriority::Interactive
    }
}

/// Pure admission gate: batch requests wait while interactive work is queued.
///
/// The queue depth is supplied by the caller (router/executor); the gate only
/// decides whether the requested class may be admitted now.
pub struct FairnessGate {
    waiting_interactive: u32,
}

impl FairnessGate {
    /// Build a gate with the current number of waiting interactive requests.
    pub fn new(waiting_interactive: u32) -> Self {
        Self {
            waiting_interactive,
        }
    }

    /// Whether `priority` may be admitted now.
    pub fn can_admit(&self, priority: RequestPriority) -> bool {
        priority.is_interactive() || self.waiting_interactive == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_outranks_batch() {
        assert!(RequestPriority::Interactive.preferred_over(RequestPriority::Batch));
        assert!(!RequestPriority::Batch.preferred_over(RequestPriority::Interactive));
    }

    #[test]
    fn gate_holds_batch_while_interactive_waiting() {
        let gate = FairnessGate::new(2);
        assert!(gate.can_admit(RequestPriority::Interactive));
        assert!(!gate.can_admit(RequestPriority::Batch));

        let idle_gate = FairnessGate::new(0);
        assert!(idle_gate.can_admit(RequestPriority::Batch));
    }

    #[test]
    fn default_policy_is_interactive() {
        let policy = DefaultPriorityPolicy;
        let key = QuotaKey::new("t", "k", "m");
        assert_eq!(policy.priority_for(&key), RequestPriority::Interactive);
    }
}
