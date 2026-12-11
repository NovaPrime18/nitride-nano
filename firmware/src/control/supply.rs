//! Output-stage supervisor: fault checks, the rev3 three-pin power-up sequence,
//! and CV/CC DAC updates. [`SupplyController::tick`] runs every
//! [`crate::board::SUPPLY_TICK_MS`] from the main loop while holding the
//! `APP_STATE` lock.
//!
//! # Power-up ordering
//!
//! rev3 replaced the single `Conv-Disable` line with three pins, and the order is
//! safety-critical. [`crate::control::sequencer`] owns the decision logic (which
//! stage we are in, and what each pin should be); this file owns the *application*
//! order within one tick, which is why the DACs are programmed from the stage
//! **before** the GPIOs move:
//!
//! 1. latch faults;
//! 2. compute `want_on`;
//! 3. step the sequencer;
//! 4. program CV/CC from the resulting stage — the CC DAC must already be at or
//!    above the cold-start floor when `CNV-EN-LOADEN` is raised, or the LT8390A
//!    never leaves its `UP/PRE` state;
//! 5. drive the three power-path pins;
//! 6. latch any fault the sequencer raised.
//!
//! # Diagnostics
//!
//! The controller emits an edge-triggered line whenever the mode, stage, enable
//! state, latched fault, or clamped current limit changes, plus one consolidated
//! snapshot per [`board::SUPPLY_LOG_MS`] split into three greppable lines:
//!
//! * `supply[ctl]:` — mode/enable/fault, setpoints, CV & CC DAC codes, and what
//!   those codes actually command (mapped Vout, CTRL voltage, CC estimate).
//! * `supply[lim]:` — the current-limit breakdown (`i_cap`, input `p_cap`, the
//!   power-derived `i_power_cap`, the winning `i_limit`) and the two flags that
//!   matter: `power_clamped` and `cc_active`.
//! * `supply[meas]:` — measured Vout/Iout (and the error vs setpoint), input
//!   telemetry, and the *nominal* vs *implied* CV DAC pin voltage.
//!
//! `dac_nom` vs `dac_impl` is the deliberate setpoint-accuracy probe: `dac_nom`
//! is `VREF·code/4095`, while `dac_impl` is what the measured output says the
//! DAC pin must be (assuming FB = 1 V and the nominal R19/R20/R36). If they
//! disagree by tens of mV, the DAC pin is not at the voltage the map assumes —
//! a DAC/reference problem, not a firmware map problem.

use crate::ulog;

use embassy_stm32::dac::{DacCh1, Value};
use embassy_stm32::mode::Blocking;
use embassy_stm32::peripherals::{DAC1, DAC2};
use embassy_time::{Duration, Instant};

use crate::board;
use crate::board::CcRange;
use crate::control::dac_cc::CcDac;
use crate::control::dac_cv::CvDac;
use crate::control::sequencer::{Inputs, Sequencer, Stage};
use crate::hal::converter_enable::ConverterEnable;
use crate::hal::high_gain::HighGain;
use crate::hal::load_enable::LoadEnable;
use crate::hal::output_switch::OutputSwitch;
use crate::state::{
    CcServoState, CvServoState, Fault, OutInaTelemetry, RunMode, RunProfile, SupplyMode,
    SweepPhase,
};

/// How the CV metrology servo is currently acting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CvServoMode {
    /// Not steering: the static map alone holds the output.
    Idle,
    /// The output is settling, then one or more model-based corrections.
    Acquire,
    /// Slow drift removal after acquisition.
    Track,
}

impl From<CvServoMode> for CvServoState {
    fn from(m: CvServoMode) -> Self {
        match m {
            CvServoMode::Idle => CvServoState::Idle,
            CvServoMode::Acquire => CvServoState::Acquire,
            CvServoMode::Track => CvServoState::Track,
        }
    }
}

impl CvServoMode {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Acquire => "acq",
            Self::Track => "track",
        }
    }
}

/// State of the CV metrology servo: the outer loop that trims the CV DAC
/// against the output INA228 (U12).
///
/// The map is the feedforward path; this loop only removes what the map cannot
/// know — DAC INL, temperature drift, and the load-path drop. Acquisition is
/// deliberately model-based: once the output is quiet, a single
/// `Δtrim = err / B` step replaces the old ±1-code-per-500 ms walk, and a
/// second step removes the residual if the plant gain was a little off.
/// Tracking afterwards is slow and bounded so it cannot chase a load transient.
struct CvServo {
    mode: CvServoMode,
    /// Setpoint this trim belongs to; a change invalidates everything.
    vset_mv: u32,
    /// Accumulated trim in DAC codes. `target = map_code − trim`, so a positive
    /// trim raises the output.
    trim_lsb: i16,
    /// Sequence number of the last U12 sample consumed.
    last_seq: u32,
    /// Bus voltage of the previous fresh sample, for the stability test.
    last_sample_mv: u32,
    /// Samples in the current quiet window (see `CV_SERVO_STABLE_SAMPLES`).
    stable_samples: u8,
    /// Earliest time the next sample may be judged.
    deadline: Instant,
    /// When this acquisition started, for the `settled` timing log.
    acquire_started: Instant,
    /// Corrections applied in this acquisition.
    steps: u8,
    /// Output voltage before the last correction and the movement the plant
    /// model expects from it, for the "did the output follow?" check.
    vout_before_mv: u32,
    expected_delta_mv: i32,
    /// Set when the output did not follow a correction.
    stuck: bool,
    /// When the last tracking correction was considered.
    last_track: Instant,
    /// One-time latch for the trim-clamp warning.
    clamp_logged: bool,
}

impl CvServo {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            mode: CvServoMode::Idle,
            vset_mv: 0,
            trim_lsb: 0,
            last_seq: 0,
            last_sample_mv: 0,
            stable_samples: 0,
            deadline: now,
            acquire_started: now,
            steps: 0,
            vout_before_mv: 0,
            expected_delta_mv: 0,
            stuck: false,
            last_track: now,
            clamp_logged: false,
        }
    }

    /// Park the loop on the static map and forget the old setpoint's trim.
    fn reset(&mut self, vset_mv: u32, now: Instant) {
        self.mode = CvServoMode::Idle;
        self.vset_mv = vset_mv;
        self.trim_lsb = 0;
        self.last_sample_mv = 0;
        self.stable_samples = 0;
        self.steps = 0;
        self.expected_delta_mv = 0;
        self.stuck = false;
        self.clamp_logged = false;
        self.last_track = now;
        self.deadline = now;
        self.acquire_started = now;
    }

    /// Start a fresh acquisition at `vset_mv`, discarding the old trim: at a new
    /// setpoint the map is the correct starting point.
    fn begin_acquire(&mut self, vset_mv: u32, out: &OutInaTelemetry, now: Instant) {
        self.mode = CvServoMode::Acquire;
        self.vset_mv = vset_mv;
        self.trim_lsb = 0;
        self.last_seq = out.sample_seq;
        self.last_sample_mv = out.bus_mv;
        self.stable_samples = 0;
        self.deadline = now + Duration::from_millis(board::CV_SERVO_MIN_SETTLE_MS);
        self.acquire_started = now;
        self.steps = 0;
        self.vout_before_mv = out.bus_mv;
        self.expected_delta_mv = 0;
        self.stuck = false;
        self.last_track = now;
        self.clamp_logged = false;
        ulog::info!(
            "cv servo: acquire (vset={} mV, vout_ina={} mV, trim={} lsb)",
            vset_mv,
            out.bus_mv,
            self.trim_lsb
        );
    }

    /// Re-measure without discarding the accumulated trim. Used when a load
    /// step moves the output after acquisition: the drift correction already
    /// earned is still valid, only the residual needs re-measuring.
    fn reacquire(&mut self, out: &OutInaTelemetry, now: Instant) {
        self.mode = CvServoMode::Acquire;
        self.last_seq = out.sample_seq;
        self.last_sample_mv = out.bus_mv;
        self.stable_samples = 0;
        self.deadline = now + Duration::from_millis(board::CV_SERVO_MIN_SETTLE_MS);
        self.acquire_started = now;
        self.steps = 0;
        self.vout_before_mv = out.bus_mv;
        self.expected_delta_mv = 0;
        self.stuck = false;
        self.clamp_logged = false;
    }

    /// One model-based correction, or the decision to stop. Called only with a
    /// sample the caller has already established is new.
    fn step(&mut self, out: &OutInaTelemetry, now: Instant) {
        self.last_seq = out.sample_seq;

        // Let the converter and at least one full conversion settle after the
        // last code change before judging anything.
        if now < self.deadline {
            return;
        }

        // Build the quiet window from post-change samples. The first sample
        // after the deadline starts a new window at its own value, so the
        // pre-change reading cannot masquerade as "no movement".
        if self.stable_samples == 0 {
            self.last_sample_mv = out.bus_mv;
            self.stable_samples = 1;
            return;
        }
        let delta_mv = out.bus_mv as i32 - self.last_sample_mv as i32;
        self.last_sample_mv = out.bus_mv;
        if delta_mv.unsigned_abs() <= board::CV_SERVO_STABLE_MV {
            self.stable_samples = self.stable_samples.saturating_add(1);
        } else {
            self.stable_samples = 1;
        }
        if self.stable_samples < board::CV_SERVO_STABLE_SAMPLES {
            return;
        }

        let err_mv = self.vset_mv as i64 - out.bus_mv as i64;
        if err_mv.unsigned_abs() <= board::CV_SERVO_DEADBAND_MV as u64 {
            self.mode = CvServoMode::Track;
            self.last_track = now;
            ulog::info!(
                "cv servo: settled after {} ms of acquisition, err={} mV, trim={} lsb (vset={} vout_ina={}, {} step(s))",
                now.duration_since(self.acquire_started).as_millis(),
                err_mv,
                self.trim_lsb,
                self.vset_mv,
                out.bus_mv,
                self.steps
            );
            return;
        }

        // Judge the correction that got us here, if any. Only reached when the
        // output is quiet *and* still outside the deadband: a correction that
        // landed inside the deadband has done its job and is not "stuck".
        if self.steps > 0 {
            let moved = out.bus_mv as i32 - self.vout_before_mv as i32;
            let expected = self.expected_delta_mv;
            let expected_abs = expected.unsigned_abs();
            let followed = expected_abs == 0
                || (moved.signum() == expected.signum()
                    && moved.unsigned_abs() * 100 >= expected_abs * board::CV_SERVO_STUCK_PCT);
            if !followed {
                self.stuck = true;
                ulog::warn!(
                    "cv servo: output did not follow the trim (expected {} mV, saw {} mV at {} mV) - holding the current trim; a no-load downward step only bleeds through the dividers (~1 V/s) and the converter cannot sink",
                    expected,
                    moved,
                    out.bus_mv
                );
            }
        }

        if self.stuck || self.steps >= board::CV_SERVO_MAX_ACQUIRE_STEPS {
            self.mode = CvServoMode::Track;
            self.last_track = now;
            ulog::warn!(
                "cv servo: holding trim={} lsb after {} step(s), err={} mV (vset={} vout_ina={}) - {}",
                self.trim_lsb,
                self.steps,
                err_mv,
                self.vset_mv,
                out.bus_mv,
                if self.stuck {
                    "output cannot follow"
                } else {
                    "step budget spent"
                }
            );
            return;
        }

        // One Newton step on the measured plant gain: Δcode = err / B. The
        // rounding leaves at most half a code of residual, which is inside the
        // deadband; a second step only exists to absorb gain error.
        let b_uv = CvDac::uv_per_lsb() as i64;
        let num = err_mv * 1_000;
        let mut step = if num >= 0 {
            (num + b_uv / 2) / b_uv
        } else {
            (num - b_uv / 2) / b_uv
        };
        step = step.clamp(
            -(board::CV_SERVO_MAX_STEP_LSB as i64),
            board::CV_SERVO_MAX_STEP_LSB as i64,
        );
        if step == 0 {
            step = if err_mv > 0 { 1 } else { -1 };
        }

        let wanted = self.trim_lsb as i64 + step;
        let clamped = wanted.clamp(
            -(board::CV_SERVO_MAX_TRIM_LSB as i64),
            board::CV_SERVO_MAX_TRIM_LSB as i64,
        );
        if clamped != wanted && !self.clamp_logged {
            self.clamp_logged = true;
            ulog::warn!(
                "cv servo: TRIM CLAMPED at {} lsb ({} lsb = ~{} mV of authority) - the map is off by more than the servo can correct; run the CV calibration (analysis/cv_cal/fit.py)",
                board::CV_SERVO_MAX_TRIM_LSB,
                board::CV_SERVO_MAX_TRIM_LSB,
                board::CV_SERVO_MAX_TRIM_LSB as u32 * CvDac::uv_per_lsb() / 1_000
            );
        }
        let applied = clamped - self.trim_lsb as i64;
        if applied == 0 {
            // Already at the clamp: no point waiting for another sample.
            self.mode = CvServoMode::Track;
            self.last_track = now;
            return;
        }

        self.trim_lsb = clamped as i16;
        self.steps = self.steps.saturating_add(1);
        self.vout_before_mv = out.bus_mv;
        self.expected_delta_mv = (applied * b_uv / 1_000) as i32;
        self.deadline = now + Duration::from_millis(board::CV_SERVO_MIN_SETTLE_MS);
        self.stable_samples = 0;
        self.last_sample_mv = out.bus_mv;

        ulog::info!(
            "cv servo: acquire err={} mV -> trim={} lsb ({} code, expected {} mV; vset={} vout_ina={})",
            err_mv,
            self.trim_lsb,
            applied,
            self.expected_delta_mv,
            self.vset_mv,
            out.bus_mv
        );
    }

    /// Slow drift removal. Only small corrections, only once per
    /// [`board::CV_SERVO_TRACK_PERIOD_MS`]; a large error hands back to
    /// acquisition so a load step is caught by one model-based step, not a
    /// 57.6 mV/s crawl.
    fn track(&mut self, out: &OutInaTelemetry, now: Instant) {
        self.last_seq = out.sample_seq;

        let err_mv = self.vset_mv as i64 - out.bus_mv as i64;
        if err_mv.unsigned_abs() <= board::CV_SERVO_DEADBAND_MV as u64 {
            self.last_track = now;
            return;
        }
        if err_mv.unsigned_abs() > board::CV_SERVO_DEADBAND_MV as u64 * 3 {
            self.reacquire(out, now);
            return;
        }
        if now.duration_since(self.last_track).as_millis() < board::CV_SERVO_TRACK_PERIOD_MS {
            return;
        }
        self.last_track = now;

        let b_uv = CvDac::uv_per_lsb() as i64;
        let num = err_mv * 1_000;
        let mut step = if num >= 0 {
            (num + b_uv / 2) / b_uv
        } else {
            (num - b_uv / 2) / b_uv
        };
        step = step.clamp(
            -(board::CV_SERVO_TRACK_MAX_STEP_LSB as i64),
            board::CV_SERVO_TRACK_MAX_STEP_LSB as i64,
        );
        if step == 0 {
            return;
        }
        let wanted = self.trim_lsb as i64 + step;
        let clamped = wanted.clamp(
            -(board::CV_SERVO_MAX_TRIM_LSB as i64),
            board::CV_SERVO_MAX_TRIM_LSB as i64,
        );
        if clamped != wanted && !self.clamp_logged {
            self.clamp_logged = true;
            ulog::warn!(
                "cv servo: TRIM CLAMPED at {} lsb - the map needs (re-)calibrating",
                board::CV_SERVO_MAX_TRIM_LSB
            );
        }
        let applied = clamped - self.trim_lsb as i64;
        if applied != 0 {
            self.trim_lsb = clamped as i16;
            ulog::info!(
                "cv servo: track err={} mV -> trim={} lsb ({} code; vset={} vout_ina={})",
                err_mv,
                self.trim_lsb,
                applied,
                self.vset_mv,
                out.bus_mv
            );
        }
    }
}

/// How the CC metrology servo is acting. Mirrors [`CvServoMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CcServoMode {
    Idle,
    Acquire,
    Track,
}

impl From<CcServoMode> for CcServoState {
    fn from(m: CcServoMode) -> Self {
        match m {
            CcServoMode::Idle => CcServoState::Idle,
            CcServoMode::Acquire => CcServoState::Acquire,
            CcServoMode::Track => CcServoState::Track,
        }
    }
}

impl CcServoMode {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Acquire => "acq",
            Self::Track => "track",
        }
    }
}

/// CC metrology servo: the outer loop that trims the CC DAC against the output
/// INA228 (U12) current.
///
/// The static map (`CcDac`) plus the loop offset is the feedforward path. This
/// loop removes what the map cannot know — the part-to-part EA2 offset, DAC
/// INL, temperature drift, and the difference between the chip's shunt and
/// U12's calibrated reading. It is the current-domain analogue of [`CvServo`].
///
/// It only acts while the hardware is actually current-limiting
/// (`cc_active`), so it never tries to "correct" a current the load is not
/// drawing. Acquisition is model-based: wait for two quiet U12 samples, then
/// one `Δcode = err / (nA per LSB)` step; a second step absorbs gain error.
struct CcServo {
    mode: CcServoMode,
    /// Effective current limit this trim belongs to.
    target_ma: u32,
    range: CcRange,
    /// Accumulated trim in CC DAC codes. `code = nominal + trim`, so a positive
    /// trim raises the current limit.
    trim_lsb: i16,
    last_seq: u32,
    last_sample_ma: u32,
    stable_samples: u8,
    deadline: Instant,
    acquire_started: Instant,
    steps: u8,
    current_before_ma: u32,
    expected_delta_ma: i32,
    stuck: bool,
    last_track: Instant,
    clamp_logged: bool,
}

impl CcServo {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            mode: CcServoMode::Idle,
            target_ma: 0,
            range: CcRange::LowGain,
            trim_lsb: 0,
            last_seq: 0,
            last_sample_ma: 0,
            stable_samples: 0,
            deadline: now,
            acquire_started: now,
            steps: 0,
            current_before_ma: 0,
            expected_delta_ma: 0,
            stuck: false,
            last_track: now,
            clamp_logged: false,
        }
    }

    /// Park on the static map and forget the old target's trim.
    fn reset(&mut self, target_ma: u32, range: CcRange, now: Instant) {
        self.mode = CcServoMode::Idle;
        self.target_ma = target_ma;
        self.range = range;
        self.trim_lsb = 0;
        self.last_sample_ma = 0;
        self.stable_samples = 0;
        self.steps = 0;
        self.expected_delta_ma = 0;
        self.stuck = false;
        self.clamp_logged = false;
        self.last_track = now;
        self.deadline = now;
        self.acquire_started = now;
    }

    /// Start a fresh acquisition, discarding the old trim.
    fn begin_acquire(&mut self, out: &OutInaTelemetry, now: Instant) {
        self.mode = CcServoMode::Acquire;
        self.trim_lsb = 0;
        self.last_seq = out.sample_seq;
        self.last_sample_ma = out.current_ma.unsigned_abs();
        self.stable_samples = 0;
        self.deadline = now + Duration::from_millis(board::CC_SERVO_MIN_SETTLE_MS);
        self.acquire_started = now;
        self.steps = 0;
        self.current_before_ma = self.last_sample_ma;
        self.expected_delta_ma = 0;
        self.stuck = false;
        self.last_track = now;
        self.clamp_logged = false;
        ulog::info!(
            "cc servo: acquire (target={} mA, iout_ina={} mA, trim={} lsb, range={:?})",
            self.target_ma,
            self.last_sample_ma,
            self.trim_lsb,
            self.range
        );
    }

    /// Re-measure without discarding the accumulated trim.
    fn reacquire(&mut self, out: &OutInaTelemetry, now: Instant) {
        self.mode = CcServoMode::Acquire;
        self.last_seq = out.sample_seq;
        self.last_sample_ma = out.current_ma.unsigned_abs();
        self.stable_samples = 0;
        self.deadline = now + Duration::from_millis(board::CC_SERVO_MIN_SETTLE_MS);
        self.acquire_started = now;
        self.steps = 0;
        self.current_before_ma = self.last_sample_ma;
        self.expected_delta_ma = 0;
        self.stuck = false;
        self.clamp_logged = false;
    }

    /// Stop threshold in mA, at least one DAC LSB so a one-code step always
    /// lands inside it.
    fn deadband_ma(&self) -> u32 {
        let lsb_ma = (CcDac::na_per_lsb(self.range) as u64 + 500_000) / 1_000_000;
        board::CC_SERVO_DEADBAND_MA.max(lsb_ma as u32)
    }

    /// One model-based correction, or the decision to stop.
    fn step(&mut self, out: &OutInaTelemetry, now: Instant) {
        self.last_seq = out.sample_seq;

        if now < self.deadline {
            return;
        }

        let actual = out.current_ma.unsigned_abs();
        if self.stable_samples == 0 {
            self.last_sample_ma = actual;
            self.stable_samples = 1;
            return;
        }
        if actual.abs_diff(self.last_sample_ma) <= board::CC_SERVO_STABLE_MA {
            self.stable_samples = self.stable_samples.saturating_add(1);
        } else {
            self.stable_samples = 1;
        }
        self.last_sample_ma = actual;
        if self.stable_samples < board::CC_SERVO_STABLE_SAMPLES {
            return;
        }

        let err_ma = self.target_ma as i64 - actual as i64;
        let deadband = self.deadband_ma() as u64;
        if err_ma.unsigned_abs() <= deadband {
            self.mode = CcServoMode::Track;
            self.last_track = now;
            ulog::info!(
                "cc servo: settled after {} ms of acquisition, err={} mA, trim={} lsb (target={} iout_ina={}, {} step(s))",
                now.duration_since(self.acquire_started).as_millis(),
                err_ma,
                self.trim_lsb,
                self.target_ma,
                actual,
                self.steps
            );
            return;
        }

        if self.steps > 0 {
            let moved = actual as i32 - self.current_before_ma as i32;
            let expected = self.expected_delta_ma;
            let expected_abs = expected.unsigned_abs();
            let followed = expected_abs == 0
                || (moved.signum() == expected.signum()
                    && moved.unsigned_abs() * 100 >= expected_abs * board::CC_SERVO_STUCK_PCT);
            if !followed {
                self.stuck = true;
                ulog::warn!(
                    "cc servo: current did not follow the trim (expected {} mA, saw {} mA at {} mA) - holding trim; the load may have left CC",
                    expected,
                    moved,
                    actual
                );
            }
        }

        if self.stuck || self.steps >= board::CC_SERVO_MAX_ACQUIRE_STEPS {
            self.mode = CcServoMode::Track;
            self.last_track = now;
            ulog::warn!(
                "cc servo: holding trim={} lsb after {} step(s), err={} mA (target={} iout_ina={}) - {}",
                self.trim_lsb,
                self.steps,
                err_ma,
                self.target_ma,
                actual,
                if self.stuck {
                    "current cannot follow"
                } else {
                    "step budget spent"
                }
            );
            return;
        }

        let na = CcDac::na_per_lsb(self.range) as i64;
        let num = err_ma * 1_000_000;
        let mut step = if num >= 0 {
            (num + na / 2) / na
        } else {
            (num - na / 2) / na
        };
        step = step.clamp(
            -(board::CC_SERVO_MAX_STEP_LSB as i64),
            board::CC_SERVO_MAX_STEP_LSB as i64,
        );
        if step == 0 {
            step = if err_ma > 0 { 1 } else { -1 };
        }

        let wanted = self.trim_lsb as i64 + step;
        let clamped = wanted.clamp(
            -(board::CC_SERVO_MAX_TRIM_LSB as i64),
            board::CC_SERVO_MAX_TRIM_LSB as i64,
        );
        if clamped != wanted && !self.clamp_logged {
            self.clamp_logged = true;
            ulog::warn!(
                "cc servo: TRIM CLAMPED at {} lsb ({} lsb of authority) - the CC map is off by more than the servo can correct; run the CC sweep",
                board::CC_SERVO_MAX_TRIM_LSB,
                board::CC_SERVO_MAX_TRIM_LSB
            );
        }
        let applied = clamped - self.trim_lsb as i64;
        if applied == 0 {
            self.mode = CcServoMode::Track;
            self.last_track = now;
            return;
        }

        self.trim_lsb = clamped as i16;
        self.steps = self.steps.saturating_add(1);
        self.current_before_ma = actual;
        self.expected_delta_ma = (applied * na / 1_000_000) as i32;
        self.deadline = now + Duration::from_millis(board::CC_SERVO_MIN_SETTLE_MS);
        self.stable_samples = 0;
        self.last_sample_ma = actual;

        ulog::info!(
            "cc servo: acquire err={} mA -> trim={} lsb ({} code, expected {} mA; target={} iout_ina={})",
            err_ma,
            self.trim_lsb,
            applied,
            self.expected_delta_ma,
            self.target_ma,
            actual
        );
    }

    /// Slow drift removal after acquisition.
    fn track(&mut self, out: &OutInaTelemetry, now: Instant) {
        self.last_seq = out.sample_seq;

        let actual = out.current_ma.unsigned_abs();
        let err_ma = self.target_ma as i64 - actual as i64;
        let deadband = self.deadband_ma() as u64;
        if err_ma.unsigned_abs() <= deadband {
            self.last_track = now;
            return;
        }
        if err_ma.unsigned_abs() > deadband * 3 {
            self.reacquire(out, now);
            return;
        }
        if now.duration_since(self.last_track).as_millis() < board::CC_SERVO_TRACK_PERIOD_MS {
            return;
        }
        self.last_track = now;

        let na = CcDac::na_per_lsb(self.range) as i64;
        let num = err_ma * 1_000_000;
        let mut step = if num >= 0 {
            (num + na / 2) / na
        } else {
            (num - na / 2) / na
        };
        step = step.clamp(
            -(board::CC_SERVO_TRACK_MAX_STEP_LSB as i64),
            board::CC_SERVO_TRACK_MAX_STEP_LSB as i64,
        );
        if step == 0 {
            return;
        }
        let wanted = self.trim_lsb as i64 + step;
        let clamped = wanted.clamp(
            -(board::CC_SERVO_MAX_TRIM_LSB as i64),
            board::CC_SERVO_MAX_TRIM_LSB as i64,
        );
        if clamped != wanted && !self.clamp_logged {
            self.clamp_logged = true;
            ulog::warn!(
                "cc servo: TRIM CLAMPED at {} lsb - the CC map needs (re-)calibrating",
                board::CC_SERVO_MAX_TRIM_LSB
            );
        }
        let applied = clamped - self.trim_lsb as i64;
        if applied != 0 {
            self.trim_lsb = clamped as i16;
            ulog::info!(
                "cc servo: track err={} mA -> trim={} lsb ({} code; target={} iout_ina={})",
                err_ma,
                self.trim_lsb,
                applied,
                self.target_ma,
                actual
            );
        }
    }
}

/// Owns the CV and CC DAC state machines, the rev3 power-up sequencer, and the
/// fault policy.
pub struct SupplyController {
    cv: CvDac,
    cc: CcDac,
    seq: Sequencer,
    /// True when the boot-time board detect confirmed the rev3 power path
    /// (see `main.rs`). While false, `want_on` is forced low, so the sequencer
    /// never leaves [`Stage::Off`] and both DACs stay parked — a rev2 board
    /// (whose converter-disable line the firmware does not drive, and whose
    /// load switch is chip-driven `LOADTG`) can never be blind-enabled into a
    /// load by a stray button press.
    rev3_power_path: bool,
    /// True when the boot self-test (`src/preflight.rs`) reported no `[FAIL]`.
    /// While false the converter enable is refused and `Fault::PreflightFailed`
    /// is latched, so an enable attempt is visibly refused rather than ignored.
    preflight_ok: bool,
    /// Edge state for the preflight refusal log.
    preflight_refused: bool,
    /// Edge state for the single refusal log while the gate blocks an enable.
    gate_refused: bool,
    /// When the output-current chain first looked implausible. The watchdog
    /// latches [`Fault::SenseOpen`] only after
    /// [`crate::board::SENSE_OPEN_CONFIRM_MS`] of a persistent mismatch, so a
    /// load's soft-start or an INA228 sample-latency gap cannot trip it.
    sense_open_since: Option<Instant>,
    /// Last tick the implausible condition was actually seen.
    ///
    /// The confirmation window is only restarted once the condition has been
    /// absent for a *full* [`crate::board::SENSE_OPEN_CONFIRM_MS`]: the input
    /// monitor is polled and averaged on the PD bus, and its reading can drop out
    /// for a second at a time (the bench log shows `pin` alternating between
    /// ~46 W and ~0.4 W), so a single quiet tick must not reset the timer.
    sense_last_suspect: Option<Instant>,
    // -----------------------------------------------------------------
    // CV metrology servo (see board::CV_SERVO_* and
    // analysis/CV_CALIBRATION_PLAN.md phase 2)
    // -----------------------------------------------------------------
    /// The trim state machine and its accumulated correction.
    cv_servo: CvServo,
    /// The CC current-trim state machine and its accumulated correction.
    cc_servo: CcServo,
    /// CV DAC target computed last tick, to detect slew-settled.
    cv_last_target: u16,
    /// Last (range, setpoint-wants) pair used for the deferred-range-change warning,
    /// so the log only fires on an edge instead of every tick.
    last_range_deferred: bool,
    /// Timestamp of the last consolidated `supply[...]` snapshot.
    last_log: Instant,
    // Edge-detection state for the change-triggered lines.
    last_enabled: bool,
    last_mode: SupplyMode,
    last_cv_force: bool,
    last_fault: Fault,
    last_stage: Stage,
    last_power_clamped: bool,
    last_cc_active: bool,
    last_cc_below_floor: bool,
    last_sagging: bool,
    last_deep_buck: bool,
    last_startup_clamped: bool,
    /// First tick the "load is above I-LIM" condition was seen. Drives both the
    /// automatic CV→CC entry and the forced-CV over-current debounce.
    cc_demand_since: Option<Instant>,
    /// First tick the "load has released / voltage recovered" condition was
    /// seen. Drives the CC→CV exit debounce.
    cc_release_since: Option<Instant>,
}

impl SupplyController {
    /// Build with both enable gates open — the normal case on a healthy board.
    pub fn new() -> Self {
        Self::with_gates(true, true)
    }

    /// Build with explicit gate verdicts: `rev3_power_path` from the board
    /// detect and `preflight_ok` from the boot self-test. Either being `false`
    /// parks the whole output path and refuses enables; see the field docs.
    pub fn with_gates(rev3_power_path: bool, preflight_ok: bool) -> Self {
        Self {
            cv: CvDac::new(),
            cc: CcDac::new(),
            seq: Sequencer::new(),
            rev3_power_path,
            preflight_ok,
            preflight_refused: false,
            gate_refused: false,
            sense_open_since: None,
            sense_last_suspect: None,
            cv_servo: CvServo::new(),
            cc_servo: CcServo::new(),
            cv_last_target: board::DAC_MAX_CODE,
            last_range_deferred: false,
            last_log: Instant::now(),
            last_enabled: false,
            last_mode: SupplyMode::Off,
            last_cv_force: false,
            last_fault: Fault::None,
            last_stage: Stage::Off,
            last_power_clamped: false,
            last_cc_active: false,
            last_cc_below_floor: false,
            last_sagging: false,
            last_deep_buck: false,
            last_startup_clamped: false,
            cc_demand_since: None,
            cc_release_since: None,
        }
    }

    fn mode_str(mode: SupplyMode) -> &'static str {
        match mode {
            SupplyMode::Off => "OFF",
            SupplyMode::Cv => "CV",
            SupplyMode::Cc => "CC",
        }
    }

    fn fault_str(fault: Fault) -> &'static str {
        match fault {
            Fault::None => "none",
            Fault::OverCurrent => "OVERCURRENT",
            Fault::OverVoltage => "OVERVOLTAGE",
            Fault::OverPower => "OVERPOWER",
            Fault::OverTemp => "OVERTEMP",
            Fault::InputOverCurrent => "IN_OCP",
            Fault::InputOverVoltage => "IN_OVP",
            Fault::OutputNotReached => "OUTPUT_NOT_REACHED",
            Fault::OutputSwitchFailed => "OUTPUT_SWITCH_FAILED",
            Fault::OutputAboveSetpoint => "OUTPUT_ABOVE_SETPOINT",
            Fault::PreflightFailed => "PREFLIGHT_FAILED",
            Fault::SenseOpen => "SENSE_OPEN",
        }
    }

    /// Follow the LT8390A's hardware CV↔CC crossover in
    /// [`crate::state::SupplyState::mode`], and enforce the forced-CV
    /// over-current rule.
    ///
    /// A normal bench supply has no "CC mode" switch: it holds the voltage
    /// until the load asks for more than the I-LIM setpoint, the current loop
    /// takes over, and CV resumes when the load falls back. The chip already
    /// does that in hardware; this function mirrors it into the firmware state
    /// (so the OLED badge and the over-current policy follow) with hysteresis.
    ///
    /// BTN1 sets [`crate::state::SupplyState::cv_force`], which suppresses the
    /// automatic CC entry. Because the hardware current limit is still armed, a
    /// load above I-LIM cannot run away — it shows up as the same "current at
    /// the limit with the output drooping" condition, and after
    /// [`board::CV_FORCE_OCP_MS`] it latches [`Fault::OverCurrent`], exactly
    /// like a CV supply with an over-current trip.
    ///
    /// Runs before the sequencer so a forced-CV trip parks the stage in the
    /// same tick.
    fn track_cv_cc(
        &mut self,
        app: &mut crate::state::AppState,
        stage: Stage,
        i_limit: u32,
        i_best_ma: u32,
    ) {
        // A latched fault parks the output and returns the next enable to the
        // normal automatic behaviour.
        if app.supply.fault != Fault::None {
            app.supply.cv_force = false;
            app.supply.mode = SupplyMode::Cv;
            self.cc_demand_since = None;
            self.cc_release_since = None;
            return;
        }

        // A CAL/PERF sweep owns the mode (every point is a CV point).
        if app.sweep.phase != SweepPhase::Off {
            app.supply.cv_force = false;
            self.cc_demand_since = None;
            self.cc_release_since = None;
            return;
        }

        let now = Instant::now();
        let tele = app.telemetry;
        let vset = app.supply.v_set_mv;
        let running = matches!(stage, Stage::SwitchOn | Stage::Running);

        // "The load wants more than I-LIM": current at the ceiling *and* the
        // output has actually fallen away from the setpoint. A load just under
        // the limit keeps its voltage and stays CV.
        let vout = tele.vout_mv as u64;
        let vset64 = vset as u64;
        let i_limit64 = i_limit as u64;
        let i_best64 = i_best_ma as u64;

        let drooped = vout * 100 < vset64 * board::CC_AUTO_DROOP_PCT as u64;
        let deep_sag = vout * 100 < vset64 * board::VOUT_SAG_PCT as u64;
        let at_limit = i_best64 * 100 >= i_limit64 * board::CC_AUTO_ENTER_PCT as u64;
        let significant = i_best64 * 100 >= i_limit64 * board::CC_ACTIVE_MIN_PCT as u64;

        // A current near the limit with any droop is the normal crossover. A
        // deep sag plus a substantial current is also CC — this is what catches
        // an uncalibrated map whose actual limit is well below the setpoint
        // (e.g. 8 A for 10 A) before the static fit/servo has closed the gap.
        let demand = running && i_limit > 0 && drooped && (at_limit || (deep_sag && significant));

        // Release when the output has recovered, or when the current is well
        // below the limit *and* the output is no longer deeply sagging. A deep
        // sag keeps the state in CC even if the measured current is low: the
        // voltage is the independent evidence that the loop is out of
        // regulation, and the servo's stuck check will hold if it is not CC.
        let released = !running
            || i_limit == 0
            || vout * 100 >= vset64 * board::CC_AUTO_RECOVER_PCT as u64
            || (i_best64 * 100 < i_limit64 * board::CC_AUTO_EXIT_PCT as u64 && !deep_sag);

        if demand {
            self.cc_demand_since.get_or_insert(now);
        } else {
            self.cc_demand_since = None;
        }
        if released {
            self.cc_release_since.get_or_insert(now);
        } else {
            self.cc_release_since = None;
        }

        if app.supply.cv_force {
            app.supply.mode = SupplyMode::Cv;
            let over = self
                .cc_demand_since
                .is_some_and(|t| now.duration_since(t).as_millis() >= board::CV_FORCE_OCP_MS);
            if over {
                ulog::warn!(
                    "Fault::OverCurrent (forced CV): BTN1 has CV forced and the load is still above I-LIM - iout={} mA >= {}% of i_limit={} mA, vout={} mV < {}% of vset={} mV. Automatic tracking would have entered CC here; forced CV trips instead",
                    i_best_ma,
                    board::CC_AUTO_ENTER_PCT,
                    i_limit,
                    tele.vout_mv,
                    board::CC_AUTO_DROOP_PCT,
                    vset
                );
                app.supply.fault = Fault::OverCurrent;
                app.supply.enabled = false;
                app.supply.cv_force = false;
                self.cc_demand_since = None;
            }
            return;
        }

        match app.supply.mode {
            SupplyMode::Cv => {
                let entered = self
                    .cc_demand_since
                    .is_some_and(|t| now.duration_since(t).as_millis() >= board::CC_AUTO_ENTER_MS);
                if entered {
                    app.supply.mode = SupplyMode::Cc;
                    self.cc_release_since = None;
                    let pct = i_best_ma.saturating_mul(100) / i_limit.max(1);
                    ulog::info!(
                        "supply: automatic CV->CC crossover: iout={} mA ({}% of i_limit={} mA), vout={} mV below {}% of vset={} mV",
                        i_best_ma,
                        pct,
                        i_limit,
                        tele.vout_mv,
                        board::CC_AUTO_DROOP_PCT,
                        vset
                    );
                }
            }
            SupplyMode::Cc => {
                let exited = self
                    .cc_release_since
                    .is_some_and(|t| now.duration_since(t).as_millis() >= board::CC_AUTO_EXIT_MS);
                if exited {
                    app.supply.mode = SupplyMode::Cv;
                    self.cc_demand_since = None;
                    ulog::info!(
                        "supply: automatic CC->CV recovery: iout={} mA below {}% of i_limit={} mA or vout={} mV recovered to {}% of vset={} mV",
                        i_best_ma,
                        board::CC_AUTO_EXIT_PCT,
                        i_limit,
                        tele.vout_mv,
                        board::CC_AUTO_RECOVER_PCT,
                        vset
                    );
                }
            }
            // `Off` is a service-park state; normal operation is CV.
            SupplyMode::Off => app.supply.mode = SupplyMode::Cv,
        }
    }

    /// One control step: latch faults, run the three-pin power-up sequence, and
    /// push new DAC codes. Any latched fault forces the output off and zeroes both
    /// DACs; the fault is cleared from the UI, not here.
    ///
    /// The power-path handles are separate types on purpose: `en` and `load_en`
    /// are both active-high inputs to the same LT8390A, and swapping them would
    /// silently invert the sequence — exactly the class of bug a pair of bare
    /// `bool`s would invite.
    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &mut self,
        app: &mut crate::state::AppState,
        dac_cv: &mut DacCh1<'_, DAC1, Blocking>,
        dac_cc: &mut DacCh1<'_, DAC2, Blocking>,
        en: &mut ConverterEnable,
        load_en: &mut LoadEnable,
        pwr_g: &mut OutputSwitch,
        high_gain: &mut HighGain,
    ) {
        let tele = app.telemetry;

        // Output-side supervision is judged only where its signals mean
        // something:
        //
        // * **Current and power** come from the LT8390A ISMON pin, which senses
        //   `ISP/ISN` across the output-return shunt R96, plus the output INA228
        //   (U12) on the same taps. `Q5` is in the **return** path, so while it
        //   is open the return node floats up to `VOUT` through any attached load
        //   and ISMON is meaningless. The checks are therefore gated on the load
        //   path actually being closed (`SwitchOn`/`Running`), which is also the
        //   only time a limit violation can deliver current anywhere. The
        //   sequencer additionally keeps `PWR_G` closed whenever the output is
        //   above `board::OUTPUT_SWITCH_SAFE_VOUT_MV` (rev3 safety net).
        // * **Overvoltage** is the converter-side node (`Vsense_REG_OUT`), real
        //   whenever the user has the output enabled, so it is judged from the
        //   moment of enable onward.
        // * **Temperature** and the **input-side** INA228 backstop are always
        //   valid (the NTCs sit on the always-on 3V3 rail, and the input checks
        //   already require `ina_ok`).
        //
        // A fault is latched on *transition* only, so a condition that persists
        // logs once instead of every 1 ms tick (a floating ISMON used to fill
        // RTT at 1 kHz).
        let out_current_valid = matches!(app.supply.stage, Stage::SwitchOn | Stage::Running);
        let out_voltage_valid = app.supply.enabled;
        let ov_threshold = crate::board::VOUT_MAX_MV * 105 / 100;

        // Best available output-current magnitude. The two paths are independent
        // consumers of the R96 taps: ISMON goes through U7/U14, U12 taps the
        // shunt directly. Taking the larger keeps the over-current/over-power
        // backstops alive when either one goes blind (rev3 bring-up: a dead range
        // mux left ISMON at 0 A while the stage delivered ~45 W into a load).
        let i_u12_ma = if tele.out_ina.ok {
            tele.out_ina.current_ma.unsigned_abs()
        } else {
            0
        };
        let i_best_ma = tele.iout_ma.max(i_u12_ma);
        let pout_best_mw = (tele.vout_mv as u64 * i_best_ma as u64 / 1_000) as u32;

        // Sense-chain plausibility (rev3 safety net, see `board::SENSE_OPEN_*`).
        //
        // Two ways the output-current chain can lie:
        //   * the converter is delivering meaningful power (input power, from a
        //     different shunt) yet neither current path sees it — open taps /
        //     shorted C71, or both readers dead;
        //   * U12 sees the load current but ISMON does not — the U7 mux / U14 /
        //     ISMON path is dead while the taps are fine.
        //
        // Either way the hardware CC loop (which reads ISP/ISN through the same
        // mux) is no longer limiting anything, so this latches a fault rather
        // than warning: a 30 V / 5 A stage with no current sense must not run.
        let expected_iout_ma = if tele.ina_ok && tele.vout_mv > 0 && tele.pin_mw > 0 {
            (tele.pin_mw as u64 * 1_000 / tele.vout_mv as u64) as u32
        } else {
            0
        };
        let blind_by_power = tele.ina_ok
            && tele.pin_mw > board::SENSE_OPEN_MIN_PIN_MW
            && (i_best_ma as u64) * 100
                < expected_iout_ma as u64 * board::SENSE_OPEN_RATIO_PCT as u64;
        let ismon_dead = tele.out_ina.ok
            && i_u12_ma >= board::SENSE_OPEN_U12_MIN_MA
            && (tele.iout_ma as u64) * 4 < i_u12_ma as u64;
        let sense_suspect = out_current_valid && (blind_by_power || ismon_dead);
        let mut sense_confirmed = false;
        if sense_suspect {
            let now = Instant::now();
            if self.sense_open_since.is_none() {
                self.sense_open_since = Some(now);
                ulog::warn!(
                    "sense: output-current chain implausible - ISMON={} mA, U12={} mA, but pin={} mW at vout={} mV (expected ~{} mA from the input monitor); vin={} mV iin={} mA. Confirming for {} ms before latching SENSE OPEN",
                    tele.iout_ma,
                    i_u12_ma,
                    tele.pin_mw,
                    tele.vout_mv,
                    expected_iout_ma,
                    tele.vin_mv,
                    tele.iin_ma,
                    board::SENSE_OPEN_CONFIRM_MS
                );
            }
            self.sense_last_suspect = Some(now);
            sense_confirmed = now
                .duration_since(self.sense_open_since.unwrap_or(now))
                .as_millis()
                >= board::SENSE_OPEN_CONFIRM_MS;
        } else if self.sense_last_suspect.is_none_or(|t| {
            Instant::now().duration_since(t).as_millis() >= board::SENSE_OPEN_CONFIRM_MS
        }) {
            // Only restart the window once the condition has been gone for a full
            // confirm period (see `sense_last_suspect`).
            self.sense_open_since = None;
            self.sense_last_suspect = None;
        }

        let mut detected = Fault::None;
        if out_current_valid && i_best_ma > crate::board::IOUT_MAX_MA {
            detected = Fault::OverCurrent;
        } else if out_voltage_valid && tele.vout_mv > ov_threshold {
            detected = Fault::OverVoltage;
        } else if out_current_valid && pout_best_mw > crate::board::POWER_MAX_MW {
            detected = Fault::OverPower;
        } else if crate::board::NTC_SENSE_ENABLE
            && (tele.temp_conv_c > crate::board::NTC_OVERTEMP_C
                || tele.temp_input_c > crate::board::NTC_OVERTEMP_C)
        {
            detected = Fault::OverTemp;
        } else if tele.ina_ok {
            // Input-side backstop from the INA228. The current limit follows the
            // negotiated PD cap (falling back to the design max on XT90 input)
            // so it does not false-trip a high-current, low-voltage DC feed.
            let iin_limit = (app.supply.input_current_cap_ma as i32
                + crate::board::IIN_MARGIN_MA)
                .min(crate::board::IIN_MAX_MA);
            if tele.iin_ma > iin_limit {
                detected = Fault::InputOverCurrent;
            } else if tele.vin_mv > crate::board::VIN_MAX_MV {
                detected = Fault::InputOverVoltage;
            }
        }
        // The sense-chain watchdog is the *lowest* priority: it only speaks up
        // when no genuine over-current/over-voltage/over-temperature/input
        // condition explains what the monitors are seeing (an input over-current,
        // for instance, also makes the output current look implausibly small).
        if detected == Fault::None && sense_confirmed {
            detected = Fault::SenseOpen;
        }
        if detected != Fault::None && detected != app.supply.fault {
            app.supply.fault = detected;
            match detected {
                Fault::OverCurrent => ulog::info!(
                    "Fault::OverCurrent: iout={} mA (ISMON {} / U12 {}) > {} mA",
                    i_best_ma,
                    tele.iout_ma,
                    i_u12_ma,
                    crate::board::IOUT_MAX_MA
                ),
                Fault::OverVoltage => ulog::info!(
                    "Fault::OverVoltage: {} mV > {} mV threshold",
                    tele.vout_mv,
                    ov_threshold
                ),
                Fault::OverPower => ulog::info!(
                    "Fault::OverPower: pout={} mW (ISMON path {}) > {} mW",
                    pout_best_mw,
                    tele.pout_mw,
                    crate::board::POWER_MAX_MW
                ),
                Fault::OverTemp => ulog::info!(
                    "Fault::OverTemp! conv_c: {}, input_c: {}, limit: {}",
                    tele.temp_conv_c,
                    tele.temp_input_c,
                    crate::board::NTC_OVERTEMP_C
                ),
                Fault::InputOverCurrent => ulog::info!(
                    "Fault::InputOverCurrent: {} mA > {} mA",
                    tele.iin_ma,
                    (app.supply.input_current_cap_ma as i32 + crate::board::IIN_MARGIN_MA)
                        .min(crate::board::IIN_MAX_MA)
                ),
                Fault::InputOverVoltage => ulog::info!(
                    "Fault::InputOverVoltage: {} mV > {} mV",
                    tele.vin_mv,
                    crate::board::VIN_MAX_MV
                ),
                Fault::SenseOpen => ulog::error!(
                    "Fault::SenseOpen: the output-current chain is blind - ISMON={} mA, U12={} mA, but pin={} mW at vout={} mV (expected ~{} mA). The CC loop AND the software over-current trip cannot see the load current, so the stage is switched off. Check the U7 range mux (S1A/S2A pins 16/3 on SENSE_P/SENSE_N), R83/R98, C71 and the R96 taps before re-enabling.",
                    tele.iout_ma,
                    i_u12_ma,
                    tele.pin_mw,
                    tele.vout_mv,
                    expected_iout_ma
                ),
                _ => {}
            }
        }

        if app.supply.fault != Fault::None {
            app.supply.enabled = false;
        }

        // Enable gates. On anything the boot detect did not confirm as rev3, or
        // where the boot self-test reported a [FAIL], the output stage is never
        // commanded on: the DACs stay parked (0 V CV target, CTRL at latch-off)
        // and the sequencer sits in `Off`, so no stray button press can ramp a
        // board the firmware cannot supervise.
        if app.supply.enabled {
            if !self.rev3_power_path {
                if !self.gate_refused {
                    self.gate_refused = true;
                    ulog::warn!(
                        "supply: output enable REFUSED - rev3 power path not detected at boot (rev2 board, or rev3 where neither the PD bus nor the OLED answered); sequencer is parked and the DACs stay at 0"
                    );
                }
                app.supply.enabled = false;
            } else if !self.preflight_ok {
                if !self.preflight_refused {
                    self.preflight_refused = true;
                    ulog::warn!(
                        "supply: output enable REFUSED - the boot self-test reported [FAIL] item(s); see the `preflight:` lines above. Fix the hardware, or accept it consciously with board::PREFLIGHT_BLOCK_ENABLE = false"
                    );
                }
                app.supply.enabled = false;
                app.supply.fault = Fault::PreflightFailed;
            }
        } else {
            self.gate_refused = false;
            self.preflight_refused = false;
        }

        // Current-limit budget. The output current ceiling is the user setpoint
        // (bounded by the design max) further limited by the *power* available
        // at the present output voltage. The PD contract's current is
        // deliberately NOT applied here: that is an input-bus (VIN-side) limit,
        // and the output stage is a converter, so only the contract's power
        // (`VIN x I`) is meaningful at the output. Input over-current is
        // enforced separately by the INA228 backstop above.
        // The range the setpoint asks for (overridden by
        // `board::FORCE_CC_RANGE`). Resolved before the budget because a forced
        // range also caps the settable current, and the ceiling below must not
        // claim a limit the CC DAC will silently clamp.
        let wanted_range = CcRange::for_setpoint(app.supply.i_set_ma);
        let i_cap = app
            .supply
            .i_set_ma
            .min(crate::board::IOUT_MAX_MA)
            .min(wanted_range.set_max_ma());
        let p_cap = app
            .supply
            .input_power_cap_mw
            .min(crate::board::POWER_MAX_MW);
        let i_power_cap = if tele.vout_mv > 0 {
            (p_cap * 1000) / tele.vout_mv
        } else {
            i_cap
        };
        let i_limit = i_cap.min(i_power_cap);
        // True when the *power* cap, not the user setpoint, is the binding limit.
        // This is the first thing to check when the converter current-limits well
        // below the number on the CC screen.
        let power_clamped = i_power_cap < i_cap;

        // Follow the hardware's CV↔CC crossover (and apply the forced-CV trip)
        // before the sequencer steps, so a forced-CV over-current parks the
        // stage in this tick rather than the next one.
        let stage_now = app.supply.stage;
        self.track_cv_cc(app, stage_now, i_limit, i_best_ma);

        // Two independent "off" requests, deliberately not merged into one flag:
        // `enabled` is the user's intent (BTN2, fault latches), `pd_park` is the
        // PD task holding the stage off while it changes the input rail. Keeping
        // them apart means a rail change can never be mistaken for the user
        // switching the supply off — and a button press during a renegotiation
        // can never be overwritten by the re-enable at the end of it.
        //
        // Computed after `track_cv_cc` so a forced-CV over-current parks the
        // stage in the same tick.
        let want_on = app.supply.enabled && !app.supply.pd_park && app.supply.fault == Fault::None;

        // Step the three-pin power-up sequence. It reads the *fast* ADC output
        // voltage, not the INA228's, so a 1 ms tick can act on it.
        //
        // `cc_limited` lets the sequencer accept a CC-limited output as a
        // completed ramp when the load switch is closed before the ramp
        // (`board::OUTPUT_SWITCH_EARLY_CLOSE`): a load that draws the limit then
        // holds the output below the setpoint on purpose. In the default
        // ramp-then-close order the load is still isolated, so the sequencer
        // requires the output to reach the setpoint instead.
        // `load_current_ma` is the best available current, used only to decide
        // whether releasing the load switch during a disable is safe.
        let cc_limited =
            i_limit > 0 && (i_best_ma as u64) * 100 >= (i_limit as u64) * 95;
        let out = self.seq.step(
            Instant::now(),
            Inputs {
                want_on,
                v_set_mv: app.supply.v_set_mv,
                vout_adc_mv: tele.vout_mv,
                // Previous tick's slew verdict (the DAC section below runs after the
                // sequencer step); a 1 ms lag is irrelevant to a ramp budget.
                cv_slew_settled: self.cv.code == self.cv_last_target,
                out_ina_ok: tele.out_ina.ok,
                // U12 is *required* only on a live USB-C side (the controller
                // answered, now or earlier this power cycle). Both monitors now
                // answer on an XT90 feed too — the PD bus pull-ups were reworked
                // onto +3V3 — but an XT90 session must not be blocked by a silent
                // U12: there the switch is confirmed by output voltage alone.
                out_ina_expected: app.pd_present || app.pd_seen,
                out_ina_current_ma: tele.out_ina.current_ma,
                load_current_ma: i_best_ma,
                cc_limited,
            },
        );
        if let Some(f) = out.fault {
            if f == Fault::OutputSwitchFailed {
                // The sequencer's own line says *why* the close was not
                // confirmed; this one adds the hardware context that separates
                // the two indistinguishable causes:
                //   * firmware/GPIO: was `PWR_G` actually driven and does the pad
                //     read back high?
                //   * power path: is anything being delivered at all (`iin`,
                //     `pin`)? With a load attached and `PWR_G` high, a dead
                //     `Q12`/`Q7`/`R58`/`Q5` chain shows 0 mA everywhere, while a
                //     bench run with no load shows the same thing by design.
                let (pb1, pb2, pb3, pb6) = board::power_path_pin_levels();
                ulog::error!(
                    "output: switch context: PB2 PWR_G reads {} (1 = load switch commanded closed), PB1 disable={} PB3 LOADEN={} PB6 x10={}; converter-side vout={} mV vs U12 bus={} mV; iout ADC={} mA U12={} mA; vin={} mV iin={} mA pin={} mW. If a load was attached and `iin`/`pin` are near zero, this is the Q12/Q7/R58/Q5 gate chain; closure cannot be proven by current with nothing attached, so leave board::OUTPUT_SWITCH_REQUIRE_LOAD = false (its default) for a no-load bench",
                    pb2 as u8,
                    pb1 as u8,
                    pb3 as u8,
                    pb6 as u8,
                    tele.vout_mv,
                    tele.out_ina.bus_mv,
                    tele.iout_ma,
                    tele.out_ina.current_ma,
                    tele.vin_mv,
                    tele.iin_ma,
                    tele.pin_mw
                );
            }
            app.supply.fault = f;
            app.supply.enabled = false;
        }
        app.supply.stage = out.stage;

        // CC sense range. The setpoint decides which range it wants, but the pin
        // may only move while the stage is parked: a range change is a ×10 step in
        // the CC loop gain (and a ~200 mV common-mode step at the chip's ISP/ISN
        // pair), so switching it while regulating would kick the loop. The ×1
        // window (2.5–50 A) still covers every setpoint above 2.5 A, so deferring
        // is bounded and safe — only a sub-2.5 A setpoint genuinely needs ×10.
        if out.stage == Stage::Off {
            high_gain.set_range(wanted_range);
        } else if high_gain.range() != wanted_range {
            if !self.last_range_deferred {
                ulog::warn!(
                    "output: HIGH-GAIN range change deferred to the next disable: iset={} mA wants {:?} but stage={} is running {:?}",
                    app.supply.i_set_ma,
                    wanted_range,
                    out.stage.label(),
                    high_gain.range()
                );
            }
            self.last_range_deferred = true;
        }
        if high_gain.range() == wanted_range {
            self.last_range_deferred = false;
        }
        let range = high_gain.range();
        app.supply.cc_range = range;

        let enabled = !out.conv_disable;

        if !enabled {
            // Inverted CV DAC: park at full-scale code = minimum output. The CC
            // DAC at code 0 holds CTRL below the LT8390A latch-off (and the
            // enable line is off), so the stage is genuinely stopped.
            self.cv.code = board::DAC_MAX_CODE;
            dac_cv.set(Value::Bit12Right(self.cv.code));
            self.cc.code = 0;
            dac_cc.set(Value::Bit12Right(0));
            app.supply.dac_cv_code = self.cv.code;
            app.supply.dac_cc_code = 0;
            self.last_cc_below_floor = false;
            self.reset_cv_trim(app.supply.v_set_mv);
        } else {
            match app.supply.mode {
                SupplyMode::Cv | SupplyMode::Cc => {
                    // CV metrology servo first: it decides this tick's trim from
                    // the *settled* state, then the trim folds into the slew
                    // target below (it never steps the DAC around the limiter).
                    self.cv_servo_tick(app, out.stage);
                    // CC metrology servo: only steers while the hardware is
                    // current-limiting; its trim is applied to the CC DAC below.
                    self.cc_servo_tick(app, out.stage, i_limit, range);

                    // Open-loop CV from the setpoint via the (inverted) map,
                    // with the DAC code slewed at most
                    // board::CV_SLEW_MAX_LSB_PER_TICK counts per tick so
                    // setpoint changes step gently (avoids ringing / FET
                    // heating). The servo trim is a code-domain correction on
                    // top of the map: `target = map − trim`, so a positive
                    // trim raises the output.
                    let map_code = self.cv.mv_to_code(app.supply.v_set_mv);
                    let target = (map_code as i32 - self.cv_servo.trim_lsb as i32)
                        .clamp(0, board::DAC_MAX_CODE as i32) as u16;
                    self.cv_last_target = target;
                    self.cv.slew(target);
                    dac_cv.set(Value::Bit12Right(self.cv.code));
                    app.supply.dac_cv_code = self.cv.code;

                    // CC limit. In CC mode the *user* limit is used; in CV mode
                    // the same limit is the safety ceiling. Both are clamped by
                    // the power budget above.
                    let cc_target = match app.supply.mode {
                        SupplyMode::Cc => app.supply.i_set_ma,
                        _ => i_cap,
                    };
                    let mut cc_req = cc_target.min(i_limit);
                    // Every stage except `Running` is a start-up stage: the
                    // LT8390A does not leave its `UP/PRE` state until CTRL is
                    // above its rising latch-off (~0.325 V), so the command is
                    // floored at the datasheet cold-start current for as long as
                    // the sequencer asks. This is a deliberate, logged overshoot
                    // of the user setpoint, bounded by the ramp window.
                    let startup_clamped =
                        out.cc_startup_clamp && cc_req < range.start_min_ma();
                    if startup_clamped {
                        cc_req = range.start_min_ma();
                    }
                    if startup_clamped && !self.last_startup_clamped {
                        ulog::info!(
                            "output: start-up CC floored at the {} mA cold-start value (CTRL >= {} mV, range {:?}) for stage={} so LOADEN can take effect",
                            range.start_min_ma(),
                            board::LT8390_CTRL_START_MV,
                            range,
                            out.stage.label()
                        );
                    }
                    self.last_startup_clamped = startup_clamped;

                    // The setpoint is the current the user expects to be drawn;
                    // `set_current` cancels the bench CC offset and clamps to the
                    // settable range. Warn only when the *power* budget forces
                    // the limit below that range, so it is clear the PD contract
                    // rather than the CC setting is binding.
                    let cc_eff = CcDac::clamp_current(cc_req, range);
                    let below_floor = cc_req < range.set_min_ma();
                    if below_floor && !self.last_cc_below_floor {
                        ulog::warn!(
                            "supply: power budget limits CC to {} mA, below the {} mA settable floor for range {:?} (R_eff={} mOhm); limiting at {} mA",
                            cc_req,
                            range.set_min_ma(),
                            range,
                            range.shunt_mohm(),
                            cc_eff
                        );
                    }
                    self.last_cc_below_floor = below_floor;
                    // The static map/offset sets the operating point; the CC
                    // servo's code-domain trim removes the residual U12 error.
                    self.cc
                        .set_current_with_trim(cc_eff, range, self.cc_servo.trim_lsb);
                    dac_cc.set(Value::Bit12Right(self.cc.code));
                    app.supply.dac_cc_code = self.cc.code;

                    // NOTE: CC mode deliberately programs the CV DAC from
                    // `v_set_mv`, exactly like CV mode. The LT8390A diode-ORs its
                    // FB error amp (regulate FB to 1 V) and its ISP/ISN current
                    // error amp (regulate to the CTRL threshold) into VC, so
                    // whichever asks for the *lower* VC wins. Parking the CV DAC
                    // at minimum output — the old CC-mode behaviour — made the
                    // voltage loop win and collapsed the output instead of
                    // current-limiting it. With the normal voltage ceiling
                    // command, the chip transitions CV↔CC on its own.

                    // The trip only means something with the load path closed:
                    // ISMON senses the return shunt behind the open Q5 until
                    // `SwitchOn`, and floats then (see the fault-gate note at
                    // the top of `tick`). Use the best of ISMON/U12: if the mux
                    // path is dead this trip is the only over-current backstop
                    // left, and U12 still sees the load.
                    //
                    // Automatic tracking enters CC at 98 % of the limit, well
                    // below this 115 % runaway margin, so in normal CV this is a
                    // backstop rather than the working CC crossover. A real load
                    // step can overshoot 15 % while `track_cv_cc` is still in its
                    // entry debounce; `cc_demand_since` is the signal that this
                    // is a CC crossover, not a runaway, so do not trip on it.
                    // Forced CV already trips on that demand condition; this
                    // remains the second line of defence.
                    if app.supply.mode == SupplyMode::Cv
                        && app.supply.fault == Fault::None
                        && self.cc_demand_since.is_none()
                        && matches!(out.stage, Stage::SwitchOn | Stage::Running)
                        && i_best_ma > i_limit * board::IOUT_TRIP_MARGIN_PCT / 100
                    {
                        ulog::warn!(
                            "Fault::OverCurrent SOFTWARE trip: iout={} mA (ISMON {} / U12 {}) > i_limit={} mA ({}% margin) vout={} mV vset={} mV cc_code={} cc_est={} mA isense_biased_high?",
                            i_best_ma,
                            tele.iout_ma,
                            i_u12_ma,
                            i_limit,
                            board::IOUT_TRIP_MARGIN_PCT,
                            tele.vout_mv,
                            app.supply.v_set_mv,
                            self.cc.code,
                            CcDac::estimated_current_ma(self.cc.code, range)
                        );
                        app.supply.fault = Fault::OverCurrent;
                    }
                }
                SupplyMode::Off => {
                    self.cv.code = board::DAC_MAX_CODE;
                    dac_cv.set(Value::Bit12Right(self.cv.code));
                    self.cc.code = 0;
                    dac_cc.set(Value::Bit12Right(0));
                    app.supply.dac_cv_code = self.cv.code;
                    app.supply.dac_cc_code = 0;
                    self.last_cc_below_floor = false;
                    self.last_startup_clamped = false;
                    self.reset_cv_trim(app.supply.v_set_mv);
                }
            }
        }

        // Apply the power-path pins. Deliberately *after* the DACs: on the way up
        // the CC command must already be legal when `CNV-EN-LOADEN` rises, and on
        // the way down the DACs are parked before the chip is shut off.
        en.set_enabled(!out.conv_disable);
        load_en.set_enabled(out.load_enable);
        pwr_g.set_closed(out.pwr_g);

        // A converter that is enabled, has a non-trivial limit, is sitting at
        // (or above) that limit, and whose output has fallen away from the
        // setpoint is being current-limited by the hardware CC loop.
        // A converter that is enabled, has a non-trivial limit, is sitting at
        // (or above) that limit, and whose output has fallen away from the
        // setpoint is being current-limited by the hardware CC loop. Gated on
        // the load path being closed: the return shunt carries no meaningful
        // current until `PWR_G` does.
        let vout = tele.vout_mv as u64;
        let vset = app.supply.v_set_mv as u64;
        let deep_sag = vout * 100 < vset * board::VOUT_SAG_PCT as u64;
        let cc_active = enabled
            && matches!(out.stage, Stage::SwitchOn | Stage::Running)
            && i_limit > 0
            && vout * 100 < vset * board::CC_AUTO_DROOP_PCT as u64
            && ((i_best_ma as u64) * 100 >= (i_limit as u64) * 90
                || (deep_sag
                    && (i_best_ma as u64) * 100 >= (i_limit as u64) * board::CC_ACTIVE_MIN_PCT as u64));
        app.supply.cc_active = cc_active;

        // Out of regulation: enabled, has a setpoint, but the output is well
        // below it. This is *not* the same as `cc_active` — it is what a
        // converter that cannot deliver the requested power looks like, and it
        // is the case the bench run hit (collapse at ~9 A while the CC limit was
        // programmed to 16 A).
        //
        // Gated on the stages where the output is *supposed* to be at the
        // setpoint: during `Precharge`/`Ramping` a low output is the ramp doing
        // its job, and during `Disabling` it is the node bleeding down, so
        // judging those produced a warning that read like a fault on every
        // enable (``OUTPUT OUT OF REGULATION ... at iout=0 mA`` mid-ramp, and
        // again after the switch opened).
        let sagging = enabled
            && matches!(out.stage, Stage::SwitchOn | Stage::Running)
            && app.supply.v_set_mv > 0
            && tele.vout_mv < app.supply.v_set_mv * board::VOUT_SAG_PCT / 100;

        // Publish the servo's actual state for the run log and the OLED. This
        // is the value the trim loop used this tick (the tick above may have
        // reset it), not a value derived from the map.
        app.supply.cv_trim_lsb = self.cv_servo.trim_lsb;
        app.supply.cv_servo = self.cv_servo.mode.into();
        app.supply.cc_trim_lsb = self.cc_servo.trim_lsb;
        app.supply.cc_servo = self.cc_servo.mode.into();

        self.log(
            app,
            enabled,
            out.stage,
            i_cap,
            p_cap,
            i_power_cap,
            i_limit,
            power_clamped,
            cc_active,
            sagging,
        );
    }

    // -----------------------------------------------------------------
    // CV metrology servo (Phase 2 of analysis/CV_CALIBRATION_PLAN.md)
    // -----------------------------------------------------------------

    /// Zero the servo trim and re-anchor it to `vset`, parking the loop on the
    /// static map.
    ///
    /// Called on every servo-invalidating event (disable, mode change,
    /// setpoint change, sweep start, fault): the map — analytic or fitted — is
    /// always the correct *starting point* at a new setpoint, and a trim earned
    /// at one voltage would over-correct at another (a B-scale error is 3.5 LSB
    /// at 20 V but only 0.9 LSB at 5 V).
    fn reset_cv_trim(&mut self, vset_mv: u32) {
        self.cv_servo.reset(vset_mv, Instant::now());
    }

    /// CV metrology servo: measure the output at the load terminals (U12, the
    /// ±0.05 % monitor behind F2) and trim the CV DAC to it.
    ///
    /// This is the outer metrology loop around the chip's fast FB loop
    /// (`VOUT = A − B·code` in `control::dac_cv`). The map removes the big
    /// systematic errors; this loop removes what a map cannot — DAC INL,
    /// temperature drift, and the load-path (bead + F2) drop.
    ///
    /// The old loop walked one code per 500 ms and took 5 s to cross a 0.65 %
    /// map error. The new one is model-based: wait for the output to stop
    /// moving, then apply `Δtrim = err / (µV per LSB)` in a single step. With a
    /// calibrated map that is one code; with the analytic map it is the whole
    /// map error, still in one step. A second step exists only to absorb gain
    /// error / DAC INL.
    ///
    /// It only acts under all of these, and every break parks it on the static
    /// map (see [`Self::reset_cv_trim`]):
    ///
    /// * steady CV: [`Stage::Running`], `mode == Cv`, not current-limiting
    ///   (`cc_active` — VOUT below setpoint is *correct* in CC, integrating
    ///   against it would wind up), not sagging, no sweep in flight;
    /// * the output INA228 is answering (its reading is the servo's only
    ///   input; without it the static map continues to hold);
    /// * the CV slew has settled (`cv.code == cv_last_target`) — never trim
    ///   mid-ramp.
    ///
    /// Authority is clamped to [`board::CV_SERVO_MAX_TRIM_LSB`] (32 codes ≈
    /// 0.92 V), far below the 105 % overvoltage guard, and each acquisition
    /// step to [`board::CV_SERVO_MAX_STEP_LSB`] (0.69 V). The step direction
    /// follows the inverted map: output measured low → trim up (code down).
    fn cv_servo_tick(&mut self, app: &crate::state::AppState, stage: Stage) {
        let tele = app.telemetry;
        let vset = app.supply.v_set_mv;

        // `cc_active` is published later in this same tick; the value read
        // here is last tick's verdict, which is right for an outer loop.
        // A PERF staircase is the one run that *wants* the servo: it is how the
        // closed-loop result is measured. CAL (both profiles) and the ramp keep
        // it frozen — the map has to be visible, and a moving setpoint would
        // reset the acquire loop on every tick.
        let run_allows_servo = app.sweep.phase != SweepPhase::Running
            || (app.sweep.mode == RunMode::Perf
                && app.sweep.profile == RunProfile::Staircase);
        let servo_ready = board::CV_SERVO_ENABLE
            && vset > 0
            && app.supply.mode == SupplyMode::Cv
            && stage == Stage::Running
            && tele.out_ina.ok
            && !app.supply.cc_active
            && run_allows_servo
            && tele.vout_mv as u64 * 100 >= vset as u64 * board::VOUT_SAG_PCT as u64;
        let slew_settled = self.cv.code == self.cv_last_target;

        if !servo_ready || vset != self.cv_servo.vset_mv {
            if self.cv_servo.mode != CvServoMode::Idle || self.cv_servo.trim_lsb != 0 {
                ulog::info!(
                    "cv servo: reset to the map (trim={} lsb, mode={}; setpoint moved or CV not steady)",
                    self.cv_servo.trim_lsb,
                    self.cv_servo.mode.label()
                );
            }
            self.reset_cv_trim(vset);
            return;
        }

        // The slew limiter may still be walking the correction the servo just
        // asked for (a 24-code step takes 6 ms at 4 codes/ms). Wait for it
        // *without* resetting: only a broken safety gate above may discard the
        // trim. (The old 1-code steps were always within one tick, so this
        // distinction did not exist.)
        if !slew_settled {
            return;
        }

        let now = Instant::now();
        if self.cv_servo.mode == CvServoMode::Idle {
            self.cv_servo.begin_acquire(vset, &tele.out_ina, now);
            return;
        }

        // The shared telemetry is republished every PD cycle, so the same
        // reading is visible for several 1 ms ticks. Consume each sample once:
        // acting twice on a 50 ms-old reading is exactly how a fast trim turns
        // into a stale-data hunt.
        if tele.out_ina.sample_seq == self.cv_servo.last_seq {
            return;
        }

        match self.cv_servo.mode {
            CvServoMode::Acquire => self.cv_servo.step(&tele.out_ina, now),
            CvServoMode::Track => self.cv_servo.track(&tele.out_ina, now),
            CvServoMode::Idle => {}
        }
    }

    /// CC metrology servo: trim the CC DAC so the U12 current matches the
    /// effective current limit while the hardware is actually current-limiting.
    ///
    /// A hard gate break (CV mode, U12 missing, sweep, output not Running, or a
    /// new target/range) parks the trim at zero and returns the loop to the
    /// static map. A temporary loss of `cc_active` (load briefly under the
    /// limit) only stops stepping and **keeps** the trim, so the correction is
    /// still there when the load returns; resetting it on every boundary tick
    /// would make the current chatter.
    fn cc_servo_tick(
        &mut self,
        app: &crate::state::AppState,
        stage: Stage,
        i_limit: u32,
        range: CcRange,
    ) {
        let tele = app.telemetry;
        let target = CcDac::clamp_current(i_limit, range);
        let now = Instant::now();

        let gate_ok = board::CC_SERVO_ENABLE
            && stage == Stage::Running
            && app.supply.mode == SupplyMode::Cc
            && tele.out_ina.ok
            && target > 0
            && app.sweep.phase == SweepPhase::Off;

        if !gate_ok
            || target.abs_diff(self.cc_servo.target_ma) > board::CC_SERVO_TARGET_TOL_MA
            || range != self.cc_servo.range
        {
            if self.cc_servo.mode != CcServoMode::Idle || self.cc_servo.trim_lsb != 0 {
                ulog::info!(
                    "cc servo: reset to the map (trim={} lsb, mode={}; target={} mA range={:?})",
                    self.cc_servo.trim_lsb,
                    self.cc_servo.mode.label(),
                    target,
                    range
                );
            }
            self.cc_servo.reset(target, range, now);
            return;
        }

        // Published later in this same tick; last tick's verdict is right for an
        // outer loop. No trim motion while the load is not actually limiting;
        // the accumulated trim is held.
        if !app.supply.cc_active {
            return;
        }

        if self.cc_servo.mode == CcServoMode::Idle {
            self.cc_servo.begin_acquire(&tele.out_ina, now);
            return;
        }

        if tele.out_ina.sample_seq == self.cc_servo.last_seq {
            return;
        }

        match self.cc_servo.mode {
            CcServoMode::Acquire => self.cc_servo.step(&tele.out_ina, now),
            CcServoMode::Track => self.cc_servo.track(&tele.out_ina, now),
            CcServoMode::Idle => {}
        }
    }

    /// Emit the change-triggered edge lines and the periodic consolidated
    /// snapshot. Split out so `tick` reads as control flow only.
    #[allow(clippy::too_many_arguments)]
    fn log(
        &mut self,
        app: &crate::state::AppState,
        enabled: bool,
        stage: Stage,
        i_cap: u32,
        p_cap: u32,
        i_power_cap: u32,
        i_limit: u32,
        power_clamped: bool,
        cc_active: bool,
        sagging: bool,
    ) {
        let tele = app.telemetry;
        let range = app.supply.cc_range;

        if enabled != self.last_enabled
            || app.supply.mode != self.last_mode
            || app.supply.cv_force != self.last_cv_force
            || app.supply.fault != self.last_fault
            || stage != self.last_stage
        {
            ulog::info!(
                "supply: state change mode={} forced_cv={} stage={} range={:?} en={} fault={} vout={} iout={} vset={} iset={}",
                Self::mode_str(app.supply.mode),
                app.supply.cv_force,
                stage.label(),
                range,
                enabled,
                Self::fault_str(app.supply.fault),
                tele.vout_mv,
                tele.iout_ma,
                app.supply.v_set_mv,
                app.supply.i_set_ma
            );
        }

        if power_clamped && !self.last_power_clamped {
            ulog::warn!(
                "supply: OUTPUT CURRENT LIMITED BY INPUT POWER CAP: iset={} mA clamped to i_limit={} mA (p_cap={} mW / vout={} mV = {} mA). Contract vin={} mV iin={} mA.",
                app.supply.i_set_ma,
                i_limit,
                p_cap,
                tele.vout_mv,
                i_power_cap,
                tele.vin_mv,
                tele.iin_ma
            );
        }

        if cc_active && !self.last_cc_active {
            ulog::info!(
                "supply: hardware CC transition: vout={} mV below vset={} mV at iout={} mA (i_limit={} mA, cc_code={} ctrl_mv={} cc_est={} mA)",
                tele.vout_mv,
                app.supply.v_set_mv,
                tele.iout_ma,
                i_limit,
                self.cc.code,
                CcDac::ctrl_mv_for_code(self.cc.code),
                CcDac::estimated_current_ma(self.cc.code, range)
            );
        }

        if sagging && !self.last_sagging {
            ulog::warn!(
                "supply: OUTPUT OUT OF REGULATION: vout={} mV < {}% of vset={} mV at iout={} mA; fb_impl={} mV (ref 1000, <1000 = chip cannot deliver); i_limit={} mA cc_est={} mA ctrl_mv={} dac_nom={} dac_impl={}; vin={} mV iin={} mA pin={} mW vin/vset={}%",
                tele.vout_mv,
                board::VOUT_SAG_PCT,
                app.supply.v_set_mv,
                tele.iout_ma,
                CvDac::implied_fb_mv(tele.vout_mv, self.cv.code),
                i_limit,
                CcDac::estimated_current_ma(self.cc.code, range),
                CcDac::ctrl_mv_for_code(self.cc.code),
                CvDac::nominal_dac_mv(self.cv.code),
                CvDac::implied_dac_mv(tele.vout_mv),
                tele.vin_mv,
                tele.iin_ma,
                tele.pin_mw,
                tele.vin_mv.saturating_mul(100) / app.supply.v_set_mv.max(1)
            );
        }

        // Advisory, not a fault: a high step-down ratio is the corner where this
        // board's power stage gives up (see `board::DEEP_BUCK_WARN_RATIO_PCT`).
        let vin_over_vset_pct = if app.supply.v_set_mv > 0 {
            tele.vin_mv.saturating_mul(100) / app.supply.v_set_mv
        } else {
            0
        };
        let deep_buck = enabled && vin_over_vset_pct >= board::DEEP_BUCK_WARN_RATIO_PCT;
        if deep_buck && !self.last_deep_buck {
            ulog::warn!(
                "supply: DEEP-BUCK OPERATING POINT: vin={} mV / vset={} mV = {}% >= {}%; this board loses regulation above ~70 W here — prefer a lower PD rail (Auto-tracking picks the gentlest step-down)",
                tele.vin_mv,
                app.supply.v_set_mv,
                vin_over_vset_pct,
                board::DEEP_BUCK_WARN_RATIO_PCT
            );
        }

        self.last_enabled = enabled;
        self.last_mode = app.supply.mode;
        self.last_cv_force = app.supply.cv_force;
        self.last_fault = app.supply.fault;
        self.last_stage = stage;
        self.last_power_clamped = power_clamped;
        self.last_cc_active = cc_active;
        self.last_sagging = sagging;
        self.last_deep_buck = deep_buck;

        let now = Instant::now();
        let period = if sagging {
            board::SUPPLY_LOG_SAG_MS
        } else {
            board::SUPPLY_LOG_MS
        };
        if now.duration_since(self.last_log).as_millis() < period {
            return;
        }
        self.last_log = now;

        let vout_err = tele.vout_mv as i64 - app.supply.v_set_mv as i64;
        let cv_code = self.cv.code;
        ulog::info!(
            "supply[ctl]: mode={} stage={} range={:?} en={} pd_park={} fault={} vset={} iset={} cv_code={} map_vout={} trim={} servo={} cc_code={} ctrl_mv={} cc_est={} cc_trim={} cc_servo={}",
            Self::mode_str(app.supply.mode),
            stage.label(),
            range,
            enabled,
            app.supply.pd_park,
            Self::fault_str(app.supply.fault),
            app.supply.v_set_mv,
            app.supply.i_set_ma,
            cv_code,
            CvDac::code_to_vout_mv(cv_code),
            self.cv_servo.trim_lsb,
            self.cv_servo.mode.label(),
            self.cc.code,
            CcDac::ctrl_mv_for_code(self.cc.code),
            CcDac::estimated_current_ma(self.cc.code, range),
            self.cc_servo.trim_lsb,
            self.cc_servo.mode.label()
        );
        ulog::info!(
            "supply[lim]: i_cap={} p_cap={} i_power_cap={} i_limit={} power_clamped={} cc_active={}",
            i_cap,
            p_cap,
            i_power_cap,
            i_limit,
            power_clamped,
            cc_active
        );
        ulog::info!(
            "supply[meas]: vout={} iout={} verr={} vin={} iin={} pin={} ina_out_ok={} ina_out_vout={} ina_out_iout={} dac_nom={} dac_impl={} fb_impl={}",
            tele.vout_mv,
            tele.iout_ma,
            vout_err,
            tele.vin_mv,
            tele.iin_ma,
            tele.pin_mw,
            tele.out_ina.ok,
            tele.out_ina.bus_mv,
            tele.out_ina.current_ma,
            CvDac::nominal_dac_mv(cv_code),
            CvDac::implied_dac_mv(tele.vout_mv),
            CvDac::implied_fb_mv(tele.vout_mv, cv_code)
        );
    }
}

impl Default for SupplyController {
    fn default() -> Self {
        Self::new()
    }
}
