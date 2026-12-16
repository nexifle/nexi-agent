use serde_json::Value;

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
            .or_else(|| usage["prompt_tokens_details"]["cached_tokens"].as_u64());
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
        bytes: u64,
        elapsed: std::time::Duration,
    ) -> Self {
        Self {
            input: input.filter(|_| actual.input.is_none()),
            output: (actual.output.is_none() && bytes > 0).then(|| bytes.div_ceil(4)),
            elapsed,
        }
    }

    pub fn counts(self, actual: Usage) -> Usage {
        let input = actual.input.or(self.input);
        let output = actual.output.or(self.output);
        let total = actual.total.or_else(|| input?.checked_add(output?));
        Usage {
            input,
            output,
            total,
            cached: actual.cached,
        }
    }

    pub fn rate(self, output: u64) -> Option<f64> {
        // A single chunk or a buffered burst cannot give a reliable speed.
        (self.elapsed.as_millis() >= 50).then(|| output as f64 / self.elapsed.as_secs_f64())
    }
}

/// Cumulative main-agent token totals across a session. Kept separate from
/// [`Usage`] so `ctx %`, `tok/s`, `cache %`, and compaction remain per-request.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub input_estimated: bool,
    pub output_estimated: bool,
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
        Self {
            input,
            output,
            input_estimated,
            output_estimated,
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
        }
    }

    /// Combined input and output so `↑ + ↓ == tokens` always holds in the footer.
    pub fn total(self) -> Option<u64> {
        Some(self.input?.saturating_add(self.output?))
    }

    pub fn total_estimated(self) -> bool {
        self.input_estimated || self.output_estimated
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
        };
        assert_eq!(max.total(), Some(u64::MAX));
        assert_eq!(max.plus(max).input, Some(u64::MAX));
    }
}
