//! Summed usage and cost, and how two sums combine.
//!
//! The reported and estimated costs never overlap: an event with a reported cost is not
//! estimated. Each is `None` when no event contributed to it, and stays `None` through
//! additions of other `None`s, so "nothing reported" is distinguishable from zero.

use crate::event::Tokens;
use crate::pricing::{AttoUsd, ModelPrice};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Totals {
    pub events: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub reported_cost_usd_micros: Option<i64>,
    pub events_without_cost: i64,
    /// Exact; reports round the sum once at the end.
    pub estimated_cost: Option<AttoUsd>,
    pub events_without_price: i64,
}

impl Totals {
    /// One event, priced with the price in force when it occurred, if any.
    pub fn of_event(tokens: &Tokens, reported_cost_usd_micros: Option<i64>, price: Option<&ModelPrice>) -> Self {
        let estimated = match reported_cost_usd_micros {
            Some(_) => None,
            None => price.map(|price| price.estimate(tokens)),
        };
        Self {
            events: 1,
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cache_read_tokens: tokens.cache_read,
            cache_write_tokens: tokens.cache_write,
            reasoning_tokens: tokens.reasoning.unwrap_or(0),
            reported_cost_usd_micros,
            events_without_cost: i64::from(reported_cost_usd_micros.is_none()),
            estimated_cost: estimated,
            events_without_price: i64::from(reported_cost_usd_micros.is_none() && price.is_none()),
        }
    }

    /// The estimate as reports show it: rounded to whole micro-USD.
    pub fn rounded_estimate(&self) -> Option<i64> {
        self.estimated_cost.map(AttoUsd::rounded_micros)
    }
}

/// SQL `sum` semantics: absent values are skipped, and the sum is absent only when all are.
fn add_present<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

impl std::ops::Add for Totals {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            events: self.events + other.events,
            input_tokens: self.input_tokens + other.input_tokens,
            output_tokens: self.output_tokens + other.output_tokens,
            cache_read_tokens: self.cache_read_tokens + other.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens + other.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens + other.reasoning_tokens,
            reported_cost_usd_micros: add_present(self.reported_cost_usd_micros, other.reported_cost_usd_micros),
            events_without_cost: self.events_without_cost + other.events_without_cost,
            estimated_cost: add_present(self.estimated_cost, other.estimated_cost),
            events_without_price: self.events_without_price + other.events_without_price,
        }
    }
}

impl std::iter::Sum for Totals {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |sum, totals| sum + totals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::tests::{fixture_tokens, sol_price};

    #[test]
    fn a_reported_cost_is_never_also_estimated() {
        let price = sol_price(None);
        let reported = Totals::of_event(&fixture_tokens(), Some(1_000_000), Some(&price));
        let estimated = Totals::of_event(&fixture_tokens(), None, Some(&price));
        let sum = reported + estimated;
        assert_eq!(
            (sum.events, sum.reported_cost_usd_micros, sum.events_without_cost, sum.rounded_estimate()),
            (2, Some(1_000_000), 1, Some(350))
        );
        assert_eq!(sum.events_without_price, 0);
    }

    #[test]
    fn events_with_neither_a_cost_nor_a_price_are_counted() {
        let unpriced = Totals::of_event(&fixture_tokens(), None, None);
        assert_eq!((unpriced.estimated_cost, unpriced.events_without_price), (None, 1));
        let twice: Totals = [unpriced, unpriced].into_iter().sum();
        assert_eq!((twice.reported_cost_usd_micros, twice.estimated_cost), (None, None));
        assert_eq!((twice.events, twice.input_tokens, twice.events_without_price), (2, 20, 2));
    }

    #[test]
    fn rounds_only_the_sum() {
        // 0.4 micro-USD each: none rounds up alone, but the sum of three does.
        let part = Totals { estimated_cost: Some(tenths(4)), ..Totals::default() };
        let sum: Totals = [part, part, part].into_iter().sum();
        assert_eq!(sum.estimated_cost, Some(tenths(12)));
        assert_eq!(sum.rounded_estimate(), Some(1));
        assert_eq!(part.rounded_estimate(), Some(0));
        let half = Totals { estimated_cost: Some(tenths(5)), ..Totals::default() };
        assert_eq!(half.rounded_estimate(), Some(1), "half rounds away from zero");
    }

    fn tenths(count: i64) -> AttoUsd {
        let tokens = crate::event::Tokens { input: 0, output: 0, cache_read: 1, cache_write: 0, reasoning: None };
        (0..count).fold(AttoUsd::ZERO, |sum, _| sum + sol_price(None).estimate(&tokens))
    }
}
