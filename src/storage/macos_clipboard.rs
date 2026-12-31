//! macOS clipboard reader that avoids `-[NSPasteboard dataForType:]`.
//!
//! Calling `dataForType:` on the pasteboard triggers AppKit's automatic type
//! conversion (`NSPasteboard(NSTypeConversion)` -> `ImageIO`). When
//! `DYLD_LIBRARY_PATH` contains `/opt/homebrew/lib`, dyld can resolve
//! `ImageIO`'s `libPng.dylib` to Homebrew's `libpng16.16.dylib` on a
//! case-insensitive filesystem, crashing the process with `SIGBUS`.
//! Reading only the raw bytes for UTIs declared on each `NSPasteboardItem` and
//! decoding them in pure Rust avoids `ImageIO` entirely.

use anyhow::{Result, bail};
use arboard::ImageData;
use image::ImageFormat;
use objc2::{
    ClassType, msg_send,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::{
    NSPasteboard, NSPasteboardItem, NSPasteboardType, NSPasteboardTypeFileURL, NSPasteboardTypePNG,
    NSPasteboardTypeString, NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSString, NSURL};
use std::{
    fs,
    io::{Cursor, Read},
    path::PathBuf,
};

const MAX_CLIPBOARD_FILE_BYTES: u64 = 64 * 1024 * 1024;
const HEADER_PEEK_BYTES: usize = 16;

pub(crate) enum ClipboardPayload {
    Png(Vec<u8>),
    Rgba(ImageData<'static>),
    Text(String),
}

pub(crate) fn read() -> Result<ClipboardPayload> {
    // `generalPasteboard` can return nil in edge-case daemon environments.
    let pasteboard: Option<Retained<NSPasteboard>> =
        unsafe { msg_send![NSPasteboard::class(), generalPasteboard] };
    let Some(pasteboard) = pasteboard else {
        bail!("Desktop clipboard unavailable");
    };
    read_pasteboard(&pasteboard)
}

fn read_pasteboard(pasteboard: &NSPasteboard) -> Result<ClipboardPayload> {
    autoreleasepool(|_| {
        let Some(items) = pasteboard.pasteboardItems() else {
            bail!("The clipboard contains no image or text");
        };

        // Pass 1: inspect declared image representations and image file URLs.
        for item in &items {
            if let Some(payload) = read_item_image(&item) {
                return Ok(payload);
            }
        }

        // Pass 2: fall back to plain text declared on any item.
        let string_type = unsafe { NSPasteboardTypeString };
        for item in &items {
            if item_has_type(&item, string_type)
                && let Some(text) = item.stringForType(string_type)
            {
                return Ok(ClipboardPayload::Text(text.to_string()));
            }
        }

        bail!("The clipboard contains no image or text");
    })
}

fn read_item_image(item: &NSPasteboardItem) -> Option<ClipboardPayload> {
    let png_type = unsafe { NSPasteboardTypePNG };
    if item_has_type(item, png_type)
        && let Some(data) = item.dataForType(png_type)
        && let Some(payload) = decode_image_bytes(data.to_vec(), ImageFormat::Png)
    {
        return Some(payload);
    }

    let file_url_type = unsafe { NSPasteboardTypeFileURL };
    if item_has_type(item, file_url_type) {
        // Finder attaches a generic icon TIFF alongside file URLs, so never
        // fall back to other raster UTIs on the same item.
        return read_item_file_url_image(item, file_url_type);
    }

    let tiff_type = unsafe { NSPasteboardTypeTIFF };
    if item_has_type(item, tiff_type)
        && let Some(data) = item.dataForType(tiff_type)
        && let Some(payload) = decode_image_bytes(data.to_vec(), ImageFormat::Tiff)
    {
        return Some(payload);
    }

    for (uti, format) in [
        ("public.jpeg", ImageFormat::Jpeg),
        ("org.webmproject.webp", ImageFormat::WebP),
        ("com.compuserve.gif", ImageFormat::Gif),
    ] {
        let ns_uti = NSString::from_str(uti);
        if item_has_type(item, &ns_uti)
            && let Some(data) = item.dataForType(&ns_uti)
            && let Some(payload) = decode_image_bytes(data.to_vec(), format)
        {
            return Some(payload);
        }
    }

    None
}

fn read_item_file_url_image(
    item: &NSPasteboardItem,
    file_url_type: &NSPasteboardType,
) -> Option<ClipboardPayload> {
    let url_str = item.stringForType(file_url_type)?;
    let url = NSURL::URLWithString(&url_str)?;
    let file_url = url.filePathURL()?;
    let path = PathBuf::from(file_url.path()?.to_string());

    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CLIPBOARD_FILE_BYTES {
        return None;
    }

    let mut file = fs::File::open(&path).ok()?;
    let mut header = [0u8; HEADER_PEEK_BYTES];
    let n = file.read(&mut header).ok()?;
    let format = image::guess_format(&header[..n]).ok()?;
    if !matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Tiff
    ) {
        return None;
    }
    drop(file);

    let bytes = fs::read(&path).ok()?;
    decode_image_bytes(bytes, format)
}

fn item_has_type(item: &NSPasteboardItem, target: &NSPasteboardType) -> bool {
    let target = target.to_string();
    item.types().iter().any(|ty| ty.to_string() == target)
}

fn decode_image_bytes(bytes: Vec<u8>, format: ImageFormat) -> Option<ClipboardPayload> {
    let decoded = image::load_from_memory_with_format(&bytes, format).ok()?;
    if format == ImageFormat::Png {
        let is_animated = png::Decoder::new(Cursor::new(&bytes))
            .read_info()
            .ok()
            .is_some_and(|reader| reader.info().animation_control().is_some());
        if !is_animated {
            return Some(ClipboardPayload::Png(bytes));
        }
    }

    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    Some(ClipboardPayload::Rgba(ImageData {
        width: width as usize,
        height: height as usize,
        bytes: rgba.into_raw().into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Paste;
    use crate::storage::SessionDir;
    use chrono::Local;
    use objc2::{Message, runtime::ProtocolObject};
    use objc2_app_kit::NSPasteboardWriting;
    use objc2_foundation::{NSArray, NSData};
    use std::sync::{Mutex, MutexGuard};

    // Serialize AppKit unique pasteboard creation/release across test threads.
    static TEST_PASTEBOARD_LOCK: Mutex<()> = Mutex::new(());

    struct TestPasteboard {
        _guard: MutexGuard<'static, ()>,
        pasteboard: Retained<NSPasteboard>,
    }

    impl TestPasteboard {
        fn new() -> Self {
            let guard = TEST_PASTEBOARD_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let pasteboard = NSPasteboard::pasteboardWithUniqueName();
            pasteboard.clearContents();
            Self {
                _guard: guard,
                pasteboard,
            }
        }

        fn write_item(&self, item: &NSPasteboardItem) {
            self.pasteboard.clearContents();
            let obj: Retained<ProtocolObject<dyn NSPasteboardWriting>> =
                ProtocolObject::from_retained(item.retain());
            let array = NSArray::from_retained_slice(&[obj]);
            assert!(self.pasteboard.writeObjects(&array));
        }
    }

    impl Drop for TestPasteboard {
        fn drop(&mut self) {
            let _: () = unsafe { msg_send![&*self.pasteboard, releaseGlobally] };
        }
    }

    fn encode_test_image(rgba: [u8; 4], format: ImageFormat) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba));
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn raw_png_round_trips_bytes_and_saves_to_session() {
        let pb = TestPasteboard::new();
        let png_bytes = encode_test_image([255, 0, 128, 255], ImageFormat::Png);

        let item = NSPasteboardItem::new();
        let data = NSData::with_bytes(&png_bytes);
        assert!(item.setData_forType(&data, unsafe { NSPasteboardTypePNG }));
        pb.write_item(&item);

        let ClipboardPayload::Png(read_bytes) = read_pasteboard(&pb.pasteboard).unwrap() else {
            panic!("expected PNG payload");
        };
        assert_eq!(read_bytes, png_bytes);

        let temp = tempfile::tempdir().unwrap();
        let mut session = SessionDir::pending(temp.path(), Local::now().date_naive());
        let Paste::Image { number, path } = session.save_png_bytes(&read_bytes).unwrap() else {
            panic!("expected saved image");
        };
        assert_eq!(number, 1);
        assert_eq!(fs::read(&path).unwrap(), png_bytes);
    }

    #[test]
    fn raw_tiff_decodes_in_pure_rust() {
        let pb = TestPasteboard::new();
        let pixel = [10, 200, 30, 255];
        let tiff_bytes = encode_test_image(pixel, ImageFormat::Tiff);

        let item = NSPasteboardItem::new();
        let data = NSData::with_bytes(&tiff_bytes);
        assert!(item.setData_forType(&data, unsafe { NSPasteboardTypeTIFF }));
        pb.write_item(&item);

        let ClipboardPayload::Rgba(image) = read_pasteboard(&pb.pasteboard).unwrap() else {
            panic!("expected RGBA payload");
        };
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 2);
        assert_eq!(&image.bytes[..4], &pixel);
    }

    #[test]
    fn raw_jpeg_decodes_in_pure_rust() {
        let pb = TestPasteboard::new();
        let jpeg_bytes = encode_test_image([240, 20, 20, 255], ImageFormat::Jpeg);

        let item = NSPasteboardItem::new();
        let data = NSData::with_bytes(&jpeg_bytes);
        assert!(item.setData_forType(&data, &NSString::from_str("public.jpeg")));
        pb.write_item(&item);

        let ClipboardPayload::Rgba(image) = read_pasteboard(&pb.pasteboard).unwrap() else {
            panic!("expected RGBA payload");
        };
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 2);
        assert_eq!(image.bytes.len(), 2 * 2 * 4);
    }

    #[test]
    fn file_url_image_with_spaces_prefers_file_over_decoy_tiff_and_text() {
        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("test photo.png");
        let png_bytes = encode_test_image([0, 128, 255, 255], ImageFormat::Png);
        fs::write(&file_path, &png_bytes).unwrap();

        let decoy_tiff = encode_test_image([255, 255, 0, 255], ImageFormat::Tiff);
        let file_url = NSURL::fileURLWithPath(&NSString::from_str(&file_path.to_string_lossy()));
        let url_string = file_url.absoluteString().unwrap();

        let pb = TestPasteboard::new();
        let item = NSPasteboardItem::new();
        assert!(item.setString_forType(&url_string, unsafe { NSPasteboardTypeFileURL }));
        assert!(
            item.setData_forType(&NSData::with_bytes(&decoy_tiff), unsafe {
                NSPasteboardTypeTIFF
            })
        );
        assert!(
            item.setString_forType(&NSString::from_str("test photo.png"), unsafe {
                NSPasteboardTypeString
            })
        );
        pb.write_item(&item);

        let ClipboardPayload::Png(read_bytes) = read_pasteboard(&pb.pasteboard).unwrap() else {
            panic!("expected PNG payload from file URL");
        };
        assert_eq!(read_bytes, png_bytes);
    }

    #[test]
    fn non_image_file_url_skips_decoy_tiff_and_returns_text() {
        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("notes.txt");
        fs::write(&file_path, b"hello world").unwrap();

        let decoy_tiff = encode_test_image([255, 255, 0, 255], ImageFormat::Tiff);
        let file_url = NSURL::fileURLWithPath(&NSString::from_str(&file_path.to_string_lossy()));
        let url_string = file_url.absoluteString().unwrap();

        let pb = TestPasteboard::new();
        let item = NSPasteboardItem::new();
        assert!(item.setString_forType(&url_string, unsafe { NSPasteboardTypeFileURL }));
        assert!(
            item.setData_forType(&NSData::with_bytes(&decoy_tiff), unsafe {
                NSPasteboardTypeTIFF
            })
        );
        assert!(
            item.setString_forType(&NSString::from_str("notes.txt"), unsafe {
                NSPasteboardTypeString
            })
        );
        pb.write_item(&item);

        let ClipboardPayload::Text(text) = read_pasteboard(&pb.pasteboard).unwrap() else {
            panic!("expected text payload for non-image file URL");
        };
        assert_eq!(text, "notes.txt");
    }

    #[test]
    fn plain_text_returns_text_payload() {
        let pb = TestPasteboard::new();
        let item = NSPasteboardItem::new();
        assert!(
            item.setString_forType(&NSString::from_str("copied text"), unsafe {
                NSPasteboardTypeString
            })
        );
        pb.write_item(&item);

        let ClipboardPayload::Text(text) = read_pasteboard(&pb.pasteboard).unwrap() else {
            panic!("expected text payload");
        };
        assert_eq!(text, "copied text");
    }

    #[test]
    fn empty_pasteboard_returns_error() {
        let pb = TestPasteboard::new();
        let error = read_pasteboard(&pb.pasteboard)
            .err()
            .expect("expected error on empty pasteboard");
        assert!(
            error
                .to_string()
                .contains("The clipboard contains no image or text"),
            "{error}"
        );
    }
}
