//! Deterministic provider-safe tool aliases.

use ring::digest;
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Builds a deterministic hashed provider alias for a server tool.
///
/// The alias is `mcp__<server>__<first 24 lowercase hex digits of
/// SHA-256(original UTF-8 tool name)>`. Server names are at most 32 bytes, so
/// the alias never exceeds 64 ASCII characters.
pub fn tool_alias(server: &str, original_name: &str) -> String {
    let digest = digest::digest(&digest::SHA256, original_name.as_bytes());
    let hash = hex_prefix(&digest, 12);
    format!("mcp__{server}__{hash}")
}

/// Builds a readable provider alias `mcp__<server>__<tool>` when unambiguous,
/// ASCII-safe, free of `__`, not shaped like a hashed fallback, and at most 64
/// bytes; otherwise appends a 16-hex-char SHA-256 suffix.
pub fn readable_alias(server: &str, tool: &str, ambiguous_server: bool) -> String {
    let header = format!("mcp__{server}__");
    if !ambiguous_server
        && !tool.is_empty()
        && tool.bytes().all(is_alias_char)
        && !tool.contains("__")
        && header.len() + tool.len() <= 64
        && !looks_hashed(tool)
    {
        return format!("{header}{tool}");
    }
    let material = format!("{}:{}{}", server.len(), server, tool);
    let digest = digest::digest(&digest::SHA256, material.as_bytes());
    let hex16 = hex_prefix(&digest, 8);
    let sanitized: String = tool
        .bytes()
        .map(|byte| {
            if is_alias_char(byte) {
                byte as char
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    let remaining = 64usize.saturating_sub(header.len());
    if remaining >= 18 && !trimmed.is_empty() {
        let prefix = &trimmed[..trimmed.len().min(remaining - 17)];
        let prefix = prefix.trim_end_matches('_');
        if !prefix.is_empty() {
            return format!("{header}{prefix}_{hex16}");
        }
    }
    if remaining >= 16 {
        format!("{header}{hex16}")
    } else {
        format!("{header}{}", &hex16[..remaining])
    }
}

/// Returns server names that overlap on a `server__` boundary and could
/// therefore produce ambiguous `mcp__<server>__<tool>` aliases.
pub fn servers_overlap(names: &[&str]) -> BTreeSet<String> {
    let mut ambiguous = BTreeSet::new();
    for (i, &a) in names.iter().enumerate() {
        for (j, &b) in names.iter().enumerate() {
            if i != j
                && a.len() > b.len() + 2
                && a.starts_with(b)
                && a.as_bytes()[b.len()..b.len() + 2] == *b"__"
            {
                ambiguous.insert(a.to_owned());
                ambiguous.insert(b.to_owned());
            }
        }
    }
    ambiguous
}

/// True when `alias` is a well-formed, bounded server alias (readable or
/// hashed): `mcp__<server>__<tool>`, at most 64 ASCII `[A-Za-z0-9_-]` chars,
/// with a valid server name and non-empty tool segment.
pub fn is_valid_alias(alias: &str) -> bool {
    if alias.len() > 64 || !alias.bytes().all(is_alias_char) {
        return false;
    }
    let Some(rest) = alias.strip_prefix("mcp__") else {
        return false;
    };
    for (idx, _) in rest.match_indices("__") {
        let server = &rest[..idx];
        let tool = &rest[idx + 2..];
        if valid_server_name(server) && !tool.is_empty() {
            return true;
        }
    }
    false
}

fn hex_prefix(digest: &digest::Digest, byte_len: usize) -> String {
    let mut out = String::with_capacity(byte_len * 2);
    for byte in &digest.as_ref()[..byte_len] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn is_alias_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn looks_hashed(tool: &str) -> bool {
    let bytes = tool.as_bytes();
    bytes.len() >= 17
        && bytes[bytes.len() - 17] == b'_'
        && bytes[bytes.len() - 16..].iter().copied().all(is_lower_hex)
}

fn valid_server_name(server: &str) -> bool {
    let mut bytes = server.bytes();
    match bytes.next() {
        Some(byte) if byte.is_ascii_lowercase() => {}
        _ => return false,
    }
    server.len() <= 32
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_is_deterministic_and_bounded() {
        let alias = tool_alias("docs", "search");
        assert_eq!(alias, tool_alias("docs", "search"));
        assert_ne!(alias, tool_alias("docs", "fetch"));
        assert_ne!(alias, tool_alias("other", "search"));
        assert!(alias.starts_with("mcp__docs__"));
        assert_eq!(alias.len(), "mcp__".len() + "docs".len() + "__".len() + 24);
        assert_eq!(alias.len(), 35);
        assert!(is_valid_alias(&alias));
    }

    #[test]
    fn alias_uses_sha256_prefix() {
        // SHA-256("search") first 24 hex digits.
        let alias = tool_alias("docs", "search");
        assert_eq!(&alias["mcp__docs__".len()..], "2419329067823cab5b4e5ac5");
    }

    #[test]
    fn max_server_name_stays_within_limit() {
        let server = "a".repeat(32);
        let alias = tool_alias(&server, "tool");
        assert_eq!(alias.len(), 63);
        assert!(is_valid_alias(&alias));
    }

    #[test]
    fn unicode_names_hash_as_utf8() {
        let alias = tool_alias("srv", "поиск");
        assert_eq!(&alias["mcp__srv__".len()..], "d89cae10e8876e2e7ce9a72f");
    }

    #[test]
    fn readable_alias_uses_plain_or_hashed_fallback() {
        assert_eq!(
            readable_alias("fff", "find_files", false),
            "mcp__fff__find_files"
        );
        assert!(is_valid_alias("mcp__fff__find_files"));
        assert_eq!(
            readable_alias("docs", "getItem-v2", false),
            "mcp__docs__getItem-v2"
        );
        assert!(is_valid_alias("mcp__docs__getItem-v2"));

        // Special chars, double underscores, hash-like suffix, ambiguity, and length overflow hash.
        let special = readable_alias("docs", "get/item", false);
        assert!(special.starts_with("mcp__docs__get_item_") && special.len() <= 64);
        assert!(is_valid_alias(&special));

        let dunder = readable_alias("docs", "a__b", false);
        assert_ne!(dunder, "mcp__docs__a__b");
        assert!(is_valid_alias(&dunder));

        let hash_shaped = readable_alias("docs", "tool_0123456789abcdef", false);
        assert_ne!(hash_shaped, "mcp__docs__tool_0123456789abcdef");
        assert!(is_valid_alias(&hash_shaped));

        let ambig = readable_alias("a", "b_c", true);
        assert_ne!(ambig, "mcp__a__b_c");
        assert!(is_valid_alias(&ambig));

        let long_tool = "x".repeat(80);
        let bounded = readable_alias(&"s".repeat(32), &long_tool, false);
        assert!(bounded.len() <= 64, "len={}", bounded.len());
        assert!(is_valid_alias(&bounded));

        let unicode = readable_alias("srv", "поиск", false);
        assert!(unicode.len() <= 64);
        assert!(is_valid_alias(&unicode));
    }

    #[test]
    fn servers_overlap_detects_dunder_prefixes() {
        let overlap = servers_overlap(&["a", "a__b", "other"]);
        assert!(overlap.contains("a"));
        assert!(overlap.contains("a__b"));
        assert!(!overlap.contains("other"));
        assert!(servers_overlap(&["a", "a_b", "ab"]).is_empty());
    }

    #[test]
    fn rejects_malformed_aliases() {
        let good = tool_alias("docs", "search");
        assert!(is_valid_alias(&good));
        assert!(!is_valid_alias(""));
        assert!(!is_valid_alias("mcp__docs__"));
        assert!(!is_valid_alias("mcp__Docs__2419329067823cab5b4e5ac5"));
        assert!(!is_valid_alias("mcp__1docs__2419329067823cab5b4e5ac5"));
        assert!(!is_valid_alias("mcp__docs__bad tool"));
        assert!(!is_valid_alias("mcp__docs__bad.tool"));
        let long = format!("mcp__{}__2419329067823cab5b4e5ac5", "a".repeat(33));
        assert!(!is_valid_alias(&long));
        let long_tool = format!("mcp__docs__{}", "a".repeat(60));
        assert!(!is_valid_alias(&long_tool));
        assert!(!is_valid_alias("search"));
    }
}
