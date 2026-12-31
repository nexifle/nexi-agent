//! Saved stdio child secrets in the OS credential store.
//!
//! A stdio environment binding may use the literal source `@stored` instead
//! of a parent environment variable name. The secret then lives only in the
//! OS credential store (`crate::mcp::credentials`) and is resolved at spawn
//! time. Nothing in TOML, argv, logs, errors or `Debug` carries the value.
//!
//! One stored secret is bound to the exact reviewed identity it was acquired
//! for: the server name, the child variable name, the command, its literal
//! arguments, the complete environment binding map (including the child), and
//! the optional working directory (`cwd`).
//! Editing any of those makes the old entry unusable and requires a new login;
//! it can never redirect an old secret to a changed configuration. Each login
//! stores one child binding. Logout removes every stored child for the server,
//! including fingerprints left behind by earlier configurations.

use crate::mcp::credentials::{self, Location, StoreGuard};
use crate::mcp::store::{self, Secret, Stdio};
use ring::digest;
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// Literal stdio environment source that refers to a stored secret.
pub(crate) const STORED: &str = store::STORED_ENV_SOURCE;
/// Upper bound for one stored stdio secret, matching the environment policy.
pub(crate) const MAX_SECRET_BYTES: usize = 8192;
const KEY_PREFIX: &str = "mcp-stdio";
const INDEX_VERSION: &str = "v1";

/// True when `source` is the stored-secret marker, not a variable name.
pub(crate) fn is_stored(source: &str) -> bool {
    store::is_stored_env_source(source)
}

/// Child variable names whose binding uses `@stored`, sorted by name.
pub(crate) fn stored_children(env: &BTreeMap<String, String>) -> Vec<String> {
    env.iter()
        .filter(|(_, source)| is_stored(source))
        .map(|(child, _)| child.clone())
        .collect()
}

/// Safe failure of a stored-secret operation. Messages name the child branch
/// or reference only; they never contain a secret value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChildKeyError {
    /// The reviewed entry has no `@stored` environment binding.
    NoStoredBinding,
    /// Several children use stored secrets and no child was selected.
    ChildRequired { children: Vec<String> },
    /// The selected child does not exist in the reviewed entry.
    UnknownChild { child: String },
    /// The selected child exists but is not bound to `@stored`.
    NotStoredChild { child: String },
    /// The supplied or stored value cannot be used as a child secret.
    InvalidSecret { child: String, reason: &'static str },
    /// The OS credential store could not be read.
    Unavailable(String),
    /// The OS credential store refused a write or deletion.
    Store(String),
}

impl fmt::Display for ChildKeyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoStoredBinding => formatter.write_str("no @stored environment binding"),
            Self::ChildRequired { children } => {
                write!(formatter, "choose a stored child ({})", children.join(", "))
            }
            Self::UnknownChild { child } => write!(formatter, "unknown stored child {child}"),
            Self::NotStoredChild { child } => {
                write!(formatter, "{child} is not an @stored binding")
            }
            Self::InvalidSecret { child, reason } => {
                write!(formatter, "{child}: {reason}")
            }
            Self::Unavailable(message) | Self::Store(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ChildKeyError {}

/// Whether a stored child secret currently resolves without revealing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoredStatus {
    /// A usable secret is present for this exact reviewed binding.
    Present,
    /// No secret is stored for this exact reviewed binding.
    Missing,
    /// A secret exists but is not usable (blank, too long or control bytes).
    Invalid,
    /// The OS credential store could not be read.
    Unavailable,
}

/// Resolve the child a login or logout targets from the reviewed environment.
///
/// One `@stored` binding is inferred automatically. Several bindings require
/// an explicit selection; the selected child must itself use `@stored`.
pub(crate) fn target_child(
    env: &BTreeMap<String, String>,
    requested: Option<&str>,
) -> Result<String, ChildKeyError> {
    let stored = stored_children(env);
    match requested {
        Some(child) => match env.get(child) {
            None => Err(ChildKeyError::UnknownChild {
                child: child.to_owned(),
            }),
            Some(source) if !is_stored(source) => Err(ChildKeyError::NotStoredChild {
                child: child.to_owned(),
            }),
            Some(_) => Ok(child.to_owned()),
        },
        None => match stored.len() {
            0 => Err(ChildKeyError::NoStoredBinding),
            1 => Ok(stored[0].clone()),
            _ => Err(ChildKeyError::ChildRequired { children: stored }),
        },
    }
}

/// True when `secret` is usable as a stored child secret.
///
/// The credential store cannot hold control bytes, and blank or oversized
/// values would be rejected at spawn time, so they are rejected up front.
pub(crate) fn store_usable(secret: &str) -> bool {
    !secret.is_empty()
        && !secret.trim().is_empty()
        && secret.len() <= MAX_SECRET_BYTES
        && !secret.chars().any(char::is_control)
}

fn validate_secret(child: &str, secret: &str) -> Result<(), ChildKeyError> {
    let reason = if secret.is_empty() {
        Some("secret must not be empty")
    } else if secret.trim().is_empty() {
        Some("secret must not be blank")
    } else if secret.chars().any(char::is_control) {
        Some("secret must not contain control characters")
    } else if secret.len() > MAX_SECRET_BYTES {
        Some("secret is too long")
    } else {
        None
    };
    match reason {
        Some(reason) => Err(ChildKeyError::InvalidSecret {
            child: child.to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

fn check_binding(env: &BTreeMap<String, String>, child: &str) -> Result<(), ChildKeyError> {
    match env.get(child) {
        None => Err(ChildKeyError::UnknownChild {
            child: child.to_owned(),
        }),
        Some(source) if !is_stored(source) => Err(ChildKeyError::NotStoredChild {
            child: child.to_owned(),
        }),
        Some(_) => Ok(()),
    }
}

fn finish_hex(context: digest::Context) -> String {
    let digest = context.finish();
    let mut hash = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hash, "{byte:02x}");
    }
    hash
}

fn tagged_server_key(tag: &[u8], server: &str) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    feed(&mut context, tag);
    feed(&mut context, server.as_bytes());
    format!("{KEY_PREFIX}-{}", finish_hex(context))
}

fn index_key(server: &str) -> String {
    tagged_server_key(b"nexi-agent/mcp-stdio/index/v2", server)
}

fn revision_key(server: &str) -> String {
    tagged_server_key(b"nexi-agent/mcp-stdio/rev/v2", server)
}

fn feed(context: &mut digest::Context, bytes: &[u8]) {
    context.update(&(bytes.len() as u64).to_be_bytes());
    context.update(bytes);
}

/// Stable digest over the exact reviewed identity: server, child, command,
/// arguments, the full environment binding map (including the child itself),
/// and optional working directory (`cwd`). When `cwd` is `None`, the digest
/// input matches the pre-`cwd` v2 format unchanged.
fn identity_digest(
    server: &str,
    child: &str,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&str>,
) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    feed(&mut context, b"nexi-agent/mcp-stdio/v2");
    feed(&mut context, server.as_bytes());
    feed(&mut context, child.as_bytes());
    feed(&mut context, command.as_bytes());
    context.update(&(args.len() as u64).to_be_bytes());
    for arg in args {
        feed(&mut context, arg.as_bytes());
    }
    context.update(&(env.len() as u64).to_be_bytes());
    for (name, source) in env {
        feed(&mut context, name.as_bytes());
        feed(&mut context, source.as_bytes());
    }
    if let Some(cwd) = cwd {
        feed(&mut context, b"cwd");
        feed(&mut context, cwd.as_bytes());
    }
    finish_hex(context)
}

fn account_key(
    server: &str,
    child: &str,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&str>,
) -> String {
    format!(
        "{KEY_PREFIX}-{}",
        identity_digest(server, child, command, args, env, cwd)
    )
}

fn key_for(server: &str, child: &str, config: &Stdio) -> String {
    account_key(
        server,
        child,
        &config.command,
        &config.args,
        &config.env,
        config.cwd.as_deref(),
    )
}

fn read_index_locked(
    loc: &Location,
    guard: &StoreGuard,
    index_key: &str,
) -> Result<Vec<String>, String> {
    let Some(value) = credentials::get_locked(loc, guard, index_key)? else {
        return Ok(Vec::new());
    };
    let mut parts = value.split('|');
    if parts.next() != Some(INDEX_VERSION) {
        return Ok(Vec::new());
    }
    Ok(parts
        .filter(|key| !key.is_empty() && key.len() <= 200)
        .map(str::to_owned)
        .collect())
}

fn encode_index(keys: &[String]) -> Result<String, String> {
    let mut value = String::from(INDEX_VERSION);
    for key in keys {
        if value.len().saturating_add(1).saturating_add(key.len()) > credentials::MAX_VALUE_BYTES {
            return Err("too many stored child secrets for this server".to_owned());
        }
        value.push('|');
        value.push_str(key);
    }
    Ok(value)
}

fn bump_revision_locked(loc: &Location, guard: &StoreGuard, key: &str) -> Result<(), String> {
    let current = credentials::get_locked(loc, guard, key)?
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let next = current.saturating_add(1).max(1);
    credentials::set_locked(loc, guard, key, &next.to_string())
}

/// Classify a credential-backend failure without exposing any value.
fn classify_store_error(message: String) -> ChildKeyError {
    if credentials::is_unavailable_error(&message) {
        ChildKeyError::Unavailable(message)
    } else {
        ChildKeyError::Store(message)
    }
}

/// Monotonic per-server revision of stored child secrets using the default
/// configuration location.
pub(crate) fn stored_revision(server: &str) -> Result<u64, String> {
    let loc = Location::for_default()?;
    stored_revision_in(&loc, server)
}

/// Monotonic per-server revision of stored child secrets at `store_path`.
#[cfg(test)]
pub(crate) fn stored_revision_at(store_path: &Path, server: &str) -> Result<u64, String> {
    let loc = Location::for_store(store_path)?;
    stored_revision_in(&loc, server)
}

fn stored_revision_in(loc: &Location, server: &str) -> Result<u64, String> {
    let Some(value) = credentials::get_at(loc, &revision_key(server))? else {
        return Ok(0);
    };
    value
        .trim()
        .parse::<u64>()
        .map_err(|_| "stored credential revision is invalid".to_owned())
}

/// Store one child secret for a reviewed stdio entry using the default config.
#[cfg(test)]
pub(crate) fn save(
    server: &str,
    config: &Stdio,
    child: &str,
    secret: &str,
) -> Result<(), ChildKeyError> {
    check_binding(&config.env, child)?;
    validate_secret(child, secret)?;
    let loc = Location::for_default().map_err(classify_store_error)?;
    save_in(&loc, server, config, child, secret)
}

/// Store one child secret for a reviewed stdio entry at `store_path`.
pub(crate) fn save_at(
    store_path: &Path,
    server: &str,
    config: &Stdio,
    child: &str,
    secret: &str,
) -> Result<(), ChildKeyError> {
    check_binding(&config.env, child)?;
    validate_secret(child, secret)?;
    let loc = Location::for_store(store_path).map_err(classify_store_error)?;
    save_in(&loc, server, config, child, secret)
}

fn save_in(
    loc: &Location,
    server: &str,
    config: &Stdio,
    child: &str,
    secret: &str,
) -> Result<(), ChildKeyError> {
    let key = key_for(server, child, config);
    let index_key = index_key(server);
    let rev_key = revision_key(server);
    credentials::with_store_lock(loc, |guard| {
        let mut keys = read_index_locked(loc, guard, &index_key)?;
        if !keys.iter().any(|existing| existing == &key) {
            keys.push(key.clone());
        }
        let encoded = encode_index(&keys)?;
        // Record the fingerprint before the secret so a failed index write can
        // never leave an unindexed secret behind. An index entry whose value
        // write then fails is harmless: logout skips absent entries.
        credentials::set_locked(loc, guard, &index_key, &encoded)?;
        credentials::set_locked(loc, guard, &key, secret)?;
        bump_revision_locked(loc, guard, &rev_key)?;
        Ok(())
    })
    .map_err(classify_store_error)
}

/// Load the secret for one stored child using the default config location.
pub(crate) fn load(
    server: &str,
    config: &Stdio,
    child: &str,
) -> Result<Option<Secret>, ChildKeyError> {
    check_binding(&config.env, child)?;
    let loc = Location::for_default().map_err(classify_store_error)?;
    load_in(&loc, server, config, child)
}

/// Load the secret for one stored child at `store_path`.
pub(crate) fn load_at(
    store_path: &Path,
    server: &str,
    config: &Stdio,
    child: &str,
) -> Result<Option<Secret>, ChildKeyError> {
    check_binding(&config.env, child)?;
    let loc = Location::for_store(store_path).map_err(classify_store_error)?;
    load_in(&loc, server, config, child)
}

fn load_in(
    loc: &Location,
    server: &str,
    config: &Stdio,
    child: &str,
) -> Result<Option<Secret>, ChildKeyError> {
    let key = key_for(server, child, config);
    let Some(value) = credentials::get_at(loc, &key).map_err(|message| {
        if credentials::is_malformed_value_error(&message) {
            ChildKeyError::InvalidSecret {
                child: child.to_owned(),
                reason: "stored secret is not usable",
            }
        } else {
            classify_store_error(message)
        }
    })?
    else {
        return Ok(None);
    };
    if !store_usable(&value) {
        return Err(ChildKeyError::InvalidSecret {
            child: child.to_owned(),
            reason: "stored secret is not usable",
        });
    }
    Ok(Some(Secret::new(value)))
}

/// Status of one stored child without revealing or retaining its value.
#[cfg(test)]
pub(crate) fn status(server: &str, config: &Stdio, child: &str) -> StoredStatus {
    if check_binding(&config.env, child).is_err() {
        return StoredStatus::Missing;
    }
    status_from_result(load(server, config, child))
}

/// Status of one stored child at `store_path`.
pub(crate) fn status_at(
    store_path: &Path,
    server: &str,
    config: &Stdio,
    child: &str,
) -> StoredStatus {
    if check_binding(&config.env, child).is_err() {
        return StoredStatus::Missing;
    }
    status_from_result(load_at(store_path, server, config, child))
}

fn status_from_result(result: Result<Option<Secret>, ChildKeyError>) -> StoredStatus {
    match result {
        Ok(Some(_)) => StoredStatus::Present,
        Ok(None) => StoredStatus::Missing,
        Err(ChildKeyError::InvalidSecret { .. }) => StoredStatus::Invalid,
        Err(_) => StoredStatus::Unavailable,
    }
}

/// Clear every stored child secret for one server using the default config.
#[cfg(test)]
pub(crate) fn logout(server: &str, config: &Stdio) -> Result<usize, ChildKeyError> {
    let loc = Location::for_default().map_err(classify_store_error)?;
    logout_in(&loc, server, config)
}

/// Clear every stored child secret for one server at `store_path`.
pub(crate) fn logout_at(
    store_path: &Path,
    server: &str,
    config: &Stdio,
) -> Result<usize, ChildKeyError> {
    let loc = Location::for_store(store_path).map_err(classify_store_error)?;
    logout_in(&loc, server, config)
}

fn logout_in(loc: &Location, server: &str, config: &Stdio) -> Result<usize, ChildKeyError> {
    let index_key = index_key(server);
    let rev_key = revision_key(server);
    credentials::with_store_lock(loc, |guard| {
        let mut keys = read_index_locked(loc, guard, &index_key)?;
        for child in stored_children(&config.env) {
            let key = key_for(server, &child, config);
            if !keys.iter().any(|existing| existing == &key) {
                keys.push(key);
            }
        }
        keys.sort();
        keys.dedup();
        let mut removed = 0usize;
        for key in &keys {
            if credentials::get_locked(loc, guard, key)?.is_some() {
                credentials::delete_locked(loc, guard, key)?;
                removed += 1;
            }
        }
        credentials::delete_locked(loc, guard, &index_key)?;
        bump_revision_locked(loc, guard, &rev_key)?;
        Ok(removed)
    })
    .map_err(classify_store_error)
}

/// Remove every stored child secret, the per-server index and the revision
/// marker for one server using the default config.
#[cfg(test)]
pub(crate) fn purge(server: &str) -> Result<usize, ChildKeyError> {
    let loc = Location::for_default().map_err(classify_store_error)?;
    purge_in(&loc, server)
}

/// Remove every stored child secret, index and revision marker at `store_path`.
pub(crate) fn purge_at(store_path: &Path, server: &str) -> Result<usize, ChildKeyError> {
    let loc = Location::for_store(store_path).map_err(classify_store_error)?;
    purge_in(&loc, server)
}

fn purge_in(loc: &Location, server: &str) -> Result<usize, ChildKeyError> {
    let index_key = index_key(server);
    let rev_key = revision_key(server);
    credentials::with_store_lock(loc, |guard| {
        let keys = read_index_locked(loc, guard, &index_key)?;
        let mut removed = 0usize;
        for key in &keys {
            if credentials::get_locked(loc, guard, key)?.is_some() {
                credentials::delete_locked(loc, guard, key)?;
                removed += 1;
            }
        }
        credentials::delete_locked(loc, guard, &index_key)?;
        credentials::delete_locked(loc, guard, &rev_key)?;
        Ok(removed)
    })
    .map_err(classify_store_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::credentials::test_support::{FakeBackend, with_fake_backend};

    fn config(command: &str, args: &[&str], env: &[(&str, &str)]) -> Stdio {
        Stdio {
            command: command.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: env
                .iter()
                .map(|(child, source)| ((*child).to_owned(), (*source).to_owned()))
                .collect(),
            cwd: None,
        }
    }

    fn stored(env: &[(&str, &str)]) -> BTreeMap<String, String> {
        env.iter()
            .map(|(child, source)| ((*child).to_owned(), (*source).to_owned()))
            .collect()
    }

    #[test]
    fn target_child_infers_single_and_requires_explicit_selection_for_multiple() {
        let single = stored(&[("APP_KEY", "@stored")]);
        assert_eq!(target_child(&single, None).unwrap(), "APP_KEY");
        assert_eq!(target_child(&single, Some("APP_KEY")).unwrap(), "APP_KEY");
        assert!(matches!(
            target_child(&single, Some("TOKEN")),
            Err(ChildKeyError::UnknownChild { .. })
        ));

        let multiple = stored(&[
            ("APP_KEY", "@stored"),
            ("TOKEN", "@stored"),
            ("OTHER", "PARENT"),
        ]);
        assert_eq!(stored_children(&multiple), vec!["APP_KEY", "TOKEN"]);
        match target_child(&multiple, None).unwrap_err() {
            ChildKeyError::ChildRequired { children } => {
                assert_eq!(children, vec!["APP_KEY", "TOKEN"])
            }
            other => panic!("unexpected error: {other}"),
        }
        assert_eq!(target_child(&multiple, Some("TOKEN")).unwrap(), "TOKEN");
        assert!(matches!(
            target_child(&multiple, Some("OTHER")),
            Err(ChildKeyError::NotStoredChild { .. })
        ));
        assert!(matches!(
            target_child(&multiple, Some("MISSING")),
            Err(ChildKeyError::UnknownChild { .. })
        ));

        let none = stored(&[("OTHER", "PARENT")]);
        assert!(matches!(
            target_child(&none, None),
            Err(ChildKeyError::NoStoredBinding)
        ));
        assert!(!is_stored("PARENT"));
        assert!(!is_stored("@stored2"));
        assert!(is_stored(STORED));
    }

    #[test]
    fn secret_policy_rejects_blank_control_and_oversized_values() {
        assert!(store_usable("token-123"));
        assert!(store_usable(" leading and trailing "));
        assert!(!store_usable(""));
        assert!(!store_usable("   "));
        assert!(!store_usable("line\nbreak"));
        assert!(!store_usable("nul\0byte"));
        assert!(!store_usable("tab\there"));
        assert!(store_usable(&"a".repeat(MAX_SECRET_BYTES)));
        assert!(!store_usable(&"a".repeat(MAX_SECRET_BYTES + 1)));
    }

    #[test]
    fn save_load_status_revision_and_redacted_debug() {
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let server = "docs";
            let entry = config(
                "/opt/bin/docs-mcp",
                &["--read-only"],
                &[("APP_KEY", "@stored")],
            );
            let canary = "stored-canary-52d1";

            assert_eq!(stored_revision(server).unwrap(), 0);
            assert_eq!(load(server, &entry, "APP_KEY").unwrap(), None);
            assert_eq!(status(server, &entry, "APP_KEY"), StoredStatus::Missing);

            save(server, &entry, "APP_KEY", canary).unwrap();
            assert_eq!(stored_revision(server).unwrap(), 1);
            assert_eq!(status(server, &entry, "APP_KEY"), StoredStatus::Present);

            let loaded = load(server, &entry, "APP_KEY").unwrap().unwrap();
            assert_eq!(loaded.expose(), canary);
            assert_eq!(format!("{loaded:?}"), "<redacted>");
            assert_eq!(format!("{loaded}"), "<redacted>");

            let snapshot = fake.snapshot();
            assert_eq!(snapshot.len(), 3, "secret, index and revision entries");
            let idx = index_key(server);
            let rev = revision_key(server);
            for key in snapshot.keys() {
                assert!(key.starts_with("mcp-stdio-"), "{key}");
                assert_eq!(key.len(), KEY_PREFIX.len() + 1 + 64, "{key}");
                assert!(!key.contains(server), "leaked server name: {key}");
                assert!(!key.contains("APP_KEY"), "leaked child name: {key}");
                assert!(!key.contains(canary), "leaked canary: {key}");
            }
            let secret_keys: Vec<&String> = snapshot
                .keys()
                .filter(|key| *key != &idx && *key != &rev)
                .collect();
            assert_eq!(secret_keys.len(), 1);
            assert_eq!(snapshot[secret_keys[0]], canary);

            // Any reviewed change invalidates the stored identity.
            let changed_command = config(
                "/opt/bin/other-mcp",
                &["--read-only"],
                &[("APP_KEY", "@stored")],
            );
            assert_eq!(load(server, &changed_command, "APP_KEY").unwrap(), None);
            let changed_args = config("/opt/bin/docs-mcp", &["--other"], &[("APP_KEY", "@stored")]);
            assert_eq!(load(server, &changed_args, "APP_KEY").unwrap(), None);
            let changed_env = config(
                "/opt/bin/docs-mcp",
                &["--read-only"],
                &[("APP_KEY", "@stored"), ("EXTRA", "PARENT")],
            );
            assert_eq!(load(server, &changed_env, "APP_KEY").unwrap(), None);
            let mut changed_cwd = entry.clone();
            changed_cwd.cwd = Some("/opt/repo".to_owned());
            assert_eq!(load(server, &changed_cwd, "APP_KEY").unwrap(), None);
            let mut other_cwd = entry.clone();
            other_cwd.cwd = Some("/opt/other".to_owned());
            assert_ne!(
                key_for(server, "APP_KEY", &changed_cwd),
                key_for(server, "APP_KEY", &other_cwd)
            );
            assert_eq!(load("other", &entry, "APP_KEY").unwrap(), None);

            // A different child needs its own login.
            let two = config(
                "/opt/bin/docs-mcp",
                &[],
                &[("APP_KEY", "@stored"), ("TOKEN", "@stored")],
            );
            assert_eq!(load(server, &two, "APP_KEY").unwrap(), None);
            save(server, &two, "TOKEN", "second-canary-9a77").unwrap();
            assert_eq!(stored_revision(server).unwrap(), 2);
            assert_eq!(status(server, &two, "TOKEN"), StoredStatus::Present);
            assert_eq!(status(server, &two, "APP_KEY"), StoredStatus::Missing);
        });
    }

    #[test]
    fn save_rejects_invalid_bindings_and_secrets_without_leaking() {
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let entry = config(
                "/opt/bin/docs-mcp",
                &[],
                &[("APP_KEY", "@stored"), ("PARENT_KEY", "PARENT")],
            );
            let canary = "invalid-canary-3c8e";

            assert!(matches!(
                save("docs", &entry, "MISSING", canary),
                Err(ChildKeyError::UnknownChild { .. })
            ));
            assert!(matches!(
                save("docs", &entry, "PARENT_KEY", canary),
                Err(ChildKeyError::NotStoredChild { .. })
            ));
            for secret in [
                String::new(),
                "   ".to_owned(),
                format!("{canary}\n"),
                format!("a\0{canary}"),
                "a".repeat(MAX_SECRET_BYTES + 1),
            ] {
                let error = save("docs", &entry, "APP_KEY", &secret).unwrap_err();
                let text = error.to_string();
                assert!(!text.contains(canary), "{text}");
                assert!(
                    matches!(error, ChildKeyError::InvalidSecret { .. }),
                    "{text}"
                );
            }
            assert_eq!(stored_revision("docs").unwrap(), 0);
            assert!(fake.snapshot().is_empty());
        });
    }

    #[test]
    fn unavailable_store_fails_closed_with_safe_status() {
        let fake = FakeBackend::unavailable("keyring locked");
        with_fake_backend(fake, || {
            let entry = config("/opt/bin/docs-mcp", &[], &[("APP_KEY", "@stored")]);
            let canary = "never-stored-canary-77aa";
            assert_eq!(status("docs", &entry, "APP_KEY"), StoredStatus::Unavailable);
            let error = load("docs", &entry, "APP_KEY").unwrap_err();
            let text = error.to_string();
            assert!(text.contains("unavailable"), "{text}");
            assert!(!text.contains(canary));
            let error = save("docs", &entry, "APP_KEY", canary).unwrap_err();
            let text = error.to_string();
            assert!(text.contains("unavailable"), "{text}");
            assert!(!text.contains(canary));
            assert!(stored_revision("docs").is_err());
            let error = logout("docs", &entry).unwrap_err();
            assert!(matches!(error, ChildKeyError::Unavailable(_)), "{error}");
            let text = error.to_string();
            assert!(text.contains("unavailable"), "{text}");
            assert!(!text.contains(canary));
            let error = purge("docs").unwrap_err();
            assert!(matches!(error, ChildKeyError::Unavailable(_)), "{error}");
            let text = error.to_string();
            assert!(text.contains("unavailable"), "{text}");
            assert!(!text.contains(canary));
        });
    }

    #[test]
    fn logout_clears_current_and_stale_fingerprints_for_one_server_only() {
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let first = config(
                "/opt/bin/docs-mcp",
                &["--one"],
                &[("APP_KEY", "@stored"), ("TOKEN", "@stored")],
            );
            let edited = config(
                "/opt/bin/docs-mcp",
                &["--two"],
                &[("APP_KEY", "@stored"), ("TOKEN", "@stored")],
            );
            let other = config(
                "/opt/bin/docs-mcp",
                &["--one"],
                &[("APP_KEY", "@stored"), ("TOKEN", "@stored")],
            );
            save("docs", &first, "APP_KEY", "first-app-1").unwrap();
            save("docs", &first, "TOKEN", "first-token-2").unwrap();
            save("docs", &edited, "APP_KEY", "edited-app-3").unwrap();
            save("other", &other, "APP_KEY", "other-app-4").unwrap();
            assert_eq!(stored_revision("docs").unwrap(), 3);
            assert_eq!(stored_revision("other").unwrap(), 1);

            assert_eq!(logout("docs", &edited).unwrap(), 3);
            assert_eq!(stored_revision("docs").unwrap(), 4);
            assert_eq!(status("docs", &edited, "APP_KEY"), StoredStatus::Missing);
            assert_eq!(status("docs", &edited, "TOKEN"), StoredStatus::Missing);
            assert_eq!(status("docs", &first, "APP_KEY"), StoredStatus::Missing);
            assert_eq!(status("docs", &first, "TOKEN"), StoredStatus::Missing);
            // Another server's stored child is untouched.
            assert_eq!(status("other", &other, "APP_KEY"), StoredStatus::Present);
            assert_eq!(stored_revision("other").unwrap(), 1);

            assert_eq!(logout("docs", &edited).unwrap(), 0);
            assert_eq!(stored_revision("docs").unwrap(), 5);
            let snapshot = fake.snapshot();
            assert!(!snapshot.contains_key(&index_key("docs")));
            assert!(snapshot.contains_key(&revision_key("docs")));
            assert!(!snapshot.contains_key(&key_for("docs", "APP_KEY", &edited)));
            assert!(!snapshot.contains_key(&key_for("docs", "APP_KEY", &first)));
            assert!(!snapshot.contains_key(&key_for("docs", "TOKEN", &first)));
        });
    }

    #[test]
    fn purge_removes_all_stored_state_for_one_server_without_config() {
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let first = config(
                "/opt/bin/docs-mcp",
                &["--one"],
                &[("APP_KEY", "@stored"), ("TOKEN", "@stored")],
            );
            let edited = config("/opt/bin/docs-mcp", &["--two"], &[("APP_KEY", "@stored")]);
            let other = config("/opt/bin/docs-mcp", &[], &[("APP_KEY", "@stored")]);
            save("docs", &first, "APP_KEY", "purge-app-1").unwrap();
            save("docs", &first, "TOKEN", "purge-token-2").unwrap();
            save("docs", &edited, "APP_KEY", "purge-edited-3").unwrap();
            save("other", &other, "APP_KEY", "purge-other-4").unwrap();
            assert_eq!(stored_revision("docs").unwrap(), 3);

            assert_eq!(purge("docs").unwrap(), 3);
            assert_eq!(stored_revision("docs").unwrap(), 0);
            assert_eq!(status("docs", &first, "APP_KEY"), StoredStatus::Missing);
            assert_eq!(status("docs", &first, "TOKEN"), StoredStatus::Missing);
            assert_eq!(status("docs", &edited, "APP_KEY"), StoredStatus::Missing);
            assert_eq!(status("other", &other, "APP_KEY"), StoredStatus::Present);
            assert_eq!(stored_revision("other").unwrap(), 1);

            let snapshot = fake.snapshot();
            assert!(!snapshot.contains_key(&index_key("docs")));
            assert!(!snapshot.contains_key(&revision_key("docs")));
            assert!(!snapshot.contains_key(&key_for("docs", "APP_KEY", &first)));
            assert!(!snapshot.contains_key(&key_for("docs", "TOKEN", &first)));
            assert!(!snapshot.contains_key(&key_for("docs", "APP_KEY", &edited)));

            // Idempotent, and later logins start from a fresh revision.
            assert_eq!(purge("docs").unwrap(), 0);
            save("docs", &edited, "APP_KEY", "purge-relogin-5").unwrap();
            assert_eq!(stored_revision("docs").unwrap(), 1);
            assert_eq!(status("docs", &edited, "APP_KEY"), StoredStatus::Present);
        });
    }

    #[test]
    fn key_is_bounded_for_maximum_names_and_valid_for_credentials() {
        let fake = FakeBackend::new();
        with_fake_backend(fake.clone(), || {
            let server = "s".repeat(32);
            let child = format!("C{}", "h".repeat(127));
            let entry = config(
                "/opt/bin/docs-mcp",
                &["--flag", "value with spaces"],
                &[(&child, "@stored"), ("SECOND", "@stored")],
            );
            save(&server, &entry, &child, "bounded-canary-44e1").unwrap();
            let key = key_for(&server, &child, &entry);
            assert!(key.len() <= 200, "key length {}", key.len());
            assert!(credentials::get(&key).unwrap().is_some());
            assert_eq!(stored_revision(&server).unwrap(), 1);
            let loaded = load(&server, &entry, &child).unwrap().unwrap();
            assert_eq!(loaded.expose(), "bounded-canary-44e1");
        });
    }

    #[test]
    fn encode_index_is_capped_and_at_variants_use_file_store() {
        let many: Vec<String> = (0..1000).map(|i| format!("mcp-stdio-{i:064x}")).collect();
        assert!(encode_index(&many).is_err());

        assert!(matches!(
            classify_store_error("too many stored child secrets".to_owned()),
            ChildKeyError::Store(_)
        ));
        assert!(matches!(
            classify_store_error("OS credential store is unavailable: locked".to_owned()),
            ChildKeyError::Unavailable(_)
        ));

        let dir = crate::mcp::private_temp::tempdir().unwrap();
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store_path = dir.path().join("mcp.toml");
        std::fs::write(&store_path, "version = 1\ncredentials_store = \"file\"\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&store_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let entry = config("/opt/bin/docs-mcp", &[], &[("APP_KEY", "@stored")]);
        assert_eq!(
            status_at(&store_path, "docs", &entry, "APP_KEY"),
            StoredStatus::Missing
        );
        save_at(&store_path, "docs", &entry, "APP_KEY", "file-secret-42").unwrap();
        assert_eq!(stored_revision_at(&store_path, "docs").unwrap(), 1);
        assert_eq!(
            load_at(&store_path, "docs", &entry, "APP_KEY")
                .unwrap()
                .unwrap()
                .expose(),
            "file-secret-42"
        );
        // Stored value containing only whitespace is classified as InvalidSecret, not Unavailable.
        let loc = Location::for_store(&store_path).unwrap();
        credentials::set_at(&loc, &key_for("docs", "APP_KEY", &entry), "   ").unwrap();
        assert!(matches!(
            load_at(&store_path, "docs", &entry, "APP_KEY"),
            Err(ChildKeyError::InvalidSecret { .. })
        ));
        assert_eq!(logout_at(&store_path, "docs", &entry).unwrap(), 1);
        assert_eq!(stored_revision_at(&store_path, "docs").unwrap(), 2);
        assert_eq!(purge_at(&store_path, "docs").unwrap(), 0);
        assert_eq!(stored_revision_at(&store_path, "docs").unwrap(), 0);
    }
}
