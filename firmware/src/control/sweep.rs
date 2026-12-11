//! Calibration / characterisation runs behind the CFG menu.
//!
//! A run is one of four combinations of [`RunMode`] and [`RunProfile`]:
//!
//! * `CAL` freezes the CV metrology servo, so the log is the raw map
//!   (`vset`/`cv_code`/U12 `vout`) — the input to the affine `VOUT = A − B·code`
//!   fit. On a CAL staircase the board fits A/B at the end and stores the result
//!   in the NVS cal pages.
//! * `PERF` enables the servo on the staircase, so the log shows the error,
//!   trim and settling the servo actually achieved at each setpoint.
//! * `STAIRCASE` walks 5 V … 56 V in 1 V steps and back, with a settle window
//!   (skipped from the log) and a measurement window (logged at the U12 rate).
//! * `RAMP` parks, steps to 5 V, holds the preamble, then ramps up and down at
//!   [`board::RUN_RAMP_MV_PER_S`], logging continuously.
//!
//! # Sequence
//!
//! ```text
//!   begin: output off, wait RUN_PARK_MS
//!     -> enable at 5 V (the preamble step; this edge is the DMM time marker)
//!     -> hold RUN_PREAMBLE_MS, logging the step response
//!     -> staircase: 5,6,...,56,56,...,5   (RUN_DWELL_MS per point)
//!        ramp:      5 -> 56 -> 5 at RUN_RAMP_MV_PER_S
//!     -> park, compute the CAL fit (staircase only), hand the RAM log to main
//! ```
//!
//! Main writes the log to NVS *after* the output is parked: a 4 KiB flash erase
//! stalls instruction fetch for tens of milliseconds and must never run inside
//! the 1 ms control loop. The controller therefore only fills RAM; the flash
//! write, the cal-page write and the fit publication happen in `main`.
//!
//! # Samples and the DMM join
//!
//! Each record has a staircase `point` index and a run-relative `t_20ms`, so the
//! PC can join a 5.5-digit DMM CSV either by plateau order (staircase — robust
//! without clock sync) or by cross-correlating the ramp. The preamble step and
//! the 56 V turnaround are the two sharp features a time-domain join uses.
//!
//! The buffer is deliberately a single static: it is 60 KiB and the main
//! future must not carry it on the stack. `new` is called exactly once.

use core::ptr::addr_of_mut;

use embassy_time::{Duration, Instant};

use crate::board;
use crate::cal::{self, Fit, FitError};
use crate::nvs::{self, Record, RunHeader, F_CC_ACTIVE, F_DOWN, F_INA_OK, F_PERF, F_POINT_VALID, F_PREAMBLE, F_RAMP, F_SAGGING, F_SERVO_ACQUIRE, F_SERVO_IDLE, F_SERVO_TRACK};
use crate::state::{
    AppState, CvServoState, Fault, RunMode, RunProfile, SweepOutcome, SweepPhase, SupplyMode,
};
use crate::ulog;

const STAIR_POINTS: u16 = board::RUN_STAIR_POINTS;
const STAIR_STEPS: u16 = board::RUN_STAIR_STEPS;

/// Single-owner record buffer. See the module docs: `SweepController::new` is
/// called once and hands out this slice for the life of the firmware.
static mut RECORDS: [Record; board::RUN_MAX_RECORDS] = [Record::EMPTY; board::RUN_MAX_RECORDS];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    /// Output disabled, waiting for the node to discharge.
    Parking,
    /// 5 V step applied; hold + log the step response.
    Preamble,
    Staircase,
    RampUp,
    RampDown,
    Finished,
}

/// Drives one calibration/characterisation run at a time.
pub struct SweepController {
    records: &'static mut [Record],
    active: bool,
    mode: RunMode,
    profile: RunProfile,
    /// Instant the run's timeline starts: the preamble step, not the park.
    start: Instant,
    phase: Phase,
    point: u16,
    /// End of the current staircase dwell, or of the park/preamble hold.
    next_step: Instant,
    /// Start of the current staircase measurement window.
    measure_at: Instant,
    ramp_start: Instant,
    /// Direction flag for the ramp *and* the staircase (true = ascending).
    ascending: bool,
    last_sample_seq: u32,
    last_sample_at: Instant,
    count: usize,
    seq: u16,
    truncated: bool,
    header: RunHeader,
    fit: Option<Fit>,
    fit_error: Option<FitError>,
    save_pending: bool,
    outcome: SweepOutcome,
    run_seq: u32,
    last_live_log: Instant,
}

impl SweepController {
    /// Take the single static record buffer. Call exactly once, from `main`.
    pub fn new() -> Self {
        // SAFETY: this is the only function that takes a reference to RECORDS,
        // it is called once at boot, and the controller is the sole owner. No
        // other code (the USB dump included) touches this RAM buffer; it reads
        // the flash log instead.
        let records: &'static mut [Record] =
            unsafe { &mut *addr_of_mut!(RECORDS) };
        Self {
            records,
            active: false,
            mode: RunMode::Cal,
            profile: RunProfile::Staircase,
            start: Instant::now(),
            phase: Phase::Idle,
            point: 0,
            next_step: Instant::now(),
            measure_at: Instant::now(),
            ramp_start: Instant::now(),
            ascending: true,
            last_sample_seq: 0,
            last_sample_at: Instant::now(),
            count: 0,
            seq: 0,
            truncated: false,
            header: RunHeader::default(),
            fit: None,
            fit_error: None,
            save_pending: false,
            outcome: SweepOutcome::None,
            run_seq: 0,
            last_live_log: Instant::now(),
        }
    }

    /// The setpoint for an inclusive staircase point: points 0..51 ascend
    /// 5..56 V; points 52..103 descend 56..5 V (56 V is measured in both
    /// directions, which is how the log shows hysteresis at the top).
    pub fn setpoint_for_point(point: u16) -> u32 {
        if point < STAIR_POINTS {
            board::RUN_START_MV + point as u32 * board::RUN_STEP_MV
        } else {
            board::RUN_END_MV - (point - STAIR_POINTS) as u32 * board::RUN_STEP_MV
        }
    }

    /// Advance the run by at most one step / one sample. Called once per supply
    /// tick, before `SupplyController::tick`, so a new setpoint reaches the CV
    /// DAC in the same pass.
    pub fn tick(&mut self, app: &mut AppState) {
        let now = Instant::now();

        if !self.active {
            if app.sweep.start_request {
                app.sweep.start_request = false;
                self.begin(app, now);
            }
            return;
        }

        // The UI aborts by clearing the phase and the output directly; a fault
        // or a PD park disables the output underneath us. Either way, close out
        // what was measured and save the partial run.
        if app.sweep.phase != SweepPhase::Running {
            self.finish(app, SweepOutcome::Aborted, now);
            return;
        }
        if app.supply.fault != Fault::None {
            self.finish(app, SweepOutcome::Fault, now);
            return;
        }
        if self.phase != Phase::Parking && !app.supply.enabled {
            self.finish(app, SweepOutcome::Fault, now);
            return;
        }

        match self.phase {
            Phase::Idle | Phase::Finished => {}
            Phase::Parking => {
                // Let the output discharge before the 0 -> 5 V preamble step.
                app.supply.v_set_mv = board::RUN_START_MV;
                if now >= self.next_step {
                    self.start = now;
                    self.header.start_uptime_ms = now.as_millis() as u32;
                    self.last_sample_seq = app.telemetry.out_ina.sample_seq;
                    self.last_sample_at = now;
                    self.last_live_log = now;
                    self.phase = Phase::Preamble;
                    self.measure_at = now;
                    self.next_step = now + Duration::from_millis(board::RUN_PREAMBLE_MS);
                    app.supply.mode = SupplyMode::Cv;
                    app.supply.v_set_mv = board::RUN_START_MV;
                    app.supply.enabled = true;
                    app.sweep.v_now_mv = board::RUN_START_MV;
                    ulog::info!(
                        "run: preamble: 5 V step, {} ms hold (the DMM time marker)",
                        board::RUN_PREAMBLE_MS
                    );
                }
            }
            Phase::Preamble => {
                self.sample(app, now);
                if now >= self.next_step {
                    match self.profile {
                        RunProfile::Staircase => {
                            self.phase = Phase::Staircase;
                            self.point = 0;
                            self.begin_point(app, now);
                        }
                        RunProfile::Ramp => {
                            self.phase = Phase::RampUp;
                            self.ramp_start = now;
                            self.ascending = true;
                            app.sweep.direction_up = true;
                            ulog::info!(
                                "run: ramp up at {} mV/s ({} V -> {} V)",
                                board::RUN_RAMP_MV_PER_S,
                                board::RUN_START_MV / 1000,
                                board::RUN_END_MV / 1000
                            );
                        }
                    }
                }
            }
            Phase::Staircase => {
                if now >= self.measure_at {
                    self.sample(app, now);
                }
                if now >= self.next_step {
                    if self.point + 1 >= STAIR_STEPS {
                        self.finish(app, SweepOutcome::Complete, now);
                    } else {
                        self.point += 1;
                        self.begin_point(app, now);
                    }
                }
            }
            Phase::RampUp | Phase::RampDown => {
                let elapsed_ms = now.duration_since(self.ramp_start).as_millis() as u32;
                let delta = elapsed_ms.saturating_mul(board::RUN_RAMP_MV_PER_S) / 1_000;
                if self.phase == Phase::RampUp {
                    let v = (board::RUN_START_MV + delta).min(board::RUN_END_MV);
                    app.supply.v_set_mv = v;
                    app.sweep.v_now_mv = v;
                    app.sweep.progress = ramp_progress(v, true);
                    self.sample(app, now);
                    if v >= board::RUN_END_MV {
                        self.phase = Phase::RampDown;
                        self.ramp_start = now;
                        self.ascending = false;
                        app.sweep.direction_up = false;
                        ulog::info!("run: 56 V reached, ramp down");
                    }
                } else {
                    let v = board::RUN_END_MV
                        .saturating_sub(delta)
                        .max(board::RUN_START_MV);
                    app.supply.v_set_mv = v;
                    app.sweep.v_now_mv = v;
                    app.sweep.progress = ramp_progress(v, false);
                    self.sample(app, now);
                    if v <= board::RUN_START_MV {
                        self.finish(app, SweepOutcome::Complete, now);
                        return;
                    }
                }
                if now.duration_since(self.last_live_log).as_millis() >= 5_000 {
                    self.last_live_log = now;
                    ulog::info!(
                        "run: ramp {} mV ({} mV/s, {}%)",
                        app.supply.v_set_mv,
                        board::RUN_RAMP_MV_PER_S,
                        app.sweep.progress
                    );
                }
            }
        }

        app.sweep.samples = self.count.min(u16::MAX as usize) as u16;
        app.sweep.v_now_mv = app.supply.v_set_mv;
    }

    /// Refuse or start a run. Refusals leave the output off and show the reason
    /// on the OLED (`NO U12`, `FAULT`).
    fn begin(&mut self, app: &mut AppState, now: Instant) {
        if app.supply.fault != Fault::None {
            ulog::warn!(
                "run refused: fault latched ({})",
                app.supply.fault.label().unwrap_or("unknown")
            );
            app.sweep.phase = SweepPhase::Done;
            app.sweep.outcome = SweepOutcome::Fault;
            return;
        }
        if app.supply.pd_park {
            ulog::warn!("run refused: the PD rail is being renegotiated; wait for the contract to settle");
            app.sweep.phase = SweepPhase::Done;
            app.sweep.outcome = SweepOutcome::NoRun;
            return;
        }
        if !app.telemetry.out_ina.ok {
            ulog::warn!(
                "run refused: the output INA228 (U12) is not answering - CAL and PERF both need it, and a run without it would only log zeros"
            );
            app.sweep.phase = SweepPhase::Done;
            app.sweep.outcome = SweepOutcome::NoU12;
            return;
        }
        if app.telemetry.vout_mv > board::RUN_START_MV + 2_000 {
            ulog::warn!(
                "run: output is at {} mV before the start (above the {} mV preamble); the {} ms park only discharges it if a load is attached",
                app.telemetry.vout_mv,
                board::RUN_START_MV,
                board::RUN_PARK_MS
            );
        }

        self.active = true;
        self.mode = app.sweep.mode;
        self.profile = app.sweep.profile;
        self.start = now;
        self.phase = Phase::Parking;
        self.point = 0;
        self.count = 0;
        self.seq = 0;
        self.truncated = false;
        self.fit = None;
        self.fit_error = None;
        self.save_pending = false;
        self.outcome = SweepOutcome::None;
        self.run_seq = 0;
        self.ascending = true;
        self.last_sample_seq = app.telemetry.out_ina.sample_seq;
        self.last_sample_at = now;
        self.last_live_log = now;
        self.next_step = now + Duration::from_millis(board::RUN_PARK_MS);

        self.header = RunHeader {
            mode: self.mode,
            profile: self.profile,
            start_mv: board::RUN_START_MV as u16,
            end_mv: board::RUN_END_MV as u16,
            step_mv: board::RUN_STEP_MV as u16,
            dwell_ms: board::RUN_DWELL_MS as u16,
            settle_ms: board::RUN_SETTLE_MS as u16,
            ramp_mv_s: board::RUN_RAMP_MV_PER_S as u16,
            preamble_ms: board::RUN_PREAMBLE_MS as u16,
            sample_ms: board::RUN_SAMPLE_MS as u16,
            points: if self.profile == RunProfile::Staircase {
                STAIR_STEPS
            } else {
                0
            },
            i_set_ma: app.supply.i_set_ma.min(u16::MAX as u32) as u16,
            ..RunHeader::default()
        };

        app.sweep.action = crate::state::SweepAction::Run;
        app.sweep.phase = SweepPhase::Running;
        app.sweep.outcome = SweepOutcome::None;
        app.sweep.point = 0;
        app.sweep.points = self.header.points;
        app.sweep.progress = 0;
        app.sweep.samples = 0;
        app.sweep.v_now_mv = 0;
        app.sweep.direction_up = true;
        app.sweep.run_seq = 0;
        app.supply.mode = SupplyMode::Cv;
        app.supply.enabled = false;
        app.supply.v_set_mv = board::RUN_START_MV;

        ulog::info!(
            "run start: mode={} profile={} {}..{} mV ({} mV steps), dwell={} ms, settle={} ms, ramp={} mV/s, preamble={} ms, park={} ms, iset={} mA",
            self.mode.label(),
            self.profile.label(),
            board::RUN_START_MV,
            board::RUN_END_MV,
            board::RUN_STEP_MV,
            board::RUN_DWELL_MS,
            board::RUN_SETTLE_MS,
            board::RUN_RAMP_MV_PER_S,
            board::RUN_PREAMBLE_MS,
            board::RUN_PARK_MS,
            app.supply.i_set_ma
        );
    }

    /// Command one staircase point and arm its settle/measure windows.
    fn begin_point(&mut self, app: &mut AppState, now: Instant) {
        let v = Self::setpoint_for_point(self.point);
        self.ascending = self.point < STAIR_POINTS;
        app.supply.v_set_mv = v;
        app.sweep.point = self.point;
        app.sweep.points = STAIR_STEPS;
        app.sweep.progress = (self.point as u32 * 100 / (STAIR_STEPS as u32 - 1)) as u8;
        app.sweep.direction_up = self.ascending;
        app.sweep.v_now_mv = v;
        self.measure_at = now + Duration::from_millis(board::RUN_SETTLE_MS);
        self.next_step = now + Duration::from_millis(board::RUN_DWELL_MS);
        ulog::info!(
            "run: point {}/{} {} mV ({})",
            self.point + 1,
            STAIR_STEPS,
            v,
            if self.ascending { "up" } else { "down" }
        );
    }

    /// Append at most one record. Gated on a fresh U12 sample, with a 200 ms
    /// fallback so a monitor dropout is visible in the log instead of freezing
    /// the trace.
    fn sample(&mut self, app: &AppState, now: Instant) {
        let oi = app.telemetry.out_ina;
        let fresh = oi.sample_seq != self.last_sample_seq;
        let overdue = now.duration_since(self.last_sample_at).as_millis() >= 200;
        if !fresh && !overdue {
            return;
        }
        self.last_sample_seq = oi.sample_seq;
        self.last_sample_at = now;

        if self.count >= self.records.len() {
            if !self.truncated {
                self.truncated = true;
                ulog::warn!(
                    "run: record buffer full at {} samples - the rest of the run is not logged (shorten the ramp or raise RUN_MAX_RECORDS)",
                    self.count
                );
            }
            return;
        }

        let vset = app.supply.v_set_mv;
        let vout_ina = oi.bus_mv.min(u16::MAX as u32) as u16;
        let vout_adc = app.telemetry.vout_mv.min(u16::MAX as u32) as u16;
        let sagging = vset > 0
            && (app.telemetry.vout_mv as u64) * 100
                < (vset as u64) * board::VOUT_SAG_PCT as u64;

        let mut flags = 0u16;
        if oi.ok {
            flags |= F_INA_OK;
        }
        if app.supply.cc_active {
            flags |= F_CC_ACTIVE;
        }
        if sagging {
            flags |= F_SAGGING;
        }
        flags |= match app.supply.cv_servo {
            CvServoState::Idle => F_SERVO_IDLE,
            CvServoState::Acquire => F_SERVO_ACQUIRE,
            CvServoState::Track => F_SERVO_TRACK,
        };
        if self.mode == RunMode::Perf {
            flags |= F_PERF;
        }
        if self.profile == RunProfile::Ramp {
            flags |= F_RAMP;
        }
        if !self.ascending {
            flags |= F_DOWN;
        }
        if self.phase == Phase::Preamble {
            flags |= F_PREAMBLE;
        }
        if self.profile == RunProfile::Staircase
            && self.phase == Phase::Staircase
            && now >= self.measure_at
            && oi.ok
            && !app.supply.cc_active
            && !sagging
            && oi.bus_mv > 1_000
        {
            flags |= F_POINT_VALID;
        }

        let point = if self.profile == RunProfile::Staircase {
            self.point
        } else {
            0
        };
        let rec = Record {
            seq: self.seq,
            t_20ms: (now.duration_since(self.start).as_millis() / 20)
                .min(u16::MAX as u64) as u16,
            point,
            vset_mv: vset.min(u16::MAX as u32) as u16,
            vout_ina_mv: vout_ina,
            vout_adc_mv: vout_adc,
            iout_ina_ma: oi.current_ma.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            iout_adc_ma: app.telemetry.iout_ma.min(i16::MAX as u32) as i16,
            vin_mv: app.telemetry.vin_mv.min(u16::MAX as u32) as u16,
            iin_ma: app.telemetry.iin_ma.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            pin_10mw: (app.telemetry.pin_mw.max(0) / 10).min(u16::MAX as i32) as u16,
            pout_10mw: (app.telemetry.display_pout_mw() / 10).min(u16::MAX as u32) as u16,
            cv_code: app.supply.dac_cv_code,
            trim_lsb: app.supply.cv_trim_lsb.clamp(i8::MIN as i16, i8::MAX as i16) as i8,
            die_temp_c: oi.die_temp_c.clamp(i8::MIN as i32, i8::MAX as i32) as i8,
            flags,
        };
        self.records[self.count] = rec;
        self.count += 1;
        self.seq = self.seq.wrapping_add(1);
    }

    /// Park, close the header, compute the CAL fit (staircase only), and hand
    /// the log to main.
    fn finish(&mut self, app: &mut AppState, outcome: SweepOutcome, now: Instant) {
        if !self.active {
            return;
        }
        self.header.duration_ms = now.duration_since(self.start).as_millis() as u32;
        self.header.samples = self.count.min(u16::MAX as usize) as u16;
        if self.truncated {
            self.header.flags |= nvs::HF_TRUNCATED;
        }
        if matches!(outcome, SweepOutcome::Aborted | SweepOutcome::Fault) {
            self.header.flags |= nvs::HF_ABORTED;
        }

        if outcome == SweepOutcome::Complete
            && self.mode == RunMode::Cal
            && self.profile == RunProfile::Staircase
        {
            match self.compute_fit() {
                Ok(fit) => {
                    self.header.fit_a_mv = fit.a_mv;
                    self.header.fit_b_uv = fit.b_uv_per_lsb;
                    self.header.fit_points = fit.points;
                    self.header.fit_max_resid_mv = fit.max_resid_mv.min(u16::MAX as u32) as u16;
                    self.header.fit_mean_resid_mv = fit.mean_resid_mv.min(u16::MAX as u32) as u16;
                    self.header.flags |= nvs::HF_FIT_STORED;
                    self.fit = Some(fit);
                    ulog::info!(
                        "run: CAL fit A={} mV B={} uV/LSB points={} max_resid={} mV mean_resid={} mV",
                        fit.a_mv,
                        fit.b_uv_per_lsb,
                        fit.points,
                        fit.max_resid_mv,
                        fit.mean_resid_mv
                    );
                }
                Err(e) => {
                    self.fit_error = Some(e);
                    ulog::warn!("run: CAL fit rejected: {}", e.label());
                }
            }
        }

        self.active = false;
        self.phase = Phase::Finished;
        self.outcome = outcome;
        self.save_pending = self.count > 0;

        app.supply.enabled = false;
        app.sweep.outcome = outcome;
        app.sweep.samples = self.count.min(u16::MAX as usize) as u16;
        app.sweep.progress = if outcome == SweepOutcome::Complete {
            100
        } else {
            app.sweep.progress
        };
        app.sweep.phase = if self.save_pending {
            SweepPhase::Saving
        } else {
            SweepPhase::Done
        };

        ulog::info!(
            "run summary: mode={} profile={} outcome={} samples={} duration={} ms{}",
            self.mode.label(),
            self.profile.label(),
            outcome_label(outcome),
            self.count,
            self.header.duration_ms,
            if self.truncated { " (truncated)" } else { "" }
        );
    }

    /// Least-squares fit over the *ascending* staircase points, one averaged
    /// (code, U12 voltage) pair per point. Down points are deliberately left
    /// out: they carry any hysteresis and, at no load, the bleed lag.
    fn compute_fit(&self) -> Result<Fit, FitError> {
        let mut pairs = [(0u16, 0u32); 64];
        let mut n = 0usize;
        for p in 0..STAIR_POINTS {
            let mut sum_v = 0u64;
            let mut sum_c = 0u64;
            let mut cnt = 0u32;
            for rec in &self.records[..self.count] {
                if rec.point != p {
                    continue;
                }
                if rec.flags & F_POINT_VALID == 0 || rec.flags & F_INA_OK == 0 {
                    continue;
                }
                if rec.flags & (F_CC_ACTIVE | F_SAGGING) != 0 {
                    continue;
                }
                if rec.vout_ina_mv <= 1_000 {
                    continue;
                }
                sum_v += rec.vout_ina_mv as u64;
                sum_c += rec.cv_code as u64;
                cnt += 1;
            }
            // Two samples per point keeps a single noisy reading from defining
            // a plateau; the settle window already removed the transition.
            if cnt >= 2 && n < pairs.len() {
                pairs[n] = (
                    ((sum_c + (cnt as u64) / 2) / cnt as u64) as u16,
                    ((sum_v + (cnt as u64) / 2) / cnt as u64) as u32,
                );
                n += 1;
            }
        }
        cal::fit(&pairs[..n])
    }

    /// Main calls this after the flash write. `Err` marks the run as saved
    /// failed so the OLED does not claim success.
    pub fn finish_save(&mut self, result: Result<u32, nvs::Error>) {
        self.save_pending = false;
        match result {
            Ok(seq) => self.run_seq = seq,
            Err(e) => {
                self.outcome = SweepOutcome::SaveFailed;
                ulog::error!("run: NVS save failed: {}", e.label());
            }
        }
    }

    pub fn save_pending(&self) -> bool {
        self.save_pending
    }

    pub fn header(&self) -> RunHeader {
        self.header
    }

    pub fn set_fit_applied(&mut self, applied: bool) {
        if applied {
            self.header.flags |= nvs::HF_FIT_APPLIED;
            self.header.fit_applied = 1;
        }
    }

    pub fn records(&self) -> &[Record] {
        &self.records[..self.count]
    }

    pub fn fit(&self) -> Option<Fit> {
        self.fit
    }

    pub fn outcome(&self) -> SweepOutcome {
        self.outcome
    }

    pub fn run_seq(&self) -> u32 {
        self.run_seq
    }
}

fn ramp_progress(v_mv: u32, up: bool) -> u8 {
    let span = board::RUN_END_MV - board::RUN_START_MV;
    if span == 0 {
        return 0;
    }
    let half = (v_mv.saturating_sub(board::RUN_START_MV)) * 50 / span;
    (if up { half } else { 100 - half }) as u8
}

fn outcome_label(outcome: SweepOutcome) -> &'static str {
    match outcome {
        SweepOutcome::Complete => "complete",
        SweepOutcome::Aborted => "aborted",
        SweepOutcome::Fault => "fault",
        _ => "?",
    }
}
