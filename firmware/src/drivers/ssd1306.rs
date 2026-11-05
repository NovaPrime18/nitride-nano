//! Minimal SSD1306 128x64 I2C driver with partial refresh support.

use embassy_stm32::i2c::{I2c, Master};
use embassy_stm32::mode::Async;
use embassy_time::Instant;

const CMD: u8 = 0x00;
const DATA: u8 = 0x40;

/// Number of pages in the SSD1306 framebuffer (64 rows / 8 pixels per page).
const NUM_PAGES: u8 = 8;

/// Bitmask with all page bits set — used to mark every page dirty after a clear.
const DIRTY_ALL: u8 = 0xFF;

/// Framebuffer-backed SSD1306 handle. Drawing primitives only touch the 1 KiB
/// RAM buffer and record which pages changed; nothing reaches the panel until
/// [`Ssd1306::flush_partial`] pushes the dirty pages over I2C.
pub struct Ssd1306 {
    addr: u8,
    fb: [u8; 1024],
    /// Bitmap of pages that have been modified since the last flush.
    /// Bit `n` corresponds to page `n` (rows `[n*8 .. (n+1)*8 - 1]`).
    dirty_pages: u8,
    /// Duration of the last [`Self::flush_partial`], in microseconds.
    ///
    /// Bring-up diagnostic: the display task reports draw time and flush time
    /// separately when a frame overruns the refresh period, which is the
    /// difference between "the screen is too expensive to compose" and "the bus
    /// is slow".
    last_flush_us: u32,
}

impl Ssd1306 {
    /// Create a handle for the panel at 7-bit I2C address `addr`
    /// (typically [`crate::board::SSD1306_ADDR`]).
    pub fn new(addr: u8) -> Self {
        Self {
            addr,
            fb: [0; 1024],
            // All pages start "dirty" so the first flush sends the entire framebuffer.
            dirty_pages: DIRTY_ALL,
            last_flush_us: 0,
        }
    }

    /// Does the panel ACK its address?
    ///
    /// Sends the SSD1306's own NOP command (`0xE3`, behind the command control
    /// byte), so it is a complete, harmless transaction: it cannot desync a
    /// panel's command parser and does not alter any setting. Used to wait out a
    /// panel's power-on reset *before* the one-shot init sequence, so that
    /// sequence is never spent on a controller that is not listening yet.
    pub async fn probe(&self, i2c: &mut I2c<'_, Async, Master>) -> bool {
        i2c.write(self.addr, &[CMD, 0xE3]).await.is_ok()
    }

    /// Send the SSD1306 power-on command sequence and clear the framebuffer.
    ///
    /// The command bytes are the datasheet-recommended sequence for a 128×64
    /// panel with charge pump enabled — do not reorder or alter them.
    pub async fn init(&mut self, i2c: &mut I2c<'_, Async, Master>) -> Result<(), ()> {
        let cmds: &[u8] = &[
            0xAE, 0xD5, 0x80, 0xA8, 0x3F, 0xD3, 0x00, 0x40, 0x8D, 0x14, 0x20, 0x00, 0xA1, 0xC8,
            0xDA, 0x12, 0x81, 0xCF, 0xD9, 0xF1, 0xDB, 0x40, 0xA4, 0xA6, 0xAF,
        ];
        for &c in cmds {
            self.cmd(i2c, c).await?;
        }
        self.clear();
        Ok(())
    }

    async fn cmd(&self, i2c: &mut I2c<'_, Async, Master>, c: u8) -> Result<(), ()> {
        match i2c.write(self.addr, &[CMD, c]).await {
            Ok(()) => Ok(()),
            Err(e) => {
                crate::drivers::note_i2c_error(&crate::drivers::I2C_UI_BUS_ERRORS, "4 (UI)", e);
                Err(())
            }
        }
    }

    /// Zero the framebuffer and mark every page as dirty so the next flush
    /// sends all 1024 bytes to the hardware (cleans up any stale pixels).
    pub fn clear(&mut self) {
        self.fb.fill(0);
        self.dirty_pages = DIRTY_ALL;
    }

    /// Mark a page as dirty.  Called by `set_pixel`, `draw_char`, etc.
    #[inline(always)]
    fn mark_page_dirty(&mut self, page: u8) {
        if page < NUM_PAGES {
            self.dirty_pages |= 1 << page;
        }
    }

    /// Set or clear one pixel. Out-of-bounds coordinates are silently ignored so
    /// drawing helpers don't need their own clipping.
    pub fn set_pixel(&mut self, x: u8, y: u8, on: bool) {
        if x >= 128 || y >= 64 {
            return;
        }
        let page = y / 8;
        let idx = (x as usize) + page as usize * 128;
        let bit = 1 << (y % 8);
        let updated = if on {
            self.fb[idx] | bit
        } else {
            self.fb[idx] & !bit
        };
        // Only a *changed* pixel dirties its page. The screen composer redraws
        // every element on every frame, so marking the page for every write (as
        // this used to) meant the "partial" flush always sent all 1024 bytes —
        // a full screen every refresh, whether anything had changed or not.
        // Comparing first makes the dirty bitmap mean what it says: a steady
        // screen costs no bus traffic at all, and a readout that changes sends
        // only the pages it touches. That is what leaves headroom for the I2C
        // bus to carry a faster refresh.
        if updated != self.fb[idx] {
            self.fb[idx] = updated;
            self.mark_page_dirty(page);
        }
    }

    /// Fill a rectangular region with black pixels, dirtying only the pages
    /// whose bytes actually changed.
    pub fn fill_rect(&mut self, x: u8, y: u8, w: u8, h: u8) {
        self.fill_rect_value(x, y, w, h, false);
    }

    /// Fill a rectangular region with lit pixels — the inverse of
    /// [`Self::fill_rect`].
    ///
    /// Selection bars use this so the bar is one solid block: inverted glyphs are
    /// drawn on top afterwards, and the 1-px inter-character gap columns (which
    /// [`Self::draw_str_inverted`] never touches) stay lit instead of punching
    /// black stripes through the highlight. Drawing the same region with
    /// [`Self::fill_rect`] first leaves the highlight looking glyph-sized.
    pub fn fill_rect_on(&mut self, x: u8, y: u8, w: u8, h: u8) {
        self.fill_rect_value(x, y, w, h, true);
    }

    /// Shared rectangle fill. An empty region is a no-op and the span is clipped to
    /// the 128×64 panel.
    ///
    /// Works a byte (= one 8-pixel page column) at a time rather than a pixel at
    /// a time: the composer fills field backgrounds and the selection bar on
    /// every frame, and on this 16 MHz core the per-pixel version was the single
    /// most expensive thing the display did.
    fn fill_rect_value(&mut self, x: u8, y: u8, w: u8, h: u8, on: bool) {
        if w == 0 || h == 0 || x >= 128 || y >= 64 {
            return;
        }
        let x_end = (x as u16 + w as u16 - 1).min(127) as u8;
        let y_end = (y as u16 + h as u16 - 1).min(63) as u8;

        for page in (y / 8)..=(y_end / 8) {
            let page_top = page as u16 * 8;
            // Rows of this page covered by the rectangle.
            let lo = (y as u16).saturating_sub(page_top) as u8; // 0..7
            let hi = ((y_end as u16).min(page_top + 7) - page_top) as u8; // 0..7
            let mask = (((1u16 << (hi - lo + 1)) - 1) as u8) << lo;
            let value = if on { mask } else { 0 };

            let base = page as usize * 128 + x as usize;
            let end = base + (x_end - x) as usize;
            let mut dirty = false;
            for idx in base..=end {
                let updated = (self.fb[idx] & !mask) | value;
                if updated != self.fb[idx] {
                    self.fb[idx] = updated;
                    dirty = true;
                }
            }
            if dirty {
                self.mark_page_dirty(page);
            }
        }
    }

    /// Write `mask`-selected bits of one page column, marking the page dirty only
    /// if a bit actually changed.
    #[inline(always)]
    fn write_bits(&mut self, x: u8, page: u8, mask: u8, value: u8) {
        if x >= 128 || page >= NUM_PAGES {
            return;
        }
        let idx = page as usize * 128 + x as usize;
        let updated = (self.fb[idx] & !mask) | (value & mask);
        if updated != self.fb[idx] {
            self.fb[idx] = updated;
            self.mark_page_dirty(page);
        }
    }

    /// Draw one 5×7 glyph column: `bits` holds rows 0..6 (bit 0 = top).
    ///
    /// A column spans two pages unless the glyph starts on a page boundary, so
    /// this writes at most two bytes instead of 7 `set_pixel` calls (which each
    /// bounds-check, index and re-mark the page).
    #[inline(always)]
    fn blit_column(&mut self, x: u8, y: u8, bits: u8) {
        if y >= 64 {
            return;
        }
        let page = y / 8;
        let shift = (y % 8) as u16;
        let bits = (bits & 0x7F) as u16;
        let mask = 0x7F_u16 << shift;
        let lo_mask = (mask & 0xFF) as u8;
        let hi_mask = (mask >> 8) as u8;
        if lo_mask != 0 {
            self.write_bits(x, page, lo_mask, (bits << shift) as u8);
        }
        if hi_mask != 0 {
            self.write_bits(x, page + 1, hi_mask, (bits >> (8 - shift)) as u8);
        }
    }

    /// Draw one 5×7 glyph with its top-left corner at (`x`, `y`).
    pub fn draw_char(&mut self, x: u8, y: u8, ch: u8) {
        if y >= 64 {
            return;
        }
        for (col, col_bits) in font5x7(ch).iter().enumerate() {
            let cx = x as u16 + col as u16;
            if cx >= 128 {
                break;
            }
            self.blit_column(cx as u8, y, *col_bits);
        }
    }

    /// Draw a string left-to-right, stopping before glyphs would cross the
    /// right edge of the panel.
    pub fn draw_str(&mut self, mut x: u8, y: u8, s: &str) {
        for b in s.bytes() {
            if x > 122 {
                break;
            }
            self.draw_char(x, y, b);
            x += 6;
        }
    }

    /// Draw one 5×7 glyph with lit and unlit pixels swapped. Used to render
    /// readable text *inside* a filled (selected) box, where normal ON-pixel
    /// glyphs would be invisible against the white fill.
    pub fn draw_char_inverted(&mut self, x: u8, y: u8, ch: u8) {
        if y >= 64 {
            return;
        }
        for (col, col_bits) in font5x7(ch).iter().enumerate() {
            let cx = x as u16 + col as u16;
            if cx >= 128 {
                break;
            }
            // `draw_char` writes the glyph bits; the inverted variant writes the
            // complement, so every on/off pixel is still written.
            self.blit_column(cx as u8, y, !*col_bits);
        }
    }

    /// Inverted [`Self::draw_str`] — glyph pixels off, background pixels on.
    pub fn draw_str_inverted(&mut self, mut x: u8, y: u8, s: &str) {
        for b in s.bytes() {
            if x > 122 {
                break;
            }
            self.draw_char_inverted(x, y, b);
            x += 6;
        }
    }

    /// Bresenham line between two points, always drawn with "on" pixels.
    pub fn draw_line(&mut self, x0: u8, y0: u8, x1: u8, y1: u8) {
        let mut x = x0 as i16;
        let mut y = y0 as i16;
        let dx = (x1 as i16 - x).abs();
        let dy = (y1 as i16 - y).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx - dy;
        loop {
            if x >= 0 && y >= 0 {
                self.set_pixel(x as u8, y as u8, true);
            }
            if x == x1 as i16 && y == y1 as i16 {
                break;
            }
            let e2 = 2 * err;
            if e2 > -dy {
                err -= dy;
                x += sx;
            }
            if e2 < dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Send only the dirty (changed) page ranges to the display hardware.
    ///
    /// Pages are grouped into contiguous runs so that a single I2C command
    /// sequence covers each run instead of issuing one per page.  After
    /// flushing, all dirty bits are cleared — subsequent draws will only
    /// re-send pages they actually modified.
    pub async fn flush_partial(&mut self, i2c: &mut I2c<'_, Async, Master>) -> Result<(), ()> {
        let started = Instant::now();
        let result = self.flush_dirty_pages(i2c).await;
        self.last_flush_us = started.elapsed().as_micros() as u32;
        result
    }

    /// Duration of the last [`Self::flush_partial`], in microseconds.
    pub fn last_flush_us(&self) -> u32 {
        self.last_flush_us
    }

    async fn flush_dirty_pages(&mut self, i2c: &mut I2c<'_, Async, Master>) -> Result<(), ()> {
        let mut page = 0u8;
        while page < NUM_PAGES {
            if self.dirty_pages & (1 << page) != 0 {
                // Found a dirty page — collect the contiguous range starting here.
                let start = page;
                while page < NUM_PAGES && self.dirty_pages & (1 << page) != 0 {
                    page += 1;
                }
                let end = page - 1;

                // Send this run: set column and page address, then write the bytes.
                let offset = start as usize * 128;
                let len = (end - start + 1) as usize * 128;

                // Anchor the GDDRAM column cursor to the left edge. In horizontal
                // addressing mode we must set BOTH the column window and the page
                // window, otherwise data resumes writing from whatever column the
                // last flush left behind — misaligning the whole frame (and worse,
                // that leftover cursor is arbitrary after a soft reset). Setting
                // 0x21/0x00..0x7F here makes every run start at column 0, exactly
                // matching the legacy full flush behaviour.
                self.cmd(i2c, 0x21).await?; // col-addr-set
                self.cmd(i2c, 0x00).await?; // start column 0
                self.cmd(i2c, 0x7F).await?; // end column 127

                self.cmd(i2c, 0x22).await?; // page-addr-set
                self.cmd(i2c, start).await?;
                self.cmd(i2c, end).await?;

                let fb_chunk = &self.fb[offset..offset + len];
                for chunk in fb_chunk.chunks(16) {
                    let mut buf = [0u8; 17];
                    buf[0] = DATA;
                    buf[1..=chunk.len()].copy_from_slice(chunk);
                    if let Err(e) = i2c.write(self.addr, &buf[..chunk.len() + 1]).await {
                        crate::drivers::note_i2c_error(
                            &crate::drivers::I2C_UI_BUS_ERRORS,
                            "4 (UI)",
                            e,
                        );
                        return Err(());
                    }
                }
            } else {
                page += 1;
            }
        }

        // All dirty pages have been sent — reset the bitmap.
        self.dirty_pages = 0;
        Ok(())
    }

    // TODO(dead-code): full-screen flush (legacy). Sends every page unconditionally and
    // clears all dirty bits. Superseded by `flush_partial`, which already covers the
    // full-screen case because `clear()` marks every page dirty. No call sites remain.
    // /// Full-screen flush (legacy). Sends every page unconditionally and clears all dirty bits.
    // /// Prefer `flush_partial` for incremental updates.
    // pub async fn flush(&mut self, i2c: &mut I2c<'_, Async, Master>) -> Result<(), ()> {
    //     self.cmd(i2c, 0x21).await?; // col-addr-set (auto)
    //     self.cmd(i2c, 0x00).await?;
    //     self.cmd(i2c, 0x7F).await?;
    //     self.cmd(i2c, 0x22).await?; // page-addr-set
    //     self.cmd(i2c, 0x00).await?;
    //     self.cmd(i2c, 0x07).await?;
    //     for chunk in self.fb.chunks(16) {
    //         let mut buf = [0u8; 17];
    //         buf[0] = DATA;
    //         buf[1..=chunk.len()].copy_from_slice(chunk);
    //         i2c.write(self.addr, &buf[..chunk.len() + 1]).await.map_err(|_| ())?;
    //     }
    //     self.dirty_pages = 0;
    //     Ok(())
    // }

    // TODO(dead-code): dirty-bitmap query — the UI flushes unconditionally on every
    // refresh tick, so nothing needs to ask whether a flush is required.
    // /// Returns true if any page has been modified since the last flush.
    // #[inline(always)]
    // pub fn is_dirty(&self) -> bool {
    //     self.dirty_pages != 0
    // }
}

/// 5×7 bitmap font lookup. Glyphs are stored column-major, LSB = top pixel.
/// Lowercase letters alias the uppercase glyphs; unknown bytes render as a box.
fn font5x7(ch: u8) -> [u8; 5] {
    match ch {
        b'0' => [0x3E, 0x51, 0x49, 0x45, 0x3E],
        b'1' => [0x00, 0x42, 0x7F, 0x40, 0x00],
        b'2' => [0x62, 0x51, 0x49, 0x49, 0x46],
        b'3' => [0x22, 0x41, 0x49, 0x49, 0x36],
        b'4' => [0x18, 0x14, 0x12, 0x7F, 0x10],
        b'5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        b'6' => [0x3C, 0x4A, 0x49, 0x49, 0x30],
        b'7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        b'8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        b'9' => [0x06, 0x49, 0x49, 0x29, 0x1E],

        // --- Replace the A..=Z range with this block ---
        b'A' => [0x7E, 0x11, 0x11, 0x11, 0x7E],
        b'B' => [0x7F, 0x49, 0x49, 0x49, 0x36],
        b'C' => [0x3E, 0x41, 0x41, 0x41, 0x22],
        b'D' => [0x7F, 0x41, 0x41, 0x22, 0x1C],
        b'E' => [0x7F, 0x49, 0x49, 0x49, 0x41],
        b'F' => [0x7F, 0x09, 0x09, 0x09, 0x01],
        b'G' => [0x3E, 0x41, 0x49, 0x49, 0x7A],
        b'H' => [0x7F, 0x08, 0x08, 0x08, 0x7F],
        b'I' => [0x00, 0x41, 0x7F, 0x41, 0x00],
        b'J' => [0x20, 0x40, 0x41, 0x3F, 0x01],
        b'K' => [0x7F, 0x08, 0x14, 0x22, 0x41],
        b'L' => [0x7F, 0x40, 0x40, 0x40, 0x40],
        b'M' => [0x7F, 0x02, 0x0C, 0x02, 0x7F],
        b'N' => [0x7F, 0x04, 0x08, 0x10, 0x7F],
        b'O' => [0x3E, 0x41, 0x41, 0x41, 0x3E],
        b'P' => [0x7F, 0x09, 0x09, 0x09, 0x06],
        b'Q' => [0x3E, 0x41, 0x51, 0x21, 0x5E],
        b'R' => [0x7F, 0x09, 0x19, 0x29, 0x46],
        b'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        b'T' => [0x01, 0x01, 0x7F, 0x01, 0x01],
        b'U' => [0x3F, 0x40, 0x40, 0x40, 0x3F],
        b'V' => [0x1F, 0x20, 0x40, 0x20, 0x1F],
        b'W' => [0x3F, 0x40, 0x38, 0x40, 0x3F],
        b'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        b'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        b'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        // -----------------------------------------------
        b'a'..=b'z' => font5x7(ch - 32),
        b' ' => [0; 5],
        b'.' => [0x60, 0x60, 0x00, 0x00, 0x00],
        b':' => [0x00, 0x36, 0x36, 0x00, 0x00],
        b'-' => [0x08, 0x08, 0x08, 0x08, 0x08],
        b'>' => [0x00, 0x41, 0x22, 0x14, 0x08],
        b'!' => [0x00, 0x00, 0x5F, 0x00, 0x00],
        b'[' => [0x00, 0x7F, 0x41, 0x41, 0x00],
        b']' => [0x00, 0x41, 0x41, 0x7F, 0x00],
        b'%' => [0x23, 0x13, 0x08, 0x64, 0x62],
        _ => [0x7F, 0x41, 0x41, 0x41, 0x7F], // Fallback block character
    }
}
