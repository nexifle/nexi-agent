use serde_json::Value;

#[derive(Default, Debug, Clone, Copy, PartialEq)]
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
        Self {
            input,
            output,
            total,
            cached,
        }
    }

    pub fn cache_rate(self) -> Option<f64> {
        let (cached, input) = (self.cached?, self.input?);
        (input > 0 && cached <= input).then(|| 100.0 * cached as f64 / input as f64)
    }
}

pub struct Reply {
    pub text: String,
    pub usage: Usage,
    pub effort: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
