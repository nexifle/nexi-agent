//! Deterministic provider-safe tool aliases.

use ring::digest;

/// Builds the deterministic provider alias for a server tool.
///
/// The alias is `mcp__<server>__<first 24 lowercase hex digits of
/// SHA-256(original UTF-8 tool name)>`. Server names are at most 32 bytes, so
/// the alias never exceeds 64 ASCII characters. The original tool name is not
/// embedded or recoverable from the alias.
pub fn tool_alias(server: &str, original_name: &str) -> String {
    let digest = digest::digest(&digest::SHA256, original_name.as_bytes());
    let bytes = digest.as_ref();
    let mut hash = String::with_capacity(24);
    for byte in &bytes[..12] {
        use std::fmt::Write as _;
        let _ = write!(hash, "{byte:02x}");
    }
    format!("mcp__{server}__{hash}")
}

/// True when `alias` is a well-formed, bounded server alias.
///
/// Requires `mcp__<server>__<first 24 lowercase hex digits of the SHA-256>`
/// with a valid server name and at most 64 ASCII characters. Anything else is
/// rejected so a guessed or malformed alias can never be routed.
pub fn is_valid_alias(alias: &str) -> bool {
    if alias.len() > 64 {
        return false;
    }
    let Some(rest) = alias.strip_prefix("mcp__") else {
        return false;
    };
    if rest.len() < 27 {
        return false;
    }
    let (server, suffix) = rest.split_at(rest.len() - 26);
    let Some(hash) = suffix.strip_prefix("__") else {
        return false;
    };
    valid_server_name(server)
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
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
    fn rejects_malformed_aliases() {
        let good = tool_alias("docs", "search");
        assert!(is_valid_alias(&good));
        assert!(!is_valid_alias(""));
        assert!(!is_valid_alias("mcp__docs__"));
        assert!(!is_valid_alias("mcp__Docs__2419329067823cab5b4e5ac5"));
        assert!(!is_valid_alias("mcp__1docs__2419329067823cab5b4e5ac5"));
        assert!(!is_valid_alias("mcp__docs__2419329067823cab5b4e5acZ"));
        let long = format!("mcp__{}__2419329067823cab5b4e5ac5", "a".repeat(33));
        assert!(!is_valid_alias(&long));
        assert!(!is_valid_alias("search"));
        assert!(!is_valid_alias(&format!("{good}extra")));
    }
}
