//! Share large strings across transcript rows, agent logs and model turns.
//! Only explicitly wrapped records interpret references. Ordinary user strings
//! (including the escape prefix) must round-trip without becoming file paths.
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{io::Write, path::Path};

const LIMIT: usize = 16 * 1024;
const PNG: &str = "data:image/png;base64,";

fn digest(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn load(root: &Path, id: &str) -> Result<Vec<u8>> {
    ensure!(
        id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid session blob ID"
    );
    let path = root.join(format!("blob-{id}"));
    ensure!(path.symlink_metadata()?.is_file(), "Invalid session blob");
    let bytes = super::read_regular(&path)?;
    ensure!(digest(&bytes) == id, "Damaged session blob");
    Ok(bytes)
}

// Btrfs and other reflink-capable filesystems can preserve the original
// clipboard image even if the user later modifies or removes the PNG.
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "sparc", target_arch = "sparc64"))
))]
fn clone_image(root: &Path, bytes: &[u8], out: &std::fs::File) -> bool {
    use std::fs;
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("image-")
            || !name.ends_with(".png")
            || !entry.file_type().is_ok_and(|t| t.is_file())
            || !entry
                .metadata()
                .is_ok_and(|m| m.len() == bytes.len() as u64)
        {
            continue;
        }
        if let Ok(source) = fs::File::open(entry.path())
            && rustix::fs::ioctl_ficlone(out, source).is_ok()
        {
            #[cfg(unix)]
            use std::os::unix::fs::FileExt;
            let mut cloned = vec![0; bytes.len()];
            if out.metadata().is_ok_and(|m| m.len() == bytes.len() as u64)
                && out.read_exact_at(&mut cloned, 0).is_ok()
                && cloned == bytes
            {
                return true;
            }
            // The candidate had the same length but different contents.
            return false;
        }
    }
    false
}

fn store(root: &Path, bytes: &[u8], image: bool) -> Result<String> {
    let id = digest(bytes);
    let path = root.join(format!("blob-{id}"));
    if path.try_exists()? {
        load(root, &id)?;
    } else {
        super::synced_write(&path, |out| {
            #[cfg(all(
                target_os = "linux",
                not(any(target_arch = "sparc", target_arch = "sparc64"))
            ))]
            if image {
                if clone_image(root, bytes, out.get_ref()) {
                    return Ok(());
                }
                out.get_ref().set_len(0)?;
            }
            let _ = image;
            Ok(out.write_all(bytes)?)
        })?;
    }
    Ok(id)
}

fn strings(value: &mut Value, visit: &mut impl FnMut(&mut String) -> Result<()>) -> Result<()> {
    match value {
        Value::String(text) => visit(text)?,
        Value::Object(map) => {
            for child in map.values_mut() {
                strings(child, visit)?;
            }
        }
        Value::Array(items) => {
            for child in items {
                strings(child, visit)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn encode(root: &Path, record: &impl Serialize) -> Result<Vec<u8>> {
    let raw = serde_json::to_vec(record)?;
    if raw.len() < LIMIT && !raw.windows(PNG.len()).any(|s| s == PNG.as_bytes()) {
        return Ok(raw);
    }
    let mut value: Value = serde_json::from_slice(&raw)?;
    let mut shared = false;
    strings(&mut value, &mut |text| {
        if let Some(encoded) = text.strip_prefix(PNG)
            && let Ok(bytes) = STANDARD.decode(encoded)
            && STANDARD.encode(&bytes) == encoded
        {
            *text = format!("~png:{}", store(root, &bytes, true)?);
            shared = true;
        } else if text.len() >= LIMIT {
            *text = format!("~text:{}", store(root, text.as_bytes(), false)?);
            shared = true;
        } else if text.starts_with('~') {
            text.insert(0, '~');
        }
        Ok(())
    })?;
    if shared {
        // Every referenced blob needs its name on disk before the caller
        // commits a record that points at it; one sync covers the batch.
        super::sync_dir(root)?;
    }
    if !shared {
        return Ok(raw);
    }
    Ok(serde_json::to_vec(
        &serde_json::json!({"shared_v1": value}),
    )?)
}

pub fn decode<T: DeserializeOwned>(root: &Path, raw: &[u8]) -> Result<T> {
    if !raw.starts_with(b"{") {
        return Ok(serde_json::from_slice(raw)?);
    }
    #[derive(serde::Deserialize)]
    struct Shared {
        shared_v1: Value,
    }
    let mut record: Shared = serde_json::from_slice(raw)?;
    strings(&mut record.shared_v1, &mut |text| {
        if let Some(id) = text.strip_prefix("~text:") {
            *text = String::from_utf8(load(root, id)?)?;
        } else if let Some(id) = text.strip_prefix("~png:") {
            *text = format!("{PNG}{}", STANDARD.encode(load(root, id)?));
        } else if text.starts_with("~~") {
            text.remove(0);
        }
        Ok(())
    })?;
    Ok(serde_json::from_value(record.shared_v1)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn shared_strings_round_trip_and_missing_or_damaged_blobs_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let text = "large output".repeat(4096);
        let path = root.join(format!("blob-{}", digest(text.as_bytes())));
        let value = vec![
            text.clone(),
            "~text:../../outside".into(),
            "~~literal".into(),
        ];
        let bytes = encode(root, &value).unwrap();
        assert!(bytes.len() < 256);
        assert_eq!(decode::<Vec<String>>(root, &bytes).unwrap(), value);
        let before_id = crate::platform::test_id(&path);
        #[cfg(unix)]
        let before = path.metadata().unwrap();
        #[cfg(unix)]
        assert_eq!(before.permissions().mode() & 0o077, 0);
        encode(root, &[text]).unwrap();
        assert_eq!(crate::platform::test_id(&path), before_id);
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        fs::write(&path, "changed").unwrap();
        assert!(decode::<Vec<String>>(root, &bytes).is_err());
        fs::remove_file(&path).unwrap();
        assert!(decode::<Vec<String>>(root, &bytes).is_err());
        assert!(decode::<Vec<String>>(root, br#"{"shared_v1":["~text:../outside"]}"#).is_err());
    }

    #[test]
    fn archived_images_survive_changes_to_the_clipboard_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let image = vec![42; LIMIT];
        let original = root.join("image-1.png");
        fs::write(&original, &image).unwrap();
        let value = vec![format!("{PNG}{}", STANDARD.encode(&image))];
        let bytes = encode(root, &value).unwrap();
        assert!(bytes.len() < 256);
        fs::write(&original, b"changed").unwrap();
        assert_eq!(decode::<Vec<String>>(root, &bytes).unwrap(), value);
    }
    #[test]
    fn new_blobs_sync_before_the_record_and_dedup_only_syncs_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = "first".repeat(LIMIT);
        let second = "second".repeat(LIMIT);
        let value = vec![first, second];
        crate::storage::faults::reset(0);
        let bytes = encode(root, &value).unwrap();
        assert_eq!(crate::storage::faults::syncs(), 3);
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
        assert_eq!(decode::<Vec<String>>(root, &bytes).unwrap(), value);

        crate::storage::faults::reset(0);
        assert_eq!(encode(root, &value).unwrap(), bytes);
        assert_eq!(crate::storage::faults::syncs(), 1);
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }

    #[test]
    fn failed_blob_syncs_publish_nothing_and_a_failed_parent_sync_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let big = "x".repeat(LIMIT);
        let one = [big.clone()];
        crate::storage::faults::reset(1);
        assert!(encode(root, &one).is_err());
        assert_eq!(crate::storage::faults::syncs(), 1);
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);

        crate::storage::faults::reset(2);
        assert!(encode(root, &one).is_err());
        assert_eq!(crate::storage::faults::syncs(), 2);
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);

        crate::storage::faults::reset(0);
        let last = [big];
        let bytes = encode(root, &last).unwrap();
        assert_eq!(crate::storage::faults::syncs(), 1);
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        assert_eq!(decode::<Vec<String>>(root, &bytes).unwrap().len(), 1);
    }
}
