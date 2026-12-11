//! USB-FS CDC-ACM log console and NVS run dump (rev3 only).
//!
//! The STM32G474's USB device lives on **PA11 (`USB_DM`) / PA12 (`USB_DP`)**, the
//! only pins that carry it, wired through the USB-C connector and the TPD4S480
//! protection (see `PCB/ECO-rev3-usb-dfu.md`). The ROM DFU bootloader uses the
//! same pins, but only before the application starts, so there is no conflict:
//! when this task is running, the application owns the peripheral.
//!
//! # Two output paths
//!
//! * **Log mirror** — the task drains the plain-text ring from [`crate::ulog`]
//!   and writes it to the CDC IN endpoint. Host input is ignored on this path.
//! * **NVS dump** — a CFG-menu request wakes the task with [`request_dump`]; it
//!   reads the newest complete run from [`crate::nvs`] through the flash
//!   memory-mapped alias and streams it as CSV. The CSV carries a
//!   machine-readable `#` header (mode, profile, dwell, sample period, fit) and
//!   one row per record, so `analysis/cv_cal/fit_dmm.py` can join it to a
//!   5.5-digit DMM log.
//!
//! The dump bypasses the 8 KiB log ring: a 50 KiB run would otherwise evict
//! itself while the host drains it. During a dump the log ring may fill (it
//! drops oldest lines by design) and is drained immediately afterwards.
//!
//! # Wiring and host side
//!
//! Plug the board's USB-C port into a host. The board also draws its 5 V from
//! that port (a PC or a USB-C charger), while the TPS26750 continues to run USB-PD
//! on CC. Any serial terminal works:
//!
//! ```text
//! # Linux
//! screen /dev/ttyACM0 115200      # or: picocom -b 115200 /dev/ttyACM0
//! # macOS
//! screen /dev/tty.usbmodem* 115200
//! ```
//!
//! The baud rate is ignored (it is a USB CDC link), but most terminals want one.
//!
//! # Backpressure
//!
//! Nothing here can stall the firmware control loop: the log macro only pushes
//! into a bounded ring ([`crate::ulog`]), and this task is the only reader. When
//! the host is not reading, the ring drops its oldest lines and the console
//! catches up when the port is opened.

use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use embassy_futures::join::join;
use embassy_futures::select::{select, Either};
use embassy_stm32::peripherals;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};
use embassy_usb::class::cdc_acm::Sender;
use embassy_usb::UsbDevice;
use heapless::String;

use crate::nvs;
use crate::state::{DumpState, RunProfile};
use crate::ulog;

/// CDC-ACM bulk endpoint size for full speed.
pub const MAX_PACKET_SIZE: u16 = 64;

/// The concrete driver type, so the task signature stays readable.
pub type UsbDriver = embassy_stm32::usb::Driver<'static, peripherals::USB>;

/// Set by the CFG "NVS DUMP" confirmation; consumed by [`stream`].
static DUMP_REQUEST: AtomicBool = AtomicBool::new(false);
/// Published for the OLED and the main loop (`DumpState as u8`).
static DUMP_STATE: AtomicU8 = AtomicU8::new(DumpState::Idle as u8);
/// Wakes [`stream`] when a dump is requested (the log ring has its own signal).
static DUMP_SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Ask the console task to dump the newest NVS run. Safe from the UI/main
/// context; the actual stream starts in the USB task.
pub fn request_dump() {
    DUMP_STATE.store(DumpState::Waiting as u8, Ordering::Relaxed);
    DUMP_REQUEST.store(true, Ordering::Release);
    DUMP_SIGNAL.signal(());
}

/// Current dump progress, for the main loop to mirror into `AppState`.
pub fn dump_state() -> DumpState {
    DumpState::from_u8(DUMP_STATE.load(Ordering::Relaxed))
}

fn set_dump_state(state: DumpState) {
    DUMP_STATE.store(state as u8, Ordering::Relaxed);
}

/// Poll the USB device and stream queued log lines / requested dumps for as long
/// as the board runs.
#[embassy_executor::task]
pub async fn log_console_task(
    mut device: UsbDevice<'static, UsbDriver>,
    mut sender: Sender<'static, UsbDriver>,
) {
    loop {
        join(device.run(), stream(&mut sender)).await;
    }
}

/// Drain the text ring into the CDC endpoint, and service dump requests.
///
/// `device.run()` is polled concurrently by the caller (via `join`), which is
/// what services enumeration and the control endpoint; this half only writes
/// data.
async fn stream(sender: &mut Sender<'static, UsbDriver>) {
    loop {
        // One line of scratch for the copy out of the ring; the ring is only
        // locked for that copy, never across the (fallible) USB write.
        let mut line = [0u8; ulog::LINE_MAX];
        while let Some(n) = ulog::pop(&mut line) {
            // If the host goes away mid-line, wait for it to come back and then
            // retry the *same* line: it is already out of the ring, and dropping
            // it here would lose the oldest data silently (the ring's own
            // eviction, which is counted, is what should report loss).
            while !write_line(sender, &line[..n]).await {
                sender.wait_connection().await;
            }
        }

        // If the ring had to evict lines (host not reading), say so now that the
        // host is reading again — a silent gap in a log is worse than a marker.
        let dropped = ulog::take_dropped();
        if dropped > 0 {
            let mut note: String<96> = String::new();
            let _ = write!(
                note,
                "[      usb ms] WARN  {} log line(s) dropped while the host was not reading\r\n",
                dropped
            );
            let _ = write_line(sender, note.as_bytes()).await;
        }

        if DUMP_REQUEST.swap(false, Ordering::AcqRel) {
            dump(sender).await;
            continue;
        }

        // Wake on a new log line or on a dump request. The signal latches, so a
        // request that lands between the swap and this wait is not lost.
        let _ = select(ulog::wait_line(), DUMP_SIGNAL.wait()).await;
    }
}

/// Stream the newest complete run as CSV.
///
/// The first line is a `# key=value` header; the second is the column header;
/// each record follows; the last line is `# end`. The record rows carry
/// `t_ms`, the staircase `point`, both voltage paths and both current paths, so
/// a DMM CSV can be joined by plateau order (staircase) or by the ramp's time
/// profile.
async fn dump(sender: &mut Sender<'static, UsbDriver>) {
    set_dump_state(DumpState::Waiting);
    // Do not hang the console forever if no terminal is attached; the UI can
    // retry the dump once a host is on the port.
    if let Either::Second(_) = select(
        sender.wait_connection(),
        Timer::after(Duration::from_secs(30)),
    )
    .await
    {
        set_dump_state(DumpState::Failed);
        return;
    }
    set_dump_state(DumpState::Active);

    // A run save rewrites the header last, but a dump that lands between the
    // erase and the header would briefly see no run. Wait it out.
    while nvs::SAVING.load(Ordering::Acquire) {
        Timer::after(Duration::from_millis(20)).await;
    }

    let Some(run) = nvs::latest_run() else {
        set_dump_state(DumpState::NoRun);
        return;
    };
    let h = run.header;
    let verified = run.verified_len();

    let cc = h.profile == RunProfile::CcStaircase;
    let cc_note = if cc { " cc_sweep=1 cc_units=ma" } else { "" };
    let mut s: String<512> = String::new();
    let _ = write!(
        s,
        "# nitride-nano run={} mode={} profile={} flags={} samples={} verified={} duration_ms={} start_mv={} end_mv={} step_mv={} dwell_ms={} settle_ms={} ramp_mv_s={} preamble_ms={} sample_ms={} points={} iset_ma={} fit_a_mv={} fit_b_uv={} fit_points={} fit_max_resid_mv={} fit_mean_resid_mv={} fit_applied={}{}\r\n",
        h.run_seq,
        h.mode.label(),
        h.profile.label(),
        h.flags,
        h.samples,
        verified,
        h.duration_ms,
        h.start_mv,
        h.end_mv,
        h.step_mv,
        h.dwell_ms,
        h.settle_ms,
        h.ramp_mv_s,
        h.preamble_ms,
        h.sample_ms,
        h.points,
        h.i_set_ma,
        h.fit_a_mv,
        h.fit_b_uv,
        h.fit_points,
        h.fit_max_resid_mv,
        h.fit_mean_resid_mv,
        h.fit_applied,
        cc_note
    );
    if !write_line(sender, s.as_bytes()).await {
        set_dump_state(DumpState::Failed);
        return;
    }

    s.clear();
    let cols: &str = if cc {
        "t_ms,seq,point,iset_ma,vout_ina_mv,vout_adc_mv,iout_ina_ma,iout_adc_ma,vin_mv,iin_ma,pin_mw,pout_mw,cc_code,cc_trim,die_temp_c,flags\r\n"
    } else {
        "t_ms,seq,point,vset_mv,vout_ina_mv,vout_adc_mv,iout_ina_ma,iout_adc_ma,vin_mv,iin_ma,pin_mw,pout_mw,cv_code,trim_lsb,die_temp_c,flags\r\n"
    };
    let _ = write!(s, "{cols}");
    if !write_line(sender, s.as_bytes()).await {
        set_dump_state(DumpState::Failed);
        return;
    }

    for i in 0..verified as usize {
        let Some(r) = run.record(i) else {
            break;
        };
        s.clear();
        let _ = write!(
            s,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\r\n",
            r.elapsed_ms(),
            r.seq,
            r.point,
            r.vset_mv,
            r.vout_ina_mv,
            r.vout_adc_mv,
            r.iout_ina_ma,
            r.iout_adc_ma,
            r.vin_mv,
            r.iin_ma,
            r.pin_10mw as u32 * 10,
            r.pout_10mw as u32 * 10,
            r.cv_code,
            r.trim_lsb,
            r.die_temp_c,
            r.flags
        );
        if !write_line(sender, s.as_bytes()).await {
            set_dump_state(DumpState::Failed);
            return;
        }
    }

    s.clear();
    if verified < h.samples {
        let _ = write!(
            s,
            "# warning: only {} of {} records verified (torn tail)\r\n",
            verified, h.samples
        );
        let _ = write_line(sender, s.as_bytes()).await;
        s.clear();
    }
    let _ = write!(s, "# end\r\n");
    if !write_line(sender, s.as_bytes()).await {
        set_dump_state(DumpState::Failed);
        return;
    }
    set_dump_state(DumpState::Done);
}

/// Write one line as a sequence of full-speed packets.
///
/// A bulk transfer only completes on a short packet (or a zero-length packet
/// after a full-sized one), so a line whose length is an exact multiple of
/// [`MAX_PACKET_SIZE`] is followed by a ZLP — otherwise the host's read would
/// sit on the last packet until the next line arrived.
async fn write_line(sender: &mut Sender<'static, UsbDriver>, line: &[u8]) -> bool {
    let mps = MAX_PACKET_SIZE as usize;
    for chunk in line.chunks(mps) {
        if sender.write_packet(chunk).await.is_err() {
            return false;
        }
    }
    if line.len().is_multiple_of(mps) && sender.write_packet(&[]).await.is_err() {
        return false;
    }
    true
}
