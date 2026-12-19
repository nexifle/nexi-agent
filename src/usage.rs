use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    Conversation,
    Compaction,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub total: Option<u64>,
    pub cached: Option<u64>,
}

impl Usage {
    pub fn parse(usage: &Value) -> Self {
        let input = usage["input_tokens"]
            .as_u64()
            .or_else(|| usage["prompt_tokens"].as_u64());
        let output = usage["output_tokens"]
            .as_u64()
            .or_else(|| usage["completion_tokens"].as_u64());
        let total = usage["total_tokens"]
            .as_u64()
            .or_else(|| input?.checked_add(output?));
        let cached = usage["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .or_else(|| usage["prompt_tokens_details"]["cached_tokens"].as_u64())
            .or_else(|| usage["prompt_cache_hit_tokens"].as_u64());
        let mut counts = Self {
            input,
            output,
            total,
            cached,
        };
        counts.complete_split();
        counts
    }

    // Two reported counters determine the third without a tokenizer estimate.
    fn complete_split(&mut self) {
        if let Some(total) = self.total {
            match (self.input, self.output) {
                (Some(input), None) => self.output = total.checked_sub(input),
                (None, Some(output)) => self.input = total.checked_sub(output),
                _ => {}
            }
        }
    }

    /// Providers send cumulative snapshots, sometimes with only one counter.
    pub fn merge(&mut self, next: Self) {
        self.input = next.input.or(self.input);
        self.output = next.output.or(self.output);
        self.cached = next.cached.or(self.cached);
        // When the provider reports only a new total, keep the known input
        // count and reconcile the cumulative output with the new total.
        if let (Some(total), Some(input), None) = (next.total, self.input, next.output) {
            self.output = total.checked_sub(input);
        }
        self.total = next
            .total
            .or_else(|| self.input?.checked_add(self.output?))
            .or(self.total);
        self.complete_split();
    }

    pub fn cache_rate(self) -> Option<f64> {
        let (cached, input) = (self.cached?, self.input?);
        (input > 0 && cached <= input).then(|| 100.0 * cached as f64 / input as f64)
    }
}

/// Round each whitespace-delimited span up to four-byte units. Keep the
/// partial unit across SSE events so transport fragmentation has no effect.
#[derive(Default)]
pub struct StreamingEstimator {
    tokens: u64,
    offset: u8,
}

impl StreamingEstimator {
    pub fn consume(&mut self, text: &str) {
        for byte in text.bytes() {
            if byte.is_ascii_whitespace() || byte == 0x0b {
                self.offset = 0;
            } else {
                self.tokens += u64::from(self.offset == 0);
                self.offset = (self.offset + 1) % 4;
            }
        }
    }

    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    pub fn text(text: &str) -> u64 {
        let mut estimator = Self::default();
        estimator.consume(text);
        estimator.tokens()
    }
}

/// Local fallback for providers without live token counts. Keep estimates
/// separate so they never enter cache accounting or override reported usage.
#[derive(Default, Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Estimate {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub elapsed: std::time::Duration,
}

impl Estimate {
    pub fn fallback(
        actual: Usage,
        input: Option<u64>,
        output: u64,
        elapsed: std::time::Duration,
    ) -> Self {
        Self {
            input: input.filter(|_| actual.input.is_none()),
            output: (actual.output.is_none() && output > 0).then_some(output),
            elapsed,
        }
    }

    pub fn rate(self, output: u64) -> Option<f64> {
        // A single chunk or a buffered burst cannot give a reliable speed.
        (self.elapsed.as_millis() >= 50).then(|| output as f64 / self.elapsed.as_secs_f64())
    }
}

/// Cumulative `supervisor` token totals across a session. Kept separate from
/// [`Usage`] so `ctx %` and `tok/s` remain per-request.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub input_estimated: bool,
    pub output_estimated: bool,
    #[serde(default)]
    pub cached: Option<u64>,
    #[serde(default)]
    pub actual_input: Option<u64>,
    #[serde(default)]
    pub cache_requests: u64,
    #[serde(default)]
    pub cache_hits: u64,
    #[serde(default)]
    pub last_input: Option<u64>,
    #[serde(default)]
    pub last_input_estimated: bool,
}

impl SessionUsage {
    pub fn from_request(actual: Usage, estimate: Estimate) -> Self {
        let (input, input_estimated) = match (actual.input, estimate.input) {
            (Some(n), _) => (Some(n), false),
            (None, Some(n)) => (Some(n), true),
            (None, None) => (None, false),
        };
        let (output, output_estimated) = match (actual.output, estimate.output) {
            (Some(n), _) => (Some(n), false),
            (None, Some(n)) => (Some(n), true),
            (None, None) => (None, false),
        };
        let (cached, actual_input) = match actual.input {
            Some(input) if actual.cached.is_some_and(|cached| cached > input) => (None, None),
            Some(input) => (actual.cached, Some(input)),
            None => (None, None),
        };
        Self {
            input,
            output,
            input_estimated,
            output_estimated,
            cached,
            actual_input,
            cache_requests: u64::from(actual_input.is_some_and(|n| n > 0)),
            cache_hits: u64::from(cached.is_some_and(|n| n > 0)),
            last_input: actual.input,
            last_input_estimated: false,
        }
    }

    pub fn add(&mut self, next: Self) {
        *self = self.plus(next);
    }

    pub fn plus(self, next: Self) -> Self {
        fn sum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                _ => a.or(b),
            }
        }
        Self {
            input: sum(self.input, next.input),
            output: sum(self.output, next.output),
            input_estimated: self.input_estimated || next.input_estimated,
            output_estimated: self.output_estimated || next.output_estimated,
            cached: sum(self.cached, next.cached),
            actual_input: sum(self.actual_input, next.actual_input),
            cache_requests: self.cache_requests.saturating_add(next.cache_requests),
            cache_hits: self.cache_hits.saturating_add(next.cache_hits),
            last_input: next.last_input.or(self.last_input),
            last_input_estimated: if next.last_input.is_some() {
                next.last_input_estimated
            } else {
                self.last_input_estimated
            },
        }
    }

    pub fn cache_rate(self) -> Option<f64> {
        Usage {
            input: self.actual_input,
            cached: self.cached,
            ..Default::default()
        }
        .cache_rate()
    }

    pub fn hit_rate(self) -> Option<f64> {
        (self.cache_requests > 0 && self.cache_hits <= self.cache_requests)
            .then(|| 100.0 * self.cache_hits as f64 / self.cache_requests as f64)
    }

    pub fn reset_cache(&mut self) {
        self.cache_requests = 0;
        self.cache_hits = 0;
        self.cached = None;
        self.actual_input = None;
    }

    /// Combined input and output so `↑ + ↓ == tokens` always holds in the footer.
    pub fn total(self) -> Option<u64> {
        Some(self.input?.saturating_add(self.output?))
    }

    pub fn total_estimated(self) -> bool {
        self.input_estimated || self.output_estimated
    }
}

impl Reply {
    pub fn estimated_output(&self) -> u64 {
        if self.usage.output.is_some() {
            return 0;
        }
        self.estimate
            .output
            .unwrap_or_else(|| StreamingEstimator::text(&self.text))
    }
}

pub struct Reply {
    pub estimate: Estimate,
    pub text: String,
    pub usage: Usage,
    pub effort: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn estimates_spans_independently_of_stream_boundaries() {
        let text = "a b   abcde\n🌍";
        for (split, _) in text.char_indices() {
            let mut estimator = StreamingEstimator::default();
            estimator.consume(&text[..split]);
            estimator.consume(&text[split..]);
            assert_eq!(estimator.tokens(), 5);
        }
    }

    #[test]
    fn cache_hits_count_requests_once_and_exclude_unreported_input() {
        let mut totals = SessionUsage::default();
        for value in [
            json!({"prompt_tokens":100,"prompt_cache_hit_tokens":20}),
            json!({"input_tokens":900,"input_tokens_details":{"cached_tokens":0}}),
            json!({"prompt_tokens":10,"prompt_cache_hit_tokens":11}),
            json!({"prompt_cache_hit_tokens":2}),
        ] {
            totals.add(SessionUsage::from_request(
                Usage::parse(&value),
                Estimate::default(),
            ));
        }
        assert_eq!(totals.hit_rate(), Some(50.0));
        assert_eq!(totals.cache_rate(), Some(2.0));
        totals.reset_cache();
        assert_eq!(totals.hit_rate(), None);
    }

    #[test]
    fn reported_totals_and_partial_counts_take_priority_over_estimates() {
        for value in [
            json!({"prompt_tokens":90,"total_tokens":100}),
            json!({"output_tokens":10,"total_tokens":100}),
        ] {
            let usage = Usage::parse(&value);
            let fallback = Estimate::fallback(usage, Some(500), 4, Default::default());
            assert_eq!(fallback, Estimate::default());
            assert_eq!(usage.input, Some(90));
            assert_eq!(usage.output, Some(10));
        }
        let mut usage = Usage::parse(&json!({"input_tokens":90}));
        usage.merge(Usage::parse(&json!({"total_tokens":100})));
        assert_eq!(usage.output, Some(10));
    }

    #[test]
    fn normalizes_both_protocols_and_missing_totals() {
        let responses = Usage::parse(&json!({"input_tokens":400,"output_tokens":20,
        "input_tokens_details":{"cached_tokens":100}}));
        let chat = Usage::parse(&json!({"prompt_tokens":400,"completion_tokens":20,
        "total_tokens":420,"prompt_tokens_details":{"cached_tokens":100}}));
        assert_eq!(responses, chat);
        assert_eq!(chat.cache_rate(), Some(25.0));
        assert_eq!(chat.total, Some(420));
        assert_eq!(Usage::parse(&Value::Null), Usage::default());
        assert_eq!(Usage::parse(&json!({"input_tokens":10})).cache_rate(), None);
        assert_eq!(
            Usage::parse(&json!({"input_tokens":0,"input_tokens_details":{"cached_tokens":0}}))
                .cache_rate(),
            None
        );
    }

    #[test]
    fn session_usage_accumulates_saturating_totals_and_estimation_flags() {
        let empty = SessionUsage::from_request(Usage::default(), Estimate::default());
        assert_eq!(empty, SessionUsage::default());
        assert_eq!(empty.total(), None);
        assert!(!empty.total_estimated());

        let mut totals = SessionUsage::default();
        totals.add(SessionUsage::from_request(
            Usage {
                input: Some(52_000),
                output: Some(1_000),
                total: Some(99_999),
                cached: Some(1_000),
            },
            Estimate::default(),
        ));
        assert_eq!(totals.total(), Some(53_000));
        assert!(!totals.total_estimated());

        // An in-flight estimate marks the affected field without mutating committed totals.
        let in_flight = SessionUsage::from_request(
            Usage {
                input: Some(52_000),
                output: None,
                total: None,
                cached: None,
            },
            Estimate {
                input: None,
                output: Some(250),
                elapsed: Default::default(),
            },
        );
        let live = totals.plus(in_flight);
        assert_eq!(live.input, Some(104_000));
        assert_eq!(live.output, Some(1_250));
        assert_eq!(live.total(), Some(105_250));
        assert!(!live.input_estimated);
        assert!(live.output_estimated);
        assert!(live.total_estimated());
        assert!(!totals.output_estimated);

        // Once an estimated request is committed, the flag sticks for subsequent actual requests.
        totals.add(in_flight);
        totals.add(SessionUsage::from_request(
            Usage {
                input: Some(10),
                output: Some(5),
                total: Some(15),
                cached: None,
            },
            Estimate::default(),
        ));
        assert_eq!(totals.input, Some(104_010));
        assert_eq!(totals.output, Some(1_255));
        assert_eq!(totals.total(), Some(105_265));
        assert!(!totals.input_estimated);
        assert!(totals.output_estimated);
        assert!(totals.total_estimated());

        // Saturates instead of overflowing u64.
        let max = SessionUsage {
            input: Some(u64::MAX),
            output: Some(1),
            input_estimated: false,
            output_estimated: false,
            cached: Some(u64::MAX),
            actual_input: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(max.total(), Some(u64::MAX));
        assert_eq!(max.plus(max).input, Some(u64::MAX));
        assert_eq!(max.plus(max).cached, Some(u64::MAX));
        assert_eq!(max.plus(max).actual_input, Some(u64::MAX));
    }

    #[test]
    fn session_usage_cache_rate_is_token_weighted_and_excludes_invalid_or_estimated_inputs() {
        let mut totals = SessionUsage::default();
        assert_eq!(totals.cache_rate(), None);

        // Estimated-only request (input: None) never enters cache accounting, even with cached set.
        totals.add(SessionUsage::from_request(
            Usage {
                input: None,
                output: None,
                total: None,
                cached: Some(500),
            },
            Estimate {
                input: Some(10_000),
                output: Some(50),
                elapsed: Default::default(),
            },
        ));
        assert_eq!(totals.input, Some(10_000));
        assert!(totals.input_estimated);
        assert_eq!(totals.cached, None);
        assert_eq!(totals.actual_input, None);
        assert_eq!(totals.cache_rate(), None);

        // Zero cached tokens on a zero-input request stays None; on positive input matches Usage.
        let zero_zero = SessionUsage::from_request(
            Usage {
                input: Some(0),
                output: None,
                total: None,
                cached: Some(0),
            },
            Estimate::default(),
        );
        assert_eq!(zero_zero.cache_rate(), None);
        let zero_pos = SessionUsage::from_request(
            Usage {
                input: Some(100),
                output: None,
                total: None,
                cached: Some(0),
            },
            Estimate::default(),
        );
        assert_eq!(
            zero_pos.cache_rate(),
            Usage {
                input: Some(100),
                cached: Some(0),
                ..Default::default()
            }
            .cache_rate()
        );
        assert_eq!(zero_pos.cache_rate(), Some(0.0));

        // Token-weighted accumulation across a large warm history and a small mostly cold request.
        totals.add(SessionUsage::from_request(
            Usage {
                input: Some(2_200_000),
                output: Some(100),
                total: Some(2_200_100),
                cached: Some(2_090_000),
            },
            Estimate::default(),
        ));
        totals.add(SessionUsage::from_request(
            Usage {
                input: Some(71_800),
                output: Some(20),
                total: Some(71_820),
                cached: Some(3_800),
            },
            Estimate::default(),
        ));
        assert_eq!(totals.cached, Some(2_093_800));
        assert_eq!(totals.actual_input, Some(2_271_800));
        let rate = totals.cache_rate().unwrap();
        assert!((rate - (100.0 * 2_093_800.0 / 2_271_800.0)).abs() < 1e-12);
        assert_eq!(format!("{rate:.1}"), "92.2");

        // Invalid cached > input is ignored for cache accounting while keeping input totals intact.
        totals.add(SessionUsage::from_request(
            Usage {
                input: Some(1_000),
                output: Some(10),
                total: Some(1_010),
                cached: Some(1_500),
            },
            Estimate::default(),
        ));
        assert_eq!(totals.cached, Some(2_093_800));
        assert_eq!(totals.actual_input, Some(2_271_800));
        assert_eq!(totals.input, Some(2_282_800));

        // A cold request omitting cached_tokens still increments actual_input.
        totals.add(SessionUsage::from_request(
            Usage {
                input: Some(28_200),
                output: Some(5),
                total: Some(28_205),
                cached: None,
            },
            Estimate::default(),
        ));
        assert_eq!(totals.cached, Some(2_093_800));
        assert_eq!(totals.actual_input, Some(2_300_000));

        // reset_cache clears only cache counters and preserves all other totals and flags.
        totals.reset_cache();
        assert_eq!(totals.cached, None);
        assert_eq!(totals.actual_input, None);
        assert_eq!(totals.cache_rate(), None);
        assert_eq!(totals.input, Some(2_311_000));
        assert_eq!(totals.output, Some(185));
        assert!(totals.input_estimated);
        assert!(totals.output_estimated);

        // Deserialized/tampered cached > actual_input stays None.
        let invalid = SessionUsage {
            cached: Some(101),
            actual_input: Some(100),
            ..Default::default()
        };
        assert_eq!(invalid.cache_rate(), None);

        // Legacy 4-field SessionUsage JSON from 3a1778a defaults cache fields to None.
        let legacy: SessionUsage = serde_json::from_str(
            r#"{"input":1200,"output":300,"input_estimated":false,"output_estimated":true}"#,
        )
        .unwrap();
        assert_eq!(
            legacy,
            SessionUsage {
                input: Some(1_200),
                output: Some(300),
                input_estimated: false,
                output_estimated: true,
                cached: None,
                actual_input: None,
                ..Default::default()
            }
        );
    }
}
