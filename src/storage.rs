use anyhow::{Context, Result};
use arboard::{Clipboard, ImageData};
use chrono::{Local, NaiveDate};
use std::{
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::BufWriter,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub enum Paste {
    Text(String),
    Image { number: usize, path: PathBuf },
}

#[derive(Clone)]
pub struct SessionDir {
    _lock: std::sync::Arc<fs::File>,
    path: PathBuf,
    images: usize,
}

impl SessionDir {
    pub fn open() -> Result<Self> {
        let root = env::home_dir()
            .context("Could not determine the home directory")?
            .join(".nexi-agent/sessions");
        Self::create(&root, Local::now().date_naive())
            .with_context(|| format!("Failed to open session at {}", root.display()))
    }

    pub(crate) fn create(root: &Path, today: NaiveDate) -> Result<Self> {
        let day = root.join(today.to_string());
        DirBuilder::new().recursive(true).mode(0o700).create(&day)?;
        cleanup(root, today);
        let path = day.join(Uuid::new_v4().to_string());
        DirBuilder::new().mode(0o700).create(&path)?;
        Self::resume(path)
    }

    pub fn paste(&mut self) -> Result<Paste> {
        let mut clipboard = Clipboard::new().context("Desktop clipboard unavailable")?;
        match clipboard.get_image() {
            Ok(image) => self
                .save_image(image)
                .context("Failed to save clipboard image"),
            Err(_) => Ok(Paste::Text(
                clipboard
                    .get_text()
                    .context("The clipboard contains no image or text")?,
            )),
        }
    }

    fn save_image(&mut self, image: ImageData<'_>) -> Result<Paste> {
        let number = self.images + 1;
        let path = self.path.join(format!("image-{number}.png"));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let result = (|| -> Result<()> {
            let mut encoder = png::Encoder::new(
                BufWriter::new(file),
                image.width.try_into()?,
                image.height.try_into()?,
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&image.bytes)?;
            writer.finish()?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        self.images = number;
        Ok(Paste::Image { number, path })
    }
}

// Never follow date/UUID symlinks. remove_dir checks emptiness atomically,
// so a concurrent writer cannot lose a file during startup cleanup.
fn cleanup(root: &Path, today: NaiveDate) {
    let Ok(days) = fs::read_dir(root) else { return };
    for day in days.flatten() {
        if !day.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = day.file_name();
        let Some(date) = name.to_str().and_then(|s| s.parse::<NaiveDate>().ok()) else {
            continue;
        };
        if name != date.to_string().as_str() || (today - date).num_days() < 7 {
            continue;
        }
        let Ok(entries) = fs::read_dir(day.path()) else {
            continue;
        };
        for dir in entries.flatten() {
            let name = dir.file_name();
            if dir.file_type().is_ok_and(|t| t.is_dir())
                && name.len() == 36
                && name.to_str().is_some_and(|s| Uuid::parse_str(s).is_ok())
            {
                let _ = fs::remove_dir(dir.path());
            }
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Summary {
    pub cwd: PathBuf,
    pub updated: i64,
    pub title: String,
    #[serde(default)]
    pub opening: String,
    pub messages: usize,
    pub agents: usize,
    pub model: Option<String>,
    #[serde(skip)]
    pub path: PathBuf,
}

impl Summary {
    pub fn id(&self) -> &str {
        self.path.file_name().unwrap().to_str().unwrap()
    }
}

pub fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&fs::File>) -> Result<()>,
) -> Result<()> {
    use std::io::Write;
    let temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    let mut out = BufWriter::new(temp.as_file());
    write(&mut out)?;
    out.flush()?;
    drop(out);
    temp.persist(path)?;
    Ok(())
}

impl SessionDir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn list(&self) -> Result<Vec<Summary>> {
        use std::io::{BufRead, BufReader};
        let cwd = env::current_dir()?;
        let mut list = Vec::new();
        for day in fs::read_dir(self.path.parent().unwrap().parent().unwrap())?.flatten() {
            if !day.file_type()?.is_dir()
                || day
                    .file_name()
                    .to_string_lossy()
                    .parse::<NaiveDate>()
                    .is_err()
            {
                continue;
            }
            for dir in fs::read_dir(day.path())?.flatten() {
                if !dir.file_type()?.is_dir()
                    || !dir
                        .file_name()
                        .to_str()
                        .is_some_and(|s| s.len() == 36 && Uuid::parse_str(s).is_ok())
                {
                    continue;
                }
                let path = dir.path().join("chat.jsonl");
                if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    continue;
                }
                let Ok(file) = fs::File::open(path) else {
                    continue;
                };
                let Some(Ok(line)) = BufReader::new(file).lines().next() else {
                    continue;
                };
                if let Ok(mut info) = serde_json::from_str::<Summary>(&line)
                    && info.cwd == cwd
                    && info.messages > 0
                {
                    info.path = dir.path();
                    list.push(info);
                }
            }
        }
        list.sort_by_key(|s| std::cmp::Reverse(s.updated));
        Ok(list)
    }

    pub fn select(&self, prefix: &str) -> Result<Self> {
        let mut matches = self
            .list()?
            .into_iter()
            .filter(|s| s.id().starts_with(prefix));
        let info = matches
            .next()
            .context("No matching session in this working directory")?;
        anyhow::ensure!(
            prefix.is_empty() || matches.next().is_none(),
            "Ambiguous session ID"
        );
        Self::resume(info.path)
    }

    pub fn resume(path: PathBuf) -> Result<Self> {
        let lock = fs::File::open(&path)?;
        lock.try_lock()
            .context("Session is already open or cannot be locked")?;
        let images = fs::read_dir(&path)?
            .flatten()
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_prefix("image-")?
                    .strip_suffix(".png")?
                    .parse::<usize>()
                    .ok()
            })
            .max()
            .unwrap_or_default();
        Ok(Self {
            path,
            images,
            _lock: lock.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn startup_prunes_only_empty_week_old_session_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let today = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let old = today - chrono::Days::new(7);
        let empty = SessionDir::create(&root, old).unwrap();
        let full = SessionDir::create(&root, old).unwrap();
        let saved = full.path.join("chat.jsonl");
        fs::write(&saved, "keep").unwrap();
        let recent = SessionDir::create(&root, old.succ_opt().unwrap()).unwrap();
        let other = root.join(old.to_string()).join("unrelated");
        fs::create_dir(&other).unwrap();
        let outside = temp.path().join("other").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&outside).unwrap();
        symlink(outside.parent().unwrap(), root.join("2020-01-01")).unwrap();
        let a = SessionDir::create(&root, today).unwrap();
        assert!(!empty.path.exists());
        assert!(recent.path.is_dir() && other.is_dir() && outside.is_dir());
        assert_eq!(fs::read_to_string(&saved).unwrap(), "keep");
        assert_eq!(a.path.parent().unwrap(), root.join("2026-01-05"));
        assert_eq!(
            Uuid::parse_str(a.path.file_name().unwrap().to_str().unwrap())
                .unwrap()
                .get_version_num(),
            4
        );
        fs::remove_file(saved).unwrap();
        let b = SessionDir::create(&root, today).unwrap();
        assert!(!full.path.exists());
        assert_ne!(a.path, b.path);
        assert!(a.path.is_dir() && b.path.is_dir());
    }

    #[test]
    fn saved_pngs_are_private_unique_and_retained() {
        let temp = tempfile::tempdir().unwrap();
        let today = Local::now().date_naive();
        let mut session = SessionDir::create(temp.path(), today).unwrap();
        for i in 1..=2 {
            let image = ImageData {
                width: 1,
                height: 1,
                bytes: vec![i, 20, 30, 255].into(),
            };
            let Paste::Image { number, path } = session.save_image(image).unwrap() else {
                panic!()
            };
            assert_eq!(number, usize::from(i));
            assert_eq!(path, session.path.join(format!("image-{i}.png")));
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
            let data = fs::read(&path).unwrap();
            let mut reader = png::Decoder::new(std::io::Cursor::new(data))
                .read_info()
                .unwrap();
            let mut rgba = [0; 4];
            reader.next_frame(&mut rgba).unwrap();
            assert_eq!(rgba, [i, 20, 30, 255]);
        }
        cleanup(temp.path(), today + chrono::Days::new(8));
        assert_eq!(fs::read_dir(session.path).unwrap().count(), 2);
    }
}
