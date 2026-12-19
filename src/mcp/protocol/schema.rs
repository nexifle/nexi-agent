//! Bounded JSON Schema subset validation, argument checking and
//! `x-mcp-header` mirroring.
//!
//! Nexi supports a conservative JSON Schema 2020-12 subset. A tool whose
//! schema uses unsupported or provider-incompatible constructs is excluded
//! with a safe reason instead of being advertised with weaker constraints.
//! Supported constructs cover types, `properties`, `required`,
//! `additionalProperties`, `items`, `enum`, `const`, numeric and length
//! bounds, `uniqueItems`, property-count bounds and `x-mcp-header` annotations
//! on statically reachable properties.

use super::jsonrpc::check_json_depth;
use super::scrub::sanitize_line;
use super::{MAX_ARGUMENTS_BYTES, MAX_JSON_DEPTH};
use base64::Engine as _;
use serde_json::Value;
use std::collections::BTreeSet;

/// Maximum schema nesting depth.
pub(crate) const MAX_SCHEMA_DEPTH: usize = 32;
/// Maximum `x-mcp-header` name length.
const MAX_HEADER_NAME: usize = 64;
/// Maximum number of allowed values in an `enum`.
const MAX_ENUM_ITEMS: usize = 256;
/// Largest integer that round-trips through JavaScript numbers.
const JS_SAFE_INT_MAX: i64 = 9_007_199_254_740_991;

const ALLOWED_KEYWORDS: &[&str] = &[
    "$schema",
    "$comment",
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "format",
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "const",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "x-mcp-header",
];

const UNSUPPORTED_KEYWORDS: &[&str] = &[
    "$ref",
    "$defs",
    "$id",
    "$anchor",
    "$dynamicRef",
    "$dynamicAnchor",
    "$vocabulary",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "if",
    "then",
    "else",
    "dependentRequired",
    "dependentSchemas",
    "patternProperties",
    "pattern",
    "propertyNames",
    "contains",
    "minContains",
    "maxContains",
    "prefixItems",
    "unevaluatedProperties",
    "unevaluatedItems",
    "additionalItems",
    "multipleOf",
];

/// Primitive JSON kinds that may be mirrored into HTTP headers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HeaderKind {
    /// String parameter.
    String,
    /// Integer parameter within the JavaScript safe range.
    Integer,
    /// Boolean parameter.
    Boolean,
}

/// One validated `x-mcp-header` annotation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HeaderSpec {
    /// Full HTTP header name (`Mcp-Param-<name>`).
    pub header: String,
    /// Exact property path from the schema root.
    pub path: Vec<String>,
    /// Value conversion rule.
    pub kind: HeaderKind,
}

fn safe_keyword(keyword: &str) -> String {
    let cleaned = sanitize_line(keyword, 32);
    if cleaned.is_empty() {
        "unknown".into()
    } else {
        cleaned
    }
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// True when `name` is a safe `Mcp-Param-<name>` suffix.
pub(crate) fn is_valid_parameter_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_HEADER_NAME && name.bytes().all(is_tchar)
}

/// True when `header` is a complete, safe `Mcp-Param-<name>` header name.
pub(crate) fn is_valid_parameter_header(header: &str) -> bool {
    header
        .strip_prefix("Mcp-Param-")
        .is_some_and(is_valid_parameter_name)
}

/// Encodes a header value using the MCP Base64 sentinel when the value cannot
/// be represented safely as a plain ASCII header value.
pub fn encode_mcp_header_value(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let plain = value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        && !value.starts_with(' ')
        && !value.ends_with(' ')
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        return value.to_string();
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(value.as_bytes());
    format!("=?base64?{encoded}?=")
}

/// Validates an `inputSchema` and returns its `x-mcp-header` annotations.
pub(crate) fn validate_input_schema(schema: &Value) -> Result<Vec<HeaderSpec>, String> {
    let headers = validate_schema(schema, true, true)?;
    Ok(headers)
}

/// Validates an `outputSchema` (which may have an array root).
pub(crate) fn validate_output_schema(schema: &Value) -> Result<(), String> {
    validate_schema(schema, false, false).map(|_| ())
}

fn validate_schema(
    schema: &Value,
    allow_headers: bool,
    require_object_root: bool,
) -> Result<Vec<HeaderSpec>, String> {
    let map = schema
        .as_object()
        .ok_or_else(|| "schema must be a JSON object".to_string())?;
    let mut headers = Vec::new();
    let mut header_names: BTreeSet<String> = BTreeSet::new();
    let mut path = Vec::new();
    validate_node(
        map,
        1,
        &mut path,
        true,
        true,
        allow_headers,
        require_object_root,
        &mut header_names,
        &mut headers,
    )?;
    Ok(headers)
}

struct SchemaType<'a> {
    primary: &'a str,
    nullable: bool,
}

fn is_non_null_type(name: &str) -> bool {
    matches!(
        name,
        "object" | "array" | "string" | "integer" | "number" | "boolean"
    )
}

fn parse_schema_type(map: &serde_json::Map<String, Value>) -> Result<SchemaType<'_>, String> {
    match map.get("type") {
        Some(Value::String(name)) => {
            if is_non_null_type(name) {
                Ok(SchemaType {
                    primary: name.as_str(),
                    nullable: false,
                })
            } else if name == "null" {
                Ok(SchemaType {
                    primary: "null",
                    nullable: true,
                })
            } else {
                Err("schema uses an unsupported type".into())
            }
        }
        Some(Value::Array(items)) => {
            let [first, second] = items.as_slice() else {
                return Err("schema type array must contain one type and \"null\"".into());
            };
            let (Some(a), Some(b)) = (first.as_str(), second.as_str()) else {
                return Err("schema type array entries must be strings".into());
            };
            let primary = match (a, b) {
                ("null", other) | (other, "null") if is_non_null_type(other) => other,
                (x, y)
                    if (is_non_null_type(x) || x == "null")
                        && (is_non_null_type(y) || y == "null") =>
                {
                    return Err("schema type array must contain one type and \"null\"".into());
                }
                _ => return Err("schema uses an unsupported type".into()),
            };
            Ok(SchemaType {
                primary,
                nullable: true,
            })
        }
        Some(_) => Err("schema type must be a single string or nullable type pair".into()),
        None => Err("schema is missing type".into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_node(
    map: &serde_json::Map<String, Value>,
    depth: usize,
    path: &mut Vec<String>,
    properties_only: bool,
    is_root: bool,
    allow_headers: bool,
    require_object_root: bool,
    header_names: &mut BTreeSet<String>,
    headers: &mut Vec<HeaderSpec>,
) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "schema nesting depth exceeds the limit of {MAX_SCHEMA_DEPTH}"
        ));
    }
    for keyword in map.keys() {
        if ALLOWED_KEYWORDS.contains(&keyword.as_str()) {
            continue;
        }
        if UNSUPPORTED_KEYWORDS.contains(&keyword.as_str()) {
            return Err(format!(
                "schema uses unsupported keyword `{}`",
                safe_keyword(keyword)
            ));
        }
        return Err(format!(
            "schema uses unknown keyword `{}`",
            safe_keyword(keyword)
        ));
    }

    if let Some(value) = map.get("$schema") {
        let declared = value
            .as_str()
            .ok_or_else(|| "$schema must be a string".to_string())?;
        let trimmed = declared.strip_suffix('#').unwrap_or(declared);
        if trimmed != "https://json-schema.org/draft/2020-12/schema" {
            return Err("schema declares an unsupported $schema dialect".into());
        }
    }

    let schema_type = parse_schema_type(map)?;
    let type_name = schema_type.primary;
    if is_root && require_object_root && (type_name != "object" || schema_type.nullable) {
        return Err("inputSchema must be an object schema".into());
    }

    if let Some(title) = map.get("title")
        && !title.is_string()
    {
        return Err("title must be a string".into());
    }
    if let Some(description) = map.get("description")
        && !description.is_string()
    {
        return Err("description must be a string".into());
    }
    if let Some(comment) = map.get("$comment")
        && !comment.is_string()
    {
        return Err("$comment must be a string".into());
    }
    if let Some(format) = map.get("format")
        && !format.is_string()
    {
        return Err("format must be a string".into());
    }
    for flag in ["deprecated", "readOnly", "writeOnly"] {
        if let Some(value) = map.get(flag)
            && !value.is_boolean()
        {
            return Err(format!("{flag} must be a boolean"));
        }
    }

    if let Some(enum_values) = map.get("enum") {
        let values = enum_values
            .as_array()
            .ok_or_else(|| "enum must be an array".to_string())?;
        if values.is_empty() {
            return Err("enum must not be empty".into());
        }
        if values.len() > MAX_ENUM_ITEMS {
            return Err(format!("enum exceeds the limit of {MAX_ENUM_ITEMS} values"));
        }
    }

    if let Some(props) = map.get("properties") {
        let props = props
            .as_object()
            .ok_or_else(|| "properties must be an object".to_string())?;
        for (name, child) in props {
            let child_map = child
                .as_object()
                .ok_or_else(|| "property schema must be an object".to_string())?;
            path.push(name.clone());
            validate_node(
                child_map,
                depth + 1,
                path,
                properties_only,
                false,
                allow_headers,
                false,
                header_names,
                headers,
            )?;
            path.pop();
        }
    }

    if let Some(required) = map.get("required") {
        let items = required
            .as_array()
            .ok_or_else(|| "required must be an array".to_string())?;
        let props = map.get("properties").and_then(Value::as_object);
        let mut seen = BTreeSet::new();
        for item in items {
            let name = item
                .as_str()
                .ok_or_else(|| "required entries must be strings".to_string())?;
            if !seen.insert(name.to_string()) {
                return Err("required contains a duplicate property".into());
            }
            if !props.is_some_and(|props| props.contains_key(name)) {
                return Err("required property is not declared in properties".into());
            }
        }
    }

    if let Some(additional) = map.get("additionalProperties") {
        match additional {
            Value::Bool(_) => {}
            Value::Object(child) => {
                validate_node(
                    child,
                    depth + 1,
                    path,
                    false,
                    false,
                    allow_headers,
                    false,
                    header_names,
                    headers,
                )?;
            }
            _ => return Err("additionalProperties must be a boolean or schema".into()),
        }
    }

    if let Some(items) = map.get("items") {
        let child = items
            .as_object()
            .ok_or_else(|| "items must be a schema object".to_string())?;
        validate_node(
            child,
            depth + 1,
            path,
            false,
            false,
            allow_headers,
            false,
            header_names,
            headers,
        )?;
    }

    let numeric = matches!(type_name, "integer" | "number");
    for keyword in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        if let Some(value) = map.get(keyword) {
            if !value.is_number() {
                return Err(format!("{keyword} must be a number"));
            }
            if !numeric {
                return Err(format!("{keyword} requires a numeric type"));
            }
        }
    }
    let check_bound = |keyword: &str, allowed_on: &[&str]| -> Result<(), String> {
        if let Some(value) = map.get(keyword) {
            if !allowed_on.contains(&type_name) {
                return Err(format!("{keyword} requires a matching type"));
            }
            if value.as_u64().is_none() {
                return Err(format!("{keyword} must be a non-negative integer"));
            }
        }
        Ok(())
    };
    check_bound("minLength", &["string"])?;
    check_bound("maxLength", &["string"])?;
    check_bound("minItems", &["array"])?;
    check_bound("maxItems", &["array"])?;
    check_bound("minProperties", &["object"])?;
    check_bound("maxProperties", &["object"])?;
    if let Some(unique) = map.get("uniqueItems") {
        if !unique.is_boolean() {
            return Err("uniqueItems must be a boolean".into());
        }
        if type_name != "array" {
            return Err("uniqueItems requires an array type".into());
        }
    }

    if map.contains_key("x-mcp-header") {
        if !allow_headers {
            return Err("x-mcp-header is not allowed in this schema".into());
        }
        if !properties_only || is_root || path.is_empty() {
            return Err("x-mcp-header must annotate a statically reachable property".into());
        }
        let name = map
            .get("x-mcp-header")
            .and_then(Value::as_str)
            .ok_or_else(|| "x-mcp-header must be a string".to_string())?;
        if !is_valid_parameter_name(name) {
            return Err("x-mcp-header value is not a valid header field name".into());
        }
        let kind = match type_name {
            "string" => HeaderKind::String,
            "integer" => HeaderKind::Integer,
            "boolean" => HeaderKind::Boolean,
            _ => {
                return Err("x-mcp-header requires a string, integer or boolean property".into());
            }
        };
        if !header_names.insert(name.to_ascii_lowercase()) {
            return Err("x-mcp-header values must be case-insensitively unique".into());
        }
        headers.push(HeaderSpec {
            header: format!("Mcp-Param-{name}"),
            path: path.clone(),
            kind,
        });
    }

    Ok(())
}

/// Validates a tool's `inputSchema` and arguments, returning header specs.
pub(crate) fn validate_arguments_with_headers(
    schema: &Value,
    arguments: &Value,
) -> Result<Vec<HeaderSpec>, String> {
    let headers = validate_input_schema(schema)?;
    validate_arguments_against(schema, arguments)?;
    Ok(headers)
}

/// Validates arguments against an original tool `inputSchema`.
///
/// Enforces an object root, JSON depth, the argument byte budget and the
/// supported schema subset. Used before an approval is shown and again at
/// dispatch.
pub fn validate_arguments(schema: &Value, arguments: &Value) -> Result<(), String> {
    validate_input_schema(schema)?;
    validate_arguments_against(schema, arguments)
}

fn validate_arguments_against(schema: &Value, arguments: &Value) -> Result<(), String> {
    if !arguments.is_object() {
        return Err("arguments must be a JSON object".into());
    }
    check_json_depth(arguments)
        .map_err(|_| format!("arguments exceed the nesting depth limit of {MAX_JSON_DEPTH}"))?;
    let size = serde_json::to_string(arguments)
        .map_err(|_| "arguments cannot be serialized".to_string())?
        .len();
    if size > MAX_ARGUMENTS_BYTES {
        return Err(format!(
            "arguments exceed the {MAX_ARGUMENTS_BYTES} byte limit"
        ));
    }
    validate_value(schema, arguments, 1)
}

fn safe_property_name(name: &str) -> String {
    let line = sanitize_line(name, 64);
    if line.is_empty() {
        "<invalid>".into()
    } else {
        line
    }
}

fn validate_value(schema: &Value, value: &Value, depth: usize) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "argument nesting depth exceeds the limit of {MAX_SCHEMA_DEPTH}"
        ));
    }
    let map = schema
        .as_object()
        .ok_or_else(|| "schema must be an object".to_string())?;
    let schema_type = parse_schema_type(map)?;
    let type_name = schema_type.primary;

    if let Some(enum_values) = map.get("enum").and_then(Value::as_array)
        && !enum_values.iter().any(|candidate| candidate == value)
    {
        return Err("value is not one of the allowed enum values".into());
    }
    if let Some(constant) = map.get("const")
        && constant != value
    {
        return Err("value does not match the required constant".into());
    }
    if value.is_null() && schema_type.nullable {
        return Ok(());
    }

    match type_name {
        "object" => {
            let object = value
                .as_object()
                .ok_or_else(|| "value must be an object".to_string())?;
            if let Some(min) = map.get("minProperties").and_then(Value::as_u64)
                && (object.len() as u64) < min
            {
                return Err(format!("object has fewer than {min} properties"));
            }
            if let Some(max) = map.get("maxProperties").and_then(Value::as_u64)
                && (object.len() as u64) > max
            {
                return Err(format!("object has more than {max} properties"));
            }
            if let Some(required) = map.get("required").and_then(Value::as_array) {
                for name in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(name) {
                        return Err(format!(
                            "missing required property `{}`",
                            safe_property_name(name)
                        ));
                    }
                }
            }
            let properties = map.get("properties").and_then(Value::as_object);
            let additional = map.get("additionalProperties");
            for (key, item) in object {
                if let Some(prop_schema) = properties.and_then(|props| props.get(key)) {
                    validate_value(prop_schema, item, depth + 1)?;
                    continue;
                }
                match additional {
                    Some(Value::Bool(false)) => {
                        return Err(format!("unexpected property `{}`", safe_property_name(key)));
                    }
                    Some(Value::Object(_)) => {
                        if let Some(schema) = additional {
                            validate_value(schema, item, depth + 1)?;
                        }
                    }
                    _ => {}
                }
            }
        }
        "array" => {
            let array = value
                .as_array()
                .ok_or_else(|| "value must be an array".to_string())?;
            if let Some(min) = map.get("minItems").and_then(Value::as_u64)
                && (array.len() as u64) < min
            {
                return Err(format!("array has fewer than {min} items"));
            }
            if let Some(max) = map.get("maxItems").and_then(Value::as_u64)
                && (array.len() as u64) > max
            {
                return Err(format!("array has more than {max} items"));
            }
            if map.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
                let mut seen = BTreeSet::new();
                for item in array {
                    let serialized = serde_json::to_string(item)
                        .map_err(|_| "array item cannot be serialized".to_string())?;
                    if !seen.insert(serialized) {
                        return Err("array items must be unique".into());
                    }
                }
            }
            if let Some(items) = map.get("items") {
                for item in array {
                    validate_value(items, item, depth + 1)?;
                }
            }
        }
        "string" => {
            let text = value
                .as_str()
                .ok_or_else(|| "value must be a string".to_string())?;
            let length = text.chars().count() as u64;
            if let Some(min) = map.get("minLength").and_then(Value::as_u64)
                && length < min
            {
                return Err(format!("string is shorter than {min} characters"));
            }
            if let Some(max) = map.get("maxLength").and_then(Value::as_u64)
                && length > max
            {
                return Err(format!("string is longer than {max} characters"));
            }
        }
        "integer" | "number" => {
            let is_integer = value.is_i64() || value.is_u64();
            if type_name == "integer" && !is_integer {
                return Err("value must be an integer".into());
            }
            if type_name == "number" && !value.is_number() {
                return Err("value must be a number".into());
            }
            let number = value
                .as_f64()
                .ok_or_else(|| "value must be a number".to_string())?;
            if let Some(min) = map.get("minimum").and_then(Value::as_f64)
                && number < min
            {
                return Err(format!("value is below the minimum of {min}"));
            }
            if let Some(max) = map.get("maximum").and_then(Value::as_f64)
                && number > max
            {
                return Err(format!("value is above the maximum of {max}"));
            }
            if let Some(min) = map.get("exclusiveMinimum").and_then(Value::as_f64)
                && number <= min
            {
                return Err(format!("value must be greater than {min}"));
            }
            if let Some(max) = map.get("exclusiveMaximum").and_then(Value::as_f64)
                && number >= max
            {
                return Err(format!("value must be less than {max}"));
            }
        }
        "boolean" => {
            if !value.is_boolean() {
                return Err("value must be a boolean".into());
            }
        }
        "null" => {
            if !value.is_null() {
                return Err("value must be null".into());
            }
        }
        _ => return Err("schema uses an unsupported type".into()),
    }
    Ok(())
}

/// Extracts and encodes `Mcp-Param-*` header values from validated arguments.
///
/// Missing or null values omit the header. Integer values outside the
/// JavaScript safe range are rejected.
pub(crate) fn header_values(
    specs: &[HeaderSpec],
    arguments: &Value,
) -> Result<Vec<(String, String)>, String> {
    let mut output = Vec::with_capacity(specs.len());
    for spec in specs {
        let mut current = Some(arguments);
        for segment in &spec.path {
            current = current.and_then(|value| value.get(segment.as_str()));
        }
        let Some(value) = current else { continue };
        if value.is_null() {
            continue;
        }
        let text = match spec.kind {
            HeaderKind::String => value
                .as_str()
                .ok_or_else(|| "header parameter must be a string".to_string())?
                .to_string(),
            HeaderKind::Integer => {
                let number = value
                    .as_i64()
                    .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
                    .ok_or_else(|| "header parameter must be an integer".to_string())?;
                if !(-JS_SAFE_INT_MAX..=JS_SAFE_INT_MAX).contains(&number) {
                    return Err(
                        "integer header parameter is outside the JavaScript safe range".into(),
                    );
                }
                number.to_string()
            }
            HeaderKind::Boolean => match value.as_bool() {
                Some(true) => "true".to_string(),
                Some(false) => "false".to_string(),
                None => return Err("header parameter must be a boolean".into()),
            },
        };
        output.push((spec.header.clone(), encode_mcp_header_value(&text)));
    }
    Ok(output)
}

/// Validates a structured result value against a previously validated schema.
pub(crate) fn validate_output_value(schema: &Value, value: &Value) -> Result<(), String> {
    check_json_depth(value)
        .map_err(|_| format!("value exceeds the nesting depth limit of {MAX_JSON_DEPTH}"))?;
    validate_value(schema, value, 1)
}
