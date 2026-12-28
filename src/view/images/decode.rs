//! Local image path resolution, bounded decoding, fitting, slicing, and caching.

use super::protocol::{
    ImageProtocol, KittyPlacement, kitty_transmit_png_bytes, kitty_transmit_png_file,
    write_virtual_placeholders,
};
use super::sixel;
use anyhow::Result;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage, imageops};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{File, Metadata};
use std::io::{BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::SystemTime;

const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 32;
const MAX_PADDED_PIXELS: u64 = 2048 * 2048;

/// Resolve a Markdown image destination to a local path, rejecting remote URLs and queries.
pub(crate) fn resolve_local_image_path(dest: &str, root: &Path) -> Option<PathBuf> {
    let dest = dest.trim();
    if dest.is_empty()
        || dest.len() > 4096
        || dest.contains(['?', '#'])
        || dest.chars().any(char::is_control)
    {
        return None;
    }
    if dest.starts_with("file://") {
        let url = reqwest::Url::parse(dest).ok()?;
        let host = url.host_str().unwrap_or("");
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return None;
        }
        return url.to_file_path().ok();
    }
    // Reject remote or non-file URI schemes such as http:, https:, data:, mailto:.
    if let Ok(url) = reqwest::Url::parse(dest)
        && url.scheme() != "file"
    {
        return None;
    }
    let path = Path::new(dest);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else if root.as_os_str().is_empty() {
        None
    } else {
        Some(root.join(path))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ImageFile {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl ImageFile {
    pub(crate) fn at(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        (metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_FILE_BYTES).then(|| {
            Self {
                path: path.to_owned(),
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        })
    }

    fn matches(&self, metadata: &Metadata) -> bool {
        metadata.is_file()
            && metadata.len() == self.len
            && metadata.modified().ok() == self.modified
    }

    fn open_matching(&self) -> Result<File, String> {
        let mut options = File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Avoid blocking the worker if a path is replaced by a FIFO.
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let file = options
            .open(&self.path)
            .map_err(|e| format!("failed to open: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("failed to stat: {e}"))?;
        if !self.matches(&meta) {
            return Err("file changed while loading".into());
        }
        Ok(file)
    }

    pub(crate) fn read_metadata(&self) -> Result<ImageMeta, String> {
        let file = self.open_matching()?;
        let mut reader = ImageReader::new(BufReader::new(file))
            .with_guessed_format()
            .map_err(|e| format!("failed to read: {e}"))?;
        let format = match reader.format() {
            Some(format) => format,
            None => {
                let format = ImageFormat::from_path(&self.path)
                    .map_err(|_| "unsupported image format".to_owned())?;
                reader.set_format(format);
                format
            }
        };
        let format_label = supported_format_label(format)?;
        let mut limits = Limits::default();
        limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
        reader.limits(limits.clone());
        let mut decoder = reader
            .into_decoder()
            .map_err(|e| format!("invalid image: {e}"))?;
        limits
            .reserve(decoder.total_bytes())
            .map_err(|_| "image exceeds decode memory limit".to_owned())?;
        let (mut w, mut h) = decoder.dimensions();
        if let Ok(orientation) = decoder.orientation()
            && matches!(
                orientation,
                Orientation::Rotate90
                    | Orientation::Rotate270
                    | Orientation::Rotate90FlipH
                    | Orientation::Rotate270FlipH
            )
        {
            std::mem::swap(&mut w, &mut h);
        }
        if w == 0 || h == 0 {
            return Err("image has zero dimensions".into());
        }
        Ok(ImageMeta {
            source_size: (w, h),
            format_label,
            file_bytes: self.len,
        })
    }

    pub(crate) fn read_decoded(&self) -> Result<DecodedImage, String> {
        let mut file = self.open_matching()?;
        let mut bytes = vec![0u8; self.len as usize];
        file.read_exact(&mut bytes)
            .map_err(|e| format!("failed to read: {e}"))?;
        let format = image::guess_format(&bytes)
            .or_else(|_| ImageFormat::from_path(&self.path))
            .map_err(|_| "unsupported image format".to_owned())?;
        let format_label = supported_format_label(format)?;
        let mut limits = Limits::default();
        limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
        let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
        reader.limits(limits.clone());
        let mut decoder = reader
            .into_decoder()
            .map_err(|e| format!("invalid image: {e}"))?;
        limits
            .reserve(decoder.total_bytes())
            .map_err(|_| "image exceeds decode memory limit".to_owned())?;
        decoder
            .set_limits(limits)
            .map_err(|e| format!("image exceeds decode limits: {e}"))?;
        let orientation = decoder.orientation().ok();
        let mut img =
            DynamicImage::from_decoder(decoder).map_err(|e| format!("failed to decode: {e}"))?;
        if let Some(orientation) = orientation {
            img.apply_orientation(orientation);
        }
        let source_size = (img.width(), img.height());
        if source_size.0 == 0 || source_size.1 == 0 {
            return Err("image has zero dimensions".into());
        }
        Ok(DecodedImage {
            image: img,
            source_size,
            format_label,
            file_bytes: self.len,
        })
    }
}

fn supported_format_label(format: ImageFormat) -> Result<&'static str, String> {
    match format {
        ImageFormat::Png => Ok("PNG"),
        ImageFormat::Jpeg => Ok("JPEG"),
        ImageFormat::Gif => Ok("GIF"),
        ImageFormat::WebP => Ok("WEBP"),
        _ => Err("unsupported image format".into()),
    }
}

pub(crate) struct DecodedImage {
    pub image: DynamicImage,
    pub source_size: (u32, u32),
    pub format_label: &'static str,
    pub file_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImageMeta {
    pub source_size: (u32, u32),
    pub format_label: &'static str,
    pub file_bytes: u64,
}

impl DecodedImage {
    pub(crate) fn meta(&self) -> ImageMeta {
        ImageMeta {
            source_size: self.source_size,
            format_label: self.format_label,
            file_bytes: self.file_bytes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewKind {
    Inline,
    Overlay,
}

pub(crate) struct TranscriptImage {
    pub protocol: ImageProtocol,
    pub columns: u16,
    pub rows: u16,
    pub pixels: RgbaImage,
    pub cell_height: u32,
}

struct FittedSpec {
    columns: u16,
    rows: u16,
    thumb_w: u32,
    thumb_h: u32,
    cell_width: u32,
    cell_height: u32,
}

/// Match `image::DynamicImage::thumbnail` dimension math so header-only layout
/// sizing is identical to decoded raster sizing.
fn resize_dimensions(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let wratio = f64::from(max_w) / f64::from(width);
    let hratio = f64::from(max_h) / f64::from(height);
    let ratio = f64::min(wratio, hratio);
    let nw = ((f64::from(width) * ratio).round() as u64).max(1);
    let nh = ((f64::from(height) * ratio).round() as u64).max(1);
    if nw > u64::from(u32::MAX) {
        let ratio = f64::from(u32::MAX) / f64::from(width);
        (
            u32::MAX,
            ((f64::from(height) * ratio).round() as u32).max(1),
        )
    } else if nh > u64::from(u32::MAX) {
        let ratio = f64::from(u32::MAX) / f64::from(height);
        (((f64::from(width) * ratio).round() as u32).max(1), u32::MAX)
    } else {
        (nw as u32, nh as u32)
    }
}

fn fit_spec(
    source_size: (u32, u32),
    max_cols: u16,
    max_rows: Option<u16>,
    protocol: ImageProtocol,
    kind: PreviewKind,
    cell_size: Option<(u32, u32)>,
) -> Option<FittedSpec> {
    if max_cols == 0 || max_rows == Some(0) {
        return None;
    }
    // Sixel paints physical pixels; guessing cell dimensions would spill past reserved rows.
    let (cell_width, cell_height) = match protocol {
        ImageProtocol::Sixel => cell_size?,
        ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => cell_size.unwrap_or((8, 16)),
    };
    let (src_w, src_h) = source_size;
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let max_cols_px = u32::from(max_cols).saturating_mul(cell_width);
    let max_rows_px = max_rows.map(|r| u32::from(r).saturating_mul(cell_height));
    let (max_width, max_height) = match (protocol, kind) {
        (ImageProtocol::Sixel, PreviewKind::Inline) => {
            const PIXELS: u32 = 160 * 80;
            const BAND_COLUMNS: u32 = 160 * 80_u32.div_ceil(6);
            let height_at_budget =
                (u64::from(PIXELS) * u64::from(src_h) / u64::from(src_w)).isqrt() as u32;
            let cap_h = 80_u32
                .min(6 * cell_height)
                .min(max_rows_px.unwrap_or(u32::MAX));
            let height = height_at_budget.clamp(1, cap_h).min(src_h);
            let width = (PIXELS / height)
                .min(BAND_COLUMNS / height.div_ceil(6))
                .min(u32::from(max_cols.min(48)).saturating_mul(cell_width));
            (width.max(1), height.max(1))
        }
        (ImageProtocol::Sixel, PreviewKind::Overlay) => {
            let cap_w = max_cols_px.min(480);
            let cap_h = max_rows_px.unwrap_or(320).min(320);
            (cap_w.max(1), cap_h.max(1))
        }
        (_, PreviewKind::Inline) => {
            let ratio = f64::from(src_w) / f64::from(src_h);
            let budget_w = if ratio >= 2.0 {
                768
            } else if ratio >= 1.01 {
                480
            } else {
                400
            };
            let cap_w = max_cols_px.min(budget_w);
            let cap_h = max_rows_px.unwrap_or(400).min(400);
            (cap_w.max(1), cap_h.max(1))
        }
        (_, PreviewKind::Overlay) => {
            let cap_w = max_cols_px.min(1600);
            let cap_h = max_rows_px.unwrap_or(1200).min(1200);
            (cap_w.max(1), cap_h.max(1))
        }
    };

    let (thumb_w, thumb_h) =
        resize_dimensions(src_w, src_h, max_width.min(src_w), max_height.min(src_h));
    let (padded_w, padded_h) = if protocol != ImageProtocol::Sixel {
        let w = thumb_w.next_multiple_of(cell_width);
        let h = thumb_h.next_multiple_of(cell_height);
        if u64::from(w).saturating_mul(u64::from(h)) <= MAX_PADDED_PIXELS {
            (w, h)
        } else {
            (thumb_w, thumb_h)
        }
    } else {
        (thumb_w, thumb_h)
    };
    let columns = (padded_w.div_ceil(cell_width) as u16).max(1).min(max_cols);
    let rows = (padded_h.div_ceil(cell_height) as u16).max(1);
    let rows = max_rows.map_or(rows, |cap| rows.min(cap));
    Some(FittedSpec {
        columns,
        rows,
        thumb_w,
        thumb_h,
        cell_width,
        cell_height,
    })
}

impl TranscriptImage {
    pub(crate) fn fit_inline_size(
        meta: ImageMeta,
        max_cols: u16,
        protocol: ImageProtocol,
        cell_size: Option<(u32, u32)>,
    ) -> Option<(u16, u16)> {
        let spec = fit_spec(
            meta.source_size,
            max_cols,
            None,
            protocol,
            PreviewKind::Inline,
            cell_size,
        )?;
        Some((spec.columns, spec.rows))
    }

    pub(crate) fn fit_from_decoded(
        decoded: &DecodedImage,
        max_cols: u16,
        max_rows: Option<u16>,
        protocol: ImageProtocol,
        kind: PreviewKind,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Arc<Self>> {
        let spec = fit_spec(
            decoded.source_size,
            max_cols,
            max_rows,
            protocol,
            kind,
            cell_size,
        )?;
        let mut pixels = decoded
            .image
            .thumbnail_exact(spec.thumb_w, spec.thumb_h)
            .into_rgba8();
        if protocol != ImageProtocol::Sixel {
            pixels = pad_to_cells(pixels, spec.cell_width, spec.cell_height);
        }
        Some(Arc::new(Self {
            protocol,
            columns: spec.columns,
            rows: spec.rows,
            pixels,
            cell_height: spec.cell_height,
        }))
    }

    /// Encode a vertical slice of this image positioned at 1-based terminal coordinates.
    pub(crate) fn encode_slice(
        &self,
        first_row: usize,
        visible_rows: u16,
        screen_col_1based: usize,
        screen_row_1based: usize,
        placement: KittyPlacement,
        tmux_passthrough: bool,
    ) -> Result<(String, Option<tempfile::NamedTempFile>)> {
        let (top, bottom) = match self.protocol {
            ImageProtocol::Sixel => (
                (first_row as u32).saturating_mul(self.cell_height),
                (first_row as u32)
                    .saturating_add(u32::from(visible_rows))
                    .saturating_mul(self.cell_height),
            ),
            ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => {
                let total_rows = u32::from(self.rows.max(1));
                let px_h = self.pixels.height();
                (
                    (first_row as u32).saturating_mul(px_h) / total_rows,
                    (first_row as u32)
                        .saturating_add(u32::from(visible_rows))
                        .saturating_mul(px_h)
                        / total_rows,
                )
            }
        };
        let top = top.min(self.pixels.height());
        let height = bottom.min(self.pixels.height()).saturating_sub(top);
        if height == 0 {
            return Ok((String::new(), None));
        }
        let cropped =
            imageops::crop_imm(&self.pixels, 0, top, self.pixels.width(), height).to_image();
        let mut out = String::new();
        let _ = write!(out, "\x1b[{screen_row_1based};{screen_col_1based}H");
        let mut temp_file = None;
        match self.protocol {
            ImageProtocol::Kitty => {
                let mut png = Cursor::new(Vec::new());
                DynamicImage::ImageRgba8(cropped).write_to(&mut png, ImageFormat::Png)?;
                let seq = kitty_transmit_png_bytes(
                    png.get_ref(),
                    self.columns,
                    visible_rows,
                    placement,
                    tmux_passthrough,
                );
                out.push_str(&seq);
                if let KittyPlacement::Virtual(id) = placement {
                    write_virtual_placeholders(
                        &mut out,
                        id,
                        screen_col_1based,
                        screen_row_1based,
                        self.columns,
                        visible_rows,
                    );
                }
            }
            ImageProtocol::KittyLocalFile => {
                let mut png = tempfile::Builder::new().suffix(".png").tempfile()?;
                DynamicImage::ImageRgba8(cropped).write_to(&mut png, ImageFormat::Png)?;
                png.flush()?;
                let seq = kitty_transmit_png_file(
                    png.path(),
                    self.columns,
                    visible_rows,
                    placement,
                    tmux_passthrough,
                )?;
                out.push_str(&seq);
                if let KittyPlacement::Virtual(id) = placement {
                    write_virtual_placeholders(
                        &mut out,
                        id,
                        screen_col_1based,
                        screen_row_1based,
                        self.columns,
                        visible_rows,
                    );
                }
                temp_file = Some(png);
            }
            ImageProtocol::Sixel => {
                let sixel_bytes =
                    sixel::encode_rgba(cropped.as_raw(), cropped.width(), cropped.height())?;
                out.push_str(std::str::from_utf8(&sixel_bytes).unwrap_or_default());
            }
        }
        Ok((out, temp_file))
    }
}

/// Pad raster dimensions up to whole terminal cells with transparency so Kitty
/// preserves aspect ratio even when a preview is cropped vertically.
fn pad_to_cells(pixels: RgbaImage, cell_width: u32, cell_height: u32) -> RgbaImage {
    let width = pixels.width().next_multiple_of(cell_width);
    let height = pixels.height().next_multiple_of(cell_height);
    if pixels.dimensions() == (width, height)
        || u64::from(width).saturating_mul(u64::from(height)) > MAX_PADDED_PIXELS
    {
        return pixels;
    }
    let mut canvas = RgbaImage::new(width, height);
    imageops::replace(&mut canvas, &pixels, 0, 0);
    canvas
}

type InlineKey = (u16, ImageProtocol, Option<(u32, u32)>);
type OverlayKey = (u16, u16, ImageProtocol, Option<(u32, u32)>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PollResult {
    pub meta_changed: bool,
    pub pixels_ready: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadKind {
    Meta,
    Pixels,
}

enum LoadPayload {
    Meta(Result<ImageMeta, String>),
    Pixels(Result<DecodedImage, String>),
}

type LoadResult = (PathBuf, Option<ImageFile>, LoadPayload);

struct MetaEntry {
    file: Option<ImageFile>,
    meta: Result<ImageMeta, String>,
}

struct PixelEntry {
    file: Option<ImageFile>,
    decoded: Arc<DecodedImage>,
    fitted_inline: Option<(InlineKey, Arc<TranscriptImage>)>,
    fitted_overlay: Option<(OverlayKey, Arc<TranscriptImage>)>,
}

/// Two-tier asynchronous image cache: unbounded per-session header metadata for
/// stable transcript layout, plus a bounded LRU pixel cache for visible images.
#[derive(Default)]
pub(crate) struct ImageCache {
    meta_entries: HashMap<PathBuf, MetaEntry>,
    pixel_entries: HashMap<PathBuf, PixelEntry>,
    pixel_order: VecDeque<PathBuf>,
    pixel_queue: VecDeque<PathBuf>,
    meta_queue: VecDeque<PathBuf>,
    in_flight: Option<(PathBuf, LoadKind, mpsc::Receiver<LoadResult>)>,
}

impl ImageCache {
    pub(crate) fn is_loading(&self) -> bool {
        self.in_flight.is_some() || !self.pixel_queue.is_empty() || !self.meta_queue.is_empty()
    }

    pub(crate) fn request_meta(&mut self, path: &Path) {
        if let Some(entry) = self.meta_entries.get(path) {
            if entry.file == ImageFile::at(path) {
                return;
            }
            self.meta_entries.remove(path);
            self.pixel_entries.remove(path);
            self.pixel_order.retain(|p| p != path);
        }
        if self.in_flight.as_ref().is_some_and(|(p, _, _)| p == path)
            || self.pixel_queue.iter().any(|p| p == path)
            || self.meta_queue.iter().any(|p| p == path)
        {
            return;
        }
        self.meta_queue.push_back(path.to_path_buf());
        self.pump();
    }

    pub(crate) fn request(&mut self, path: &Path) {
        let current_file = ImageFile::at(path);
        if let Some(entry) = self.pixel_entries.get(path) {
            if entry.file == current_file {
                self.touch_pixel(path);
                return;
            }
            self.pixel_entries.remove(path);
            self.pixel_order.retain(|p| p != path);
            self.meta_entries.remove(path);
        } else if self
            .meta_entries
            .get(path)
            .is_some_and(|entry| entry.file == current_file && entry.meta.is_err())
        {
            return;
        }
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(p, kind, _)| p == path && *kind == LoadKind::Pixels)
            || self.pixel_queue.iter().any(|p| p == path)
        {
            return;
        }
        self.meta_queue.retain(|p| p != path);
        self.pixel_queue.push_back(path.to_path_buf());
        self.pump();
    }

    pub(crate) fn poll(&mut self) -> PollResult {
        let mut result = PollResult::default();
        if let Some((_, _, rx)) = &self.in_flight {
            match rx.try_recv() {
                Ok((path, file, payload)) => {
                    self.in_flight = None;
                    match payload {
                        LoadPayload::Meta(meta) => {
                            let meta_changed = self
                                .meta_entries
                                .get(&path)
                                .is_none_or(|prev| prev.file != file || prev.meta != meta);
                            self.meta_entries.insert(path, MetaEntry { file, meta });
                            result.meta_changed = meta_changed;
                        }
                        LoadPayload::Pixels(decoded) => {
                            let new_meta = decoded
                                .as_ref()
                                .map(DecodedImage::meta)
                                .map_err(Clone::clone);
                            let meta_changed = self
                                .meta_entries
                                .get(&path)
                                .is_none_or(|prev| prev.file != file || prev.meta != new_meta);
                            self.meta_entries.insert(
                                path.clone(),
                                MetaEntry {
                                    file: file.clone(),
                                    meta: new_meta,
                                },
                            );
                            match decoded {
                                Ok(decoded_img) => {
                                    self.insert_pixel(path, file, decoded_img);
                                }
                                Err(_) => {
                                    self.pixel_entries.remove(&path);
                                    self.pixel_order.retain(|p| p != &path);
                                }
                            }
                            result.meta_changed = meta_changed;
                            result.pixels_ready = true;
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.in_flight = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        self.pump();
        result
    }

    pub(crate) fn metadata(&self, path: &Path) -> Option<Result<ImageMeta, &str>> {
        let entry = self.meta_entries.get(path)?;
        Some(match &entry.meta {
            Ok(meta) => Ok(*meta),
            Err(err) => Err(err.as_str()),
        })
    }

    pub(crate) fn fitted_inline(
        &mut self,
        path: &Path,
        max_cols: u16,
        protocol: ImageProtocol,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Arc<TranscriptImage>> {
        let fitted = {
            let entry = self.pixel_entries.get_mut(path)?;
            let key = (max_cols, protocol, cell_size);
            if let Some((cached_key, img)) = &entry.fitted_inline
                && *cached_key == key
            {
                Arc::clone(img)
            } else {
                let img = TranscriptImage::fit_from_decoded(
                    &entry.decoded,
                    max_cols,
                    None,
                    protocol,
                    PreviewKind::Inline,
                    cell_size,
                )?;
                entry.fitted_inline = Some((key, Arc::clone(&img)));
                img
            }
        };
        self.touch_pixel(path);
        Some(fitted)
    }

    pub(crate) fn fitted_overlay(
        &mut self,
        path: &Path,
        max_cols: u16,
        max_rows: u16,
        protocol: ImageProtocol,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Arc<TranscriptImage>> {
        let fitted = {
            let entry = self.pixel_entries.get_mut(path)?;
            let key = (max_cols, max_rows, protocol, cell_size);
            if let Some((cached_key, img)) = &entry.fitted_overlay
                && *cached_key == key
            {
                Arc::clone(img)
            } else {
                let img = TranscriptImage::fit_from_decoded(
                    &entry.decoded,
                    max_cols,
                    Some(max_rows),
                    protocol,
                    PreviewKind::Overlay,
                    cell_size,
                )?;
                entry.fitted_overlay = Some((key, Arc::clone(&img)));
                img
            }
        };
        self.touch_pixel(path);
        Some(fitted)
    }

    fn touch_pixel(&mut self, path: &Path) {
        if self.pixel_order.back().map(PathBuf::as_path) != Some(path) {
            self.pixel_order.retain(|p| p != path);
            self.pixel_order.push_back(path.to_path_buf());
        }
    }

    fn insert_pixel(&mut self, path: PathBuf, file: Option<ImageFile>, decoded: DecodedImage) {
        if !self.pixel_entries.contains_key(&path)
            && self.pixel_entries.len() >= MAX_CACHE_ENTRIES
            && let Some(oldest) = self.pixel_order.pop_front()
        {
            self.pixel_entries.remove(&oldest);
        }
        self.pixel_order.retain(|p| p != &path);
        self.pixel_order.push_back(path.clone());
        self.pixel_entries.insert(
            path,
            PixelEntry {
                file,
                decoded: Arc::new(decoded),
                fitted_inline: None,
                fitted_overlay: None,
            },
        );
    }

    fn pump(&mut self) {
        if self.in_flight.is_some() {
            return;
        }
        let (path, kind) = if let Some(path) = self.pixel_queue.pop_front() {
            (path, LoadKind::Pixels)
        } else if let Some(path) = self.meta_queue.pop_front() {
            (path, LoadKind::Meta)
        } else {
            return;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let worker_path = path.clone();
        if std::thread::Builder::new()
            .name("nexi-image-decode".into())
            .spawn(move || {
                let file = ImageFile::at(&worker_path);
                let payload = match kind {
                    LoadKind::Meta => LoadPayload::Meta(match &file {
                        Some(info) => info.read_metadata(),
                        None => Err("file is missing, unreadable, or too large".into()),
                    }),
                    LoadKind::Pixels => LoadPayload::Pixels(match &file {
                        Some(info) => info.read_decoded(),
                        None => Err("file is missing, unreadable, or too large".into()),
                    }),
                };
                let _ = tx.send((worker_path, file, payload));
            })
            .is_ok()
        {
            self.in_flight = Some((path, kind, rx));
        }
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&mut self, path: PathBuf, decoded: DecodedImage) {
        let file = ImageFile::at(&path);
        let meta = Ok(decoded.meta());
        self.meta_entries.insert(
            path.clone(),
            MetaEntry {
                file: file.clone(),
                meta,
            },
        );
        self.insert_pixel(path, file, decoded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn write_test_png(path: &Path, width: u32, height: u32) {
        let img = RgbaImage::from_pixel(width, height, Rgba([20, 140, 220, 255]));
        DynamicImage::ImageRgba8(img)
            .save_with_format(path, ImageFormat::Png)
            .unwrap();
    }

    #[test]
    fn resolves_local_and_rejects_remote_image_paths() {
        let root = Path::new("/work/project");
        assert_eq!(
            resolve_local_image_path("out/chart.png", root),
            Some(PathBuf::from("/work/project/out/chart.png"))
        );
        assert_eq!(
            resolve_local_image_path("/tmp/demo.png", root),
            Some(PathBuf::from("/tmp/demo.png"))
        );
        assert_eq!(
            resolve_local_image_path("file:///tmp/demo.png", root),
            Some(PathBuf::from("/tmp/demo.png"))
        );
        assert_eq!(
            resolve_local_image_path("file://localhost/tmp/demo.png", root),
            Some(PathBuf::from("/tmp/demo.png"))
        );
        assert!(resolve_local_image_path("file://remote.example/a.png", root).is_none());
        assert!(resolve_local_image_path("https://example.org/a.png", root).is_none());
        assert!(resolve_local_image_path("http://example.org/a.png", root).is_none());
        assert!(resolve_local_image_path("data:image/png;base64,AA==", root).is_none());
        assert!(resolve_local_image_path("out/a.png?token=1", root).is_none());
        assert!(resolve_local_image_path("out/a.png#frag", root).is_none());
        assert!(resolve_local_image_path("", root).is_none());
    }

    #[test]
    fn decodes_fits_pads_and_slices_png_for_kitty_and_sixel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.png");
        write_test_png(&path, 120, 60);

        let file = ImageFile::at(&path).unwrap();
        let decoded = file.read_decoded().unwrap();
        assert_eq!(decoded.source_size, (120, 60));
        assert_eq!(decoded.format_label, "PNG");

        let kitty = TranscriptImage::fit_from_decoded(
            &decoded,
            40,
            None,
            ImageProtocol::Kitty,
            PreviewKind::Inline,
            Some((8, 16)),
        )
        .unwrap();
        assert_eq!(kitty.pixels.width() % 8, 0);
        assert_eq!(kitty.pixels.height() % 16, 0);
        assert_eq!(kitty.columns, 15);
        assert_eq!(kitty.rows, 4);

        let (slice, tmp) = kitty
            .encode_slice(1, 2, 5, 10, KittyPlacement::Cursor(42), false)
            .unwrap();
        assert!(tmp.is_none());
        assert!(slice.starts_with("\x1b[10;5H\x1b_Ga=T,t=d,f=100,c=15,r=2,q=2,i=42,"));

        // Sixel requires known cell size.
        assert!(
            TranscriptImage::fit_from_decoded(
                &decoded,
                40,
                None,
                ImageProtocol::Sixel,
                PreviewKind::Inline,
                None,
            )
            .is_none()
        );
        let sixel_img = TranscriptImage::fit_from_decoded(
            &decoded,
            40,
            None,
            ImageProtocol::Sixel,
            PreviewKind::Inline,
            Some((8, 16)),
        )
        .unwrap();
        let (sixel_seq, _) = sixel_img
            .encode_slice(0, sixel_img.rows, 5, 2, KittyPlacement::Cursor(1), false)
            .unwrap();
        assert!(sixel_seq.starts_with("\x1b[2;5H\x1bP9;1;0q"));
    }

    #[test]
    fn cache_loads_and_revalidates_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.png");
        write_test_png(&path, 32, 32);

        let mut cache = ImageCache::default();
        cache.request(&path);
        assert!(cache.is_loading());
        for _ in 0..100 {
            if cache.poll().pixels_ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(matches!(cache.metadata(&path), Some(Ok(_))));
        assert!(
            cache
                .fitted_inline(&path, 40, ImageProtocol::Kitty, Some((8, 16)))
                .is_some()
        );

        let missing = dir.path().join("missing.png");
        cache.request(&missing);
        for _ in 0..100 {
            if cache.poll().pixels_ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(matches!(cache.metadata(&missing), Some(Err(_))));
    }

    #[test]
    fn metadata_and_fit_inline_size_match_decoded_across_aspect_ratios() {
        let dir = tempfile::tempdir().unwrap();
        for (idx, (w, h)) in [(120u32, 60u32), (80, 120), (300, 100), (64, 64)]
            .into_iter()
            .enumerate()
        {
            let path = dir.path().join(format!("aspect_{idx}.png"));
            write_test_png(&path, w, h);
            let file = ImageFile::at(&path).unwrap();
            let meta = file.read_metadata().unwrap();
            let decoded = file.read_decoded().unwrap();
            assert_eq!(meta, decoded.meta());

            for protocol in [ImageProtocol::Kitty, ImageProtocol::Sixel] {
                for max_cols in [12u16, 40, 80] {
                    let expected = TranscriptImage::fit_from_decoded(
                        &decoded,
                        max_cols,
                        None,
                        protocol,
                        PreviewKind::Inline,
                        Some((8, 16)),
                    )
                    .map(|img| (img.columns, img.rows));
                    let actual =
                        TranscriptImage::fit_inline_size(meta, max_cols, protocol, Some((8, 16)));
                    assert_eq!(
                        actual, expected,
                        "mismatch for {w}x{h} protocol={protocol:?} max_cols={max_cols}"
                    );
                }
            }
        }
    }

    #[test]
    fn cache_keeps_all_metadata_and_lru_bounds_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let total = MAX_CACHE_ENTRIES + 8;
        let paths: Vec<PathBuf> = (0..total)
            .map(|i| {
                let path = dir.path().join(format!("img_{i:02}.png"));
                write_test_png(&path, 24, 24);
                path
            })
            .collect();

        let mut cache = ImageCache::default();
        for path in &paths {
            cache.request_meta(path);
        }
        for _ in 0..500 {
            if !cache.is_loading() {
                break;
            }
            let _ = cache.poll();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!cache.is_loading());
        for path in &paths {
            assert!(
                matches!(cache.metadata(path), Some(Ok(_))),
                "missing metadata for {}",
                path.display()
            );
        }
        assert!(cache.pixel_entries.is_empty());

        // Fill pixel cache to capacity.
        for path in &paths[..MAX_CACHE_ENTRIES] {
            cache.request(path);
        }
        for _ in 0..500 {
            if !cache.is_loading() {
                break;
            }
            let _ = cache.poll();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(cache.pixel_entries.len(), MAX_CACHE_ENTRIES);

        // Touch entry 0 so entry 1 becomes least recently used.
        assert!(
            cache
                .fitted_inline(&paths[0], 40, ImageProtocol::Kitty, Some((8, 16)))
                .is_some()
        );
        cache.request(&paths[MAX_CACHE_ENTRIES]);
        for _ in 0..200 {
            if !cache.is_loading() {
                break;
            }
            let _ = cache.poll();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(cache.pixel_entries.len(), MAX_CACHE_ENTRIES);
        assert!(
            cache.pixel_entries.contains_key(&paths[0]),
            "LRU touch should keep entry 0 cached"
        );
        assert!(
            !cache.pixel_entries.contains_key(&paths[1]),
            "entry 1 should have been evicted"
        );
        assert!(cache.pixel_entries.contains_key(&paths[MAX_CACHE_ENTRIES]));
        for path in &paths {
            assert!(matches!(cache.metadata(path), Some(Ok(_))));
        }
    }
}
