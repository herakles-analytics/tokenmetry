//! List prices per model and the estimate they give for one request.
//!
//! A price applies from its `effective_from` instant (or always) until the next price for
//! the same model. The long-context rule is decided per request: a prompt above the
//! threshold is billed at the multiplied rates for the whole request, as the provider's
//! pricing page describes. Rates are USD per million tokens, which is exactly micro-USD
//! per token, so an estimate is `tokens × rate × multiplier` in micro-USD.
//!
//! Estimates are exact. A rate or multiplier has at most [`PRICE_DECIMALS`] decimals
//! (checked by [`ModelPrice::check`]), so `rate × 10⁶` and `multiplier × 10⁶` are
//! integers and their product with a token count is an integer number of atto-USD
//! (10⁻¹⁸ USD, 10⁻¹² micro-USD). Sums of [`AttoUsd`] never round, so a total is the
//! same however events are grouped or rolled up; only a report's final figure is
//! rounded, half away from zero as Postgres `round(numeric)` does in the TypeScript server.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::event::Tokens;
use crate::ids::ModelName;
use crate::time::{Day, Timestamp};

pub const MAX_RATE_USD_PER_MTOK: f64 = 10_000.0;
pub const MAX_MULTIPLIER: f64 = 100.0;
pub const MAX_THRESHOLD_TOKENS: i64 = 1_000_000_000;
pub const MAX_SOURCE_URL_LEN: usize = 300;
/// The most decimals a rate (USD per million tokens) or a multiplier may have.
pub const PRICE_DECIMALS: u32 = 6;
const SCALE: i128 = 10_i128.pow(PRICE_DECIMALS);
const ATTO_PER_MICRO: i128 = 1_000_000_000_000;

/// An exact amount of USD in units of 10⁻¹⁸ USD. Never negative: it is built only from
/// token counts and checked prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct AttoUsd(i128);

impl AttoUsd {
    pub const ZERO: Self = Self(0);

    pub fn from_micros(micros: i64) -> Self {
        Self(i128::from(micros) * ATTO_PER_MICRO)
    }

    pub fn atto(self) -> i128 {
        self.0
    }

    /// Whole micro-USD, half away from zero, as Postgres `round(numeric)`. A sum beyond
    /// `i64` micro-USD (over nine trillion USD) saturates.
    pub fn rounded_micros(self) -> i64 {
        let rounded = (self.0 + ATTO_PER_MICRO / 2).div_euclid(ATTO_PER_MICRO);
        i64::try_from(rounded).unwrap_or(i64::MAX)
    }

    /// The decimal digits a store persists, without sign or separators.
    pub fn to_digits(self) -> String {
        self.0.to_string()
    }

    /// Reads [`Self::to_digits`]: ASCII digits only, so a sign, a fraction or an
    /// exponent is refused rather than reinterpreted.
    pub fn from_digits(text: &str) -> Option<Self> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse().ok().map(Self)
    }
}

impl std::ops::Add for AttoUsd {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self(self.0 + other.0)
    }
}

/// `value × 10⁶` as an integer, when `value` has at most [`PRICE_DECIMALS`] decimals:
/// the integer divided by 10⁶ must give back exactly the same `f64`. Both are exact in
/// `f64` and the division rounds correctly, so a decimal like 0.1 comes back as the
/// nearest `f64` to 0.1, which is what its literal parses to. A finer figure such as
/// 0.49999999999 comes back as 0.5 and is refused rather than rounded.
fn scaled(value: f64) -> Option<i128> {
    let whole = (value * SCALE as f64).round();
    (value.is_finite() && whole / SCALE as f64 == value).then_some(whole as i128)
}

/// Scaled checked figures. A price that fails [`ModelPrice::check`] is never stored,
/// so the fallback of zero is unreachable from a store.
fn scaled_or_zero(value: f64) -> i128 {
    scaled(value).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LongContext {
    pub threshold_tokens: i64,
    pub input_multiplier: f64,
    pub cache_multiplier: f64,
    pub output_multiplier: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrice {
    pub model: ModelName,
    /// `None` applies from the beginning of time.
    #[serde(skip)]
    pub effective_from: Option<Timestamp>,
    pub input_usd_per_mtok: f64,
    pub cached_input_usd_per_mtok: f64,
    pub cache_write_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
    pub long_context: Option<LongContext>,
    /// The provider's published page the figures were taken from.
    pub source_url: String,
    pub checked_on: Day,
}

impl ModelPrice {
    pub fn is_long(&self, tokens: &Tokens) -> bool {
        self.long_context.is_some_and(|long| tokens.prompt() > long.threshold_tokens)
    }

    /// The exact estimate; reports round only their totals.
    pub fn estimate(&self, tokens: &Tokens) -> AttoUsd {
        let one = SCALE;
        let (input, cache, output) = match self.long_context.filter(|_| self.is_long(tokens)) {
            Some(long) => (
                scaled_or_zero(long.input_multiplier),
                scaled_or_zero(long.cache_multiplier),
                scaled_or_zero(long.output_multiplier),
            ),
            None => (one, one, one),
        };
        let count = |tokens: i64| i128::from(tokens);
        AttoUsd(
            count(tokens.input) * scaled_or_zero(self.input_usd_per_mtok) * input
                + (count(tokens.cache_read) * scaled_or_zero(self.cached_input_usd_per_mtok)
                    + count(tokens.cache_write) * scaled_or_zero(self.cache_write_usd_per_mtok))
                    * cache
                + count(tokens.output) * scaled_or_zero(self.output_usd_per_mtok) * output,
        )
    }

    /// The bounds the TypeScript `ModelPrice` schema enforces, plus at most
    /// [`PRICE_DECIMALS`] decimals per figure so estimates stay exact. The error names the field.
    pub fn check(&self) -> Result<(), &'static str> {
        let exact = |value: f64| scaled(value).is_some();
        let rate = |value: f64| exact(value) && (0.0..=MAX_RATE_USD_PER_MTOK).contains(&value);
        let multiplier = |value: f64| exact(value) && (1.0..=MAX_MULTIPLIER).contains(&value);
        let checks = [
            (rate(self.input_usd_per_mtok), "inputUsdPerMtok"),
            (rate(self.cached_input_usd_per_mtok), "cachedInputUsdPerMtok"),
            (rate(self.cache_write_usd_per_mtok), "cacheWriteUsdPerMtok"),
            (rate(self.output_usd_per_mtok), "outputUsdPerMtok"),
            (is_source_url(&self.source_url), "sourceUrl"),
        ];
        let long = self.long_context.map_or([(true, ""); 4], |long| {
            [
                ((1..=MAX_THRESHOLD_TOKENS).contains(&long.threshold_tokens), "longContext.thresholdTokens"),
                (multiplier(long.input_multiplier), "longContext.inputMultiplier"),
                (multiplier(long.cache_multiplier), "longContext.cacheMultiplier"),
                (multiplier(long.output_multiplier), "longContext.outputMultiplier"),
            ]
        });
        checks.into_iter().chain(long).find(|(ok, _)| !ok).map_or(Ok(()), |(_, field)| Err(field))
    }
}

/// `^https://[^\s/]+/\S*$`, at most 300 characters.
pub fn is_source_url(url: &str) -> bool {
    url.len() <= MAX_SOURCE_URL_LEN
        && url.strip_prefix("https://").and_then(|rest| rest.split_once('/')).is_some_and(|(host, path)| {
            !host.is_empty() && !host.contains(char::is_whitespace) && !path.contains(char::is_whitespace)
        })
}

/// Every price, per model, in the order they took effect.
#[derive(Debug, Clone, Default)]
pub struct PriceBook {
    by_model: BTreeMap<ModelName, Vec<ModelPrice>>,
}

impl PriceBook {
    pub fn new(prices: impl IntoIterator<Item = ModelPrice>) -> Self {
        let mut by_model: BTreeMap<ModelName, Vec<ModelPrice>> = BTreeMap::new();
        prices.into_iter().for_each(|price| by_model.entry(price.model.clone()).or_default().push(price));
        // `None` (always) sorts before every instant.
        by_model.values_mut().for_each(|entries| entries.sort_by_key(|price| price.effective_from));
        Self { by_model }
    }

    /// The price in force for `model` at `at`: the latest that took effect by then.
    pub fn price_at(&self, model: &ModelName, at: Timestamp) -> Option<&ModelPrice> {
        self.by_model.get(model)?.iter().rev().find(|price| price.effective_from.is_none_or(|from| from <= at))
    }

    /// The price in force at `at` per model, ordered by model. A model whose first price is
    /// still to come is left out.
    pub fn current(&self, at: Timestamp) -> Vec<&ModelPrice> {
        self.by_model
            .values()
            .filter_map(|entries| entries.iter().rev().find(|price| price.effective_from.is_none_or(|from| from <= at)))
            .collect()
    }
}

/// The prices the TypeScript server seeds (migration 0003), from OpenAI's model pages.
pub fn seed_prices() -> Vec<ModelPrice> {
    const ROWS: [(&str, f64, f64, f64, f64, f64); 6] = [
        ("gpt-6.1-sol", 2.0, 0.1, 2.5, 10.0, 2.0),
        ("gpt-6.1-terra", 1.0, 0.05, 1.25, 5.0, 2.0),
        ("gpt-6-luna", 0.1, 0.01, 0.125, 0.5, 2.0),
        ("gpt-5.6-sol", 4.0, 0.4, 5.0, 20.0, 1.0),
        ("gpt-5.6-terra", 2.0, 0.2, 2.5, 12.0, 1.0),
        ("gpt-5.6-luna", 0.2, 0.02, 0.25, 1.2, 1.0),
    ];
    let checked_on = Day::from_ymd(2026, 11, 4).expect("a valid day");
    ROWS.iter()
        .map(|&(model, input, cached, cache_write, output, cache_multiplier)| ModelPrice {
            model: ModelName::parse(model).expect("a valid model name"),
            effective_from: None,
            input_usd_per_mtok: input,
            cached_input_usd_per_mtok: cached,
            cache_write_usd_per_mtok: cache_write,
            output_usd_per_mtok: output,
            long_context: Some(LongContext {
                threshold_tokens: 272_000,
                input_multiplier: 2.0,
                cache_multiplier,
                output_multiplier: 1.5,
            }),
            source_url: format!("https://developers.openai.com/api/docs/models/{model}"),
            checked_on,
        })
        .collect()
}

/// Google's Gemini Developer API list prices as published on 2026-11-09, paid Standard
/// tier, text input, the same rows the TypeScript server seeds (migration 0013). Google
/// lists no charge for writing the cache, so that rate is the input rate. Gemini 3.1 Pro
/// and 2.5 Pro charge 2× input and cache and 1.5× output above 200,000 prompt tokens. A
/// dated next price starts at midnight UTC on its date, since the page gives no time zone.
pub fn gemini_prices() -> Vec<ModelPrice> {
    /// Model, start (none for the first price), input, cached input and output USD per
    /// million tokens, and whether the long-context rate applies.
    type Row = (&'static str, Option<&'static str>, f64, f64, f64, bool);
    const ROWS: [Row; 14] = [
        ("gemini-4-argon", None, 2.0, 0.1, 10.0, false),
        ("gemini-4-argon", Some("2026-12-01T00:00:00Z"), 4.0, 0.2, 20.0, false),
        ("gemini-3.8-flash", None, 0.75, 0.075, 3.75, false),
        ("gemini-3.8-flash", Some("2027-01-01T00:00:00Z"), 1.5, 0.15, 7.5, false),
        ("gemini-3.6-flash", None, 0.75, 0.075, 3.75, false),
        ("gemini-3.6-flash", Some("2027-01-01T00:00:00Z"), 1.5, 0.15, 7.5, false),
        ("gemini-3.5-flash-lite", None, 0.3, 0.03, 2.5, false),
        ("gemini-3.1-pro-preview", None, 2.0, 0.2, 12.0, true),
        ("gemini-3.1-pro-preview-customtools", None, 2.0, 0.2, 12.0, true),
        ("gemini-3.1-flash-lite", None, 0.25, 0.025, 1.5, false),
        ("gemini-3-flash-preview", None, 0.5, 0.05, 3.0, false),
        ("gemini-2.5-pro", None, 1.25, 0.125, 10.0, true),
        ("gemini-2.5-flash", None, 0.3, 0.03, 2.5, false),
        ("gemini-2.5-flash-lite", None, 0.1, 0.01, 0.4, false),
    ];
    let checked_on = Day::from_ymd(2026, 11, 9).expect("a valid day");
    ROWS.iter()
        .map(|&(model, from, input, cached, output, long)| ModelPrice {
            model: ModelName::parse(model).expect("a valid model name"),
            effective_from: from.map(|text| Timestamp::parse_rfc3339(text).expect("a valid instant")),
            input_usd_per_mtok: input,
            cached_input_usd_per_mtok: cached,
            cache_write_usd_per_mtok: input,
            output_usd_per_mtok: output,
            long_context: long.then_some(LongContext {
                threshold_tokens: 200_000,
                input_multiplier: 2.0,
                cache_multiplier: 2.0,
                output_multiplier: 1.5,
            }),
            source_url: "https://aistudio.google.com/docs/pricing".to_owned(),
            checked_on,
        })
        .collect()
}

/// SQLite version 4 catches up with the hosted Claude and GPT-6.2 seeds and the
/// 2026-12-18 Standard price review. Dates without a time zone start at midnight UTC.
pub fn december_2026_prices() -> Vec<ModelPrice> {
    const OPENAI: &str = "https://developers.openai.com/api/docs/pricing?latest-pricing-expanded=true";
    const GOOGLE: &str = "https://aistudio.google.com/docs/pricing";
    const CLAUDE: &str = "https://platform.claude.com/docs/en/about-claude/pricing";
    let gpt = Some(LongContext {
        threshold_tokens: 272_000,
        input_multiplier: 2.0,
        cache_multiplier: 2.0,
        output_multiplier: 1.5,
    });
    let haiku = Some(LongContext {
        threshold_tokens: 100_000,
        input_multiplier: 5.0,
        cache_multiplier: 5.0,
        output_multiplier: 5.0,
    });
    let checked = "2026-12-18";
    let regular = Some("2026-11-30");
    let redirect = Some("2026-12-01");
    let writes = Some("2027-01-12");
    const ASTRA_63: &str = "https://developers.openai.com/api/docs/models/gpt-6.3-astra";
    const ASTRA_62: &str = "https://developers.openai.com/api/docs/models/gpt-6.2-astra";
    const SOL_62: &str = "https://developers.openai.com/api/docs/models/gpt-6.2-sol";
    const SOL_56: &str = "https://developers.openai.com/api/docs/models/gpt-5.6-sol";
    // Model, start, input, cache read, cache write, output, long context, source, check date.
    let rows = [
        ("gpt-6.3-astra", None, 8.0, 0.4, 10.0, 40.0, gpt, ASTRA_63, checked),
        ("gpt-6.2-astra", None, 8.0, 0.4, 10.0, 40.0, gpt, ASTRA_62, "2026-12-09"),
        ("gpt-6.2-sol", None, 2.0, 0.1, 2.5, 10.0, gpt, SOL_62, "2026-12-09"),
        ("gpt-6-astra", None, 10.0, 1.0, 12.5, 50.0, gpt, OPENAI, checked),
        ("gpt-6-sol", None, 2.0, 0.2, 2.5, 10.0, gpt, OPENAI, checked),
        ("gpt-5.6-sol", regular, 5.0, 0.5, 6.25, 30.0, gpt, OPENAI, checked),
        ("gpt-5.6", regular, 5.0, 0.5, 6.25, 30.0, gpt, SOL_56, checked),
        // The Long table confirms 2x cache, with no earlier switch date.
        ("gpt-5.6-terra", Some(checked), 2.0, 0.2, 2.5, 12.0, gpt, OPENAI, checked),
        ("gpt-5.6-luna", Some(checked), 0.2, 0.02, 0.25, 1.2, gpt, OPENAI, checked),
        ("claude-fable-5-2", None, 8.0, 0.2, 16.0, 40.0, None, CLAUDE, checked),
        ("claude-opus-5-5", None, 4.0, 0.2, 8.0, 20.0, None, CLAUDE, "2026-11-09"),
        ("claude-sonnet-5-5", None, 2.0, 0.1, 4.0, 10.0, None, CLAUDE, "2026-11-09"),
        ("claude-haiku-5-5", None, 0.1, 0.01, 0.2, 0.5, haiku, CLAUDE, "2026-11-09"),
        // https://aistudio.google.com/docs/deprecations specifies the replacement rates.
        ("gemini-2.5-pro", redirect, 0.75, 0.075, 0.75, 3.75, None, GOOGLE, checked),
        ("gemini-2.5-pro", Some("2027-01-01"), 1.5, 0.15, 1.5, 7.5, None, GOOGLE, checked),
        ("gemini-2.5-flash", redirect, 0.3, 0.03, 0.3, 2.5, None, GOOGLE, checked),
        ("gemini-4-carbon", None, 4.0, 0.2, 4.0, 20.0, None, GOOGLE, checked),
        ("gemini-4-neon", None, 3.0, 0.15, 3.0, 15.0, None, GOOGLE, checked),
        ("gemini-4-hydrogen", None, 1.5, 0.075, 1.5, 7.5, None, GOOGLE, checked),
        ("gemini-4-argon", writes, 4.0, 0.2, 5.0, 20.0, None, GOOGLE, checked),
        ("gemini-4-carbon", writes, 4.0, 0.2, 5.0, 20.0, None, GOOGLE, checked),
        ("gemini-4-neon", writes, 3.0, 0.15, 3.75, 15.0, None, GOOGLE, checked),
        ("gemini-4-hydrogen", writes, 1.5, 0.075, 1.875, 7.5, None, GOOGLE, checked),
    ];
    rows.into_iter()
        .map(|(model, start, input, cached, write, output, long_context, source, day)| ModelPrice {
            model: ModelName::parse(model).expect("a valid model name"),
            effective_from: start.map(|date| Day::parse(date).expect("a valid day").start()),
            input_usd_per_mtok: input,
            cached_input_usd_per_mtok: cached,
            cache_write_usd_per_mtok: write,
            output_usd_per_mtok: output,
            long_context,
            source_url: source.to_owned(),
            checked_on: Day::parse(day).expect("a valid day"),
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn sol_price(effective_from: Option<Timestamp>) -> ModelPrice {
        seed_prices().into_iter().next().map(|price| ModelPrice { effective_from, ..price }).unwrap()
    }

    pub fn fixture_tokens() -> Tokens {
        Tokens { input: 10, output: 20, cache_read: 300, cache_write: 40, reasoning: None }
    }

    #[test]
    fn estimates_the_fixture_event_at_350_micros() {
        assert_eq!(sol_price(None).estimate(&fixture_tokens()), AttoUsd::from_micros(350));
    }

    #[test]
    fn a_long_prompt_bills_the_whole_request_at_the_long_context_rates() {
        let long = Tokens { input: 100_000, output: 1_000, cache_read: 200_000, cache_write: 0, reasoning: None };
        let price = sol_price(None);
        assert!(price.is_long(&long));
        assert_eq!(price.estimate(&long), AttoUsd::from_micros(455_000));
        // At the threshold itself the request is not long.
        let edge = Tokens { input: 272_000, output: 0, cache_read: 0, cache_write: 0, reasoning: None };
        assert!(!price.is_long(&edge));
        assert_eq!(price.estimate(&edge), AttoUsd::from_micros(544_000));
    }

    #[test]
    fn uses_the_price_in_force_when_the_request_was_made() {
        let noon = Timestamp::parse_rfc3339("2026-11-03T12:00:00Z").unwrap();
        let doubled = ModelPrice {
            effective_from: Some(noon),
            input_usd_per_mtok: 4.0,
            cached_input_usd_per_mtok: 0.2,
            cache_write_usd_per_mtok: 5.0,
            output_usd_per_mtok: 20.0,
            long_context: None,
            ..sol_price(None)
        };
        let book = PriceBook::new([doubled, sol_price(None)]);
        let model = ModelName::parse("gpt-6.1-sol").unwrap();
        let at = |text: &str| Timestamp::parse_rfc3339(text).unwrap();
        let estimate =
            |text: &str| book.price_at(&model, at(text)).unwrap().estimate(&fixture_tokens()).rounded_micros();
        assert_eq!(estimate("2026-11-03T01:00:00Z"), 350);
        assert_eq!(estimate("2026-11-03T12:00:00Z"), 700);
        assert_eq!(estimate("2026-11-03T13:00:00Z"), 700);
        assert_eq!(book.current(noon)[0].effective_from, Some(noon));
        assert_eq!(book.current(at("2026-11-03T11:00:00Z"))[0].effective_from, None, "a later price is not current");
        assert!(book.price_at(&ModelName::parse("unpriced").unwrap(), noon).is_none());
    }

    #[test]
    fn checks_the_typescript_bounds() {
        assert_eq!(sol_price(None).check(), Ok(()));
        assert_eq!(ModelPrice { input_usd_per_mtok: -1.0, ..sol_price(None) }.check(), Err("inputUsdPerMtok"));
        assert_eq!(ModelPrice { output_usd_per_mtok: f64::NAN, ..sol_price(None) }.check(), Err("outputUsdPerMtok"));
        let long =
            LongContext { threshold_tokens: 0, input_multiplier: 2.0, cache_multiplier: 1.0, output_multiplier: 1.0 };
        assert_eq!(
            ModelPrice { long_context: Some(long), ..sol_price(None) }.check(),
            Err("longContext.thresholdTokens")
        );
        for bad in ["http://example.com/x", "https://example.com", "https:///x", "https://ex ample.com/x"] {
            assert!(!is_source_url(bad), "{bad:?}");
        }
        assert!(is_source_url("https://developers.openai.com/api/docs/models/gpt-6.1-sol"));
    }

    #[test]
    fn every_seeded_figure_is_exact_and_finer_figures_are_refused() {
        for price in seed_prices().into_iter().chain(gemini_prices()).chain(december_2026_prices()) {
            assert_eq!(price.check(), Ok(()), "{}", price.model);
        }
        let finer = ModelPrice { cached_input_usd_per_mtok: 0.000_000_5, ..sol_price(None) };
        assert_eq!(finer.check(), Err("cachedInputUsdPerMtok"));
        let almost_half = ModelPrice { input_usd_per_mtok: 0.499_999_999_99, ..sol_price(None) };
        assert_eq!(almost_half.check(), Err("inputUsdPerMtok"), "never rounded to 0.5");
        let tenth = ModelPrice { input_usd_per_mtok: 0.1, ..sol_price(None) };
        assert_eq!(tenth.check(), Ok(()));
        let finest_allowed = ModelPrice { cached_input_usd_per_mtok: 0.000_001, ..sol_price(None) };
        assert_eq!(finest_allowed.check(), Ok(()));
        let one = Tokens { input: 0, output: 0, cache_read: 1, cache_write: 0, reasoning: None };
        assert_eq!(finest_allowed.estimate(&one).atto(), 1_000_000);
    }

    #[test]
    fn a_tenth_of_a_micro_usd_sums_exactly_and_rounds_half_up() {
        let one_cached = Tokens { input: 0, output: 0, cache_read: 1, cache_write: 0, reasoning: None };
        let tenth = sol_price(None).estimate(&one_cached);
        assert_eq!(tenth.atto(), 100_000_000_000);
        let sum = |count: usize| (0..count).fold(AttoUsd::ZERO, |sum, _| sum + tenth);
        assert_eq!(sum(9) + sum(46), sum(55));
        assert_eq!(sum(55).rounded_micros(), 6, "5.5 micro-USD rounds half away from zero");
        assert_eq!(sum(54).rounded_micros(), 5);
        assert_eq!(sum(4).rounded_micros(), 0);
        assert_eq!(sum(5).rounded_micros(), 1);
    }

    #[test]
    fn digits_round_trip_and_nothing_else_is_read() {
        let amount = AttoUsd::from_micros(350) + AttoUsd(1);
        assert_eq!(AttoUsd::from_digits(&amount.to_digits()), Some(amount));
        for bad in ["", "-1", "+1", "1.5", "1e3", " 1", "1 "] {
            assert_eq!(AttoUsd::from_digits(bad), None, "{bad:?}");
        }
    }
}
