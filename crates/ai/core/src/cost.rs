//! Cost calculation for usage events.
//!
//! Prices are integer micro-USD per **million** tokens, so a $0.15/M prompt
//! price is `150_000`. Cached prompt tokens and reasoning tokens are priced at
//! their own rates and are excluded from the base rate to avoid double billing.
//!
//! ## Rounding
//!
//! The legacy path ([`ModelPrice::cost_micros`]) rounds each bucket up to the
//! next micro-USD before summing. [`ModelPrice::cost_micros_with`] instead sums
//! the bucket products into one numerator and divides once, applying the chosen
//! [`Rounding`] strategy. A [`StaticCostTable`] keeps the legacy per-bucket ceil
//! until [`StaticCostTable::with_rounding`] enables an aggregate strategy.

use crate::usage::Usage;
use std::collections::HashMap;

/// Aggregate rounding applied after summing the bucket products.
///
/// The default is [`Rounding::Ceil`] so a table that opts into aggregate
/// rounding starts from the most conservative (ceil) behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rounding {
    /// Round the aggregate fraction up to the next micro-USD.
    #[default]
    Ceil,
    /// Round half up: fractions ≥ 0.5 go up, otherwise down.
    HalfUp,
    /// Round the aggregate fraction down.
    Floor,
}

/// Per-model price table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelPrice {
    /// Uncached prompt tokens, micro-USD per million.
    pub prompt_micros_per_million: u64,
    /// Completion tokens that are not reasoning, micro-USD per million.
    pub completion_micros_per_million: u64,
    /// Cached prompt tokens, micro-USD per million.
    pub cached_micros_per_million: u64,
    /// Reasoning tokens, micro-USD per million.
    pub reasoning_micros_per_million: u64,
}

/// Divisor: prices are micro-USD per million tokens.
const DEN: u128 = 1_000_000;

impl ModelPrice {
    /// All-zero price (free).
    pub const ZERO: Self = Self {
        prompt_micros_per_million: 0,
        completion_micros_per_million: 0,
        cached_micros_per_million: 0,
        reasoning_micros_per_million: 0,
    };

    /// Build a price.
    pub const fn new(
        prompt_micros_per_million: u64,
        completion_micros_per_million: u64,
        cached_micros_per_million: u64,
        reasoning_micros_per_million: u64,
    ) -> Self {
        Self {
            prompt_micros_per_million,
            completion_micros_per_million,
            cached_micros_per_million,
            reasoning_micros_per_million,
        }
    }

    /// Build a price from micro-USD per **thousand** tokens; internally
    /// normalized to per-million with saturated `×1000`.
    pub const fn from_per_thousand(
        prompt: u64,
        completion: u64,
        cached: u64,
        reasoning: u64,
    ) -> Self {
        Self {
            prompt_micros_per_million: prompt.saturating_mul(1000),
            completion_micros_per_million: completion.saturating_mul(1000),
            cached_micros_per_million: cached.saturating_mul(1000),
            reasoning_micros_per_million: reasoning.saturating_mul(1000),
        }
    }

    /// Cost for one usage record, rounded up to the next micro-USD per bucket
    /// (legacy behavior: each bucket is ceiled before the bucket sum).
    pub fn cost_micros(&self, usage: &Usage) -> u64 {
        let uncached_prompt = usage.prompt_tokens.saturating_sub(usage.cached_tokens);
        let non_reasoning_completion = usage
            .completion_tokens
            .saturating_sub(usage.reasoning_tokens);
        let parts = [
            (uncached_prompt, self.prompt_micros_per_million),
            (non_reasoning_completion, self.completion_micros_per_million),
            (usage.cached_tokens, self.cached_micros_per_million),
            (usage.reasoning_tokens, self.reasoning_micros_per_million),
        ];
        parts.iter().fold(0u64, |total, (tokens, rate)| {
            total.saturating_add(tokens.saturating_mul(*rate).div_ceil(1_000_000))
        })
    }

    /// Cost for one usage record with aggregate rounding: bucket products are
    /// summed into one numerator, then divided once under `rounding`.
    ///
    /// Intermediate arithmetic is `u128`; the result saturates to `u64::MAX`
    /// instead of wrapping.
    pub fn cost_micros_with(&self, usage: &Usage, rounding: Rounding) -> u64 {
        let uncached_prompt = usage.prompt_tokens.saturating_sub(usage.cached_tokens);
        let non_reasoning_completion = usage
            .completion_tokens
            .saturating_sub(usage.reasoning_tokens);
        let parts = [
            (uncached_prompt, self.prompt_micros_per_million),
            (non_reasoning_completion, self.completion_micros_per_million),
            (usage.cached_tokens, self.cached_micros_per_million),
            (usage.reasoning_tokens, self.reasoning_micros_per_million),
        ];
        let numerator = parts.iter().fold(0u128, |total, (tokens, rate)| {
            total.saturating_add((*tokens as u128).saturating_mul(*rate as u128))
        });
        // `numerator` already saturates at `u128::MAX`; the half-up bias must
        // saturate too, otherwise `numerator + DEN/2` panics in debug / wraps
        // in release when two or more buckets saturate. Ceil and Floor have no
        // add path and cannot overflow.
        let result = match rounding {
            Rounding::Ceil => numerator.div_ceil(DEN),
            Rounding::HalfUp => numerator.saturating_add(DEN / 2) / DEN,
            Rounding::Floor => numerator / DEN,
        };
        u64::try_from(result).unwrap_or(u64::MAX)
    }
}

/// Cost lookup used by the executor.
pub trait ICostCalculator: Send + Sync {
    /// Cost of `usage` for the public model alias, in micro-USD.
    fn cost_micros(&self, model: &str, usage: &Usage) -> u64;
}

/// Zero-cost calculator (default when pricing is not configured).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCost;

impl ICostCalculator for NoCost {
    fn cost_micros(&self, _model: &str, _usage: &Usage) -> u64 {
        0
    }
}

/// Static per-model price table with an optional default and an optional
/// aggregate rounding strategy.
#[derive(Debug, Clone, Default)]
pub struct StaticCostTable {
    prices: HashMap<String, ModelPrice>,
    default: ModelPrice,
    rounding: Option<Rounding>,
}

impl StaticCostTable {
    /// Empty table (unknown models are free).
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace a model price.
    pub fn with_price(mut self, model: impl Into<String>, price: ModelPrice) -> Self {
        self.prices.insert(model.into(), price);
        self
    }

    /// Price used for models not in the table.
    pub fn with_default_price(mut self, price: ModelPrice) -> Self {
        self.default = price;
        self
    }

    /// Enable aggregate rounding; when unset the legacy per-bucket ceil
    /// ([`ModelPrice::cost_micros`]) is preserved byte-for-byte (2.x compat).
    pub fn with_rounding(mut self, rounding: Rounding) -> Self {
        self.rounding = Some(rounding);
        self
    }

    /// Number of explicit model prices.
    pub fn len(&self) -> usize {
        self.prices.len()
    }

    /// Whether the table has no explicit model prices.
    pub fn is_empty(&self) -> bool {
        self.prices.is_empty()
    }
}

impl ICostCalculator for StaticCostTable {
    fn cost_micros(&self, model: &str, usage: &Usage) -> u64 {
        let price = self.prices.get(model).unwrap_or(&self.default);
        match self.rounding {
            Some(rounding) => price.cost_micros_with(usage, rounding),
            None => price.cost_micros(usage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage() -> Usage {
        Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 500_000,
            cached_tokens: 200_000,
            reasoning_tokens: 100_000,
        }
    }

    #[test]
    fn prices_uncached_and_special_buckets_separately() {
        let price = ModelPrice::new(100_000, 400_000, 25_000, 600_000);
        // 800k * 0.1 + 400k * 0.4 + 200k * 0.025 + 100k * 0.6 = 80k + 160k + 5k + 60k
        assert_eq!(price.cost_micros(&usage()), 305_000);
    }

    #[test]
    fn table_uses_default_for_unknown_models() {
        let table = StaticCostTable::new()
            .with_price("fast", ModelPrice::new(1_000_000, 0, 0, 0))
            .with_default_price(ModelPrice::new(2_000_000, 0, 0, 0));
        let usage = Usage {
            prompt_tokens: 1,
            ..Usage::ZERO
        };
        assert_eq!(table.cost_micros("fast", &usage), 1);
        assert_eq!(table.cost_micros("other", &usage), 2);
        assert_eq!(NoCost.cost_micros("fast", &usage), 0);
    }

    #[test]
    fn zero_usage_is_free() {
        let price = ModelPrice::new(1, 1, 1, 1);
        for rounding in [Rounding::Ceil, Rounding::HalfUp, Rounding::Floor] {
            assert_eq!(price.cost_micros_with(&Usage::ZERO, rounding), 0);
        }
        assert_eq!(price.cost_micros(&Usage::ZERO), 0);
    }

    #[test]
    fn from_per_thousand_normalizes_to_per_million() {
        let price = ModelPrice::from_per_thousand(150, 400, 25, 60);
        assert_eq!(price, ModelPrice::new(150_000, 400_000, 25_000, 60_000));
        // Saturating normalization.
        let saturated = ModelPrice::from_per_thousand(u64::MAX, 0, 0, 0);
        assert_eq!(saturated.prompt_micros_per_million, u64::MAX);
    }

    #[test]
    fn aggregate_rounding_boundaries() {
        // One prompt token at a per-million rate; the numerator is the rate.
        let one_token = || Usage {
            prompt_tokens: 1,
            ..Usage::ZERO
        };

        // Numerator 1_500_000: ceil 2, half-up 2, floor 1.
        let half_up = ModelPrice::new(1_500_000, 0, 0, 0);
        assert_eq!(half_up.cost_micros_with(&one_token(), Rounding::Ceil), 2);
        assert_eq!(half_up.cost_micros_with(&one_token(), Rounding::HalfUp), 2);
        assert_eq!(half_up.cost_micros_with(&one_token(), Rounding::Floor), 1);

        // Numerator 1_499_999: ceil 2, half-up 1, floor 1.
        let below_half = ModelPrice::new(1_499_999, 0, 0, 0);
        assert_eq!(below_half.cost_micros_with(&one_token(), Rounding::Ceil), 2);
        assert_eq!(
            below_half.cost_micros_with(&one_token(), Rounding::HalfUp),
            1
        );
        assert_eq!(
            below_half.cost_micros_with(&one_token(), Rounding::Floor),
            1
        );

        // Numerator exactly 1_000_000: every strategy yields 1.
        let exact = ModelPrice::new(1_000_000, 0, 0, 0);
        for rounding in [Rounding::Ceil, Rounding::HalfUp, Rounding::Floor] {
            assert_eq!(exact.cost_micros_with(&one_token(), rounding), 1);
        }
    }

    #[test]
    fn aggregate_rounding_saturates_instead_of_wrapping() {
        let price = ModelPrice::new(u64::MAX, u64::MAX, u64::MAX, u64::MAX);
        // Two buckets saturate at once: prompt and completion tokens are both
        // u64::MAX, every rate is u64::MAX, so the numerator hits u128::MAX.
        let usage = Usage {
            prompt_tokens: u64::MAX,
            completion_tokens: u64::MAX,
            ..Usage::ZERO
        };
        for rounding in [Rounding::Ceil, Rounding::HalfUp, Rounding::Floor] {
            assert_eq!(price.cost_micros_with(&usage, rounding), u64::MAX);
        }
        // Legacy path: each saturated bucket multiplies first, then divides;
        // two buckets sum to two ceils without reaching u64::MAX here.
        let per_bucket = u64::MAX.div_ceil(1_000_000);
        assert_eq!(price.cost_micros(&usage), per_bucket.saturating_mul(2));
    }

    #[test]
    fn default_table_keeps_legacy_per_bucket_ceil_byte_for_byte() {
        let price = ModelPrice::new(1_500_000, 1_499_999, 250_000, 0);
        let usage = Usage {
            prompt_tokens: 3,
            completion_tokens: 2,
            cached_tokens: 1,
            reasoning_tokens: 0,
        };
        let table = StaticCostTable::new().with_price("fast", price);

        // Legacy per-bucket ceil, locked for 2.x compat.
        let legacy = price.cost_micros(&usage);
        assert_eq!(table.cost_micros("fast", &usage), legacy);
        assert!(legacy > 0);

        // A table that opts into aggregate rounding may differ from the legacy
        // sum; that difference is the documented trade-off of `with_rounding`.
        let rounded = StaticCostTable::new()
            .with_price("fast", price)
            .with_rounding(Rounding::HalfUp);
        assert_eq!(
            rounded.cost_micros("fast", &usage),
            price.cost_micros_with(&usage, Rounding::HalfUp)
        );
    }
}
