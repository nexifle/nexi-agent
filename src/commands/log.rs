use crate::platform::NoFollow;
use crate::platform::PrivateMode;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};

const SEGMENT: usize = 10 * 1024 * 1024;
const SEGMENTS: usize = 10;
const PREVIEW: usize = 256 * 1024;
/// Default byte cap for one model-facing command result.
pub const READ_LIMIT: usize = 16 * 1024;
/// Smallest configured cap: below this a result cannot carry both ends and
/// its own metadata.
pub const MIN_OUTPUT_LIMIT: usize = 4 * 1024;
/// Largest configured cap, which also bounds one page read.
pub const MAX_OUTPUT_LIMIT: usize = 256 * 1024;
/// Most lines one log search returns.
pub const MAX_SEARCH_MATCHES: usize = 200;
/// A matching line is reported from its first bytes only.
const SEARCH_LINE_SHOWN: usize = 400;
/// Longer lines are matched on this prefix only, so one huge line cannot
/// claim more memory than a page.
const SEARCH_LINE_SCANNED: usize = 64 * 1024;
// One newline count per block, not one offset per line (even for `yes`).
const BLOCK: usize = 16 * 1024;

pub struct LogRead {
    pub discarded: u64,
    pub output: String,
    pub offset: usize,
    pub next_offset: usize,
    pub total: usize,
    pub truncated: bool,
    pub paths: Vec<PathBuf>,
}

pub struct LogPage {
    pub discarded: u64,
    pub top: usize,
    pub total: usize,
    pub lines: Vec<String>,
}

/// One model-facing view of the retained stream: its oldest bytes and its
/// newest bytes, with the offsets needed to page what lies between them.
pub struct InlineRead {
    pub discarded: u64,
    pub head: String,
    pub tail: String,
    /// Offset where forward paging continues after `head`.
    pub head_end: usize,
    /// Offset of the first byte of `tail`; equal to `head_end` when nothing
    /// was left out.
    pub tail_start: usize,
    pub total: usize,
    pub truncated: bool,
    pub paths: Vec<PathBuf>,
}

impl InlineRead {
    /// Bytes the view does not carry between `head` and `tail`.
    pub fn omitted(&self) -> usize {
        self.tail_start.saturating_sub(self.head_end)
    }
}

/// One line a search found, with the offset of its first byte.
pub struct LogMatch {
    pub offset: usize,
    pub line: String,
}

pub struct LogSearch {
    pub discarded: u64,
    pub total: usize,
    pub matches: Vec<LogMatch>,
    /// More matches exist past the requested count.
    pub more: bool,
    pub paths: Vec<PathBuf>,
}

pub(super) struct CommandLog {
    pub(super) discarded: u64,
    path: PathBuf,
    file: Option<File>,
    len: usize,
    // Count independently of len: after interruption the newest file may be empty.
    older: usize,
    tail: VecDeque<u8>,
    counts: OnceLock<VecDeque<u16>>,
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .private_mode(0o600)
        .open(path)
}

fn reader(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true).no_follow().open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Not a command log file"));
    }
    Ok(file)
}

fn newlines(bytes: &[u8]) -> u16 {
    bytes.iter().filter(|&&b| b == b'\n').count() as u16
}

impl CommandLog {
    pub(super) fn new(path: PathBuf) -> io::Result<Self> {
        Ok(Self {
            file: Some(create(&path)?),
            path,
            len: 0,
            older: 0,
            discarded: 0,
            tail: VecDeque::new(),
            counts: OnceLock::from(VecDeque::new()),
        })
    }

    // Restoring a session must not read the entire history or hold open files.
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        let mut log = Self {
            path,
            file: None,
            len: 0,
            older: 0,
            discarded: 0,
            tail: VecDeque::new(),
            counts: OnceLock::new(),
        };
        for age in 0..SEGMENTS {
            let size = match reader(&log.segment(age)) {
                Ok(file) => file.metadata()?.len(),
                Err(e) if age != 0 && e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(e),
            };
            if size > SEGMENT as u64 || (age != 0 && size != SEGMENT as u64) {
                return Err(io::Error::other("Invalid command log segment size"));
            }
            log.len += size as usize;
            log.older = age;
        }
        Ok(log)
    }

    fn segment(&self, age: usize) -> PathBuf {
        if age == 0 {
            self.path.clone()
        } else {
            self.path.with_added_extension(age.to_string())
        }
    }

    fn paths(&self) -> Vec<PathBuf> {
        (0..=self.older)
            .rev()
            .map(|age| self.segment(age))
            .collect()
    }

    // The current file stays human-readable. Rename whole files rather than
    // copying the retained prefix on each write once the disk limit is reached.
    fn rotate(&mut self) -> io::Result<()> {
        self.file.take();
        if self.older == SEGMENTS - 1 {
            fs::remove_file(self.segment(SEGMENTS - 1))?;
            self.len -= SEGMENT;
            self.discarded += SEGMENT as u64;
            if let Some(counts) = self.counts.get_mut() {
                counts.drain(..SEGMENT / BLOCK);
            }
        } else {
            self.older += 1;
        }
        for age in (0..self.older).rev() {
            fs::rename(self.segment(age), self.segment(age + 1))?;
        }
        self.file = Some(create(&self.path)?);
        Ok(())
    }

    pub(super) fn append(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            return Err(io::Error::other("Command log is closed"));
        }
        while !bytes.is_empty() {
            if self.len == (self.older + 1) * SEGMENT {
                self.rotate()?;
            }
            let (part, rest) = bytes.split_at(bytes.len().min(SEGMENT - self.len % SEGMENT));
            self.file.as_mut().unwrap().write_all(part)?;
            if let Some(counts) = self.counts.get_mut() {
                let mut remaining = part;
                while !remaining.is_empty() {
                    let pos = (self.len + part.len() - remaining.len()) % BLOCK;
                    if pos == 0 {
                        counts.push_back(0);
                    }
                    let (block, rest) = remaining.split_at(remaining.len().min(BLOCK - pos));
                    *counts.back_mut().unwrap() += newlines(block);
                    remaining = rest;
                }
            }
            let keep = &part[part.len().saturating_sub(PREVIEW)..];
            self.tail
                .drain(..(self.tail.len() + keep.len()).saturating_sub(PREVIEW));
            self.tail.extend(keep);
            self.len += part.len();
            bytes = rest;
        }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        // Finished logs are served from disk segments; release the in-memory ring buffer.
        self.tail = VecDeque::new();
        Ok(())
    }

    fn bytes(&self, mut offset: usize, end: usize) -> io::Result<Vec<u8>> {
        if offset >= end {
            return Ok(Vec::new());
        }
        if !self.tail.is_empty() && offset >= self.len - self.tail.len() {
            return Ok(self
                .tail
                .range(offset - (self.len - self.tail.len())..)
                .take(end - offset)
                .copied()
                .collect());
        }
        let mut data = vec![0; end - offset];
        let mut out = &mut data[..];
        while offset < end {
            let age = self.older - offset / SEGMENT;
            let pos = offset % SEGMENT;
            let (chunk, rest) = out.split_at_mut(out.len().min(SEGMENT - pos));
            #[cfg(unix)]
            reader(&self.segment(age))?.read_exact_at(chunk, pos as u64)?;
            #[cfg(windows)]
            crate::windows::read_exact_at(&reader(&self.segment(age))?, chunk, pos as u64)?;
            offset += chunk.len();
            out = rest;
        }
        Ok(data)
    }

    // Completion transfers the preview to the job without keeping a second
    // copy in the log cache or reading it back from disk.
    pub(super) fn preview(&mut self) -> String {
        let preview = decode(self.tail.make_contiguous(), PREVIEW, true).0;
        if self.file.is_none() {
            self.tail = VecDeque::new();
        }
        preview
    }

    // Byte offsets refer to the retained stream. In tail mode skip `offset`
    // bytes from the end, then read up to `limit` bytes immediately before it.
    pub(super) fn read(&self, offset: usize, limit: usize, tail: bool) -> io::Result<LogRead> {
        let limit = limit.min(MAX_OUTPUT_LIMIT);
        let (mut start, mut end) = if tail {
            let end = self.len.saturating_sub(offset);
            (end.saturating_sub(limit), end)
        } else {
            let start = offset.min(self.len);
            (start, (start + limit).min(self.len))
        };
        let data = self.bytes(start, end)?;
        let (output, consumed) = decode(&data, limit, tail);
        if tail {
            start = end - consumed;
        } else {
            end = start + consumed;
        }
        Ok(LogRead {
            discarded: self.discarded,
            output,
            offset: start,
            next_offset: end,
            total: self.len,
            truncated: start != 0 || end != self.len,
            paths: self.paths(),
        })
    }

    // A long result is split between its oldest and its newest bytes, so the
    // end of a command's output is in view without another round trip. The
    // joined ends stay within `budget`, and both end on UTF-8 boundaries.
    pub(super) fn inline(&self, budget: usize) -> io::Result<InlineRead> {
        let budget = budget.clamp(1, MAX_OUTPUT_LIMIT);
        if self.len <= budget {
            let page = self.read(0, budget, false)?;
            let end = page.next_offset;
            return Ok(InlineRead {
                discarded: page.discarded,
                head: page.output,
                tail: String::new(),
                head_end: end,
                tail_start: end,
                total: page.total,
                truncated: page.truncated,
                paths: page.paths,
            });
        }
        let head_budget = budget.div_ceil(2);
        let head = self.read(0, head_budget, false)?;
        let tail = self.read(0, budget - head_budget, true)?;
        Ok(InlineRead {
            discarded: head.discarded,
            head: head.output,
            tail: tail.output,
            head_end: head.next_offset,
            tail_start: tail.offset,
            total: head.total,
            truncated: true,
            paths: head.paths,
        })
    }

    // Scans the retained stream oldest first for a literal needle. Offsets are
    // byte offsets in the retained stream, so a match can be paged directly.
    pub(super) fn search(&self, needle: &str, max_matches: usize) -> io::Result<LogSearch> {
        let needle = needle.as_bytes();
        let max_matches = max_matches.min(MAX_SEARCH_MATCHES);
        let mut matches = Vec::new();
        let mut more = false;
        if needle.is_empty() || max_matches == 0 {
            return Ok(LogSearch {
                discarded: self.discarded,
                total: self.len,
                matches,
                more,
                paths: self.paths(),
            });
        }
        let found = |line: &[u8], offset: usize, matches: &mut Vec<LogMatch>| {
            matches.push(LogMatch {
                offset,
                line: display_line(line, SEARCH_LINE_SHOWN),
            });
        };
        let mut line: Vec<u8> = Vec::new();
        let mut line_start = 0;
        let mut stopped = false;
        let mut offset = 0;
        'scan: while offset < self.len {
            let end = (offset + BLOCK).min(self.len);
            let data = self.bytes(offset, end)?;
            let mut pos = offset;
            for part in data.split_inclusive(|&b| b == b'\n') {
                let complete = part.ends_with(b"\n");
                let text = &part[..part.len() - usize::from(complete)];
                let room = SEARCH_LINE_SCANNED.saturating_sub(line.len());
                line.extend_from_slice(&text[..text.len().min(room)]);
                pos += part.len();
                if !complete {
                    continue;
                }
                if line.windows(needle.len()).any(|window| window == needle) {
                    found(&line, line_start, &mut matches);
                    if matches.len() == max_matches {
                        more = pos < self.len;
                        stopped = true;
                        break 'scan;
                    }
                }
                line.clear();
                line_start = pos;
            }
            offset = end;
        }
        // Output without a final newline is a line too, as `page` counts it.
        if !stopped && line.windows(needle.len()).any(|window| window == needle) {
            if matches.len() == max_matches {
                more = true;
            } else {
                found(&line, line_start, &mut matches);
            }
        }
        Ok(LogSearch {
            discarded: self.discarded,
            total: self.len,
            matches,
            more,
            paths: self.paths(),
        })
    }

    fn counts(&self) -> io::Result<&VecDeque<u16>> {
        if let Some(counts) = self.counts.get() {
            return Ok(counts);
        }
        let mut counts = VecDeque::new();
        let mut buf = [0; BLOCK];
        let mut remaining = self.len;
        for path in self.paths() {
            let mut file = reader(&path)?;
            let mut len = remaining.min(SEGMENT);
            remaining -= len;
            while len != 0 {
                let chunk = &mut buf[..len.min(BLOCK)];
                file.read_exact(chunk)?;
                counts.push_back(newlines(chunk));
                len -= chunk.len();
            }
        }
        Ok(self.counts.get_or_init(|| counts))
    }

    pub(super) fn page(&self, top: Option<usize>, visible: usize) -> io::Result<LogPage> {
        let counts = self.counts()?;
        let incomplete = self.len != 0 && self.bytes(self.len - 1, self.len)? != b"\n";
        let total = counts.iter().map(|&n| usize::from(n)).sum::<usize>() + usize::from(incomplete);
        let top = top.unwrap_or(usize::MAX).min(total.saturating_sub(visible));
        let mut skip = top;
        let mut lines = Vec::new();
        let mut line = Vec::new();
        // Don't allocate an entire unbroken 100 MiB line to render one row.
        let cap = READ_LIMIT.min(PREVIEW / visible.max(1));
        for (i, &count) in counts.iter().enumerate() {
            if lines.len() == visible {
                break;
            }
            if skip > usize::from(count) {
                skip -= usize::from(count);
                continue;
            }
            if count == 0 && line.len() > cap {
                continue;
            }
            let data = self.bytes(i * BLOCK, ((i + 1) * BLOCK).min(self.len))?;
            for part in data.split_inclusive(|&b| b == b'\n') {
                let complete = part.ends_with(b"\n");
                if skip != 0 {
                    skip -= usize::from(complete);
                    continue;
                }
                let text = &part[..part.len() - usize::from(complete)];
                line.extend_from_slice(&text[..text.len().min(cap + 1 - line.len())]);
                if complete {
                    lines.push(display_line(&line, cap));
                    line.clear();
                    if lines.len() == visible {
                        break;
                    }
                }
            }
        }
        if !line.is_empty() {
            lines.push(display_line(&line, cap));
        }
        Ok(LogPage {
            top,
            total,
            lines,
            discarded: self.discarded,
        })
    }
}

// Avoid splitting valid UTF-8 at page boundaries. Arbitrary binary output can
// expand 3x on lossy conversion, so report only bytes actually returned.
fn decode(mut bytes: &[u8], budget: usize, tail: bool) -> (String, usize) {
    loop {
        if tail {
            let split = bytes
                .iter()
                .take(3)
                .take_while(|&&b| b & 0xc0 == 0x80)
                .count();
            if split < bytes.len() {
                bytes = &bytes[split..];
            }
        } else if let Err(e) = str::from_utf8(bytes)
            && e.error_len().is_none()
            && e.valid_up_to() > 0
        {
            bytes = &bytes[..e.valid_up_to()];
        }
        let output = String::from_utf8_lossy(bytes);
        if output.len() <= budget {
            return (output.into_owned(), bytes.len());
        }
        let trim = (output.len() - budget).div_ceil(3);
        bytes = if tail {
            &bytes[trim..]
        } else {
            &bytes[..bytes.len() - trim]
        };
    }
}

fn display_line(line: &[u8], cap: usize) -> String {
    if line.len() > cap {
        format!("{}…", String::from_utf8_lossy(&line[..cap]))
    } else {
        String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn rotation_keeps_order_and_renames_instead_of_rewriting() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cmd-id.log");
        let mut log = CommandLog::new(path.clone())?;
        #[cfg(unix)]
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        // Prepare sparse segments so the test doesn't write 100 MiB.
        for age in 1..SEGMENTS {
            let file = create(&log.segment(age))?;
            file.set_len(SEGMENT as u64)?;
            #[cfg(unix)]
            file.write_all_at(&[age as u8], 0)?;
            #[cfg(windows)]
            std::io::Write::write_all(&mut &file, &[age as u8])?;
        }
        let original = crate::platform::test_id(&path);
        log.file.as_ref().unwrap().set_len((SEGMENT - 1) as u64)?;
        use std::io::{Seek, SeekFrom};
        log.file.as_mut().unwrap().seek(SeekFrom::End(0))?;
        log.len = SEGMENTS * SEGMENT - 1;
        log.older = SEGMENTS - 1;
        log.counts
            .get_mut()
            .unwrap()
            .resize(log.len.div_ceil(BLOCK), 0);
        log.append(b"A\nB")?;
        assert_eq!(crate::platform::test_id(&log.segment(1)), original);
        let result = log.read(9 * SEGMENT - 1, 3, false)?;
        assert_eq!(result.output, "A\nB");
        assert_eq!(result.total, 9 * SEGMENT + 2);
        assert_eq!(result.discarded, SEGMENT as u64);
        assert_eq!(result.paths.len(), SEGMENTS);
        assert_eq!(result.paths.last().unwrap(), &path);
        assert_eq!(log.read(0, 1, false)?.output.as_bytes(), &[8]);
        assert_eq!(log.page(None, 1)?.lines, ["B"]);
        assert_eq!(fs::read_dir(dir.path())?.count(), SEGMENTS);
        log.finish()?;
        let restored = CommandLog::open(path.clone())?;
        assert!(restored.counts.get().is_none());
        assert_eq!(restored.read(0, 3, true)?.output, "A\nB");
        // Interrupted between rotating the log and writing the first byte.
        fs::write(&path, [])?;
        assert_eq!(CommandLog::open(path)?.read(0, 1, true)?.output, "A");
        Ok(())
    }

    #[test]
    fn bounded_tail_and_byte_pages_survive_invalid_utf8_and_resume() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut log = CommandLog::new(dir.path().join("cmd.log"))?;
        assert_eq!(log.page(None, 8)?.total, 0);
        log.append(&vec![b'x'; PREVIEW + 100])?;
        log.append(b"abcdef")?;
        assert_eq!(log.tail.len(), PREVIEW);
        assert_eq!(log.preview().len(), PREVIEW);
        assert!(log.preview().ends_with("abcdef"));
        let head = log.read(1, READ_LIMIT, false)?;
        assert!(head.truncated);
        assert_eq!(head.output.len(), READ_LIMIT);
        assert_eq!(head.next_offset, READ_LIMIT + 1);
        let tail = log.read(2, 3, true)?;
        assert_eq!(tail.output, "bcd");
        assert_eq!(tail.offset, head.total - 5);
        assert_eq!(log.read(usize::MAX, 99, false)?.output, "");
        log.append(&vec![0xff; READ_LIMIT])?;
        let binary = log.read(0, READ_LIMIT, true)?;
        assert!(binary.output.len() <= READ_LIMIT);
        assert_eq!(binary.output.chars().count(), binary.total - binary.offset);
        log.append("🌿foo".as_bytes())?;
        assert_eq!(log.read(0, 4, true)?.output, "foo");
        log.finish()?;
        let restored = CommandLog::open(log.path.clone())?;
        assert_eq!(restored.read(0, 7, true)?.output, "🌿foo");
        Ok(())
    }

    #[test]
    fn line_pages_skip_long_lines_and_clamp_at_the_tail() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut log = CommandLog::new(dir.path().join("cmd.log"))?;
        log.append(b"first\r\n\n")?;
        log.append(&vec![b'a'; PREVIEW + BLOCK])?;
        log.append(b"\nthird\npartial")?;
        let first = log.page(Some(0), 3)?;
        assert_eq!(first.total, 5);
        assert_eq!(&first.lines[..2], ["first", ""]);
        assert!(first.lines[2].ends_with('…'));
        let last = log.page(None, 2)?;
        assert_eq!(last.top, 3);
        assert_eq!(last.lines, ["third", "partial"]);
        log.append(b" line\n")?;
        log.finish()?;
        let restored = CommandLog::open(log.path.clone())?;
        let last = restored.page(Some(usize::MAX), 2)?;
        assert_eq!(last.total, 5);
        assert_eq!(last.lines, ["third", "partial line"]);
        Ok(())
    }

    #[test]
    fn inline_view_keeps_both_ends_and_reports_the_gap() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut log = CommandLog::new(dir.path().join("cmd.log"))?;
        log.append(b"HEAD\n")?;
        log.append(&vec![b'.'; 4096])?;
        log.append(b"\nTAIL\n")?;
        // When the stream fits, the view is the whole stream and nothing is left out.
        let whole = log.inline(64 * 1024)?;
        assert!(!whole.truncated);
        assert_eq!(whole.omitted(), 0);
        assert!(whole.tail.is_empty());
        assert!(whole.head.starts_with("HEAD"));
        assert!(whole.head.ends_with("TAIL\n"));
        assert_eq!(whole.head_end, whole.total);
        // A smaller budget keeps the first and the newest bytes, with the gap
        // addressable from both offsets.
        let split = log.inline(1024)?;
        assert!(split.truncated);
        assert!(split.head.len() + split.tail.len() <= 1024);
        assert!(split.head.starts_with("HEAD"));
        assert!(split.tail.ends_with("TAIL\n"));
        assert_eq!(split.total, whole.total);
        assert_eq!(split.omitted(), split.tail_start - split.head_end);
        assert!(split.omitted() > 0);
        let gap = log.read(split.head_end, split.omitted(), false)?;
        assert_eq!(gap.output.len(), split.omitted());
        assert_eq!(gap.next_offset, split.tail_start);
        Ok(())
    }

    #[test]
    fn inline_view_never_splits_a_codepoint() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut log = CommandLog::new(dir.path().join("cmd.log"))?;
        log.append("é".repeat(2000).as_bytes())?;
        for budget in [1024, 1025, 2048, 4097] {
            let view = log.inline(budget)?;
            assert!(view.head.len() + view.tail.len() <= budget, "{budget}");
            assert!(view.head.chars().all(|c| c == 'é'), "{budget}");
            assert!(view.tail.chars().all(|c| c == 'é'), "{budget}");
            // 4000 bytes fit in 4097, so only the smaller budgets split.
            assert_eq!(view.truncated, budget < 4000, "{budget}");
        }
        Ok(())
    }

    #[test]
    fn search_reports_matching_lines_and_their_offsets() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut log = CommandLog::new(dir.path().join("cmd.log"))?;
        let mut content = Vec::new();
        content.extend_from_slice(b"first error: one\nsecond\nthird error: two\n");
        let long_line = content.len();
        content.extend_from_slice(&[b'y'; 64]);
        content.extend_from_slice(b"error: early");
        content.extend_from_slice(&[b'z'; SEARCH_LINE_SCANNED]);
        content.push(b'\n');
        let last_line = content.len();
        content.extend_from_slice(b"last error: three");
        log.append(&content)?;

        let found = log.search("error:", 2)?;
        assert_eq!(found.matches.len(), 2);
        assert!(found.more);
        assert_eq!(found.matches[0].offset, 0);
        assert_eq!(found.matches[0].line, "first error: one");
        assert_eq!(found.matches[1].offset, 24);

        let all = log.search("error:", 10)?;
        assert!(!all.more);
        assert_eq!(all.matches.len(), 4);
        // A very long line reports its first bytes and still matches them.
        assert_eq!(all.matches[2].offset, long_line);
        assert!(all.matches[2].line.ends_with('…'));
        // Output without a final newline is a line too.
        assert_eq!(all.matches[3].offset, last_line);
        assert_eq!(all.matches[3].line, "last error: three");
        // An offset pages straight to the match.
        assert!(
            log.read(last_line, 64, false)?
                .output
                .starts_with("last error")
        );
        assert!(log.search("absent", 5)?.matches.is_empty());
        assert!(log.search("", 5)?.matches.is_empty());
        assert_eq!(log.search("error:", 1)?.matches.len(), 1);
        Ok(())
    }

    #[test]
    fn finish_releases_tail_buffer_while_disk_reads_stay_intact() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut log = CommandLog::new(dir.path().join("cmd.log"))?;
        let payload = "alpha beta gamma\n".repeat(4096);
        log.append(payload.as_bytes())?;
        assert!(!log.tail.is_empty());
        assert!(log.tail.capacity() > 0);
        log.finish()?;
        assert!(log.tail.is_empty());
        assert_eq!(log.tail.capacity(), 0);

        let read = log.read(0, 64, false)?;
        assert_eq!(read.output, &payload[..64]);
        let page = log.page(Some(0), 2)?;
        assert_eq!(page.lines[0], "alpha beta gamma");
        let inline = log.inline(256)?;
        assert!(!inline.head.is_empty() && !inline.tail.is_empty());
        let search = log.search("gamma", 5)?;
        assert_eq!(search.matches.len(), 5);
        Ok(())
    }
}
