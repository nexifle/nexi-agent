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
}
