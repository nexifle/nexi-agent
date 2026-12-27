//! Terminal inline image rendering (Kitty, KittyLocalFile, tmux virtual, Sixel).

#[path = "images/decode.rs"]
pub(crate) mod decode;
#[path = "images/protocol.rs"]
pub(crate) mod protocol;
#[path = "images/sixel.rs"]
pub(crate) mod sixel;

pub(crate) use decode::TranscriptImage;
pub(crate) use protocol::{ImageProtocol, KittyPlacement, TerminalGraphics};
use std::fmt::Write as _;
use std::sync::Arc;

/// First Kitty image ID used for transcript and overlay placements.
pub(crate) const FIRST_IMAGE_ID: u32 = 0xC100;

/// Desired image placement for a single rendered frame, using 0-based screen coordinates.
#[derive(Clone)]
pub(crate) struct ImagePlacement {
    pub image: Arc<TranscriptImage>,
    pub x: usize,
    pub y: usize,
    pub cols: u16,
    pub rows: u16,
    pub first_row: usize,
}

impl PartialEq for ImagePlacement {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.image, &other.image)
            && self.x == other.x
            && self.y == other.y
            && self.cols == other.cols
            && self.rows == other.rows
            && self.first_row == other.first_row
    }
}

struct RetainedPlacement {
    placement: ImagePlacement,
    terminal_id: u32,
    _file: Option<tempfile::NamedTempFile>,
}

pub(crate) struct ReconcileResult {
    pub sequences: String,
    pub sixel_cleared: bool,
}

/// Tracks active graphics placements on screen and emits minimal updates per frame.
#[derive(Default)]
pub(crate) struct ImageLayer {
    retained: Vec<RetainedPlacement>,
}

impl ImageLayer {
    pub(crate) fn has_retained(&self) -> bool {
        !self.retained.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn clear_all(&mut self, graphics: Option<TerminalGraphics>) -> ReconcileResult {
        self.reconcile(graphics, &[], false, false)
    }

    /// Reconcile the terminal's retained placements against `desired`.
    ///
    /// When `force_redraw` is true (for example after a full screen clear),
    /// active placements are re-emitted even if their geometry did not change.
    /// When `viewport_repainted` is true, the frame text has just been written
    /// over every visible cell, so each placement loses the cells it covered:
    /// Sixel output is re-emitted and Kitty placements are restored without
    /// re-uploading their pixels.
    pub(crate) fn reconcile(
        &mut self,
        graphics: Option<TerminalGraphics>,
        desired: &[ImagePlacement],
        force_redraw: bool,
        viewport_repainted: bool,
    ) -> ReconcileResult {
        let Some(graphics) = graphics else {
            let had_sixel = self
                .retained
                .iter()
                .any(|r| r.placement.image.protocol == ImageProtocol::Sixel);
            self.retained.clear();
            return ReconcileResult {
                sequences: String::new(),
                sixel_cleared: had_sixel,
            };
        };

        let first_id = graphics.virtual_image_base.unwrap_or(FIRST_IMAGE_ID);
        let virtual_placements = graphics.virtual_image_base.is_some();
        let mut old = std::mem::take(&mut self.retained);
        let mut next: Vec<Option<RetainedPlacement>> = (0..desired.len()).map(|_| None).collect();
        let mut to_draw = Vec::new();
        let mut to_move = Vec::new();
        let mut to_mark = Vec::new();
        let mut sixel_cleared = false;

        // 1. Exact matches keep their uploaded pixels and terminal IDs.
        for (idx, want) in desired.iter().enumerate() {
            if let Some(pos) = old.iter().position(|r| r.placement == *want) {
                let retained = old.swap_remove(pos);
                if force_redraw
                    || (viewport_repainted && want.image.protocol == ImageProtocol::Sixel)
                {
                    to_draw.push(idx);
                } else if viewport_repainted {
                    // Repainted cells erase the placement, so restore it cheaply.
                    if virtual_placements {
                        to_mark.push(idx);
                    } else if want.image.protocol == ImageProtocol::Kitty
                        && graphics.retains_image_data
                    {
                        to_move.push(idx);
                    } else {
                        to_draw.push(idx);
                    }
                }
                next[idx] = Some(retained);
            }
        }

        // 2. Moved placements reuse their uploaded image data via a move command.
        // Virtual placeholder placements only move while the cells they used are
        // repainted, so the stale placeholder glyphs are already gone.
        if graphics.retains_image_data && (!virtual_placements || viewport_repainted) {
            for (idx, want) in desired.iter().enumerate() {
                if next[idx].is_some() || want.image.protocol == ImageProtocol::Sixel {
                    continue;
                }
                if let Some(pos) = old.iter().position(|r| {
                    r.placement.image.protocol != ImageProtocol::Sixel
                        && Arc::ptr_eq(&r.placement.image, &want.image)
                        && r.placement.first_row == want.first_row
                        && r.placement.cols == want.cols
                        && r.placement.rows == want.rows
                }) {
                    let mut retained = old.swap_remove(pos);
                    retained.placement = want.clone();
                    if force_redraw {
                        to_draw.push(idx);
                    } else if virtual_placements {
                        to_mark.push(idx);
                    } else {
                        to_move.push(idx);
                    }
                    next[idx] = Some(retained);
                }
            }
        }

        let mut body = String::new();

        // 3. Delete removed placements (or mark Sixel areas for text repaint).
        for removed in old {
            match removed.placement.image.protocol {
                ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => {
                    body.push_str(&protocol::kitty_delete_image(
                        removed.terminal_id,
                        graphics.tmux_passthrough,
                    ));
                }
                ImageProtocol::Sixel => {
                    sixel_cleared = true;
                }
            }
        }

        // 4. Allocate terminal IDs for newly placed images.
        let mut next_id = first_id;
        for (idx, want) in desired.iter().enumerate() {
            if next[idx].is_some() {
                continue;
            }
            while next.iter().flatten().any(|r| r.terminal_id == next_id) {
                next_id = next_id.saturating_add(1);
            }
            next[idx] = Some(RetainedPlacement {
                placement: want.clone(),
                terminal_id: next_id,
                _file: None,
            });
            to_draw.push(idx);
            next_id = next_id.saturating_add(1);
        }

        self.retained = next.into_iter().flatten().collect();

        // 5. Re-place reused Kitty placements, moved or repainted.
        for idx in to_move {
            let entry = &self.retained[idx];
            let p = &entry.placement;
            let _ = write!(body, "\x1b[{};{}H", p.y + 1, p.x + 1);
            body.push_str(&protocol::kitty_move_image(
                entry.terminal_id,
                p.cols,
                p.rows,
                graphics.tmux_passthrough,
            ));
        }

        // 6. Upload/draw new or redrawn placements.
        for idx in to_draw {
            let entry = &mut self.retained[idx];
            let p = &entry.placement;
            let kitty = if virtual_placements {
                KittyPlacement::Virtual(entry.terminal_id)
            } else {
                KittyPlacement::Cursor(entry.terminal_id)
            };
            if let Ok((seq, file)) = p.image.encode_slice(
                p.first_row,
                p.rows,
                p.x + 1,
                p.y + 1,
                kitty,
                graphics.tmux_passthrough,
            ) {
                body.push_str(&seq);
                entry._file = file;
            }
        }

        // 7. Restore virtual placements by rewriting their placeholder cells.
        for idx in to_mark {
            let entry = &self.retained[idx];
            let p = &entry.placement;
            protocol::write_virtual_placeholders(
                &mut body,
                entry.terminal_id,
                p.x + 1,
                p.y + 1,
                p.cols,
                p.rows,
            );
        }
        let sequences = if body.is_empty() {
            String::new()
        } else {
            format!("\x1b7{body}\x1b8")
        };
        ReconcileResult {
            sequences,
            sixel_cleared,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbaImage;

    fn dummy_image(protocol: ImageProtocol, cols: u16, rows: u16) -> Arc<TranscriptImage> {
        let cw = 8u32;
        let ch = 16u32;
        let pixels = RgbaImage::from_pixel(
            u32::from(cols) * cw,
            u32::from(rows) * ch,
            image::Rgba([255, 0, 0, 255]),
        );
        Arc::new(TranscriptImage {
            protocol,
            columns: cols,
            rows,
            pixels,
            cell_height: ch,
        })
    }

    #[test]
    fn layer_uploads_moves_and_deletes_kitty_placements() {
        let graphics = TerminalGraphics {
            protocol: ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        };
        let mut layer = ImageLayer::default();
        let img = dummy_image(ImageProtocol::Kitty, 4, 2);
        let p1 = ImagePlacement {
            image: Arc::clone(&img),
            x: 4,
            y: 2,
            cols: 4,
            rows: 2,
            first_row: 0,
        };

        let first = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, false);
        assert!(first.sequences.contains("\x1b_Ga=T,"));
        assert!(!first.sixel_cleared);

        // Unchanged without force_redraw emits nothing.
        let same = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, false);
        assert!(same.sequences.is_empty());

        // Moving emits kitty_move_image without re-uploading.
        let moved = ImagePlacement { y: 5, ..p1.clone() };
        let res = layer.reconcile(Some(graphics), std::slice::from_ref(&moved), false, false);
        assert!(res.sequences.contains("a=p,"));
        assert!(!res.sequences.contains("a=T,"));

        // Removing deletes the Kitty ID.
        let cleared = layer.clear_all(Some(graphics));
        assert!(cleared.sequences.contains("a=d,d=I,"));
    }

    #[test]
    fn layer_restores_kitty_placements_after_viewport_repaint() {
        let graphics = TerminalGraphics {
            protocol: ImageProtocol::Kitty,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: true,
        };
        let mut layer = ImageLayer::default();
        let img = dummy_image(ImageProtocol::Kitty, 4, 2);
        let p1 = ImagePlacement {
            image: img,
            x: 4,
            y: 2,
            cols: 4,
            rows: 2,
            first_row: 0,
        };
        let first = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, false);
        assert!(first.sequences.contains("\x1b_Ga=T,"));

        // A repainted viewport erases the cells under the image, so the placement
        // is restored in place without uploading the pixels again.
        let repainted = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, true);
        assert!(
            repainted.sequences.contains("\x1b[3;5H"),
            "{:?}",
            repainted.sequences
        );
        assert!(
            repainted.sequences.contains("a=p,"),
            "{:?}",
            repainted.sequences
        );
        assert!(
            !repainted.sequences.contains("a=T,"),
            "{:?}",
            repainted.sequences
        );

        // Restoring is idempotent: the next repaint emits the same sequence.
        let again = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, true);
        assert_eq!(again.sequences, repainted.sequences);
    }

    #[test]
    fn layer_repaints_virtual_placeholders_without_reupload() {
        let graphics = TerminalGraphics {
            protocol: ImageProtocol::Kitty,
            virtual_image_base: Some(0x80_0000),
            tmux_passthrough: true,
            retains_image_data: true,
        };
        let mut layer = ImageLayer::default();
        let img = dummy_image(ImageProtocol::Kitty, 3, 2);
        let p1 = ImagePlacement {
            image: Arc::clone(&img),
            x: 1,
            y: 0,
            cols: 3,
            rows: 2,
            first_row: 0,
        };
        let first = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, false);
        assert!(first.sequences.contains("a=T,"));
        assert!(first.sequences.contains('\u{10eeee}'));

        // Untouched cells keep their placeholders.
        let same = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, false);
        assert!(same.sequences.is_empty(), "{:?}", same.sequences);

        // Repainted cells only get their placeholder glyphs back.
        let repainted = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, true);
        assert!(
            repainted.sequences.contains("\x1b[1;2H\u{10eeee}"),
            "{:?}",
            repainted.sequences
        );
        assert!(
            repainted.sequences.contains("\x1b[2;2H\u{10eeee}"),
            "{:?}",
            repainted.sequences
        );
        assert!(
            !repainted.sequences.contains("a=T,"),
            "{:?}",
            repainted.sequences
        );

        // A scrolled placement reuses its uploaded image data too.
        let moved = ImagePlacement { y: 4, ..p1 };
        let shifted = layer.reconcile(Some(graphics), std::slice::from_ref(&moved), false, true);
        assert!(
            shifted.sequences.contains("\x1b[5;2H\u{10eeee}"),
            "{:?}",
            shifted.sequences
        );
        assert!(
            !shifted.sequences.contains("a=T,"),
            "{:?}",
            shifted.sequences
        );
    }

    #[test]
    fn layer_flags_sixel_clear_when_removed() {
        let graphics = TerminalGraphics {
            protocol: ImageProtocol::Sixel,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: false,
        };
        let mut layer = ImageLayer::default();
        let img = dummy_image(ImageProtocol::Sixel, 4, 2);
        let p1 = ImagePlacement {
            image: img,
            x: 4,
            y: 2,
            cols: 4,
            rows: 2,
            first_row: 0,
        };
        let first = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, false);
        assert!(first.sequences.contains("\x1bP9;1;0q"));
        assert!(!first.sixel_cleared);

        // Viewport text repaint re-emits Sixel so text cannot overwrite it.
        let repainted = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, true);
        assert!(repainted.sequences.contains("\x1bP9;1;0q"));

        let cleared = layer.clear_all(Some(graphics));
        assert!(cleared.sixel_cleared);
    }

    #[test]
    fn layer_reemits_kitty_local_file_placements_after_viewport_repaint() {
        // iTerm2 keeps no image data, so a repaint must resend the file reference.
        let graphics = TerminalGraphics {
            protocol: ImageProtocol::KittyLocalFile,
            virtual_image_base: None,
            tmux_passthrough: false,
            retains_image_data: false,
        };
        let mut layer = ImageLayer::default();
        let img = dummy_image(ImageProtocol::KittyLocalFile, 4, 2);
        let p1 = ImagePlacement {
            image: img,
            x: 4,
            y: 2,
            cols: 4,
            rows: 2,
            first_row: 0,
        };
        let first = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, false);
        assert!(first.sequences.contains("a=T,"));
        let repainted = layer.reconcile(Some(graphics), std::slice::from_ref(&p1), false, true);
        assert!(
            repainted.sequences.contains("a=T,"),
            "{:?}",
            repainted.sequences
        );
    }
}
