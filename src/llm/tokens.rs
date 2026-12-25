use ring::digest::{Context as Sha256, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;

pub(super) fn text_tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RequestCost {
    pub serialized_bytes: u64,
    pub text_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_identity: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opaque_identity: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Calibration {
    pub scope_hash: u64,
    pub serialized_bytes: u64,
    pub text_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_identity: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opaque_identity: Option<[u8; 32]>,
    pub exact_input_tokens: u64,
}

const MIN_BYTES_PER_TOKEN: u128 = 2;
const MAX_BYTES_PER_TOKEN: u128 = 16;

impl Calibration {
    pub(super) fn plausible(self) -> bool {
        if self.serialized_bytes == 0 || self.exact_input_tokens == 0 {
            return false;
        }
        if self.image_identity.is_some() || self.opaque_identity.is_some() {
            return true;
        }
        let bytes = u128::from(self.serialized_bytes);
        let tokens = u128::from(self.exact_input_tokens);
        bytes >= tokens * MIN_BYTES_PER_TOKEN && bytes <= tokens * MAX_BYTES_PER_TOKEN
    }

    pub(super) fn applies(self, scope_hash: u64, cost: RequestCost) -> bool {
        self.scope_hash == scope_hash
            && self.serialized_bytes > 0
            && self.exact_input_tokens > 0
            && self.image_identity == cost.image_identity
            && self.opaque_identity == cost.opaque_identity
    }

    pub(super) fn estimate(self, cost: RequestCost) -> u64 {
        if cost.image_identity.is_some() || cost.opaque_identity.is_some() {
            let adjusted = if cost.text_tokens >= self.text_tokens {
                self.exact_input_tokens
                    .saturating_add(cost.text_tokens - self.text_tokens)
            } else {
                self.exact_input_tokens
                    .saturating_sub(self.text_tokens - cost.text_tokens)
            };
            adjusted.max(cost.text_tokens)
        } else {
            mul_div_ceil_saturating(
                cost.serialized_bytes,
                self.exact_input_tokens,
                self.serialized_bytes,
            )
            .max(1)
        }
    }

    pub(super) fn estimate_delta(self, cost: RequestCost) -> u64 {
        if cost.serialized_bytes == 0 {
            return 0;
        }
        if self.serialized_bytes > 0
            && self.exact_input_tokens > 0
            && self.image_identity.is_none()
            && self.opaque_identity.is_none()
            && cost.image_identity.is_none()
            && cost.opaque_identity.is_none()
        {
            mul_div_ceil_saturating(
                cost.serialized_bytes,
                self.exact_input_tokens,
                self.serialized_bytes,
            )
            .max(1)
        } else {
            cost.text_tokens
        }
    }
}

pub(super) fn tokens_for(
    cost: RequestCost,
    calibration: Option<Calibration>,
    scope_hash: u64,
) -> u64 {
    calibration
        .filter(|cal| cal.applies(scope_hash, cost))
        .map_or(cost.text_tokens, |cal| cal.estimate(cost))
}

pub(super) fn tokens_for_bytes(
    bytes: u64,
    calibration: Option<Calibration>,
    scope_hash: u64,
    base_cost: RequestCost,
) -> u64 {
    if bytes == 0 {
        return 0;
    }
    let Some(cal) = calibration.filter(|cal| cal.applies(scope_hash, base_cost)) else {
        return bytes.div_ceil(4);
    };
    cal.estimate(RequestCost {
        serialized_bytes: bytes,
        text_tokens: bytes.div_ceil(4),
        image_identity: base_cost.image_identity,
        opaque_identity: base_cost.opaque_identity,
    })
}

pub(super) fn bytes_budget_for_tokens(
    tokens: u64,
    calibration: Option<Calibration>,
    scope_hash: u64,
    base_cost: RequestCost,
) -> u64 {
    let Some(cal) = calibration.filter(|cal| cal.applies(scope_hash, base_cost)) else {
        return tokens.saturating_mul(4);
    };
    if base_cost.image_identity.is_some() || base_cost.opaque_identity.is_some() {
        let base_tokens = cal.estimate(base_cost);
        if tokens < base_tokens {
            return 0;
        }
        return base_cost
            .serialized_bytes
            .saturating_add(tokens.saturating_sub(base_tokens).saturating_mul(4));
    }
    let scaled = u128::from(tokens).saturating_mul(u128::from(cal.serialized_bytes))
        / u128::from(cal.exact_input_tokens);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

fn mul_div_ceil_saturating(value: u64, numerator: u64, denominator: u64) -> u64 {
    if denominator == 0 {
        return value;
    }
    let product = u128::from(value).saturating_mul(u128::from(numerator));
    let denom = u128::from(denominator);
    let result = product.div_ceil(denom);
    u64::try_from(result).unwrap_or(u64::MAX)
}

#[derive(Default)]
struct Measurer {
    bytes: u64,
    image_hasher: Option<Sha256>,
    opaque_hasher: Option<Sha256>,
}

impl Write for Measurer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.push(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Measurer {
    fn push(&mut self, bytes: &[u8]) {
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
    }

    fn push_json_str(&mut self, text: &str) {
        let _ = serde_json::to_writer(&mut *self, text);
    }

    fn record_image(&mut self, kind: &str, detail: &str, url: &str) {
        let hasher = self
            .image_hasher
            .get_or_insert_with(|| Sha256::new(&SHA256));
        for part in [kind, detail, url] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
    }

    fn record_opaque(&mut self, value: &Value) {
        let hasher = self
            .opaque_hasher
            .get_or_insert_with(|| Sha256::new(&SHA256));
        let bytes = match value {
            Value::String(text) => std::borrow::Cow::Borrowed(text.as_bytes()),
            other => std::borrow::Cow::Owned(other.to_string().into_bytes()),
        };
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }

    fn visit(&mut self, value: &Value) {
        match value {
            Value::Object(fields) => {
                let kind = fields.get("type").and_then(Value::as_str);
                let detail = fields
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let image_url_obj = kind == Some("image_url")
                    && fields
                        .get("image_url")
                        .and_then(|v| v.get("url"))
                        .and_then(Value::as_str)
                        .is_some();
                let input_image_obj = kind == Some("input_image")
                    && fields.get("image_url").and_then(Value::as_str).is_some();
                let encrypted_reasoning =
                    kind == Some("reasoning") && fields.contains_key("encrypted_content");
                let encrypted_compaction =
                    kind == Some("compaction") && fields.contains_key("encrypted_content");

                self.push(b"{");
                for (index, (key, val)) in fields.iter().enumerate() {
                    if index > 0 {
                        self.push(b",");
                    }
                    self.push_json_str(key);
                    self.push(b":");
                    if encrypted_reasoning && key == "encrypted_content" {
                        self.push(b"\"\"");
                    } else if encrypted_compaction && key == "encrypted_content" {
                        self.record_opaque(val);
                        self.push(b"\"\"");
                    } else if input_image_obj && key == "image_url" {
                        if let Some(url) = val.as_str() {
                            self.record_image("input_image", detail, url);
                        }
                        self.push(b"\"\"");
                    } else if image_url_obj && key == "image_url" {
                        self.push(b"{");
                        if let Some(inner) = val.as_object() {
                            for (inner_index, (inner_key, inner_val)) in inner.iter().enumerate() {
                                if inner_index > 0 {
                                    self.push(b",");
                                }
                                self.push_json_str(inner_key);
                                self.push(b":");
                                if inner_key == "url" {
                                    if let Some(url) = inner_val.as_str() {
                                        self.record_image("image_url", detail, url);
                                    }
                                    self.push(b"\"\"");
                                } else {
                                    self.visit(inner_val);
                                }
                            }
                        }
                        self.push(b"}");
                    } else {
                        self.visit(val);
                    }
                }
                self.push(b"}");
            }
            Value::Array(items) => {
                self.push(b"[");
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        self.push(b",");
                    }
                    self.visit(item);
                }
                self.push(b"]");
            }
            Value::String(text) => self.push_json_str(text),
            Value::Number(num) => {
                let _ = write!(&mut *self, "{num}");
            }
            Value::Bool(true) => self.push(b"true"),
            Value::Bool(false) => self.push(b"false"),
            Value::Null => self.push(b"null"),
        }
    }

    fn finish(self) -> RequestCost {
        let image_identity = self.image_hasher.map(|h| {
            let digest = h.finish();
            let mut out = [0u8; 32];
            out.copy_from_slice(digest.as_ref());
            out
        });
        let opaque_identity = self.opaque_hasher.map(|h| {
            let digest = h.finish();
            let mut out = [0u8; 32];
            out.copy_from_slice(digest.as_ref());
            out
        });
        RequestCost {
            serialized_bytes: self.bytes,
            text_tokens: self.bytes.div_ceil(4),
            image_identity,
            opaque_identity,
        }
    }
}

pub(super) fn measure_value(value: &Value) -> RequestCost {
    let mut measurer = Measurer::default();
    measurer.visit(value);
    measurer.finish()
}

pub(super) fn measure_items(items: &[Value]) -> RequestCost {
    let mut measurer = Measurer::default();
    measurer.push(b"[");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            measurer.push(b",");
        }
        measurer.visit(item);
    }
    measurer.push(b"]");
    measurer.finish()
}

pub(super) fn measure_added_items(items: &[Value]) -> RequestCost {
    let mut measurer = Measurer::default();
    for item in items {
        measurer.visit(item);
        measurer.push(b",");
    }
    measurer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn added_items_match_exact_serialized_byte_delta() {
        let base = json!({
            "messages": [{"role": "user", "content": "hi"}]
        });
        let added = vec![
            json!({"role": "assistant", "content": "hello"}),
            json!({"role": "user", "content": "next"}),
        ];
        let mut full = base.clone();
        full["messages"]
            .as_array_mut()
            .unwrap()
            .extend(added.clone());
        assert_eq!(
            measure_value(&base).serialized_bytes + measure_added_items(&added).serialized_bytes,
            measure_value(&full).serialized_bytes
        );
    }

    #[test]
    fn calibration_plausibility_rejects_extreme_text_ratios() {
        let too_dense = Calibration {
            scope_hash: 1,
            serialized_bytes: 20_000,
            text_tokens: 5_000,
            image_identity: None,
            opaque_identity: None,
            exact_input_tokens: 15_000,
        };
        assert!(!too_dense.plausible());
        let too_sparse = Calibration {
            scope_hash: 1,
            serialized_bytes: 20_000,
            text_tokens: 5_000,
            image_identity: None,
            opaque_identity: None,
            exact_input_tokens: 1_000,
        };
        assert!(!too_sparse.plausible());
        let ok_text = Calibration {
            scope_hash: 1,
            serialized_bytes: 20_000,
            text_tokens: 5_000,
            image_identity: None,
            opaque_identity: None,
            exact_input_tokens: 5_000,
        };
        assert!(ok_text.plausible());
        let with_image = Calibration {
            scope_hash: 1,
            serialized_bytes: 1_000,
            text_tokens: 250,
            image_identity: Some([1u8; 32]),
            opaque_identity: None,
            exact_input_tokens: 15_000,
        };
        assert!(with_image.plausible());
        let with_opaque = Calibration {
            scope_hash: 1,
            serialized_bytes: 1_000,
            text_tokens: 250,
            image_identity: None,
            opaque_identity: Some([2u8; 32]),
            exact_input_tokens: 15_000,
        };
        assert!(with_opaque.plausible());
    }

    #[test]
    fn images_and_opaque_blocks_exclude_payloads_and_use_delta_calibration() {
        let small_chat_img = json!({
            "type": "image_url",
            "image_url": {"url": "data:image/png;base64,AA=="}
        });
        let large_chat_img = json!({
            "type": "image_url",
            "image_url": {"url": format!("data:image/png;base64,{}", "A".repeat(40_000))}
        });
        let c_small = measure_value(&small_chat_img);
        let c_large = measure_value(&large_chat_img);
        assert_eq!(c_small.serialized_bytes, c_large.serialized_bytes);
        assert_eq!(c_small.text_tokens, c_large.text_tokens);
        assert!(c_small.image_identity.is_some());
        assert_ne!(c_small.image_identity, c_large.image_identity);

        let input_img_a = json!({"type": "input_image", "image_url": "data:image/png;base64,AA=="});
        let input_img_b = json!({"type": "input_image", "image_url": "data:image/png;base64,BBBB"});
        assert_eq!(
            measure_value(&input_img_a).serialized_bytes,
            measure_value(&input_img_b).serialized_bytes
        );
        assert_ne!(
            measure_value(&input_img_a).image_identity,
            measure_value(&input_img_b).image_identity
        );

        let rs_small = json!({"type": "reasoning", "encrypted_content": "abc"});
        let rs_large = json!({"type": "reasoning", "encrypted_content": "X".repeat(40_000)});
        assert_eq!(measure_value(&rs_small), measure_value(&rs_large));
        assert_eq!(measure_value(&rs_small).opaque_identity, None);

        let ckpt_small = json!({"type": "compaction", "encrypted_content": "abc"});
        let ckpt_large = json!({"type": "compaction", "encrypted_content": "Z".repeat(40_000)});
        let ck_s = measure_value(&ckpt_small);
        let ck_l = measure_value(&ckpt_large);
        assert_eq!(ck_s.serialized_bytes, ck_l.serialized_bytes);
        assert_eq!(ck_s.text_tokens, ck_l.text_tokens);
        assert!(ck_s.opaque_identity.is_some());
        assert_ne!(ck_s.opaque_identity, ck_l.opaque_identity);

        let scope = 7u64;
        let cal = Calibration {
            scope_hash: scope,
            serialized_bytes: ck_l.serialized_bytes,
            text_tokens: ck_l.text_tokens,
            image_identity: None,
            opaque_identity: ck_l.opaque_identity,
            exact_input_tokens: 18_500,
        };
        let next = RequestCost {
            serialized_bytes: ck_l.serialized_bytes + 400,
            text_tokens: ck_l.text_tokens + 100,
            image_identity: None,
            opaque_identity: ck_l.opaque_identity,
        };
        assert!(cal.applies(scope, next));
        assert_eq!(tokens_for(next, Some(cal), scope), 18_600);
        assert!(!cal.applies(scope, ck_s));
    }

    #[test]
    fn text_calibration_scales_proportionally_without_fixed_ratio_clamps() {
        let scope = 42u64;
        let base = RequestCost {
            serialized_bytes: 1_000,
            text_tokens: 250,
            image_identity: None,
            opaque_identity: None,
        };
        let cal = Calibration {
            scope_hash: scope,
            serialized_bytes: base.serialized_bytes,
            text_tokens: base.text_tokens,
            image_identity: None,
            opaque_identity: None,
            exact_input_tokens: 500,
        };
        let double = RequestCost {
            serialized_bytes: 2_000,
            text_tokens: 500,
            image_identity: None,
            opaque_identity: None,
        };
        assert_eq!(tokens_for(double, Some(cal), scope), 1_000);
        assert_eq!(cal.estimate_delta(base), 500);
        assert_eq!(tokens_for(double, Some(cal), 99), 500);
    }
}
