//! NVS run log and calibration store in the top 128 KiB of flash.
//!
//! Layout (see [`crate::board`]):
//!
//! ```text
//!   0x0806_0000  cal page A     4 KiB  ┐ ping-pong: one valid copy always
//!   0x0806_1000  cal page B     4 KiB  ┘ survives a power loss mid-write
//!   0x0806_2000  log bank A    60 KiB  ┐ one run per bank; the banks alternate
//!   0x0807_1000  log bank B    60 KiB  ┘ so the previous run is never lost
//!   0x0808_0000  end
//! ```
//!
//! # Why a bank, not a record ring
//!
//! A run is a coherent, self-describing blob: a header plus up to
//! [`crate::board::RUN_MAX_RECORDS`] fixed 32-byte records. Writing it into a
//! freshly erased bank and **writing the header last** means a power loss at
//! any point leaves that bank without a valid header — the boot scan ignores it
//! and the other bank still holds the last complete run. There is no torn
//! record to reason about and no index to keep in sync.
//!
//! The header is 64 bytes, every record 32 bytes, and every write is 8-byte
//! aligned, which is what the STM32G4 flash program unit requires.
//!
//! # Host side
//!
//! [`latest_run`] and [`RunRef::record`] read the flash through its
//! memory-mapped alias and verify each record's CRC, so the USB dump task does
//! not need the flash peripheral (which only the main loop owns for erase and
//! program). `analysis/cv_cal/fit_dmm.py` consumes the dump.

use core::ptr::write_volatile;
use core::sync::atomic::{fence, AtomicBool, Ordering};

use cortex_m::interrupt;
use embassy_stm32::pac;

use crate::board;
use crate::cal::Fit;
use crate::state::{RunMode, RunProfile};

/// Header magic: "NNV1".
pub const MAGIC: u32 = 0x4E4E_5631;
pub const VERSION: u8 = 1;

pub const HEADER_BYTES: usize = 64;
pub const CAL_BYTES: usize = 64;
pub const REC_BYTES: usize = 32;

// Run-header flags.
pub const HF_TRUNCATED: u8 = 1 << 0;
pub const HF_ABORTED: u8 = 1 << 1;
pub const HF_FIT_STORED: u8 = 1 << 2;
pub const HF_FIT_APPLIED: u8 = 1 << 3;
/// This run is a CC staircase: `start_mv`/`end_mv`/`step_mv` are mA and each
/// record's `vset_mv`/`cv_code`/`trim_lsb` are the current setpoint / CC DAC
/// code / CC servo trim.
pub const HF_CC_SWEEP: u8 = 1 << 4;

// Record flags.
pub const F_INA_OK: u16 = 1 << 0;
pub const F_CC_ACTIVE: u16 = 1 << 1;
pub const F_SAGGING: u16 = 1 << 2;
/// Servo mode in bits 3..4: 0 idle/off, 1 acquire, 2 track.
pub const F_SERVO_SHIFT: u16 = 3;
pub const F_SERVO_MASK: u16 = 0b11 << F_SERVO_SHIFT;
pub const F_SERVO_IDLE: u16 = 0 << F_SERVO_SHIFT;
pub const F_SERVO_ACQUIRE: u16 = 1 << F_SERVO_SHIFT;
pub const F_SERVO_TRACK: u16 = 2 << F_SERVO_SHIFT;
pub const F_PERF: u16 = 1 << 5;
pub const F_DOWN: u16 = 1 << 6;
pub const F_POINT_VALID: u16 = 1 << 7;
pub const F_RAMP: u16 = 1 << 8;
pub const F_PREAMBLE: u16 = 1 << 9;
/// This record belongs to a CC staircase: `vset_mv` is the current setpoint in
/// mA, `cv_code` is the CC DAC code, and `trim_lsb` is the CC servo trim.
pub const F_CC_SWEEP: u16 = 1 << 10;
/// The CC record was taken in the ×10 (`HighGain`) range.
pub const F_CC_HIGH_GAIN: u16 = 1 << 11;

/// Which physical bank a run lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bank {
    A,
    B,
}

impl Bank {
    pub const fn offset(self) -> u32 {
        match self {
            Self::A => board::NVS_BANK_A_OFFSET,
            Self::B => board::NVS_BANK_B_OFFSET,
        }
    }

    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
        }
    }
}

/// One logged sample or staircase point.
///
/// The field order matches [`Self::to_bytes`]; the two are the on-flash format
/// and must not drift. `vout_ina_mv` is the authoritative load-terminal voltage
/// (U12); `vout_adc_mv` is the fast ADC path for comparison. Powers are stored
/// in 10 mW units so the whole record fits 32 bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Record {
    /// Sample index within the run (0-based, monotonic).
    pub seq: u16,
    /// Milliseconds since run start, in 20 ms units (0..1310 s).
    pub t_20ms: u16,
    /// Staircase point index (0..103); 0 on the ramp.
    pub point: u16,
    pub vset_mv: u16,
    pub vout_ina_mv: u16,
    pub vout_adc_mv: u16,
    pub iout_ina_ma: i16,
    pub iout_adc_ma: i16,
    pub vin_mv: u16,
    pub iin_ma: i16,
    pub pin_10mw: u16,
    pub pout_10mw: u16,
    pub cv_code: u16,
    pub trim_lsb: i8,
    pub die_temp_c: i8,
    pub flags: u16,
}

impl Record {
    /// All-zero record, for the static RAM buffer. Zero `flags` means "no INA, no
    /// servo, no point valid", which is also the safe default.
    pub const EMPTY: Self = Self {
        seq: 0,
        t_20ms: 0,
        point: 0,
        vset_mv: 0,
        vout_ina_mv: 0,
        vout_adc_mv: 0,
        iout_ina_ma: 0,
        iout_adc_ma: 0,
        vin_mv: 0,
        iin_ma: 0,
        pin_10mw: 0,
        pout_10mw: 0,
        cv_code: 0,
        trim_lsb: 0,
        die_temp_c: 0,
        flags: 0,
    };

    pub fn to_bytes(self) -> [u8; REC_BYTES] {
        let mut b = [0u8; REC_BYTES];
        put_u16(&mut b, 0, self.seq);
        put_u16(&mut b, 2, self.t_20ms);
        put_u16(&mut b, 4, self.point);
        put_u16(&mut b, 6, self.vset_mv);
        put_u16(&mut b, 8, self.vout_ina_mv);
        put_u16(&mut b, 10, self.vout_adc_mv);
        put_u16(&mut b, 12, self.iout_ina_ma as u16);
        put_u16(&mut b, 14, self.iout_adc_ma as u16);
        put_u16(&mut b, 16, self.vin_mv);
        put_u16(&mut b, 18, self.iin_ma as u16);
        put_u16(&mut b, 20, self.pin_10mw);
        put_u16(&mut b, 22, self.pout_10mw);
        put_u16(&mut b, 24, self.cv_code);
        b[26] = self.trim_lsb as u8;
        b[27] = self.die_temp_c as u8;
        put_u16(&mut b, 28, self.flags);
        let crc = crc16(&b[..30]);
        put_u16(&mut b, 30, crc);
        b
    }

    pub fn from_bytes(b: &[u8; REC_BYTES]) -> Option<Self> {
        if crc16(&b[..30]) != get_u16(b, 30) {
            return None;
        }
        Some(Self {
            seq: get_u16(b, 0),
            t_20ms: get_u16(b, 2),
            point: get_u16(b, 4),
            vset_mv: get_u16(b, 6),
            vout_ina_mv: get_u16(b, 8),
            vout_adc_mv: get_u16(b, 10),
            iout_ina_ma: get_u16(b, 12) as i16,
            iout_adc_ma: get_u16(b, 14) as i16,
            vin_mv: get_u16(b, 16),
            iin_ma: get_u16(b, 18) as i16,
            pin_10mw: get_u16(b, 20),
            pout_10mw: get_u16(b, 22),
            cv_code: get_u16(b, 24),
            trim_lsb: b[26] as i8,
            die_temp_c: b[27] as i8,
            flags: get_u16(b, 28),
        })
    }

    pub fn elapsed_ms(&self) -> u32 {
        self.t_20ms as u32 * 20
    }

    pub fn servo_mode(&self) -> u8 {
        ((self.flags & F_SERVO_MASK) >> F_SERVO_SHIFT) as u8
    }
}

/// Run metadata, written as the last operation of a save.
#[derive(Clone, Copy, Debug, Default)]
pub struct RunHeader {
    pub run_seq: u32,
    pub start_uptime_ms: u32,
    pub mode: RunMode,
    pub profile: RunProfile,
    pub flags: u8,
    pub start_mv: u16,
    pub end_mv: u16,
    pub step_mv: u16,
    pub dwell_ms: u16,
    pub settle_ms: u16,
    pub ramp_mv_s: u16,
    pub preamble_ms: u16,
    pub sample_ms: u16,
    /// Staircase steps the profile intended (0 when not known).
    pub points: u16,
    /// Records actually stored.
    pub samples: u16,
    pub duration_ms: u32,
    pub i_set_ma: u16,
    pub fit_a_mv: u32,
    pub fit_b_uv: u32,
    pub fit_points: u16,
    pub fit_max_resid_mv: u16,
    pub fit_mean_resid_mv: u16,
    /// 1 when the on-board CAL fit was applied to the live map.
    pub fit_applied: u8,
}

impl RunHeader {
    pub fn to_bytes(self) -> [u8; HEADER_BYTES] {
        let mut b = [0u8; HEADER_BYTES];
        put_u32(&mut b, 0, MAGIC);
        b[4] = VERSION;
        b[5] = self.mode as u8;
        b[6] = self.profile as u8;
        b[7] = self.flags;
        put_u32(&mut b, 8, self.run_seq);
        put_u32(&mut b, 12, self.start_uptime_ms);
        put_u16(&mut b, 16, self.start_mv);
        put_u16(&mut b, 18, self.end_mv);
        put_u16(&mut b, 20, self.step_mv);
        put_u16(&mut b, 22, self.dwell_ms);
        put_u16(&mut b, 24, self.settle_ms);
        put_u16(&mut b, 26, self.ramp_mv_s);
        put_u16(&mut b, 28, self.preamble_ms);
        put_u16(&mut b, 30, self.sample_ms);
        put_u16(&mut b, 32, self.points);
        put_u16(&mut b, 34, self.samples);
        put_u32(&mut b, 36, self.duration_ms);
        put_u16(&mut b, 40, self.i_set_ma);
        put_u32(&mut b, 44, self.fit_a_mv);
        put_u32(&mut b, 48, self.fit_b_uv);
        put_u16(&mut b, 52, self.fit_points);
        put_u16(&mut b, 54, self.fit_max_resid_mv);
        put_u16(&mut b, 56, self.fit_mean_resid_mv);
        b[58] = self.fit_applied;
        // 59..60 reserved.
        let crc = crc16(&b[..60]);
        put_u16(&mut b, 60, crc);
        b
    }

    pub fn from_bytes(b: &[u8; HEADER_BYTES]) -> Option<Self> {
        if get_u32(b, 0) != MAGIC || b[4] != VERSION {
            return None;
        }
        if crc16(&b[..60]) != get_u16(b, 60) {
            return None;
        }
        Some(Self {
            run_seq: get_u32(b, 8),
            start_uptime_ms: get_u32(b, 12),
            mode: RunMode::from_u8(b[5])?,
            profile: RunProfile::from_u8(b[6])?,
            flags: b[7],
            start_mv: get_u16(b, 16),
            end_mv: get_u16(b, 18),
            step_mv: get_u16(b, 20),
            dwell_ms: get_u16(b, 22),
            settle_ms: get_u16(b, 24),
            ramp_mv_s: get_u16(b, 26),
            preamble_ms: get_u16(b, 28),
            sample_ms: get_u16(b, 30),
            points: get_u16(b, 32),
            samples: get_u16(b, 34),
            duration_ms: get_u32(b, 36),
            i_set_ma: get_u16(b, 40),
            fit_a_mv: get_u32(b, 44),
            fit_b_uv: get_u32(b, 48),
            fit_points: get_u16(b, 52),
            fit_max_resid_mv: get_u16(b, 54),
            fit_mean_resid_mv: get_u16(b, 56),
            fit_applied: b[58],
        })
    }

    /// The stored fit as a [`Fit`], if one was recorded.
    pub fn stored_fit(&self) -> Option<Fit> {
        if self.fit_points == 0 || self.fit_b_uv == 0 {
            return None;
        }
        Some(Fit {
            a_mv: self.fit_a_mv,
            b_uv_per_lsb: self.fit_b_uv,
            points: self.fit_points,
            max_resid_mv: self.fit_max_resid_mv as u32,
            mean_resid_mv: self.fit_mean_resid_mv as u32,
        })
    }
}

/// A complete run found in flash.
#[derive(Clone, Copy, Debug)]
pub struct RunRef {
    pub bank: Bank,
    pub header: RunHeader,
}

impl RunRef {
    /// Read record `index`; `None` past the end or on a CRC failure (a torn
    /// write — the dump then reports what it has).
    pub fn record(&self, index: usize) -> Option<Record> {
        if index >= self.header.samples as usize || index >= board::RUN_MAX_RECORDS {
            return None;
        }
        let offset = self.bank.offset()
            + HEADER_BYTES as u32
            + (index as u32) * REC_BYTES as u32;
        let mut b = [0u8; REC_BYTES];
        read_flash(offset, &mut b);
        Record::from_bytes(&b)
    }

    /// Number of records that read back with a valid CRC. The header was
    /// written last, so this should equal `samples`; a short count means the
    /// flash read itself failed or the record was corrupted.
    pub fn verified_len(&self) -> u16 {
        let mut n = 0;
        while n < self.header.samples && self.record(n as usize).is_some() {
            n += 1;
        }
        n
    }
}

/// The newest complete run, or `None` if both banks are blank/incomplete.
pub fn latest_run() -> Option<RunRef> {
    let a = read_header(Bank::A);
    let b = read_header(Bank::B);
    match (a, b) {
        (Some(ha), Some(hb)) => {
            if ha.run_seq >= hb.run_seq {
                Some(RunRef { bank: Bank::A, header: ha })
            } else {
                Some(RunRef { bank: Bank::B, header: hb })
            }
        }
        (Some(h), None) => Some(RunRef { bank: Bank::A, header: h }),
        (None, Some(h)) => Some(RunRef { bank: Bank::B, header: h }),
        (None, None) => None,
    }
}

/// Read and validate one bank's header.
pub fn read_header(bank: Bank) -> Option<RunHeader> {
    let mut b = [0u8; HEADER_BYTES];
    read_flash(bank.offset(), &mut b);
    let h = RunHeader::from_bytes(&b)?;
    if h.samples as usize > board::RUN_MAX_RECORDS {
        return None;
    }
    if HEADER_BYTES as u32 + (h.samples as u32) * REC_BYTES as u32 > board::NVS_BANK_BYTES {
        return None;
    }
    Some(h)
}

/// A calibration record: the fit plus enough provenance to tell two copies
/// apart and to explain where it came from.
#[derive(Clone, Copy, Debug)]
pub struct CalRecord {
    pub fit: Fit,
    pub seq: u32,
    pub uptime_ms: u32,
    /// 0 = on-board CAL fit, 1 = PC/DMM fit written by a future command.
    pub source: u8,
}

impl CalRecord {
    fn to_bytes(self) -> [u8; CAL_BYTES] {
        let mut b = [0u8; CAL_BYTES];
        put_u32(&mut b, 0, MAGIC);
        b[4] = VERSION;
        b[5] = 1; // valid
        b[6] = self.source;
        put_u32(&mut b, 8, self.seq);
        put_u32(&mut b, 12, self.fit.a_mv);
        put_u32(&mut b, 16, self.fit.b_uv_per_lsb);
        put_u16(&mut b, 20, self.fit.points);
        put_u16(&mut b, 22, self.fit.max_resid_mv.min(u16::MAX as u32) as u16);
        put_u16(&mut b, 24, self.fit.mean_resid_mv.min(u16::MAX as u32) as u16);
        put_u32(&mut b, 28, self.uptime_ms);
        let crc = crc16(&b[..60]);
        put_u16(&mut b, 60, crc);
        b
    }

    fn from_bytes(b: &[u8; CAL_BYTES]) -> Option<Self> {
        if get_u32(b, 0) != MAGIC || b[4] != VERSION || b[5] != 1 {
            return None;
        }
        if crc16(&b[..60]) != get_u16(b, 60) {
            return None;
        }
        let fit = Fit {
            a_mv: get_u32(b, 12),
            b_uv_per_lsb: get_u32(b, 16),
            points: get_u16(b, 20),
            max_resid_mv: get_u16(b, 22) as u32,
            mean_resid_mv: get_u16(b, 24) as u32,
        };
        fit.check().ok()?;
        Some(Self {
            fit,
            seq: get_u32(b, 8),
            uptime_ms: get_u32(b, 28),
            source: b[6],
        })
    }
}

/// Read the newest valid calibration record. Raw read: safe before the flash
/// peripheral is claimed.
pub fn read_cal() -> Option<CalRecord> {
    let a = read_cal_page(board::NVS_CAL_A_OFFSET);
    let b = read_cal_page(board::NVS_CAL_B_OFFSET);
    match (a, b) {
        (Some(ca), Some(cb)) => Some(if ca.seq >= cb.seq { ca } else { cb }),
        (Some(c), None) | (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

fn read_cal_page(offset: u32) -> Option<CalRecord> {
    let mut b = [0u8; CAL_BYTES];
    read_flash(offset, &mut b);
    CalRecord::from_bytes(&b)
}

/// Whether a save is in progress; the dump task uses this to avoid reading a
/// header that is being rewritten. (The header is written last, so this is
/// belt-and-braces; the CRC is the real guard.)
pub static SAVING: AtomicBool = AtomicBool::new(false);

/// Owns the NVS erase/program path. Reads use the memory-mapped alias.
///
/// The driver talks to the FLASH controller through the PAC rather than
/// `embassy_stm32::flash` because this part may be configured **single-bank or
/// dual-bank**, and the embassy driver refuses to construct on a mismatch. The
/// NVS region sits at 0x0806_0000..0x0808_0000:
///
/// * single-bank: 4 KiB pages, page number = offset / 4096;
/// * dual-bank:   bank 2 starts at 0x0804_0000 with 2 KiB pages; page number =
///   (offset − 0x0804_0000) / 2048 and `BKER` selects bank 2.
///
/// Both modes program 64-bit doublewords, which is what every write here is
/// aligned to. The mode is read once from `FLASH_OPTR.DBANK` at boot.
pub struct Nvs {
    /// Highest run sequence seen in either bank.
    run_seq: u32,
    /// Sequence of the newest cal record.
    cal_seq: u32,
    /// `FLASH_OPTR.DBANK`.
    dual: bool,
}

/// First and last byte owned by the NVS, as offsets from the flash base.
const NVS_START: u32 = board::NVS_CAL_A_OFFSET;
const NVS_END: u32 = board::NVS_CAL_A_OFFSET + 0x0002_0000;
/// Start of bank 2 in dual-bank mode.
const DUAL_BANK2: u32 = 0x0004_0000;

impl Nvs {
    pub fn new() -> Self {
        let dual = pac::FLASH.optr().read().dbank();
        let run_seq = match latest_run() {
            Some(r) => r.header.run_seq,
            None => 0,
        };
        let cal_seq = read_cal().map(|c| c.seq).unwrap_or(0);
        Self {
            run_seq,
            cal_seq,
            dual,
        }
    }

    pub fn last_run_seq(&self) -> u32 {
        self.run_seq
    }

    /// True when the part is in dual-bank mode (the NVS then uses 2 KiB pages
    /// in bank 2). Logged at boot: it is the one piece of flash configuration
    /// that changes the erase geometry.
    pub fn dual_bank(&self) -> bool {
        self.dual
    }

    /// Erase the destination bank, write the records, then the header. The
    /// caller must have parked the output: a page erase stalls instruction
    /// fetch for tens of milliseconds.
    ///
    /// Returns the header as stored (with `run_seq`/`samples` filled in), or an
    /// error if a flash operation or the read-back verify failed.
    pub fn save_run(
        &mut self,
        mut header: RunHeader,
        records: &[Record],
    ) -> Result<RunHeader, Error> {
        SAVING.store(true, Ordering::Release);
        let result = self.save_run_inner(&mut header, records);
        SAVING.store(false, Ordering::Release);
        result
    }

    fn save_run_inner(
        &mut self,
        header: &mut RunHeader,
        records: &[Record],
    ) -> Result<RunHeader, Error> {
        let bank = match latest_run() {
            Some(r) => r.bank.other(),
            None => Bank::A,
        };
        let base = bank.offset();

        if records.len() > board::RUN_MAX_RECORDS {
            header.flags |= HF_TRUNCATED;
        }
        let n = records.len().min(board::RUN_MAX_RECORDS);

        self.erase_range(base, board::NVS_BANK_BYTES)?;

        // Serialise a page at a time (128 records = 4 KiB) so the stack never
        // holds the whole run. 32 bytes per record is already 8-byte aligned.
        let mut buf = [0u8; 4096];
        let mut done = 0usize;
        while done < n {
            let chunk = (n - done).min(128);
            for i in 0..chunk {
                let bytes = records[done + i].to_bytes();
                buf[i * REC_BYTES..(i + 1) * REC_BYTES].copy_from_slice(&bytes);
            }
            self.program(
                base + HEADER_BYTES as u32 + (done * REC_BYTES) as u32,
                &buf[..chunk * REC_BYTES],
            )?;
            done += chunk;
        }

        self.run_seq = self.run_seq.wrapping_add(1).max(1);
        header.run_seq = self.run_seq;
        header.samples = n as u16;
        let hb = header.to_bytes();
        self.program(base, &hb)?;

        // Read back the header and the last record: a failed program must not
        // masquerade as a saved run.
        let mut verify = [0u8; HEADER_BYTES];
        read_flash(base, &mut verify);
        let stored = RunHeader::from_bytes(&verify).ok_or(Error::Verify)?;
        if stored.run_seq != header.run_seq || stored.samples != header.samples {
            return Err(Error::Verify);
        }
        if n > 0 {
            let mut rb = [0u8; REC_BYTES];
            read_flash(
                base + HEADER_BYTES as u32 + ((n - 1) * REC_BYTES) as u32,
                &mut rb,
            );
            if Record::from_bytes(&rb).is_none() {
                return Err(Error::Verify);
            }
        }
        Ok(stored)
    }

    /// Write a calibration fit into the older cal page. The other page keeps
    /// the previous record until this one verifies, so a power loss leaves at
    /// least one valid copy.
    pub fn save_cal(&mut self, fit: &Fit, uptime_ms: u32) -> Result<CalRecord, Error> {
        fit.check().map_err(|_| Error::InvalidFit)?;
        let a = read_cal_page(board::NVS_CAL_A_OFFSET);
        let b = read_cal_page(board::NVS_CAL_B_OFFSET);
        // Erase the page that is not the newest valid one; when both are
        // invalid, start with A.
        let (offset, old_seq) = match (a, b) {
            (Some(ca), Some(cb)) => {
                if ca.seq >= cb.seq {
                    (board::NVS_CAL_B_OFFSET, ca.seq)
                } else {
                    (board::NVS_CAL_A_OFFSET, cb.seq)
                }
            }
            (Some(c), None) => (board::NVS_CAL_B_OFFSET, c.seq),
            (None, Some(c)) => (board::NVS_CAL_A_OFFSET, c.seq),
            (None, None) => (board::NVS_CAL_A_OFFSET, self.cal_seq),
        };
        let seq = old_seq.max(self.cal_seq).wrapping_add(1).max(1);
        let rec = CalRecord {
            fit: *fit,
            seq,
            uptime_ms,
            source: 0,
        };
        self.erase_range(offset, board::NVS_PAGE_BYTES)?;
        let bytes = rec.to_bytes();
        self.program(offset, &bytes)?;
        let mut verify = [0u8; CAL_BYTES];
        read_flash(offset, &mut verify);
        let stored = CalRecord::from_bytes(&verify).ok_or(Error::Verify)?;
        if stored.seq != seq || stored.fit != *fit {
            return Err(Error::Verify);
        }
        self.cal_seq = seq;
        Ok(stored)
    }

    /// Erase both cal pages and forget the stored fit. The compiled map (if
    /// `CV_CAL_VALID`) or the analytic network takes over.
    pub fn clear_cal(&mut self) -> Result<(), Error> {
        self.erase_range(board::NVS_CAL_A_OFFSET, board::NVS_PAGE_BYTES)?;
        self.erase_range(board::NVS_CAL_B_OFFSET, board::NVS_PAGE_BYTES)?;
        if read_cal().is_some() {
            return Err(Error::Verify);
        }
        self.cal_seq = 0;
        Ok(())
    }

    fn page_size(&self) -> u32 {
        if self.dual {
            2_048
        } else {
            4_096
        }
    }

    fn page_number(&self, offset: u32) -> u32 {
        if self.dual {
            (offset - DUAL_BANK2) / 2_048
        } else {
            offset / 4_096
        }
    }

    fn range_ok(&self, offset: u32, len: u32) -> bool {
        offset >= NVS_START
            && len > 0
            && offset
                .checked_add(len)
                .map(|end| end <= NVS_END)
                .unwrap_or(false)
    }

    fn erase_range(&mut self, offset: u32, len: u32) -> Result<(), Error> {
        if !self.range_ok(offset, len) {
            return Err(Error::Range);
        }
        let page = self.page_size();
        if offset % page != 0 || len % page != 0 {
            return Err(Error::Unaligned);
        }
        let mut at = offset;
        let end = offset + len;
        while at < end {
            self.erase_page(at)?;
            at += page;
        }
        Ok(())
    }

    fn erase_page(&mut self, offset: u32) -> Result<(), Error> {
        if !self.range_ok(offset, 1) || offset % self.page_size() != 0 {
            return Err(Error::Unaligned);
        }
        self.unlock();
        self.clear_errors();
        let page = self.page_number(offset);
        let dual = self.dual;
        // Cross-check the page number against the address it must erase. This
        // catches an arithmetic/mode mismatch before it can touch a page
        // outside the reserved region (the code lives below 0x0806_0000).
        let page_addr = if dual {
            DUAL_BANK2 + page * 2_048
        } else {
            page * 4_096
        };
        if page_addr != offset || page_addr < NVS_START || page_addr >= NVS_END {
            self.lock();
            return Err(Error::Range);
        }
        interrupt::free(|_| {
            pac::FLASH.cr().modify(|w| {
                w.set_per(true);
                if dual {
                    // The NVS region lives entirely in bank 2 when DBANK=1.
                    w.set_bker(true);
                }
                w.set_pnb(page as u8);
                w.set_strt(true);
            });
        });
        self.wait_busy();
        let result = self.check_errors();
        pac::FLASH.cr().modify(|w| w.set_per(false));
        self.lock();
        result
    }

    fn program(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Error> {
        if !self.range_ok(offset, bytes.len() as u32) {
            return Err(Error::Range);
        }
        if offset % 8 != 0 || bytes.len() % 8 != 0 {
            return Err(Error::Unaligned);
        }
        self.unlock();
        self.clear_errors();
        pac::FLASH.cr().modify(|w| w.set_pg(true));
        let mut addr = board::NVS_FLASH_BASE + offset;
        let mut result = Ok(());
        for chunk in bytes.chunks(8) {
            let lo = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let hi = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            unsafe {
                write_volatile(addr as *mut u32, lo);
                fence(Ordering::SeqCst);
                write_volatile((addr + 4) as *mut u32, hi);
                fence(Ordering::SeqCst);
            }
            self.wait_busy();
            if let Err(e) = self.check_errors() {
                result = Err(e);
                break;
            }
            addr += 8;
        }
        pac::FLASH.cr().modify(|w| w.set_pg(false));
        self.lock();
        result
    }

    fn unlock(&self) {
        self.wait_busy();
        if pac::FLASH.cr().read().lock() {
            pac::FLASH.keyr().write_value(0x4567_0123);
            pac::FLASH.keyr().write_value(0xCDEF_89AB);
        }
    }

    fn lock(&self) {
        pac::FLASH.cr().modify(|w| w.set_lock(true));
    }

    fn wait_busy(&self) {
        while pac::FLASH.sr().read().bsy() {}
    }

    fn clear_errors(&self) {
        // Write the status register back to itself: the error bits are W1C.
        pac::FLASH.sr().modify(|_| {});
    }

    fn check_errors(&self) -> Result<(), Error> {
        let sr = pac::FLASH.sr().read();
        if sr.wrperr() {
            Err(Error::Protected)
        } else if sr.pgaerr() {
            Err(Error::Unaligned)
        } else if sr.progerr()
            || sr.operr()
            || sr.sizerr()
            || sr.pgserr()
            || sr.miserr()
            || sr.fasterr()
            || sr.rderr()
        {
            Err(Error::Prog)
        } else {
            Ok(())
        }
    }
}

impl Default for Nvs {
    fn default() -> Self {
        Self::new()
    }
}

/// NVS operation failure, for the caller's log line.
#[derive(Clone, Copy, Debug)]
pub enum Error {
    /// An offset outside the reserved NVS region — refused before touching
    /// flash, so a bad calculation can never erase code.
    Range,
    Unaligned,
    Protected,
    Prog,
    Verify,
    InvalidFit,
}

impl Error {
    pub fn label(self) -> &'static str {
        match self {
            Self::Range => "NVS offset outside the reserved region",
            Self::Unaligned => "flash offset/length not 8-byte aligned",
            Self::Protected => "flash write-protected (option bytes)",
            Self::Prog => "flash program/erase error",
            Self::Verify => "flash read-back verify failed",
            Self::InvalidFit => "fit rejected",
        }
    }
}

// ---------------------------------------------------------------------------
// Byte helpers
// ---------------------------------------------------------------------------

fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn get_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// CRC-16/CCITT-FALSE. Small and table-free: the log is at most 60 KiB, and a
/// save already blocks the loop, so the bitwise loop is not worth a table.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Read from the memory-mapped flash alias. The region is reserved in
/// `memory.x` and never aliased by a Rust reference, so a raw read is sound.
fn read_flash(offset: u32, out: &mut [u8]) {
    let addr = (board::NVS_FLASH_BASE + offset) as *const u8;
    unsafe {
        core::ptr::copy_nonoverlapping(addr, out.as_mut_ptr(), out.len());
    }
}

/// Build the NVS owner. Reads the flash geometry and the last run/cal
/// sequence; no peripheral is claimed (the controller is driven through the
/// PAC), so this is safe to call before the board detect.
pub fn init() -> Nvs {
    Nvs::new()
}
