//! Dual-transport logging: `defmt` over RTT (SWD) **and** plain text over USB.
//!
//! The firmware logs through [`info!`](crate::ulog::info),
//! [`warn!`](crate::ulog::warn) and [`error!`](crate::ulog::error) rather than
//! through `defmt` directly. Each call does two things:
//!
//! 1. `defmt::info!`/`warn!`/`error!` — unchanged, so `probe-rs run` /
//!    `defmt-print` and every existing RTT workflow keep working byte-for-byte.
//! 2. Renders the same line with `core::fmt` into a small ring buffer that the
//!    USB CDC-ACM console task (`crate::usb`) drains. This is what makes the log
//!    readable from any serial terminal, with no ELF or host tooling.
//!
//! # Why the wrapper macro
//!
//! `defmt` and `core::fmt` are different formatting systems: `defmt` encodes
//! arguments for a host-side decoder, `core::fmt` renders text on the device.
//! One macro expansion feeds both, so a line can never appear in one stream and
//! not the other.
//!
//! Measured cost on this image (release, `opt-level = "s"`, 512 KiB part): the
//! text copy adds **~37 KiB of flash** over the binary-only build — ~16 KiB of
//! code and ~21 KiB of `.rodata` for the per-call-site `format_args!` argument
//! tables. The USB stack itself is another ~19 KiB. That is 11 % of the part and
//! buys a log readable in any terminal; if flash ever gets tight, dropping the
//! text leg and putting `defmt` frames on the CDC endpoint recovers it, at the
//! cost of needing `defmt-print` on the host.
//!
//! Arguments are evaluated **twice** (once by each formatter), so a log line must
//! not carry a side-effecting expression — every existing site takes plain
//! variables, field reads or pure helpers.
//!
//! Format strings must be valid for **both** systems. In practice that means:
//! plain `{}`, `{:02x}`, `{:?}` (on a type that also implements `Debug`), or a
//! `&str`. `defmt`-only specifiers (`{=u32}`, `{=[u8]:a}`, …) cannot be used in
//! a `ulog` line — there is one such site in the PD manager, which passes a
//! `&str` instead (see `pd::manager`).
//!
//! # Filtering
//!
//! `defmt` filters at compile time via `DEFMT_LOG`. The text copy is compiled in
//! unconditionally but is *disabled* until [`enable`] is called, so a board that
//! never starts the USB stack (anything that is not a recognised rev3) pays one
//! atomic load per log line and nothing else. This also means the text stream is
//! never filtered — it carries INFO/WARN/ERROR whatever `DEFMT_LOG` says.
//!
//! # Buffering
//!
//! The ring is a flat byte buffer ([`RING_BYTES`]) holding whole `\r\n`-terminated
//! lines, which is ~40 average boot lines — enough to replay the boot banner to a
//! terminal opened after boot. When it fills (host absent or not reading) the
//! **oldest whole line** is evicted, so a late reader gets the most recent
//! history and then live data.
//!
//! Nothing in the log path ever blocks or awaits: this runs inside the 1 ms
//! control loop, and a stuck USB endpoint must never stall it. The critical
//! section only covers the byte copy (~150 B typical), not the formatting.

use core::cell::RefCell;
use core::fmt::{self, Write as _};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::Instant;
use heapless::String;

/// Longest line kept for the USB stream, in bytes (including the `\r\n`).
///
/// The longest boot-time lines (the `power budget` / `load-switch` warnings) run
/// to ~570 characters once rendered; 640 leaves headroom. Anything longer is
/// truncated and marked with `~`.
pub const LINE_MAX: usize = 640;

/// Ring capacity in bytes; 8 KiB is ~40 typical lines.
const RING_BYTES: usize = 8192;

static LINES: Mutex<CriticalSectionRawMutex, RefCell<Ring>> = Mutex::new(RefCell::new(Ring::new()));
static LINE_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();
static ENABLED: AtomicBool = AtomicBool::new(false);
static DROPPED: AtomicU32 = AtomicU32::new(0);

/// Log severity, used only for the text prefix (`defmt` carries its own).
#[derive(Clone, Copy)]
pub enum Level {
    Error,
    Warn,
    Info,
}

impl Level {
    const fn tag(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
        }
    }
}

/// A flat ring of `\r\n`-terminated lines.
///
/// `RING_BYTES` is a power of two, so the wrap arithmetic is a mask. Every entry
/// is a whole line, which is what lets the ring evict the oldest line without
/// cutting one in half.
struct Ring {
    buf: [u8; RING_BYTES],
    /// Index of the oldest byte.
    read: usize,
    /// Bytes currently stored (always a whole number of lines).
    len: usize,
}

impl Ring {
    const fn new() -> Self {
        Self {
            buf: [0; RING_BYTES],
            read: 0,
            len: 0,
        }
    }

    /// Skip the oldest line. Returns `false` if the ring holds no complete line.
    fn drop_line(&mut self) -> bool {
        let mut i = 0;
        while i < self.len {
            let b = self.buf[(self.read + i) & (RING_BYTES - 1)];
            i += 1;
            if b == b'\n' {
                self.read = (self.read + i) & (RING_BYTES - 1);
                self.len -= i;
                return true;
            }
        }
        false
    }

    /// Append one line, evicting whole old lines until it fits.
    ///
    /// Returns the number of lines evicted. `line` is at most [`LINE_MAX`], far
    /// below `RING_BYTES`, so a single push always fits after clearing.
    fn push(&mut self, line: &[u8]) -> u32 {
        let mut evicted = 0;
        while RING_BYTES - self.len < line.len() {
            if !self.drop_line() {
                return evicted; // cannot happen: line.len() <= LINE_MAX < RING_BYTES
            }
            evicted += 1;
        }

        let write = (self.read + self.len) & (RING_BYTES - 1);
        let first = (RING_BYTES - write).min(line.len());
        self.buf[write..write + first].copy_from_slice(&line[..first]);
        self.buf[..line.len() - first].copy_from_slice(&line[first..]);
        self.len += line.len();
        evicted
    }

    /// Copy the oldest line (including its `\n`) into `out`.
    fn pop(&mut self, out: &mut [u8]) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let mut i = 0;
        while i < self.len && i < out.len() {
            let b = self.buf[(self.read + i) & (RING_BYTES - 1)];
            out[i] = b;
            i += 1;
            if b == b'\n' {
                break;
            }
        }
        self.read = (self.read + i) & (RING_BYTES - 1);
        self.len -= i;
        Some(i)
    }
}

/// Start mirroring log lines to USB. Called once, after the board has been
/// recognised as a rev3 and the USB stack is about to be spawned.
pub fn enable() {
    ENABLED.store(true, Ordering::Release);
}

/// Render one line and hand it to the USB console.
///
/// Called by the macros below; never called directly. Safe from any context.
pub fn text(level: Level, args: fmt::Arguments<'_>) {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }

    let mut line: String<LINE_MAX> = String::new();
    // Milliseconds since boot. Integer formatting only: a float here would pull
    // `flt2dec` into the image for no benefit. The prefix cannot overflow a
    // 640-byte buffer.
    let _ = write!(
        line,
        "[{:>9} ms] {} ",
        Instant::now().as_millis(),
        level.tag()
    );
    // `heapless` refuses an argument that would not fit *whole* and returns Err,
    // leaving the line short — so the error, not the length, is the truncation
    // signal.
    let mut truncated = line.write_fmt(args).is_err();
    if line.len() + 2 > LINE_MAX {
        truncated = true;
    }

    if truncated {
        // Keep the newline so the next line starts on a fresh terminal row, and
        // mark the cut.
        while line.len() + 3 > LINE_MAX {
            if line.pop().is_none() {
                break;
            }
        }
        let _ = line.push_str("~\r\n");
    } else {
        let _ = line.push_str("\r\n");
    }

    let evicted = LINES.lock(|r| r.borrow_mut().push(line.as_bytes()));
    if evicted > 0 {
        DROPPED.fetch_add(evicted, Ordering::Relaxed);
    }
    LINE_READY.signal(());
}

/// Copy the oldest queued line into `out`; returns its length (including `\n`).
pub fn pop(out: &mut [u8]) -> Option<usize> {
    LINES.lock(|r| r.borrow_mut().pop(out))
}

/// Resolve when at least one line has been queued since the last call.
pub async fn wait_line() {
    LINE_READY.wait().await;
}

/// Number of lines dropped because the ring was full, then reset the count.
///
/// The console task reports this once the host starts reading, which is the only
/// moment the information is actionable.
pub fn take_dropped() -> u32 {
    DROPPED.swap(0, Ordering::Relaxed)
}

/// Log at INFO on both transports.
#[macro_export]
macro_rules! ulog_info {
    ($($arg:tt)*) => {{
        ::defmt::info!($($arg)*);
        $crate::ulog::text($crate::ulog::Level::Info, ::core::format_args!($($arg)*));
    }};
}

/// Log at WARN on both transports.
#[macro_export]
macro_rules! ulog_warn {
    ($($arg:tt)*) => {{
        ::defmt::warn!($($arg)*);
        $crate::ulog::text($crate::ulog::Level::Warn, ::core::format_args!($($arg)*));
    }};
}

/// Log at ERROR on both transports.
#[macro_export]
macro_rules! ulog_error {
    ($($arg:tt)*) => {{
        ::defmt::error!($($arg)*);
        $crate::ulog::text($crate::ulog::Level::Error, ::core::format_args!($($arg)*));
    }};
}

// `pub use ulog_warn as warn;` would be rejected as ambiguous with the builtin
// `warn` attribute when the path is a bare name; aliasing from the `crate::`
// path keeps the call site `ulog::warn!`.
pub use crate::{ulog_error as error, ulog_info as info, ulog_warn as warn};
