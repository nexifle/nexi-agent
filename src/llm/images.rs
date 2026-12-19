//! Attach checks for images returned by the `read` tool.
//!
//! A tool-returned image travels to the provider as a base64 data URL, so the
//! host verifies the bytes before the model sees them. The header must give
//! both dimensions, neither side may pass [`MAX_IMAGE_SIDE`], the image must
//! be a still frame and its encoded form must stay within
//! [`MAX_ENCODED_IMAGE_BYTES`]. Only headers are read: no pixel is decoded and
//! no extra dependency is needed. Every parser bounds-checks its input and
//! reports an unverifiable image instead of panicking.

/// Largest accepted width or height of an attached image, in pixels.
pub(crate) const MAX_IMAGE_SIDE: u32 = 8000;

/// Largest accepted base64-encoded attachment size, in bytes.
pub(crate) const MAX_ENCODED_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// PNG file signature.
const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Offset just past the PNG IHDR chunk: signature (8), length (4), type (4),
/// header data (13) and CRC (4).
const PNG_IHDR_END: usize = 8 + 4 + 4 + 13 + 4;

/// Start of image marker that opens every JPEG stream.
const JPEG_SOI: &[u8] = &[0xFF, 0xD8];

/// GIF version headers.
const GIF_MAGICS: [&[u8]; 2] = [b"GIF87a", b"GIF89a"];

/// RIFF container signature and the WebP form type inside it.
const RIFF_MAGIC: &[u8] = b"RIFF";
const WEBP_FORM: &[u8] = b"WEBP";

/// Why an image stays a text-only result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The header was missing, truncated or malformed, or a side is zero.
    Unverified,
    /// A side is above [`MAX_IMAGE_SIDE`].
    Oversize { width: u32, height: u32 },
    /// A GIF with several frames, an APNG or an animated WebP.
    Animated,
    /// The base64 form would be above [`MAX_ENCODED_IMAGE_BYTES`].
    Encoded { encoded: usize },
}

impl Refusal {
    /// What was refused, phrased to follow `not attached: `.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Unverified => "its dimensions could not be verified".to_owned(),
            Self::Oversize { width, height } => format!(
                "dimensions {width}x{height} exceed the {MAX_IMAGE_SIDE} pixel per side limit"
            ),
            Self::Animated => "the image is animated".to_owned(),
            Self::Encoded { encoded } => {
                format!("the base64 encoded size {encoded} exceeds the 5 MiB attach limit")
            }
        }
    }

    /// What the model can do next.
    pub(crate) fn advice(&self) -> &'static str {
        match self {
            Self::Animated => "Save a still frame as PNG and read that file.",
            Self::Oversize { .. } | Self::Encoded { .. } => {
                "Save a smaller copy and read that file."
            }
            Self::Unverified => "Save a PNG copy and read that file.",
        }
    }
}

/// Checks one image against the attach limits.
///
/// Returns the model-facing refusal text for an image that stays a text-only
/// result, and `None` when the image may be attached unchanged.
pub(crate) fn refusal(media_type: &'static str, bytes: &[u8]) -> Option<String> {
    let refusal = check(bytes)?;
    Some(format!(
        "Image {media_type}, {} bytes, not attached: {}. {}",
        bytes.len(),
        refusal.reason(),
        refusal.advice()
    ))
}

/// Returns the first limit `bytes` breaks, or `None` for an attachable image.
fn check(bytes: &[u8]) -> Option<Refusal> {
    let Some(info) = inspect(bytes) else {
        return Some(Refusal::Unverified);
    };
    if info.width == 0 || info.height == 0 {
        return Some(Refusal::Unverified);
    }
    if info.width > MAX_IMAGE_SIDE || info.height > MAX_IMAGE_SIDE {
        return Some(Refusal::Oversize {
            width: info.width,
            height: info.height,
        });
    }
    if info.animated {
        return Some(Refusal::Animated);
    }
    let encoded = encoded_len(bytes.len());
    if encoded > MAX_ENCODED_IMAGE_BYTES {
        return Some(Refusal::Encoded { encoded });
    }
    None
}

/// Padded base64 length of `len` raw bytes.
fn encoded_len(len: usize) -> usize {
    len.div_ceil(3).saturating_mul(4)
}

/// Dimensions and animation state read from an image header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImageInfo {
    width: u32,
    height: u32,
    animated: bool,
}

/// Reads the header of `bytes` according to its magic.
///
/// `None` means the format is unknown or the header is truncated or
/// malformed.
fn inspect(bytes: &[u8]) -> Option<ImageInfo> {
    if bytes.starts_with(PNG_MAGIC) {
        png(bytes)
    } else if bytes.starts_with(JPEG_SOI) {
        jpeg(bytes)
    } else if GIF_MAGICS.iter().any(|magic| bytes.starts_with(magic)) {
        gif(bytes)
    } else if bytes.starts_with(RIFF_MAGIC) && bytes.get(8..12) == Some(WEBP_FORM) {
        webp(bytes)
    } else {
        None
    }
}

/// Reads a PNG whose IHDR chunk opens the file.
fn png(bytes: &[u8]) -> Option<ImageInfo> {
    if bytes.len() < PNG_IHDR_END {
        return None;
    }
    if be_u32(bytes, 8)? != 13 || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    Some(ImageInfo {
        width: be_u32(bytes, 16)?,
        height: be_u32(bytes, 20)?,
        animated: png_animation_control(bytes),
    })
}

/// Walks the chunk headers after IHDR looking for an APNG animation control
/// chunk. A chunk that does not fit stops the walk: no further chunk can be
/// read, so no animation can follow it.
fn png_animation_control(bytes: &[u8]) -> bool {
    let mut at = PNG_IHDR_END;
    while let Some(head) = at.checked_add(8).and_then(|end| bytes.get(at..end)) {
        let kind = &head[4..8];
        if kind == b"acTL" {
            return true;
        }
        if kind == b"IEND" {
            return false;
        }
        let Ok(size) = usize::try_from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]))
        else {
            return false;
        };
        let Some(next) = at
            .checked_add(8)
            .and_then(|p| p.checked_add(size))
            .and_then(|p| p.checked_add(4))
        else {
            return false;
        };
        at = next;
    }
    false
}

/// Reads the frame header of a JPEG, skipping every segment before it.
fn jpeg(bytes: &[u8]) -> Option<ImageInfo> {
    let mut at = JPEG_SOI.len();
    loop {
        // Fill bytes: any number of 0xFF may precede the marker.
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        while bytes.get(at) == Some(&0xFF) {
            at += 1;
        }
        let marker = *bytes.get(at)?;
        at += 1;
        match marker {
            // Stuffed byte, a second SOI or EOI, or the start of scan: none of
            // these may appear before the frame header.
            0x00 | 0xD8 | 0xD9 | 0xDA => return None,
            // Standalone markers carry no length.
            0x01 | 0xD0..=0xD7 => {}
            // SOF0..SOF15 except DHT (C4), JPG (C8) and DAC (CC).
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                // Length (2), precision (1), height (2), width (2).
                if usize::from(be_u16(bytes, at)?) < 7 {
                    return None;
                }
                return Some(ImageInfo {
                    width: u32::from(be_u16(bytes, at + 5)?),
                    height: u32::from(be_u16(bytes, at + 3)?),
                    animated: false,
                });
            }
            _ => {
                // Every other segment starts with a length that counts its
                // own two bytes.
                let length = usize::from(be_u16(bytes, at)?);
                if length < 2 {
                    return None;
                }
                at = at.checked_add(length)?;
            }
        }
    }
}

/// Reads the logical screen descriptor of a GIF and counts its frames.
fn gif(bytes: &[u8]) -> Option<ImageInfo> {
    let width = u32::from(le_u16(bytes, 6)?);
    let height = u32::from(le_u16(bytes, 8)?);
    let packed = *bytes.get(10)?;
    let mut at = 13_usize;
    if packed & 0x80 != 0 {
        // A global color table follows the logical screen descriptor.
        at = at.checked_add(3usize << ((packed & 0x07) + 1))?;
    }
    if at > bytes.len() {
        return None;
    }
    let mut frames = 0_u32;
    let mut animated = false;
    // A file that ends on a block boundary holds no further frame.
    while let Some(&introducer) = bytes.get(at) {
        match introducer {
            // Trailer.
            0x3B => break,
            // Some encoders leave a stray zero byte before the trailer.
            0x00 => at += 1,
            // Extension: a label, then length-prefixed sub-blocks.
            0x21 => {
                bytes.get(at + 1)?;
                at = skip_sub_blocks(bytes, at + 2)?;
            }
            // Image descriptor: nine header bytes, an optional local color
            // table, the LZW code size and the data sub-blocks.
            0x2C => {
                frames += 1;
                if frames > 1 {
                    animated = true;
                    break;
                }
                let packed = *bytes.get(at + 9)?;
                let mut next = at + 10;
                if packed & 0x80 != 0 {
                    next = next.checked_add(3usize << ((packed & 0x07) + 1))?;
                }
                bytes.get(next)?;
                at = skip_sub_blocks(bytes, next + 1)?;
            }
            _ => return None,
        }
    }
    Some(ImageInfo {
        width,
        height,
        animated,
    })
}

/// Skips a chain of length-prefixed sub-blocks and returns the offset just
/// past the terminating zero-length block.
fn skip_sub_blocks(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let length = usize::from(*bytes.get(at)?);
        if length == 0 {
            return at.checked_add(1);
        }
        at = at.checked_add(1)?.checked_add(length)?;
    }
}

/// Reads a WebP canvas or frame header.
fn webp(bytes: &[u8]) -> Option<ImageInfo> {
    let mut at = 12_usize;
    let mut canvas = None;
    let mut frame = None;
    let mut animated = false;
    while let Some(head) = at.checked_add(8).and_then(|end| bytes.get(at..end)) {
        let size =
            usize::try_from(u32::from_le_bytes([head[4], head[5], head[6], head[7]])).ok()?;
        let kind = &head[0..4];
        let payload_at = at + 8;
        let payload_end = payload_at.checked_add(size)?;
        // Chunks are padded to an even size.
        let next = payload_end.checked_add(size & 1)?;
        if kind == b"VP8X" {
            let payload = bytes.get(payload_at..payload_end)?;
            if payload.len() < 10 {
                return None;
            }
            // Bit 1 of the flags marks an animated canvas.
            if payload[0] & 0x02 != 0 {
                animated = true;
            }
            // The canvas holds width-1 and height-1 as 24-bit values.
            canvas = Some((le_u24(payload, 4)? + 1, le_u24(payload, 7)? + 1));
        } else if kind == b"ANIM" {
            animated = true;
        } else if kind == b"VP8 " {
            let payload = bytes.get(payload_at..payload_end)?;
            // Three frame-tag bytes, the key-frame start code, then a 14-bit
            // width and height in little-endian 16-bit values.
            if payload.len() < 10 || payload[3..6] != [0x9D, 0x01, 0x2A] {
                return None;
            }
            frame = Some((
                u32::from(le_u16(payload, 6)?) & 0x3FFF,
                u32::from(le_u16(payload, 8)?) & 0x3FFF,
            ));
        } else if kind == b"VP8L" {
            let payload = bytes.get(payload_at..payload_end)?;
            // Signature byte, then 14 bits of width-1 and 14 bits of
            // height-1 in a little-endian 32-bit value.
            if payload.len() < 5 || payload[0] != 0x2F {
                return None;
            }
            let bits = le_u32(payload, 1)?;
            frame = Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1));
        }
        at = next;
    }
    let (width, height) = canvas.or(frame)?;
    Some(ImageInfo {
        width,
        height,
        animated,
    })
}

fn be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let slice = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn le_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let slice = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn le_u24(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at.checked_add(3)?)?;
    Some(u32::from(slice[0]) | (u32::from(slice[1]) << 8) | (u32::from(slice[2]) << 16))
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::from(PNG_MAGIC);
        out.extend_from_slice(&13_u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        // Bit depth, color type, compression, filter and interlace method.
        out.extend_from_slice(&[8, 2, 0, 0, 0]);
        out.extend_from_slice(&[0; 4]);
        out
    }

    fn png_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out.extend_from_slice(&[0; 4]);
        out
    }

    fn gif_header(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::from(b"GIF89a".as_slice());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        // Packed fields: no global color table, background and aspect ratio.
        out.extend_from_slice(&[0, 0, 0]);
        out
    }

    fn gif_image(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0x2C];
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        // No local color table, two-bit LZW code size, one data sub-block.
        out.push(0);
        out.push(2);
        out.extend_from_slice(&[0x02, 0x51, 0x4C]);
        out.push(0);
        out
    }

    fn gif_extension(label: u8, data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x21, label, data.len() as u8];
        out.extend_from_slice(data);
        out.push(0);
        out
    }

    fn animated_gif() -> Vec<u8> {
        let mut out = gif_header(2, 2);
        out.extend_from_slice(&gif_image(2, 2));
        out.extend_from_slice(&gif_image(2, 2));
        out.push(0x3B);
        out
    }

    fn still_gif() -> Vec<u8> {
        let mut out = gif_header(2, 2);
        // A graphic control extension and an application extension, each with
        // its own length-prefixed sub-blocks.
        out.extend_from_slice(&gif_extension(0xF9, &[0, 10, 0, 0]));
        out.extend_from_slice(&gif_extension(0xFF, b"NETSCAPE2.0"));
        out.extend_from_slice(&gif_image(2, 2));
        out.push(0x3B);
        out
    }

    fn jpeg_segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, marker];
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn jpeg_app0() -> Vec<u8> {
        // JFIF identifier, version, density units and thumbnail size.
        jpeg_segment(0xE0, b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00")
    }

    fn jpeg_sof(width: u16, height: u16) -> Vec<u8> {
        let mut payload = vec![8];
        payload.extend_from_slice(&height.to_be_bytes());
        payload.extend_from_slice(&width.to_be_bytes());
        // One component: id, sampling factors, quantization table.
        payload.extend_from_slice(&[1, 0x11, 0]);
        jpeg_segment(0xC0, &payload)
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::from(JPEG_SOI);
        out.extend_from_slice(&jpeg_app0());
        out.extend_from_slice(&jpeg_sof(width, height));
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    fn webp_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::from(*kind);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn webp_file(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = chunks.concat();
        let mut out = Vec::from(RIFF_MAGIC);
        out.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        out.extend_from_slice(WEBP_FORM);
        out.extend_from_slice(&body);
        out
    }

    fn vp8x_payload(width: u32, height: u32, animation: bool) -> Vec<u8> {
        let mut out = vec![if animation { 0x02 } else { 0 }, 0, 0, 0];
        out.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        out.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        out
    }

    fn vp8_payload(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0, 0, 0];
        out.extend_from_slice(&[0x9D, 0x01, 0x2A]);
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out
    }

    fn vp8l_payload(width: u32, height: u32) -> Vec<u8> {
        let bits = ((width - 1) & 0x3FFF) | (((height - 1) & 0x3FFF) << 14);
        let mut out = vec![0x2F];
        out.extend_from_slice(&bits.to_le_bytes());
        out
    }

    #[test]
    fn png_dimensions_come_from_the_ihdr_chunk() {
        let bytes = png_header(640, 480);
        assert_eq!(
            inspect(&bytes),
            Some(ImageInfo {
                width: 640,
                height: 480,
                animated: false,
            })
        );
        assert_eq!(check(&bytes), None);
        assert_eq!(refusal("image/png", &bytes), None);

        // A PNG whose first chunk is not IHDR is not verifiable.
        let mut wrong = Vec::from(PNG_MAGIC);
        wrong.extend_from_slice(&png_chunk(b"IDAT", &[0; 16]));
        wrong.extend_from_slice(&png_header(1, 1)[PNG_IHDR_END..]);
        assert_eq!(check(&wrong), Some(Refusal::Unverified));
        // A signature alone is not verifiable either.
        assert_eq!(check(PNG_MAGIC), Some(Refusal::Unverified));
    }

    #[test]
    fn jpeg_dimensions_come_from_the_first_sof_segment() {
        let bytes = jpeg(1920, 1080);
        assert_eq!(
            inspect(&bytes),
            Some(ImageInfo {
                width: 1920,
                height: 1080,
                animated: false,
            })
        );
        assert_eq!(check(&bytes), None);
        assert_eq!(refusal("image/jpeg", &bytes), None);

        // Fill bytes before a marker and a standard segment before it are
        // both skipped, and a progressive frame header is accepted too.
        let mut filled = Vec::from(JPEG_SOI);
        filled.extend_from_slice(&jpeg_app0());
        filled.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
        filled.extend_from_slice(&jpeg_segment(0xDB, &[0; 6]));
        let mut sof2 = jpeg_sof(33, 64);
        sof2[1] = 0xC2;
        filled.extend_from_slice(&sof2);
        assert_eq!(
            inspect(&filled),
            Some(ImageInfo {
                width: 33,
                height: 64,
                animated: false,
            })
        );

        // A stream with no frame header before the scan is not verifiable.
        let mut no_sof = Vec::from(JPEG_SOI);
        no_sof.extend_from_slice(&jpeg_app0());
        no_sof.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04]);
        assert_eq!(check(&no_sof), Some(Refusal::Unverified));
        // A segment length below two is malformed.
        let mut short = Vec::from(JPEG_SOI);
        short.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x01]);
        assert_eq!(check(&short), Some(Refusal::Unverified));
    }

    #[test]
    fn gif_dimensions_come_from_the_logical_screen_descriptor() {
        let bytes = still_gif();
        assert_eq!(
            inspect(&bytes),
            Some(ImageInfo {
                width: 2,
                height: 2,
                animated: false,
            })
        );
        assert_eq!(check(&bytes), None);
        assert_eq!(refusal("image/gif", &bytes), None);

        // A global color table sits between the descriptor and the blocks.
        let mut with_table = gif_header(300, 200);
        let packed = with_table.len() - 3;
        // Global color table flag plus a size of 2: 8 entries of three bytes.
        with_table[packed] = 0x82;
        with_table.extend_from_slice(&[0; 24]);
        with_table.extend_from_slice(&gif_image(300, 200));
        with_table.push(0x3B);
        assert_eq!(
            inspect(&with_table),
            Some(ImageInfo {
                width: 300,
                height: 200,
                animated: false,
            })
        );
    }

    #[test]
    fn webp_dimensions_are_read_from_all_three_headers() {
        let lossy = webp_file(&[webp_chunk(b"VP8 ", &vp8_payload(1024, 768))]);
        assert_eq!(
            inspect(&lossy),
            Some(ImageInfo {
                width: 1024,
                height: 768,
                animated: false,
            })
        );
        assert_eq!(check(&lossy), None);
        assert_eq!(refusal("image/webp", &lossy), None);

        let lossless = webp_file(&[webp_chunk(b"VP8L", &vp8l_payload(1024, 768))]);
        assert_eq!(
            inspect(&lossless),
            Some(ImageInfo {
                width: 1024,
                height: 768,
                animated: false,
            })
        );
        assert_eq!(check(&lossless), None);

        let extended = webp_file(&[
            webp_chunk(b"VP8X", &vp8x_payload(12000, 300, false)),
            webp_chunk(b"VP8 ", &vp8_payload(100, 100)),
        ]);
        assert_eq!(
            inspect(&extended),
            Some(ImageInfo {
                width: 12000,
                height: 300,
                animated: false,
            })
        );
        assert_eq!(
            check(&extended),
            Some(Refusal::Oversize {
                width: 12000,
                height: 300,
            })
        );

        // The lossy header start code is required.
        let mut broken = vp8_payload(16, 16);
        broken[3] = 0x00;
        let broken = webp_file(&[webp_chunk(b"VP8 ", &broken)]);
        assert_eq!(check(&broken), Some(Refusal::Unverified));
        // A RIFF container without a WebP form type is not an image.
        assert_eq!(
            check(b"RIFF\x00\x00\x00\x00WAVE"),
            Some(Refusal::Unverified)
        );
    }

    #[test]
    fn the_side_limit_is_inclusive_at_eight_thousand_pixels() {
        let at_limit = png_header(8000, 8000);
        assert_eq!(check(&at_limit), None);
        let wide = png_header(8001, 1);
        assert_eq!(
            check(&wide),
            Some(Refusal::Oversize {
                width: 8001,
                height: 1,
            })
        );
        let tall = png_header(1, 8001);
        assert_eq!(
            check(&tall),
            Some(Refusal::Oversize {
                width: 1,
                height: 8001,
            })
        );
        assert_eq!(
            refusal("image/png", &wide).unwrap(),
            format!(
                "Image image/png, {} bytes, not attached: dimensions 8001x1 exceed the 8000 pixel per side limit. Save a smaller copy and read that file.",
                wide.len()
            )
        );
        // The limit applies to GIF, JPEG and WebP headers too.
        assert_eq!(
            check(&jpeg(8001, 1)),
            Some(Refusal::Oversize {
                width: 8001,
                height: 1,
            })
        );
        assert_eq!(
            check(&webp_file(&[webp_chunk(b"VP8L", &vp8l_payload(8001, 1))])),
            Some(Refusal::Oversize {
                width: 8001,
                height: 1,
            })
        );
    }

    #[test]
    fn a_zero_side_or_truncated_header_is_unverifiable() {
        for bytes in [
            png_header(0, 10),
            png_header(10, 0),
            gif_header(0, 0),
            jpeg(0, 10),
            webp_file(&[webp_chunk(b"VP8 ", &vp8_payload(0, 10))]),
            // Truncated headers and garbage.
            Vec::new(),
            b"not an image".to_vec(),
            PNG_MAGIC.to_vec(),
            png_header(8, 8)[..20].to_vec(),
            gif_header(8, 8)[..8].to_vec(),
            JPEG_SOI.to_vec(),
            b"RIFF\x10\x00\x00\x00WEBP".to_vec(),
            webp_file(&[webp_chunk(b"VP8L", &vp8l_payload(8, 8))])[..20].to_vec(),
        ] {
            assert_eq!(check(&bytes), Some(Refusal::Unverified), "{bytes:?}");
        }
    }

    #[test]
    fn an_animated_gif_is_refused() {
        let bytes = animated_gif();
        assert_eq!(check(&bytes), Some(Refusal::Animated));
        assert_eq!(
            refusal("image/gif", &bytes).unwrap(),
            format!(
                "Image image/gif, {} bytes, not attached: the image is animated. Save a still frame as PNG and read that file.",
                bytes.len()
            )
        );
        // A still frame after extension sub-blocks is accepted.
        assert_eq!(check(&still_gif()), None);
        // A GIF whose blocks cannot be walked is unverifiable.
        let mut broken = gif_header(2, 2);
        broken.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0, 2, 0x05]);
        assert_eq!(check(&broken), Some(Refusal::Unverified));
        let mut unknown = gif_header(2, 2);
        unknown.extend_from_slice(&[0x7F]);
        assert_eq!(check(&unknown), Some(Refusal::Unverified));
    }

    #[test]
    fn an_apng_or_animated_webp_is_refused() {
        let mut apng = png_header(4, 4);
        apng.extend_from_slice(&png_chunk(b"acTL", &[1, 0, 0, 0, 0, 0, 0, 0]));
        apng.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert_eq!(check(&apng), Some(Refusal::Animated));
        assert_eq!(
            refusal("image/png", &apng).unwrap(),
            format!(
                "Image image/png, {} bytes, not attached: the image is animated. Save a still frame as PNG and read that file.",
                apng.len()
            )
        );

        // A still PNG with an IDAT chunk before IEND stays attachable.
        let mut still = png_header(4, 4);
        still.extend_from_slice(&png_chunk(b"IDAT", &[0; 8]));
        still.extend_from_slice(&png_chunk(b"IEND", &[]));
        assert_eq!(check(&still), None);

        let animated = webp_file(&[
            webp_chunk(b"VP8X", &vp8x_payload(16, 16, true)),
            webp_chunk(b"ANIM", &[0, 0, 0, 0, 0, 0]),
        ]);
        assert_eq!(check(&animated), Some(Refusal::Animated));
        assert_eq!(
            refusal("image/webp", &animated).unwrap(),
            format!(
                "Image image/webp, {} bytes, not attached: the image is animated. Save a still frame as PNG and read that file.",
                animated.len()
            )
        );
    }

    #[test]
    fn the_encoded_size_limit_is_inclusive_at_five_mebibytes() {
        // 3,932,160 raw bytes encode to exactly 5 MiB.
        let mut at_limit = png_header(1, 1);
        at_limit.resize(3 * (MAX_ENCODED_IMAGE_BYTES / 4), 0);
        assert_eq!(encoded_len(at_limit.len()), MAX_ENCODED_IMAGE_BYTES);
        assert_eq!(check(&at_limit), None);

        let mut over = at_limit.clone();
        over.push(0);
        assert_eq!(encoded_len(over.len()), MAX_ENCODED_IMAGE_BYTES + 4);
        assert_eq!(
            check(&over),
            Some(Refusal::Encoded {
                encoded: MAX_ENCODED_IMAGE_BYTES + 4,
            })
        );
        assert_eq!(
            refusal("image/png", &over).unwrap(),
            format!(
                "Image image/png, {} bytes, not attached: the base64 encoded size {} exceeds the 5 MiB attach limit. Save a smaller copy and read that file.",
                over.len(),
                MAX_ENCODED_IMAGE_BYTES + 4
            )
        );
        assert_eq!(encoded_len(0), 0);
        assert_eq!(encoded_len(1), 4);
        assert_eq!(encoded_len(3), 4);
        assert_eq!(encoded_len(4), 8);
    }

    // Real encoder output, embedded so the tests need no tool at run time. Each
    // file was written by Pillow (PIL) on a solid-colour image; the comment
    // names the call that produced it.

    /// Still GIF, `Image.new("RGB", (4, 3)).save(path, "GIF")`, 47 bytes.
    const STILL_GIF: &str = "R0lGODdhBAADAIEAAP8AAAAAAAAAAAAAACwAAAAABAADAAAICAABCBxIUGBAADs=";

    /// Animated GIF, `save(path, "GIF", save_all=True, append_images=[...])`,
    /// 4x3 and 115 bytes.
    const ANIMATED_GIF: &str = concat!(
        "R0lGODlhBAADAIEAAP8AAAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQACgAAACwAAAAABAADAAAI",
        "CAABCBxIUGBAACH5BAEKAAEALAAAAAAEAAMAgQAA/wAAAAAAAAAAAAgIAAEIHEhQYEAAOw==",
    );

    /// Baseline JPEG, `convert("RGB").save(path, "JPEG")`, 5x3 and 633 bytes.
    const BASELINE_JPEG: &str = concat!(
        "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4n",
        "ICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/2wBDAQkJCQwLDBgNDRgyIRwhMjIyMjIyMjIyMjIyMjIyMjIy",
        "MjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjL/wAARCAADAAUDASIAAhEBAxEB/8QAHwAAAQUBAQEB",
        "AQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKB",
        "kaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1",
        "dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl",
        "5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcF",
        "BAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5",
        "OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0",
        "tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwDn6KKK+0Pi",
        "D//Z",
    );

    /// Progressive JPEG, `save(path, "JPEG", progressive=True)`, 5x3 and 520
    /// bytes.
    const PROGRESSIVE_JPEG: &str = concat!(
        "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4n",
        "ICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/2wBDAQkJCQwLDBgNDRgyIRwhMjIyMjIyMjIyMjIyMjIyMjIy",
        "MjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjL/wgARCAADAAUDASIAAhEBAxEB/8QAFQABAQAAAAAA",
        "AAAAAAAAAAAAAAX/xAAUAQEAAAAAAAAAAAAAAAAAAAAF/9oADAMBAAIQAxAAAAGeGg//xAAUEAEAAAAAAAAA",
        "AAAAAAAAAAAA/9oACAEBAAEFAn//xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oACAEDAQE/AX//xAAUEQEAAAAA",
        "AAAAAAAAAAAAAAAA/9oACAECAQE/AX//xAAUEAEAAAAAAAAAAAAAAAAAAAAA/9oACAEBAAY/An//xAAUEAEA",
        "AAAAAAAAAAAAAAAAAAAA/9oACAEBAAE/IX//2gAMAwEAAgADAAAAEAf/xAAUEQEAAAAAAAAAAAAAAAAAAAAA",
        "/9oACAEDAQE/EH//xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oACAECAQE/EH//xAAUEAEAAAAAAAAAAAAAAAAA",
        "AAAA/9oACAEBAAE/EH//2Q==",
    );

    /// Lossy WebP, `save(path, "WEBP", lossless=False)`, 6x4 and 60 bytes.
    const LOSSY_WEBP: &str =
        "UklGRjQAAABXRUJQVlA4ICgAAACQAQCdASoGAAQAAUAmJQBOl0AAjNAA/vhff9REQUksP0KNlEvmAAAA";

    /// Lossless WebP, `save(path, "WEBP", lossless=True)`, 6x4 and 38 bytes.
    const LOSSLESS_WEBP: &str = "UklGRh4AAABXRUJQVlA4TBEAAAAvBcAAAAdQnnpUq/+BiOh/AAA=";

    /// Animated WebP, `save(path, "WEBP", save_all=True, append_images=[...],
    /// duration=100)`, 6x4 canvas with two ANMF frames and 206 bytes.
    const ANIMATED_WEBP: &str = concat!(
        "UklGRsYAAABXRUJQVlA4WAoAAAACAAAABQAAAwAAQU5JTQYAAAAAAAAAAABBTk1GSAAAAAAAAAAAAAUAAAMA",
        "AGQAAAJWUDggMAAAADABAJ0BKgYABAABQCYloAADcAD+934v//yDH+DX+YfRL//+JC//4kL//iQv/D+AAEFO",
        "TUZKAAAAAAAAAAAABQAAAwAAZAAAAFZQOCAyAAAANAEAnQEqBgAEAAAAJiWgAANwAP7guX//7Gb//p3f/9O7",
        "+3R//958//7nz//ufP+cYAA=",
    );

    fn fixture(encoded: &str) -> Vec<u8> {
        STANDARD.decode(encoded).expect("fixture is valid base64")
    }

    #[test]
    fn real_gif_fixtures_are_read_correctly() {
        let still = fixture(STILL_GIF);
        assert_eq!(
            inspect(&still),
            Some(ImageInfo {
                width: 4,
                height: 3,
                animated: false,
            })
        );
        assert_eq!(check(&still), None);
        assert_eq!(refusal("image/gif", &still), None);

        let animated = fixture(ANIMATED_GIF);
        assert_eq!(
            inspect(&animated),
            Some(ImageInfo {
                width: 4,
                height: 3,
                animated: true,
            })
        );
        assert_eq!(check(&animated), Some(Refusal::Animated));
        assert_eq!(
            refusal("image/gif", &animated).unwrap(),
            format!(
                "Image image/gif, {} bytes, not attached: the image is animated. Save a still frame as PNG and read that file.",
                animated.len()
            )
        );
    }

    #[test]
    fn real_jpeg_fixtures_are_read_correctly() {
        for (encoded, frame) in [
            (BASELINE_JPEG, "baseline"),
            (PROGRESSIVE_JPEG, "progressive"),
        ] {
            let bytes = fixture(encoded);
            assert_eq!(
                inspect(&bytes),
                Some(ImageInfo {
                    width: 5,
                    height: 3,
                    animated: false,
                }),
                "{frame}"
            );
            assert_eq!(check(&bytes), None, "{frame}");
            assert_eq!(refusal("image/jpeg", &bytes), None, "{frame}");
        }
    }

    #[test]
    fn real_webp_fixtures_are_read_correctly() {
        // The two still files carry a `VP8 ` and a `VP8L` frame header; the
        // animated file carries `VP8X` plus `ANIM` and two `ANMF` frames.
        for (encoded, name) in [(LOSSY_WEBP, "VP8 "), (LOSSLESS_WEBP, "VP8L")] {
            let bytes = fixture(encoded);
            assert_eq!(
                inspect(&bytes),
                Some(ImageInfo {
                    width: 6,
                    height: 4,
                    animated: false,
                }),
                "{name}"
            );
            assert_eq!(check(&bytes), None, "{name}");
            assert_eq!(refusal("image/webp", &bytes), None, "{name}");
        }

        let animated = fixture(ANIMATED_WEBP);
        assert_eq!(
            inspect(&animated),
            Some(ImageInfo {
                width: 6,
                height: 4,
                animated: true,
            })
        );
        assert_eq!(check(&animated), Some(Refusal::Animated));
        assert_eq!(
            refusal("image/webp", &animated).unwrap(),
            format!(
                "Image image/webp, {} bytes, not attached: the image is animated. Save a still frame as PNG and read that file.",
                animated.len()
            )
        );
    }
}
