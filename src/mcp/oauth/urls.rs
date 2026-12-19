//! Validated absolute URLs for OAuth metadata endpoints.
//!
//! The MCP resource URL itself is validated by [`crate::mcp::store::Endpoint`]
//! (no userinfo, query or fragment). OAuth endpoint URLs come from server
//! metadata, so they get their own conservative check: absolute HTTPS, no
//! userinfo, no fragment, and plain HTTP only for explicit numeric loopback
//! (local mock servers in tests). Query strings are permitted because
//! registered endpoint URLs may legitimately carry one.

use crate::mcp::store::{Endpoint, Scheme};
use reqwest::Url;
use std::net::{IpAddr, Ipv6Addr};

/// Why an OAuth URL was rejected (static, never echoes the input).
fn url_problem(text: &str) -> Option<&'static str> {
    if text.is_empty() {
        return Some("URL is empty");
    }
    if text.len() > 2048 {
        return Some("URL is too long");
    }
    if !text.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Some("URL contains whitespace, control or non-ASCII characters");
    }
    if text.contains('\\') || text.contains('#') {
        return Some("URL must not contain backslash or fragment");
    }
    None
}

/// Validate an OAuth endpoint URL from configuration or metadata.
///
/// Returns a parsed `Url`; errors never include the input string.
pub(crate) fn endpoint_url(text: &str) -> Result<Url, String> {
    if let Some(problem) = url_problem(text) {
        return Err(problem.to_owned());
    }
    let parsed = Url::parse(text).map_err(|_| "URL is malformed".to_string())?;
    validate_parsed(&parsed)?;
    Ok(parsed)
}

/// Apply the transport policy to an already parsed URL.
pub(crate) fn validate_parsed(url: &Url) -> Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL must not contain userinfo".into());
    }
    if url.fragment().is_some() {
        return Err("URL must not contain a fragment".into());
    }
    let Some(host) = url.host_str() else {
        return Err("URL has no host".into());
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match url.scheme() {
        "https" => {
            if bare.is_empty() {
                return Err("URL has no host".into());
            }
            Ok(())
        }
        "http" => {
            // Plain HTTP is allowed only on explicit numeric loopback (for
            // local development and loopback testing); remote OAuth traffic
            // strictly requires HTTPS.
            let loopback = bare
                .parse::<IpAddr>()
                .map(|ip| match ip {
                    IpAddr::V4(v4) => v4.is_loopback(),
                    IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST,
                })
                .unwrap_or(false);
            if loopback {
                Ok(())
            } else {
                Err("plain HTTP is allowed only on explicit numeric loopback".into())
            }
        }
        _ => Err("URL must use https".into()),
    }
}

/// RFC 8707 / RFC 3986 normalized resource indicator for an MCP endpoint.
///
/// Lowercase scheme and host, no default port (`:443` / `:80` dropped), path
/// exactly as configured (a root `/` is omitted), no query or fragment. This
/// is the value sent as `resource` on the authorization request, the code
/// exchange and every refresh, and stored as `Session::resource`.
/// `store::Endpoint::url()` remains the separate store/display form.
pub(crate) fn resource_of(endpoint: &Endpoint) -> String {
    let (scheme, default_port) = match endpoint.scheme {
        Scheme::Https => ("https", 443),
        Scheme::Http => ("http", 80),
    };
    let host = if endpoint.host.contains(':') {
        format!("[{}]", endpoint.host)
    } else {
        endpoint.host.clone()
    };
    let authority = if endpoint.port == default_port {
        host
    } else {
        format!("{host}:{}", endpoint.port)
    };
    let path = if endpoint.path == "/" {
        ""
    } else {
        endpoint.path.as_str()
    };
    format!("{scheme}://{authority}{path}")
}

/// Normalized origin (`scheme://host[:port]`, no default port, no trailing
/// slash) used as the issuer during RFC 9728-less MCP 2025-03-26 fallback.
pub(crate) fn origin_issuer(endpoint: &Endpoint) -> String {
    let (scheme, default_port) = match endpoint.scheme {
        Scheme::Https => ("https", 443),
        Scheme::Http => ("http", 80),
    };
    let host = if endpoint.host.contains(':') {
        format!("[{}]", endpoint.host)
    } else {
        endpoint.host.clone()
    };
    if endpoint.port == default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{}", endpoint.port)
    }
}

/// True when two parsed URLs share scheme, normalized host and effective port.
pub(crate) fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && normalized_host(left) == normalized_host(right)
        && left.port_or_known_default() == right.port_or_known_default()
}

/// Compare two resource identifiers after URL normalization (case-insensitive
/// scheme and host, default port elision, trailing-slash tolerant). Allows an
/// exact normalized path match or a whole-segment prefix match where `declared`
/// covers `target` (for example `https://example.com` matches
/// `https://example.com/mcp`, while `https://example.com/api` does not match
/// `https://example.com/api2`). Query, fragment and userinfo always fail.
pub(crate) fn same_resource(declared: &str, target: &str) -> bool {
    let (Ok(left), Ok(right)) = (Url::parse(declared), Url::parse(target)) else {
        return false;
    };
    if !same_origin(&left, &right) {
        return false;
    }
    for url in [&left, &right] {
        if url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return false;
        }
    }
    let left_path = left.path().trim_end_matches('/');
    let right_path = right.path().trim_end_matches('/');
    if left_path == right_path {
        return true;
    }
    if left_path.is_empty() {
        return true;
    }
    right_path
        .strip_prefix(left_path)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn normalized_host(url: &Url) -> String {
    url.host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

/// RFC 9728 protected-resource metadata URL for a resource.
///
/// `https://host/mcp` becomes `https://host/.well-known/oauth-protected-resource/mcp`.
pub(crate) fn resource_metadata_url(resource: &Url) -> Result<Url, String> {
    well_known_with_path(resource, ".well-known/oauth-protected-resource", true)
}

/// Root protected-resource metadata URL (`https://host/.well-known/oauth-protected-resource`).
pub(crate) fn resource_metadata_root(resource: &Url) -> Result<Url, String> {
    well_known_with_path(resource, ".well-known/oauth-protected-resource", false)
}

/// RFC 8414 authorization server metadata URL for an issuer.
///
/// Path components of the issuer are appended after the well-known prefix.
pub(crate) fn authorization_server_metadata_url(issuer: &Url) -> Result<Url, String> {
    well_known_with_path(issuer, ".well-known/oauth-authorization-server", true)
}

/// OpenID Connect discovery URL appended to the issuer path
/// (`issuer/.well-known/openid-configuration`).
pub(crate) fn openid_configuration_url(issuer: &Url) -> Result<Url, String> {
    if issuer.query().is_some() {
        return Err("authorization server issuer must not contain a query".into());
    }
    let path = issuer.path().trim_end_matches('/');
    let target = format!("{path}/.well-known/openid-configuration");
    let mut url = issuer.clone();
    url.set_path(&target);
    Ok(url)
}

/// OpenID Connect discovery URL inserted before the issuer path
/// (`/.well-known/openid-configuration/<path>`).
pub(crate) fn openid_configuration_inserted_url(issuer: &Url) -> Result<Url, String> {
    well_known_with_path(issuer, ".well-known/openid-configuration", true)
}

fn well_known_with_path(base: &Url, well_known: &str, include_path: bool) -> Result<Url, String> {
    if base.query().is_some() {
        return Err("resource or issuer URL must not contain a query".into());
    }
    if base.host_str().is_none() {
        return Err("URL has no host".into());
    }
    let base_path = base.path().trim_end_matches('/');
    let target = if include_path && !base_path.is_empty() {
        format!("/{well_known}{base_path}")
    } else {
        format!("/{well_known}")
    };
    let mut url = base.clone();
    url.set_path(&target);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_and_loopback_policy() {
        assert!(endpoint_url("https://auth.example.com/authorize").is_ok());
        assert!(endpoint_url("https://auth.example.com/authorize?tenant=a").is_ok());
        assert!(endpoint_url("http://127.0.0.1:9000/token").is_ok());
        assert!(endpoint_url("http://[::1]:9000/token").is_ok());
        assert!(endpoint_url("http://auth.example.com/token").is_err());
        assert!(endpoint_url("http://127.0.0.2/token").is_ok());
        assert!(endpoint_url("https://user:pw@auth.example.com/token").is_err());
        assert!(endpoint_url("https://auth.example.com/token#frag").is_err());
        assert!(endpoint_url("https://auth.example.com/to ken").is_err());
        assert!(endpoint_url("javascript:alert(1)").is_err());
        assert!(endpoint_url("ftp://auth.example.com/token").is_err());
        assert!(endpoint_url("").is_err());
    }

    #[test]
    fn well_known_path_insertion() {
        let resource = endpoint_url("https://mcp.example.com/v1/mcp").unwrap();
        assert_eq!(
            resource_metadata_url(&resource).unwrap().as_str(),
            "https://mcp.example.com/.well-known/oauth-protected-resource/v1/mcp"
        );
        assert_eq!(
            resource_metadata_root(&resource).unwrap().as_str(),
            "https://mcp.example.com/.well-known/oauth-protected-resource"
        );
        let issuer = endpoint_url("https://auth.example.com/tenant1").unwrap();
        assert_eq!(
            authorization_server_metadata_url(&issuer).unwrap().as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server/tenant1"
        );
        assert_eq!(
            openid_configuration_url(&issuer).unwrap().as_str(),
            "https://auth.example.com/tenant1/.well-known/openid-configuration"
        );
        assert_eq!(
            openid_configuration_inserted_url(&issuer).unwrap().as_str(),
            "https://auth.example.com/.well-known/openid-configuration/tenant1"
        );
        let root = endpoint_url("https://auth.example.com").unwrap();
        assert_eq!(
            authorization_server_metadata_url(&root).unwrap().as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server"
        );
        assert_eq!(
            openid_configuration_url(&root).unwrap().as_str(),
            "https://auth.example.com/.well-known/openid-configuration"
        );
    }

    #[test]
    fn resource_comparison() {
        assert!(same_resource(
            "https://a.example/mcp",
            "https://a.example/mcp"
        ));
        assert!(same_resource("https://a.example/", "https://a.example"));
        assert!(same_resource(
            "https://a.example:443/mcp",
            "https://a.example/mcp"
        ));
        assert!(same_resource(
            "https://A.Example:443/mcp",
            "https://a.example/mcp"
        ));
        assert!(same_resource(
            "https://a.example/mcp/",
            "https://a.example/mcp"
        ));
        assert!(same_resource("https://a.example", "https://a.example/mcp"));
        assert!(same_resource("https://a.example/", "https://a.example/mcp"));
        assert!(same_resource(
            "https://a.example/api",
            "https://a.example/api/mcp"
        ));
        assert!(!same_resource(
            "https://a.example/api",
            "https://a.example/api2"
        ));
        assert!(!same_resource(
            "https://a.example/mcp/sub",
            "https://a.example/mcp"
        ));
        assert!(!same_resource(
            "https://a.example/mcp",
            "https://a.example/other"
        ));
        assert!(!same_resource(
            "https://a.example/mcp",
            "https://b.example/mcp"
        ));
        assert!(!same_resource(
            "https://a.example:8443/mcp",
            "https://a.example/mcp"
        ));
        assert!(!same_resource(
            "https://a.example/mcp?x=1",
            "https://a.example/mcp"
        ));
        assert!(!same_resource("", ""));
    }
}
