//! Runtime CV-map calibration: which affine map is in force, and the
//! least-squares fit behind the CAL routine.
//!
//! The CV DAC map is `VOUT = A − B·code` (the feedback network inverts the
//! DAC). Three sources can supply A/B, in this order:
//!
//! 1. **compiled** — [`board::CV_CAL_VALID`] with [`board::CV_CAL_A_MV`] /
//!    [`board::CV_CAL_B_UV_PER_LSB`]. This is where a PC fit against the bench
//!    DMM is pasted; it always wins, so a good DMM-derived map can never be
//!    shadowed by an older on-board fit.
//! 2. **NVS** — a fit produced by a previous `CAL` run and stored in the cal
//!    pages (see [`crate::nvs`]). Used only while the compiled map is invalid.
//! 3. **analytic** — the resistor-derived map in
//!    [`crate::control::dac_cv`], used when neither of the above exists.
//!
//! The on-board fit is a plain ordinary-least-squares line through
//! (CV DAC code, U12 bus voltage) pairs. It is deterministic integer
//! arithmetic — no floating point, no LLM — so a run can be reproduced and
//! audited. Its accuracy is bounded by the output INA228; the DMM comparison is
//! what turns it into a metrology-grade map (`analysis/cv_cal/fit_dmm.py`).
//!
//! # Why the fit is gated
//!
//! A mis-wired probe, a missing U12 or a sweep that hit the CC limit can
//! produce a plausible-looking line that is wrong at the output. [`Fit::check`]
//! therefore refuses anything outside the analytic window or with a residual
//! larger than [`board::RUN_CAL_MAX_RESID_MV`]; a rejected fit is logged and
//! stored with the run, but never applied.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::board;

/// Where the A/B pair currently in force came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `board::CV_CAL_*` with `CV_CAL_VALID = true`.
    Compiled,
    /// A fit stored in the NVS cal pages.
    Nvs,
    /// The resistor-derived analytic map.
    Analytic,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Compiled => "compiled (DMM fit)",
            Self::Nvs => "NVS (on-board fit)",
            Self::Analytic => "analytic (R19/R20/R36)",
        }
    }
}

/// A fitted affine CV map, in the units the DAC map consumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fit {
    /// Output at CV DAC code 0, in millivolts.
    pub a_mv: u32,
    /// Output change per +1 DAC code, in microvolts (the map is inverted).
    pub b_uv_per_lsb: u32,
    /// Points that entered the fit.
    pub points: u16,
    /// Largest |measured − predicted| over those points, in millivolts.
    pub max_resid_mv: u32,
    /// Mean |residual|, in millivolts.
    pub mean_resid_mv: u32,
}

impl Fit {
    /// Reject a fit that cannot be a real CV map. The windows are deliberately
    /// wide (the analytic values are A ≈ 72 400 mV, B ≈ 28 790 µV/LSB); they
    /// exist to catch a broken fit, not to grade a good one.
    pub fn check(&self) -> Result<(), FitError> {
        if self.points < board::RUN_CAL_MIN_POINTS {
            return Err(FitError::TooFewPoints);
        }
        if !(board::RUN_CAL_A_MIN_MV..=board::RUN_CAL_A_MAX_MV).contains(&self.a_mv) {
            return Err(FitError::BadIntercept);
        }
        if !(board::RUN_CAL_B_MIN_UV..=board::RUN_CAL_B_MAX_UV).contains(&self.b_uv_per_lsb) {
            return Err(FitError::BadSlope);
        }
        if self.max_resid_mv > board::RUN_CAL_MAX_RESID_MV {
            return Err(FitError::BadResidual);
        }
        Ok(())
    }

    /// Predicted output for a DAC code, in millivolts. Only used for the
    /// residual report and diagnostics.
    pub fn predicted_mv(&self, code: u16) -> i64 {
        self.a_mv as i64 - (self.b_uv_per_lsb as i64 * code as i64) / 1_000
    }
}

/// Why a fit was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitError {
    TooFewPoints,
    Degenerate,
    BadIntercept,
    BadSlope,
    BadResidual,
}

impl FitError {
    pub fn label(self) -> &'static str {
        match self {
            Self::TooFewPoints => "too few valid points",
            Self::Degenerate => "all points share one DAC code",
            Self::BadIntercept => "intercept outside the analytic window",
            Self::BadSlope => "slope outside the analytic window",
            Self::BadResidual => "residual too large (CC limit, load step or bad U12?)",
        }
    }
}

/// Least-squares fit of `vout_mv` against `code`, using only finite,
/// plausible points. The caller decides which points are eligible (settled,
/// U12 live, not current-limited); this function only does the arithmetic.
pub fn fit(points: &[(u16, u32)]) -> Result<Fit, FitError> {
    let n = points.len() as i64;
    if n < board::RUN_CAL_MIN_POINTS as i64 {
        return Err(FitError::TooFewPoints);
    }

    let mut sx = 0i64;
    let mut sy = 0i64;
    let mut sxx = 0i64;
    let mut sxy = 0i64;
    for &(code, vout) in points {
        let x = code as i64;
        let y = vout as i64;
        sx += x;
        sy += y;
        sxx += x * x;
        sxy += x * y;
    }

    // slope = (n·Σxy − Σx·Σy) / (n·Σx² − (Σx)²); the plant slope is negative
    // because a larger code produces less output.
    let num = n * sxy - sx * sy;
    let den = n * sxx - sx * sx;
    if den == 0 {
        return Err(FitError::Degenerate);
    }

    // A = (Σy·den − num·Σx) / (den·n), rounded to the nearest millivolt.
    let a_num = (sy * den - num * sx) as i128;
    let a_den = (den * n) as i128;
    let a_mv = div_round(a_num, a_den);

    // B = −slope·1000 µV/LSB, rounded.
    let b_uv = div_round(-(num as i128) * 1_000, den as i128);

    let mut max_resid = 0i64;
    let mut sum_resid = 0i64;
    for &(code, vout) in points {
        let pred = a_mv - (b_uv * code as i128) / 1_000;
        let resid = (vout as i128 - pred).abs();
        max_resid = max_resid.max(resid as i64);
        sum_resid += resid as i64;
    }

    let fit = Fit {
        a_mv: a_mv.clamp(0, u32::MAX as i128) as u32,
        b_uv_per_lsb: b_uv.clamp(0, u32::MAX as i128) as u32,
        points: n as u16,
        max_resid_mv: max_resid as u32,
        mean_resid_mv: (sum_resid / n) as u32,
    };
    fit.check()?;
    Ok(fit)
}

/// Integer division rounded to the nearest integer, handling a negative
/// numerator (the slope is negative).
fn div_round(num: i128, den: i128) -> i128 {
    debug_assert!(den != 0);
    if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    }
}

// ---------------------------------------------------------------------------
// The fit in force
// ---------------------------------------------------------------------------

/// NVS-stored fit, published by the boot loader and the CAL run. Atomics
/// because the supply tick reads them without the `APP_STATE` lock.
static NVS_VALID: AtomicBool = AtomicBool::new(false);
static NVS_A_MV: AtomicU32 = AtomicU32::new(board::CV_CAL_A_MV);
static NVS_B_UV: AtomicU32 = AtomicU32::new(board::CV_CAL_B_UV_PER_LSB);
static NVS_POINTS: AtomicU32 = AtomicU32::new(0);

/// The map in force, with the compiled constants taking precedence.
pub fn source() -> Source {
    if board::CV_CAL_VALID {
        Source::Compiled
    } else if NVS_VALID.load(Ordering::Relaxed) {
        Source::Nvs
    } else {
        Source::Analytic
    }
}

/// True when a fitted (not analytic) map is in force.
pub fn valid() -> bool {
    board::CV_CAL_VALID || NVS_VALID.load(Ordering::Relaxed)
}

/// `A` of the map in force. Meaningful only when [`valid`] is true.
pub fn a_mv() -> u32 {
    if board::CV_CAL_VALID {
        board::CV_CAL_A_MV
    } else {
        NVS_A_MV.load(Ordering::Relaxed)
    }
}

/// `B` of the map in force, in µV per DAC code. Meaningful only when [`valid`]
/// is true.
pub fn b_uv_per_lsb() -> u32 {
    if board::CV_CAL_VALID {
        board::CV_CAL_B_UV_PER_LSB
    } else {
        NVS_B_UV.load(Ordering::Relaxed)
    }
}

/// Publish a fit loaded from NVS. It takes effect only while the compiled map
/// is invalid (see [`source`]); it is still recorded so the boot banner can
/// report that the stored fit was superseded.
pub fn publish_nvs(fit: &Fit) -> bool {
    NVS_A_MV.store(fit.a_mv, Ordering::Relaxed);
    NVS_B_UV.store(fit.b_uv_per_lsb, Ordering::Relaxed);
    NVS_POINTS.store(fit.points as u32, Ordering::Relaxed);
    NVS_VALID.store(true, Ordering::Release);
    // The compiled map always wins; report whether this one will be used.
    !board::CV_CAL_VALID
}

/// Drop the NVS fit and fall back to the compiled map / analytic network.
pub fn clear_nvs() {
    NVS_VALID.store(false, Ordering::Release);
    NVS_POINTS.store(0, Ordering::Relaxed);
}

/// Number of points behind the NVS fit (0 when none is published); for the
/// boot banner and the OLED.
pub fn nvs_points() -> u16 {
    NVS_POINTS.load(Ordering::Relaxed) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_a_known_line() {
        // Eight points exactly on VOUT = 72 400 − 28.790·code (mV).
        let mut pts = [(0u16, 0u32); 8];
        for (i, p) in pts.iter_mut().enumerate() {
            let code = 100 * (i as u16 + 1);
            *p = (code, 72_400 - 2_879 * (i as u32 + 1));
        }
        let f = fit(&pts).unwrap();
        assert_eq!(f.a_mv, 72_400);
        assert_eq!(f.b_uv_per_lsb, 28_790);
        assert_eq!(f.max_resid_mv, 0);
    }
}
