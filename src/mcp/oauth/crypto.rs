//! Randomness, hashing, base64url and token-text primitives for OAuth.
//!
//! Uses only crates Nexi already depends on: `ring` for the system CSPRNG and
//! SHA-256, `base64` for unpadded base64url. Nothing here logs or returns
//! secret material in errors.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};

/// PKCE verifier length in random bytes (43 base64url characters).
const VERIFIER_BYTES: usize = 32;
/// `state` length in random bytes (43 base64url characters).
const STATE_BYTES: usize = 32;

/// Upper bound for an access token.
pub(crate) const MAX_ACCESS_TOKEN_BYTES: usize = 8192;
/// Upper bound for a refresh token.
pub(crate) const MAX_REFRESH_TOKEN_BYTES: usize = 16 * 1024;
/// Upper bound for a client identifier.
pub(crate) const MAX_CLIENT_ID_BYTES: usize = 512;

/// Fill `len` bytes from the system CSPRNG.
pub(crate) fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
    let mut buffer = vec![0u8; len];
    SystemRandom::new()
        .fill(&mut buffer)
        .map_err(|_| "secure random source unavailable".to_string())?;
    Ok(buffer)
}

/// Unpadded base64url encoding.
pub(crate) fn base64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// SHA-256 digest.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = digest::digest(&digest::SHA256, data);
    let mut output = [0u8; 32];
    output.copy_from_slice(digest.as_ref());
    output
}

/// PKCE code verifier (RFC 7636): 32 random bytes, base64url without padding.
pub(crate) fn pkce_verifier() -> Result<String, String> {
    Ok(base64url(&random_bytes(VERIFIER_BYTES)?))
}

/// PKCE S256 code challenge for a verifier.
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    base64url(&sha256(verifier.as_bytes()))
}

/// Opaque `state` value: 32 random bytes, base64url without padding.
pub(crate) fn state_value() -> Result<String, String> {
    Ok(base64url(&random_bytes(STATE_BYTES)?))
}

/// Constant-time equality for short identifiers such as `state`.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// True when `value` can be sent as an HTTP header value or opaque OAuth token
/// without quoting or control characters.
pub(crate) fn header_safe(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// True when `value` is usable as an access token.
pub(crate) fn usable_access_token(value: &str) -> bool {
    header_safe(value, MAX_ACCESS_TOKEN_BYTES)
}

/// True when `value` is usable as a refresh token.
pub(crate) fn usable_refresh_token(value: &str) -> bool {
    header_safe(value, MAX_REFRESH_TOKEN_BYTES)
}

/// True when `value` is usable as a client identifier.
pub(crate) fn usable_client_id(value: &str) -> bool {
    header_safe(value, MAX_CLIENT_ID_BYTES)
}

/// Sanitize a server-supplied OAuth `error` code for display. Anything outside
/// a small identifier alphabet, or too long, becomes `unknown_error`.
pub(crate) fn error_code(value: &str) -> String {
    if !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        value.to_owned()
    } else {
        "unknown_error".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_verifier_and_challenge_match_rfc7636_example() {
        // RFC 7636 appendix B reference vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_values_are_unique_and_url_safe() {
        let first = pkce_verifier().unwrap();
        let second = pkce_verifier().unwrap();
        assert_ne!(first, second);
        assert_eq!(first.len(), 43);
        assert!(
            first
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        let state = state_value().unwrap();
        assert_eq!(state.len(), 43);
    }

    #[test]
    fn constant_time_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn token_text_rules() {
        assert!(usable_access_token("abc-123"));
        assert!(!usable_access_token(""));
        assert!(!usable_access_token("a b"));
        assert!(!usable_access_token("a\r\nb"));
        assert!(!usable_access_token(
            &"a".repeat(MAX_ACCESS_TOKEN_BYTES + 1)
        ));
        assert!(usable_refresh_token(&"r".repeat(MAX_REFRESH_TOKEN_BYTES)));
        assert!(!usable_refresh_token(
            &"r".repeat(MAX_REFRESH_TOKEN_BYTES + 1)
        ));
        assert!(usable_client_id("client-1"));
        assert!(!usable_client_id("bad client"));
    }

    #[test]
    fn error_codes_are_sanitized() {
        assert_eq!(error_code("invalid_grant"), "invalid_grant");
        assert_eq!(error_code("access-denied.x"), "access-denied.x");
        assert_eq!(error_code(""), "unknown_error");
        assert_eq!(error_code("has space"), "unknown_error");
        assert_eq!(error_code("bad<script>"), "unknown_error");
        assert_eq!(error_code(&"a".repeat(65)), "unknown_error");
    }
}
