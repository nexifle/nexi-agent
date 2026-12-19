//! Saved stdio child secrets in the OS credential store.
//!
//! A stdio environment binding may use the literal source `@stored` instead
//! of a parent environment variable name. The secret then lives only in the
//! OS credential store (`crate::mcp::credentials`) and is resolved at spawn
//! time. Nothing in TOML, argv, logs, errors or `Debug` carries the value.
//!
//! One stored secret is bound to the exact reviewed identity it was acquired
//! for: the server name, the child variable name, the command, its literal
//! arguments and the complete environment binding map (including the child).
//! Editing any of those makes the old entry unusable and requires a new login;
//! it can never redirect an old secret to a changed configuration. Each login
//! stores one child binding. Logout removes every stored child for the server,
//! including fingerprints left behind by earlier configurations.

use crate::mcp::credentials;
use crate::mcp::store::{self, Secret, Stdio};
use ring::digest;
use std::collections::BTreeMap;
use std::fmt;

/// Literal stdio environment source that refers to a stored secret.
pub(crate) const STORED: &str = store::STORED_ENV_SOURCE;
/// Upper bound for one stored stdio secret, matching the environment policy.
pub(crate) const MAX_SECRET_BYTES: usize = 8192;
const KEY_PREFIX: &str = "mcp-stdio";
const INDEX_VERSION: &str = "v1";
const CHILD_PREFIX_LEN: usize = 48;
const DIGEST_HEX_LEN: usize = 32;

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

fn index_key(server: &str) -> String {
    format!("{KEY_PREFIX}/{server}/index")
}

fn revision_key(server: &str) -> String {
    format!("{KEY_PREFIX}/{server}/rev")
}

fn feed(context: &mut digest::Context, bytes: &[u8]) {
    context.update(&(bytes.len() as u64).to_be_bytes());
    context.update(bytes);
}

/// Stable digest over the exact reviewed identity: server, child, command,
/// arguments and the full environment binding map including the child itself.
fn identity_digest(
    server: &str,
    child: &str,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    feed(&mut context, b"nexi-agent/mcp-stdio/v1");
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
    let digest = context.finish();
    let mut hash = String::with_capacity(DIGEST_HEX_LEN);
    for byte in &digest.as_ref()[..DIGEST_HEX_LEN / 2] {
        use std::fmt::Write as _;
        let _ = write!(hash, "{byte:02x}");
    }
    hash
}

fn account_key(
    server: &str,
    child: &str,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> String {
    let mut prefix: String = child
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .take(CHILD_PREFIX_LEN)
        .collect();
    if prefix.is_empty() {
        prefix.push_str("child");
    }
    format!(
        "{KEY_PREFIX}/{server}/{prefix}/{}",
        identity_digest(server, child, command, args, env)
    )
}

fn key_for(server: &str, child: &str, config: &Stdio) -> String {
    account_key(server, child, &config.command, &config.args, &config.env)
}

fn read_index(index_key: &str) -> Result<Vec<String>, String> {
    let Some(value) = credentials::get(index_key)? else {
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

fn encode_index(keys: &[String]) -> String {
    let mut value = String::from(INDEX_VERSION);
    for key in keys {
        value.push('|');
        value.push_str(key);
    }
    value
}

fn bump_revision(key: &str) -> Result<(), String> {
    let current = credentials::get(key)?
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let next = current.saturating_add(1).max(1);
    credentials::set(key, &next.to_string())
}

/// Classify a credential-backend failure without exposing any value.
fn classify_store_error(message: String) -> ChildKeyError {
    if message.starts_with("OS credential store is unavailable:")
        || message.starts_with("credential test backend is not installed")
    {
        ChildKeyError::Unavailable(message)
    } else {
        ChildKeyError::Store(message)
    }
}

/// Monotonic per-server revision of stored child secrets.
///
/// Zero means nothing was ever stored. The value changes on every login and
/// logout in any process so a session can retire state on credential changes.
pub(crate) fn stored_revision(server: &str) -> Result<u64, String> {
    let Some(value) = credentials::get(&revision_key(server))? else {
        return Ok(0);
    };
    value
        .trim()
        .parse::<u64>()
        .map_err(|_| "stored credential revision is invalid".to_owned())
}

/// Store one child secret for a reviewed stdio entry.
///
/// Writes the secret and its per-server index entry under one lock and
/// advances the server revision. The value never appears in errors.
pub(crate) fn save(
    server: &str,
    config: &Stdio,
    child: &str,
    secret: &str,
) -> Result<(), ChildKeyError> {
    check_binding(&config.env, child)?;
    validate_secret(child, secret)?;
    let key = key_for(server, child, config);
    let index_key = index_key(server);
    let rev_key = revision_key(server);
    credentials::with_lock(&index_key, || {
        let mut keys = read_index(&index_key)?;
        if !keys.iter().any(|existing| existing == &key) {
            keys.push(key.clone());
        }
        // Record the fingerprint before the secret so a failed index write can
        // never leave an unindexed secret behind. An index entry whose value
        // write then fails is harmless: logout skips absent entries.
        credentials::set(&index_key, &encode_index(&keys))?;
        credentials::set(&key, secret)?;
        bump_revision(&rev_key)?;
        Ok(())
    })
    .map_err(classify_store_error)
}

/// Load the secret for one stored child, or `None` when no entry exists for
/// the exact reviewed binding. A present but unusable entry is an error, never
/// a silent fallback.
pub(crate) fn load(
    server: &str,
    config: &Stdio,
    child: &str,
) -> Result<Option<Secret>, ChildKeyError> {
    check_binding(&config.env, child)?;
    let key = key_for(server, child, config);
    let Some(value) = credentials::get(&key).map_err(ChildKeyError::Unavailable)? else {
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
pub(crate) fn status(server: &str, config: &Stdio, child: &str) -> StoredStatus {
    if check_binding(&config.env, child).is_err() {
        return StoredStatus::Missing;
    }
    match load(server, config, child) {
        Ok(Some(_)) => StoredStatus::Present,
        Ok(None) => StoredStatus::Missing,
        Err(ChildKeyError::InvalidSecret { .. }) => StoredStatus::Invalid,
        Err(_) => StoredStatus::Unavailable,
    }
}

/// Clear every stored child secret for one server and return how many entries
/// were actually removed.
///
/// Removes the secrets for the currently reviewed `@stored` bindings plus
/// every fingerprint recorded in the per-server index, so secrets stored for
/// earlier commands, arguments or environment maps are cleared too. The
/// revision marker is kept and advanced so a later login never reuses an older
/// revision. Idempotent; nothing stored yields `Ok(0)` and never reveals a value.
pub(crate) fn logout(server: &str, config: &Stdio) -> Result<usize, ChildKeyError> {
    let index_key = index_key(server);
    let rev_key = revision_key(server);
    credentials::with_lock(&index_key, || {
        let mut keys = read_index(&index_key)?;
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
            if credentials::get(key)?.is_some() {
                credentials::delete(key)?;
                removed += 1;
            }
        }
        credentials::delete(&index_key)?;
        bump_revision(&rev_key)?;
        Ok(removed)
    })
    .map_err(classify_store_error)
}

/// Remove every stored child secret, the per-server index and the revision
/// marker for one server.
///
/// Used when the configuration entry itself is being removed, so no reviewed
/// stdio configuration is needed and secrets left by earlier edited
/// configurations are cleared too. Returns how many secrets were actually
/// removed. The next login starts a fresh revision from zero; a re-added entry
/// requires fresh trust anyway. Idempotent; nothing stored yields `Ok(0)`.
pub(crate) fn purge(server: &str) -> Result<usize, ChildKeyError> {
    let index_key = index_key(server);
    let rev_key = revision_key(server);
    credentials::with_lock(&index_key, || {
        let keys = read_index(&index_key)?;
        let mut removed = 0usize;
        for key in &keys {
            if credentials::get(key)?.is_some() {
                credentials::delete(key)?;
                removed += 1;
            }
        }
        credentials::delete(&index_key)?;
        credentials::delete(&rev_key)?;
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
            let secret_keys: Vec<&String> = snapshot
                .keys()
                .filter(|key| !key.ends_with("/index") && !key.ends_with("/rev"))
                .collect();
            assert_eq!(secret_keys.len(), 1);
            assert!(secret_keys[0].starts_with("mcp-stdio/docs/APP_KEY/"));
            assert!(!secret_keys[0].contains(canary));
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
            assert!(!snapshot.contains_key("mcp-stdio/docs/index"));
            assert!(snapshot.contains_key("mcp-stdio/docs/rev"));
            let remaining: Vec<&String> = snapshot
                .keys()
                .filter(|key| key.starts_with("mcp-stdio/docs/") && !key.ends_with("/rev"))
                .collect();
            assert!(remaining.is_empty(), "{remaining:?}");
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
            let remaining: Vec<&String> = snapshot
                .keys()
                .filter(|key| key.starts_with("mcp-stdio/docs/"))
                .collect();
            assert!(remaining.is_empty(), "{remaining:?}");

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
}
