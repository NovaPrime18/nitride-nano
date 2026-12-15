//! Display layout for the dual-colour 128×64 SSD1306.
//!
//! Colour zones are hardware-fixed and cannot be changed in software:
//!   Yellow  →  rows  0..16  (16 px)
//!   Blue    →  rows 16..64  (48 px)
//!
//! Screen layout:
//!
//!   ┌──────────────────────────────────────────┐  row 0
//!   │  T1:30.0 T2:35.0            CV  ON        │  ← yellow header
//!   ├──────────────────────────────────────────┤  row 16  (separator line)
//!   │  Vin   12.000 V   Iin   0.500 A           │  row 18  input values
//!   │  [████████░░░░]   [██░░░░░░░░░░]          │  row 26  input bars
//!   │  Vout         Iout         Pout           │  row 32  output headers
//!   │  5.000 V      0.500 A      2.500 W        │  row 40  output values
//!   │  [██░░░░░]    [█░░░░░░]    [██░░░░░]      │  row 48  output bars
//!   │  ▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓  │  row 54  ceiling bar
//!   │  >MAIN             Eff 87.5% [███░░░░]    │  row 56  status / eff.
//!   └──────────────────────────────────────────┘  row 63
//!
//! The blue zone is 48 px (rows 16..63) and the 5-px bar is what makes the
//! content fit: every element gets a 1-px gap, and both the row under the
//! divider and the panel's last row stay clear.  Inputs sit in two 60-px fields
//! on one line; outputs form three 42-px columns whose reading is
//! right-justified directly under its header, so the digits line up in columns.
//! Every reading keeps a bordered bar graph, scaled from the board's configured
//! range for that channel (`board.rs`) — no magic bounds live here.  The Iin
//! field doubles as the input-monitor status field (`NO PD` / `INA!`), and the
//! efficiency readout shares the bottom line with the screen tag.
//!
//! Two other fullscreen layouts share the panel:
//! - the CFG (Settings) list — header + up to [`CFG_VISIBLE_ROWS`] option rows,
//!   the selected row filled with inverted text and a right-edge scrollbar when
//!   the list overflows; and
//! - the PD contract grid and EEPROM progress screens (below).
//!
//! The CFG "Output V sweep" has no screen of its own: while it is armed,
//! running, or done, the power screen's bottom line is replaced by a sweep
//! status line (`>SWEEP` plus the confirm prompt / point progress / `DONE`),
//! which also displaces the efficiency readout.
//!
//! The voltage setpoint has two routes to the same field, and they render
//! identically: the `CvSetpoint` screen (one stop in the BTN3 cycle) and VSET
//! mode, a mode of the power screen entered with the encoder button. In both the
//! tag reads `>V-SET`, the setpoint replaces the efficiency readout, and the
//! header shows Fine/Coarse — so switching routes never moves anything on the
//! panel. Setpoint readouts (`v_set`, `i_set`) use one fractional digit;
//! measurement channels keep three.
//!
//! # The 4-switch notifier
//!
//! When the output setpoint puts the LT8390A in its buck-boost band
//! ([`AppState::vset_in_four_switch_band`]), the readout that setpoint drives is
//! drawn in inverse video for half of a 1 Hz cycle: the `Vout` value on the
//! power screen (or its header while the stage is parked and that value is still
//! 0.000 V), or the `SET` value on the two V-SET routes (which is the field
//! being turned). It adds no element and no pixels — the panel has no spare room
//! — and inverse video is already the menu idiom for "this one". The blink is
//! what separates a warning from a selection, and it also keeps the flag
//! unambiguous while the output is parked. A CFG sweep drives the setpoint
//! itself, so the notifier is suppressed for its duration.
//!
//! NOTE: uses `draw_line(x0, y0, x1, y1)` for horizontal and vertical rules.

use core::fmt::Write as _;

use embassy_stm32::i2c::{I2c, Master};
use embassy_stm32::mode::Async;
use embassy_time::{Duration, Instant, Timer};

use crate::board::{
    IOUT_MAX_MA,
    POWER_MAX_MW,
    SSD1306_ADDR,
    VBUS_SENSE_NUM, // Vin full-scale (mV at ADC ceiling)
    VOUT_MAX_MV,
    VOUT_MIN_MV,
};
use crate::control::sequencer::Stage;
use crate::drivers::ssd1306::Ssd1306;
use crate::pd::auto_track::nearest_preset_index;
use crate::state::{
    AppState, MenuScreen, PdAutoError, PdMode, RailRegion, RunMode, RunProfile,
    StepMode, SupplyMode, SweepAction, SweepPhase, CFG_ITEMS, CFG_VISIBLE_ROWS,
    PD_PRESET_VOLTAGES_MV,
};

// ── Layout constants ──────────────────────────────────────────────────────────

/// Pixel width of one character cell (6 px for the typical 5×7 font + 1 gap).
const FONT_W: u8 = 6;

/// Full display width in pixels.
const DISPLAY_W: u8 = 128;

// Row y-coordinates.  The blue zone is 48 px (rows 16..63).  A 5-px bar is
// what lets the content plus a 1-px gap around every element fit, keeping both
// the row under the divider (17) and the panel's last row (63) clear.
const ROW_HEADER: u8 = 4; // vertically centred in the 16-px yellow zone
const ROW_DIVIDER: u8 = 16; // separator line at colour boundary (first blue row)
const ROW_IN_VALUES: u8 = 18; // Vin | Iin readings, side by side
const ROW_IN_BARS: u8 = 25; // bars occupy rows 26..30
const ROW_OUT_LABELS: u8 = 32; // Vout | Iout | Pout column headers
const ROW_OUT_VALUES: u8 = 40; // output readings, under their headers
const ROW_OUT_BARS: u8 = 47; // bars occupy rows 48..52
const ROW_POWER_BAR: u8 = 54; // 1-px setpoint-ceiling bar
const ROW_STATUS: u8 = 56; // screen tag + setpoint / sweep / efficiency

// Input row: two equal 60-px fields, each laid out as "label value unit" with
// the value right-justified so the decimal points stay put.
//   "Vin 12.000 V"    label 0,  value ends at 53, unit at 54
//   "Iin  0.500 A"    label 66, value ends at 119, unit at 120
const COL_IN_LABEL: u8 = 0;
const COL_IN_VALUE_RIGHT: u8 = 54; // Vin value is right-justified to here
const COL_IN2_LABEL: u8 = 66;
const COL_IN2_VALUE_RIGHT: u8 = 120; // Iin value is right-justified to here
const IN_VALUE_CLEAR_X: u8 = 18; // Vin value + unit field, cleared each frame
const IN_VALUE_CLEAR_W: u8 = 42; // 18..59
const IN2_VALUE_CLEAR_X: u8 = 84; // Iin value + unit field (also `NO PD`/`INA!`)
const IN2_VALUE_CLEAR_W: u8 = 42; // 84..125

// Input bars: one 60-px bar under each field.
const IN_BAR0_LEFT: u8 = 0;
const IN_BAR0_RIGHT: u8 = 59;
const IN_BAR1_LEFT: u8 = 66;
const IN_BAR1_RIGHT: u8 = 125;

// Output group: three ~42-px columns.  The header sits at the column's left
// edge on ROW_OUT_LABELS; the value is right-justified to the column's right
// edge on ROW_OUT_VALUES; the bar spans the column on ROW_OUT_BARS.  The 42-px
// width is 7 character cells, which is exactly "value + unit" at the widest
// formatting the channels can produce.
const OUT_COL0_LEFT: u8 = 0;
const OUT_COL0_RIGHT: u8 = 42; // value right edge (exclusive)
const OUT_COL1_LEFT: u8 = 43;
const OUT_COL1_RIGHT: u8 = 85;
const OUT_COL2_LEFT: u8 = 86;
const OUT_COL2_RIGHT: u8 = 128;
const OUT_BAR0_LEFT: u8 = 0;
const OUT_BAR0_RIGHT: u8 = 41;
const OUT_BAR1_LEFT: u8 = 43;
const OUT_BAR1_RIGHT: u8 = 84;
const OUT_BAR2_LEFT: u8 = 86;
const OUT_BAR2_RIGHT: u8 = 127;

// Efficiency readout, right side of the status line: "Eff 87.5%" is
// right-justified to col 89 and followed by a wide 0–100 % bar.
const EFF_LABEL: &str = "Eff ";
const COL_EFF_RIGHT: u8 = 89;
const EFF_BAR_LEFT: u8 = 92;
const EFF_BAR_RIGHT: u8 = 127;
/// Efficiency bar span, in whole percent.
const EFF_RANGE: (u32, u32) = (0, 100);

// CC sense-range badge on the I-LIM screen's status line: `x1` / `x10`, with a
// trailing `*` when the setpoint wants the other range but the pin is latched.
// Sits right after the ">I-LIM" tag (cols 0..36) and well clear of the
// right-justified setpoint.
const CC_RANGE_X: u8 = 42;
const CC_RANGE_W: u8 = 26;

// Bar height: 5 px tall, inset 1 px from the top of the 8-px character cell so
// the row above the bar and the row below it stay clear.
//   top border  = y + 1
//   fill rows   = y + 2 … y + 4   (3 px)
//   bot border  = y + 5
const BAR_OFFSET_TOP: u8 = 1;
const BAR_OFFSET_BOT: u8 = 5;

// Header badge positions (right side of yellow zone)
const COL_MODE: u8 = 92;
const COL_ENABLE: u8 = 110;

// Label column for the header's left-hand content (temperatures / fault text).
const COL_LABEL: u8 = 0;

// ── Measurement display ranges ────────────────────────────────────────────────
//
// Each tuple is (min_milliunit, max_milliunit) used to scale the inline bar
// graph.  All bounds are sourced directly from `board.rs`; no magic numbers
// live here.

/// Vin bar spans 0 V → VBUS_SENSE_NUM (the ADC full-scale input voltage).
const VIN_RANGE: (u32, u32) = (0, VBUS_SENSE_NUM);
/// Vout bar spans VOUT_MIN_MV → VOUT_MAX_MV.
const VOUT_RANGE: (u32, u32) = (VOUT_MIN_MV, VOUT_MAX_MV);
/// Iout bar spans 0 A → IOUT_MAX_MA.
const IOUT_RANGE: (u32, u32) = (0, IOUT_MAX_MA);
/// Pout bar spans 0 W → POWER_MAX_MW.
const POUT_RANGE: (u32, u32) = (0, POWER_MAX_MW);
/// Iin bar uses the same full-scale current as the output stage's INA228.
const IIN_RANGE: (u32, u32) = (0, IOUT_MAX_MA);

const SSD1306_POWER_ON_DELAY_MS: u64 = 50;

// ── 4-switch notifier ────────────────────────────────────────────────────────
//
// When the output setpoint sits in the LT8390A's 4-switch buck-boost band, the
// reading it drives is drawn in inverse video, toggling on and off on a 1 Hz
// square wave. That is one element, on a screen that already has no spare room:
// the `Vout` value on the power screen, or the `SET` value on the two V-SET
// routes (which is the field the user is actually turning).
//
// Inverse video alone would be easy to mistake for the menus' "selected" look,
// and it would be ambiguous when the output is parked; the blink separates it
// from both. The phase comes from the monotonic clock, so the composer needs no
// state of its own and every redraw lands on the same half-cycle.

/// Half-period of the notifier blink: 500 ms on, 500 ms off (1 Hz).
const NOTIFIER_BLINK_MS: u64 = 500;

/// True during the inverted half of the notifier's 1 Hz blink.
fn notifier_blink_high() -> bool {
    (Instant::now().as_millis() / NOTIFIER_BLINK_MS) % 2 == 1
}

// ── Public type ───────────────────────────────────────────────────────────────

/// Screen composer for the bench supply UI. Owns the framebuffer driver and
/// knows the pixel layout of each screen; all methods end with a partial
/// flush, so callers never deal with the dirty-page machinery.
pub struct Ssd1306Ui {
    display: Ssd1306,
}

impl Ssd1306Ui {
    pub fn new() -> Self {
        Self {
            display: Ssd1306::new(SSD1306_ADDR),
        }
    }

    /// Does the panel ACK its address? A NOP-command probe (see
    /// [`Ssd1306::probe`]) — harmless and non-mutating, so the UI task can wait
    /// out the panel's power-on reset before spending its one-shot init on it.
    pub async fn probe(&self, i2c: &mut I2c<'_, Async, Master>) -> bool {
        self.display.probe(i2c).await
    }

    /// Power-on delay (panel VDD stabilization), then the SSD1306 init sequence.
    pub async fn init(&mut self, i2c: &mut I2c<'_, Async, Master>) -> Result<(), ()> {
        Timer::after(Duration::from_millis(SSD1306_POWER_ON_DELAY_MS)).await;
        self.display.init(i2c).await
    }

    /// Duration of the last screen flush, in microseconds (bring-up diagnostic;
    /// see [`Ssd1306::last_flush_us`]).
    pub fn last_flush_us(&self) -> u32 {
        self.display.last_flush_us()
    }

    /// Force the panel to fully repaint on the next flush.
    ///
    /// Zeros the model framebuffer and marks every page dirty, so the following
    /// [`Ssd1306::flush_partial`] sends all 1024 bytes (equivalent to a full,
    /// column-anchored repaint). Call this on screen transitions and once after
    /// init to re-sync the physical panel with the framebuffer, guaranteeing no
    /// stale pixels or leftover-cursor misalignment survive between layouts.
    pub fn invalidate(&mut self) {
        self.display.clear();
    }

    /// Redraw the power screen, reusing existing framebuffer content where possible.
    ///
    /// Unlike `clear()`-based redraws this only touches pages that actually changed,
    /// so typical telemetry updates send a fraction of the 1024-byte framebuffer over I2C.
    pub async fn draw_power_screen(
        &mut self,
        i2c: &mut I2c<'_, Async, Master>,
        app: &AppState,
    ) -> Result<(), ()> {
        // One band test and one phase per frame, shared by the telemetry and
        // status draws below, so the two cannot disagree inside a frame. A CFG
        // sweep drives the setpoint itself (and owns the status line while it
        // does), so it is not the moment to flash the warning.
        let notifier = app.sweep.phase == SweepPhase::Off
            && app.vset_in_four_switch_band()
            && notifier_blink_high();
        // No clear() — only dirty pages are flushed at the end.
        self.draw_header(app);
        self.draw_telemetry(app, notifier);
        self.draw_power_bar(app);
        self.draw_status_bar(app, notifier);
        self.display.flush_partial(i2c).await
    }

    // ── Private drawing helpers ───────────────────────────────────────────────

    /// Yellow zone: temperatures (or a latched fault, or the Fine/Coarse step
    /// mode while editing) on the left, mode and enable badges on the right.
    fn draw_header(&mut self, app: &AppState) {
        // Clear any stale pixels in the header region before redrawing.
        // This is needed because partial refresh only sends dirty pages to hardware,
        // so text shorter than previous content (e.g. "OFF" → "ON") would leave ghost pixels.
        self.display.fill_rect(0, 0, DISPLAY_W, ROW_DIVIDER);

        // A latched fault always owns the header — even while a setpoint screen or
        // VSET mode is active — so the reason the output is off stays visible.
        if let Some(label) = app.supply.fault.label() {
            self.display.draw_str(COL_LABEL, ROW_HEADER, label);
        } else if app.ui.screen == MenuScreen::CvSetpoint
            || app.ui.screen == MenuScreen::CcLimit
            || (app.ui.screen == MenuScreen::Main && app.ui.vset_mode)
        {
            // Show the active encoder step while a setpoint is editable.
            let mode_text = match app.ui.encoder_step_mode {
                StepMode::Fine => "Fine",
                StepMode::Coarse => "Coarse",
            };
            self.display.draw_str(COL_LABEL, ROW_HEADER, mode_text);
        } else {
            self.draw_header_label_or_temps(app);
        }

        // The badge always shows the *effective* mode. `SupplyMode` now follows
        // the LT8390A's CV↔CC crossover automatically (`control::supply`), so it
        // reads CV when unloaded, CC once the load reaches the I-LIM ceiling, and
        // returns to CV when the load falls back. Forced CV from BTN1 also shows
        // here, which makes it visible before the output is enabled.
        let mode = match app.supply.mode {
            SupplyMode::Cv => "CV",
            SupplyMode::Cc => "CC",
            SupplyMode::Off => "--",
        };
        self.display.draw_str(COL_MODE, ROW_HEADER, mode);
        // The enable badge doubles as the rev3 sequence indicator: a transient
        // power-up/power-down stage is far more informative than a bare "ON",
        // which is all a healthy `Running` would say. `PRE`/`RAMP`/`SWON`/`DOWN`
        // are the sequencer's intermediate stages; `ON` is only shown once the
        // load switch has been verified closed.
        let enable_badge = match app.supply.stage {
            Stage::Running => "ON",
            Stage::Off => "OFF",
            other => other.label(),
        };
        self.display
            .draw_str(COL_ENABLE, ROW_HEADER, enable_badge);

        // Separator line marks the hardware colour boundary
        self.display
            .draw_line(0, ROW_DIVIDER, DISPLAY_W - 1, ROW_DIVIDER);
    }

    /// The two telemetry groups: `Vin | Iin` on one line with a bar each, then
    /// the `Vout | Iout | Pout` triple as header/value/bar columns.
    ///
    /// `notifier` is the 4-switch warning state for this frame (already gated by
    /// the blink); it highlights the Vout column unless a V-SET field is on
    /// screen, because that field carries the warning instead. Which part of the
    /// column it highlights depends on whether the reading means anything yet:
    /// the value while the stage is regulating, its header before that (a parked
    /// output reads 0.000 V, and flashing that looks like a fault).
    fn draw_telemetry(&mut self, app: &AppState, notifier: bool) {
        let warn_vout = notifier && !app.editing_vset();
        let reading_live = app.supply.stage.is_regulating();
        self.draw_input_values(app);
        self.draw_input_bars(app);
        self.draw_output_header(app, warn_vout && !reading_live);
        self.draw_output_values(app, warn_vout && reading_live);
        self.draw_output_bars(app);
    }

    /// Input readings side by side, each with its unit.  The Iin field is also
    /// where a missing input monitor or PD source is reported.
    fn draw_input_values(&mut self, app: &AppState) {
        // Vin — the INA228 when present, otherwise the ADC's Vbus fallback. The
        // BTN3 debug source forces the ADC divider via `screen_vin_mv()`.
        self.display.draw_str(COL_IN_LABEL, ROW_IN_VALUES, "Vin");
        self.display
            .fill_rect(IN_VALUE_CLEAR_X, ROW_IN_VALUES, IN_VALUE_CLEAR_W, 8);
        let mut vin_buf = [0u8; 8];
        let vin = fmt_value(&mut vin_buf, app.screen_vin_mv());
        self.display.draw_str(
            COL_IN_VALUE_RIGHT.saturating_sub(vin.len() as u8 * FONT_W),
            ROW_IN_VALUES,
            vin,
        );
        self.display.draw_str(COL_IN_VALUE_RIGHT, ROW_IN_VALUES, "V");

        // Iin — the field is cleared first so `NO PD`/`INA!` cannot ghost.
        self.display.draw_str(COL_IN2_LABEL, ROW_IN_VALUES, "Iin");
        self.display
            .fill_rect(IN2_VALUE_CLEAR_X, ROW_IN_VALUES, IN2_VALUE_CLEAR_W, 8);

        // The Iin field is measured by the input INA228 (U9) on the PD bus. That
        // bus now runs from the always-on `+3V3` (the pull-ups were reworked off
        // the TPS26750's LDO), so **U9 answers on an XT90 session too** — show
        // its reading whenever it is live, whichever input negotiated.
        //
        // The field follows `ina_held`, not `ina_ok`: a burst of noisy reads on a
        // loaded converter used to blank the current for a moment, and the
        // presence watchdog then dropped the poll cadence, so the blank lasted
        // seconds. While `ina_held` is true the number shown is U9's last good
        // sample. The text fallbacks are only for a monitor that has really gone:
        //   `XT90` — no monitor *ever* answered and no controller (a board without
        //            the pull-up rework), where there is simply nothing to read;
        //   `INA!` — U9 answered earlier in this power cycle and has since dropped
        //            off the bus (a real fault, never labelled `XT90`);
        //   `NO PD` — USB-PD is up but no source capabilities were read.
        if !app.telemetry.ina_held {
            let lost = app.telemetry.ina_seen || app.pd_bus_alive();
            self.display.draw_str(
                IN2_VALUE_CLEAR_X,
                ROW_IN_VALUES,
                if lost { "INA!" } else { "XT90" },
            );
            return;
        }
        // The controller has never answered: an XT90/DC feed, where there is no
        // USB-PD to negotiate and the current reading above is the whole story.
        // With USB-PD up but no source attached, say that instead.
        if app.pd_seen && app.pd_control.error == PdAutoError::NoCable {
            self.display
                .draw_str(IN2_VALUE_CLEAR_X, ROW_IN_VALUES, "NO PD");
            return;
        }

        let mut iin_buf = [0u8; 8];
        let iin = fmt_signed_value(&mut iin_buf, app.telemetry.iin_ma);
        self.display.draw_str(
            COL_IN2_VALUE_RIGHT.saturating_sub(iin.len() as u8 * FONT_W),
            ROW_IN_VALUES,
            iin,
        );
        self.display.draw_str(COL_IN2_VALUE_RIGHT, ROW_IN_VALUES, "A");
    }

    /// One bar under each input field, spanning the channel's full range.  The
    /// Iin bar is empty whenever the reading is unavailable.
    fn draw_input_bars(&mut self, app: &AppState) {
        // The bar follows the same decision as the Iin field: the monitor is the
        // only thing that has to be live. Requiring a negotiated contract here
        // would leave the bar empty on an XT90 session even though U9 is
        // measuring the input current perfectly well.
        let iin_ma = if app.telemetry.ina_held {
            app.telemetry.iin_ma.max(0) as u32
        } else {
            0
        };

        draw_bar(
            &mut self.display,
            IN_BAR0_LEFT,
            IN_BAR0_RIGHT,
            ROW_IN_BARS,
            app.screen_vin_mv(),
            VIN_RANGE,
        );
        draw_bar(
            &mut self.display,
            IN_BAR1_LEFT,
            IN_BAR1_RIGHT,
            ROW_IN_BARS,
            iin_ma,
            IIN_RANGE,
        );
    }

    /// Column headers for the output triple, plus the source of the output V/I/P
    /// values: `INA` while the U12 output monitor (R96 shunt) is answering, `ADC`
    /// when they have fallen back to the MCU divider / ISMON path.
    ///
    /// The badge follows [`AppState::screen_output_adc`], the same predicate the
    /// value getters use, so the label always names the source the numbers on the
    /// next row actually came from. That predicate includes the BTN3 debug
    /// override, so holding BTN3 flips both the numbers and this badge to `ADC`.
    /// `held` outlasts `ok` by [`crate::board::INA228_DISPLAY_HOLD_MS`] of failed
    /// reads, so a short burst of bus errors no longer flips a healthy monitor to
    /// `ADC` and back.
    ///
    /// `invert_vout` is the 4-switch notifier's parked-output form: the `Vout`
    /// header itself is drawn in inverse video instead of the (0.000 V) reading.
    fn draw_output_header(&mut self, app: &AppState, invert_vout: bool) {
        // Cleared first: the notifier may have left the header's inverse block
        // lit, and `draw_str` only ever sets pixels.
        self.display
            .fill_rect(OUT_COL0_LEFT, ROW_OUT_LABELS, 4 * FONT_W, 8);
        if invert_vout {
            self.display
                .fill_rect_on(OUT_COL0_LEFT, ROW_OUT_LABELS, 4 * FONT_W, 7);
            self.display
                .draw_str_inverted(OUT_COL0_LEFT, ROW_OUT_LABELS, "Vout");
        } else {
            self.display
                .draw_str(OUT_COL0_LEFT, ROW_OUT_LABELS, "Vout");
        }
        self.display.draw_str(OUT_COL1_LEFT, ROW_OUT_LABELS, "Iout");
        self.display.draw_str(OUT_COL2_LEFT, ROW_OUT_LABELS, "Pout");
        // 3 chars right-justified in the Pout column (86..128), clear of "Pout".
        self.display.draw_str(
            OUT_COL2_RIGHT - 3 * FONT_W,
            ROW_OUT_LABELS,
            if app.screen_output_adc() {
                "ADC"
            } else {
                "INA"
            },
        );
    }

    /// Output readings right-justified directly beneath their headers.
    fn draw_output_values(&mut self, app: &AppState, invert_vout: bool) {
        draw_column_value(
            &mut self.display,
            OUT_COL0_LEFT,
            OUT_COL0_RIGHT,
            ROW_OUT_VALUES,
            app.screen_vout_mv(),
            "V",
            invert_vout,
        );
        draw_column_value(
            &mut self.display,
            OUT_COL1_LEFT,
            OUT_COL1_RIGHT,
            ROW_OUT_VALUES,
            app.screen_iout_ma(),
            "A",
            false,
        );
        draw_column_value(
            &mut self.display,
            OUT_COL2_LEFT,
            OUT_COL2_RIGHT,
            ROW_OUT_VALUES,
            app.screen_pout_mw(),
            "W",
            false,
        );
    }

    /// One bar per output channel, spanning each channel's configured range.
    fn draw_output_bars(&mut self, app: &AppState) {
        draw_bar(
            &mut self.display,
            OUT_BAR0_LEFT,
            OUT_BAR0_RIGHT,
            ROW_OUT_BARS,
            app.screen_vout_mv(),
            VOUT_RANGE,
        );
        draw_bar(
            &mut self.display,
            OUT_BAR1_LEFT,
            OUT_BAR1_RIGHT,
            ROW_OUT_BARS,
            app.screen_iout_ma(),
            IOUT_RANGE,
        );
        draw_bar(
            &mut self.display,
            OUT_BAR2_LEFT,
            OUT_BAR2_RIGHT,
            ROW_OUT_BARS,
            app.screen_pout_mw(),
            POUT_RANGE,
        );
    }

    /// Thin bar showing output power relative to the configured v_set × i_set ceiling.
    fn draw_power_bar(&mut self, app: &AppState) {
        let max_mw = ((app.supply.v_set_mv as u64 * app.supply.i_set_ma as u64) / 1_000).max(1);
        let bar_len =
            ((app.screen_pout_mw() as u64 * DISPLAY_W as u64) / max_mw).min(DISPLAY_W as u64) as u8;

        // Clear the whole row first so a shrinking bar doesn't leave its old
        // length lit.
        self.display.fill_rect(0, ROW_POWER_BAR, DISPLAY_W, 1);

        if bar_len > 0 {
            self.display
                .draw_line(0, ROW_POWER_BAR, bar_len - 1, ROW_POWER_BAR);
        }
    }

    /// Bottom row: active screen name on the left, then the setpoint (V-SET or
    /// I-LIM, including Main in VSET mode) or the efficiency readout (bare Main)
    /// on the right.
    ///
    /// `notifier` is the 4-switch warning state for this frame. It highlights the
    /// voltage setpoint — the field being turned — on both V-SET routes; a
    /// current setpoint is never highlighted, because the warning is about the
    /// output voltage.
    fn draw_status_bar(&mut self, app: &AppState, notifier: bool) {
        // A CFG sweep owns the whole bottom line while armed/running/done.
        if app.sweep.phase != SweepPhase::Off {
            self.draw_sweep_status(app);
            return;
        }

        // Clear the whole line: the tag, the setpoint, the efficiency readout
        // and the transient sweep text all differ in length, and this row is
        // not otherwise redrawn, so leftover pixels would ghost.
        self.display.fill_rect(0, ROW_STATUS, DISPLAY_W, 8);

        let auto = app.pd_control.mode == PdMode::Auto;
        let tag = match app.ui.screen {
            MenuScreen::Main => {
                if app.ui.vset_mode {
                    "V-SET"
                } else if auto {
                    "AUTO"
                } else {
                    "MAIN"
                }
            }
            // The dedicated V-SET screen and Main's VSET mode show the same tag
            // and the same field; only the route differs.
            MenuScreen::CvSetpoint => "V-SET",
            MenuScreen::CcLimit => "I-LIM",
            MenuScreen::PdContract => "PD",
            MenuScreen::Settings => "CFG",
            MenuScreen::EepromFlash => "EE",
        };

        self.display.draw_str(0, ROW_STATUS, ">");
        self.display.draw_str(FONT_W, ROW_STATUS, tag);

        match app.ui.screen {
            MenuScreen::CvSetpoint => draw_setpoint_right(
                &mut self.display,
                app.supply.v_set_mv,
                Unit::Voltage,
                notifier,
            ),
            MenuScreen::CcLimit => {
                self.draw_cc_range_badge(app);
                draw_setpoint_right(&mut self.display, app.supply.i_set_ma, Unit::Current, false)
            }
            MenuScreen::Main if app.ui.vset_mode => draw_setpoint_right(
                &mut self.display,
                app.supply.v_set_mv,
                Unit::Voltage,
                notifier,
            ),
            MenuScreen::Main => self.draw_efficiency(app),
            _ => {}
        }
    }

    /// On the I-LIM screen, show which CC sense range is actually in force and
    /// whether the setpoint is asking for the other one.
    ///
    /// The range can only move while the output stage is parked (`High-Gain` is a
    /// ×10 step in CC loop gain), so a setpoint that wants the other range while
    /// running is *deferred*. A trailing `*` means the number under the cursor is
    /// not the range currently limiting; cycling the output applies it.
    fn draw_cc_range_badge(&mut self, app: &AppState) {
        let range = app.supply.cc_range;
        let deferred = crate::board::CcRange::for_setpoint(app.supply.i_set_ma) != range;
        let text: &str = match (range, deferred) {
            (crate::board::CcRange::LowGain, false) => "x1",
            (crate::board::CcRange::LowGain, true) => "x1*",
            (crate::board::CcRange::HighGain, false) => "x10",
            (crate::board::CcRange::HighGain, true) => "x10*",
        };
        // Clear first: "x1" and "x10*" differ in length and this row is not
        // otherwise redrawn on this screen, so leftover pixels would ghost.
        self.display.fill_rect(CC_RANGE_X, ROW_STATUS, CC_RANGE_W, 8);
        self.display.draw_str(CC_RANGE_X, ROW_STATUS, text);
    }

    /// Efficiency readout on the main screen's status line: the input-to-output
    /// percentage, right-justified next to the tag, followed by a 0–100 % bar.
    ///
    /// `pin_mw` is the input INA228's power and `pout_mw` the output power the
    /// user sees (the output INA228 when it is live, else the ADC), so the ratio
    /// is only meaningful while both monitors are responding.
    fn draw_efficiency(&mut self, app: &AppState) {
        // The ratio is *derived* from two live measurements, so unlike the raw
        // channels it is not held: a held input sample and a fresh (or ADC) output
        // one would be a ratio of two different instants. Either monitor missing
        // shows `--%` until it answers again.
        let pin_mw = if app.telemetry.ina_held {
            app.telemetry.pin_mw
        } else {
            0
        };
        let pout_mw = app.telemetry.display_pout_mw();

        let mut buf = [0u8; 8];
        let pct = fmt_efficiency(&mut buf, pin_mw, pout_mw);
        let text_w = (EFF_LABEL.len() + pct.len()) as u8 * FONT_W;
        let x = COL_EFF_RIGHT.saturating_sub(text_w);
        self.display.draw_str(x, ROW_STATUS, EFF_LABEL);
        self.display
            .draw_str(x + EFF_LABEL.len() as u8 * FONT_W, ROW_STATUS, pct);

        // Bar caps at 100 % so a measurement-error reading above unity still
        // shows a full bar next to its `>100%` label.
        let bar_pct = if pin_mw > 0 {
            let pin = pin_mw as i64;
            let pout = pout_mw as i64;
            (pout.clamp(0, pin) * 100 / pin) as u32
        } else {
            0
        };
        draw_bar(
            &mut self.display,
            EFF_BAR_LEFT,
            EFF_BAR_RIGHT,
            ROW_STATUS,
            bar_pct,
            EFF_RANGE,
        );
    }

    /// Bottom line while a calibration/utility action is armed, running,
    /// saving, or done.
    ///
    /// Clears the entire row first so the previous `MAIN`/`AUTO` tag and the
    /// efficiency readout cannot ghost through underneath it.
    fn draw_sweep_status(&mut self, app: &AppState) {
        self.display.fill_rect(0, ROW_STATUS, DISPLAY_W, 8);
        let tag = match app.sweep.action {
            SweepAction::Run => match app.sweep.mode {
                RunMode::Cal => ">CAL",
                RunMode::Perf => ">PERF",
            },
            SweepAction::Dump => ">DUMP",
            SweepAction::CalClear => ">CLR",
        };
        self.display.draw_str(0, ROW_STATUS, tag);

        match app.sweep.phase {
            SweepPhase::Armed => {
                let prompt = match app.sweep.action {
                    SweepAction::Run => "ENC TO START",
                    SweepAction::Dump => "ENC TO DUMP",
                    SweepAction::CalClear => "ENC TO CLEAR",
                };
                draw_str_right(&mut self.display, ROW_STATUS, prompt);
            }
            SweepPhase::Running => match app.sweep.action {
                SweepAction::Run => {
                    let mut s: heapless::String<24> = heapless::String::new();
                    if app.sweep.profile == RunProfile::Ramp {
                        let _ = write!(
                            s,
                            "{} {}.{}V {}%",
                            if app.sweep.direction_up { "UP" } else { "DN" },
                            app.sweep.v_now_mv / 1_000,
                            (app.sweep.v_now_mv % 1_000) / 100,
                            app.sweep.progress.min(100)
                        );
                    } else {
                        let _ = write!(
                            s,
                            "{} {}/{} {}%",
                            if app.sweep.direction_up { "UP" } else { "DN" },
                            app.sweep.point + 1,
                            app.sweep.points,
                            app.sweep.progress.min(100)
                        );
                    }
                    draw_str_right(&mut self.display, ROW_STATUS, &s);
                }
                SweepAction::Dump => {
                    draw_str_right(&mut self.display, ROW_STATUS, app.sweep.dump_state.label());
                }
                SweepAction::CalClear => {
                    draw_str_right(&mut self.display, ROW_STATUS, "CLEARING");
                }
            },
            SweepPhase::Saving => {
                draw_str_right(&mut self.display, ROW_STATUS, "SAVING");
            }
            SweepPhase::Done => {
                let text = if app.sweep.outcome.label().is_empty() {
                    "DONE"
                } else {
                    app.sweep.outcome.label()
                };
                draw_str_right(&mut self.display, ROW_STATUS, text);
            }
            SweepPhase::Off => {}
        }
    }

    /// EEPROM flashing progress screen (title, message, percent bar).
    pub async fn draw_eeprom_screen(
        &mut self,
        i2c: &mut I2c<'_, Async, Master>,
        app: &AppState,
        title: &str,
        message: &str,
        progress_percent: u8,
    ) -> Result<(), ()> {
        // Full redraw — completely different layout from the power screen.
        self.display.clear();
        self.draw_temp_header(app, "EE");

        self.display.draw_str(0, 22, title);
        self.display.draw_str(0, 34, message);
        // 8-px bar at rows 47..54, keeping row 55 clear above the percentage
        // text on the status row.
        draw_percent_bar(&mut self.display, 47, progress_percent);

        let mut pct_buf = [0u8; 4];
        let pct = fmt_percent(&mut pct_buf, progress_percent);
        let x = DISPLAY_W.saturating_sub((pct.len() as u8 + 1) * FONT_W);
        self.display.draw_str(x, ROW_STATUS, pct);
        self.display
            .draw_str(x + pct.len() as u8 * FONT_W, ROW_STATUS, "%");

        // clear() marks everything dirty → flush_partial sends all pages (equivalent to full flush).
        self.display.flush_partial(i2c).await
    }

    /// Fullscreen CFG (Settings) list: header, then the scrollable option rows
    /// with the highlighted entry filled and inverted.
    pub async fn draw_cfg_screen(
        &mut self,
        i2c: &mut I2c<'_, Async, Master>,
        app: &AppState,
    ) -> Result<(), ()> {
        // Full redraw — different layout from the power screen.
        self.display.clear();
        self.draw_temp_header_for_screen(app, "CFG");
        self.draw_cfg_list(app);
        self.display.flush_partial(i2c).await
    }

    // ── CFG screen private helpers ──────────────────────────────────────────

    /// CFG list rows. Four 11-px rows fit between the header divider (row 16)
    /// and the panel bottom; the viewport scrolls once the list grows past
    /// [`CFG_VISIBLE_ROWS`].
    fn draw_cfg_list(&mut self, app: &AppState) {
        const ROW0: u8 = 20;
        const PITCH: u8 = 11;

        let total = CFG_ITEMS.len() as u8;
        let scroll = app.ui.cfg_scroll.min(total.saturating_sub(1));
        let show_scrollbar = total > CFG_VISIBLE_ROWS;
        // Keep the right margin clear for the scrollbar when one is shown.
        let row_w = if show_scrollbar {
            DISPLAY_W - 4
        } else {
            DISPLAY_W
        };

        for row in 0..CFG_VISIBLE_ROWS {
            let idx = scroll.saturating_add(row);
            if idx >= total {
                break;
            }
            let y = ROW0 + row * PITCH;
            let label = CFG_ITEMS[idx as usize].label();

            if idx == app.ui.cfg_index {
                // Solid lit selection bar, one row taller and two rows shorter than
                // the 7-px glyph cell so the highlight reads as a block instead of
                // hugging the characters. The inverted glyphs go on top: strokes
                // dark, and the 1-px inter-character gaps stay lit because the bar
                // underneath is already lit (the PD grid's selection works the same
                // way).
                self.display.fill_rect_on(0, y - 1, row_w, 10);
                self.display.draw_str_inverted(2, y, label);
            } else {
                self.display.draw_str(2, y, label);
            }
        }

        if show_scrollbar {
            self.draw_scrollbar(total, scroll);
        }
    }

    /// Thin proportional scrollbar on the right edge, drawn only when the list
    /// overflows the viewport.
    fn draw_scrollbar(&mut self, total: u8, scroll: u8) {
        const COL: u8 = 126;
        const TOP: u8 = 18;
        const BOT: u8 = 62;

        self.display.draw_line(COL, TOP, COL, BOT);

        let track_h = (BOT - TOP + 1) as u16;
        let thumb_h = (track_h * CFG_VISIBLE_ROWS as u16 / total as u16).max(2);
        let max_scroll = total.saturating_sub(CFG_VISIBLE_ROWS).max(1) as u16;
        let max_off = track_h.saturating_sub(thumb_h);
        let off = (max_off * scroll as u16 / max_scroll) as u8;
        let thumb_top = TOP + off;
        let thumb_bot = (thumb_top + thumb_h as u8 - 1).min(BOT);
        self.display
            .draw_line(COL + 1, thumb_top, COL + 1, thumb_bot);
    }

    /// Fullscreen PD contract selection screen with 2×3 grid.
    pub async fn draw_pd_contract_screen(
        &mut self,
        i2c: &mut I2c<'_, Async, Master>,
        app: &AppState,
    ) -> Result<(), ()> {
        // Full redraw — completely different layout from the power screen.
        self.display.clear();
        self.draw_pd_header(app);
        self.draw_pd_grid(app);
        self.draw_pd_footer(app);
        self.display.flush_partial(i2c).await
    }

    // ── PD screen private helpers ───────────────────────────────────────────

    fn draw_pd_header(&mut self, app: &AppState) {
        self.draw_temp_header_for_screen(app, "PD");
    }

    /// Draw 2×3 grid of preset voltage buttons with bordered boxes.
    fn draw_pd_grid(&mut self, app: &AppState) {
        // Grid layout: 3 columns × 2 rows
        // Each box: ~22px wide × 10px tall (bordered)
        const BOX_W: u8 = 22;
        const BOX_H: u8 = 10;
        const GAP_X: u8 = 10;
        const GAP_Y: u8 = 14;
        const START_X: u8 = 14; // center the 3 boxes
        const START_Y_ROW0: u8 = 22;
        const START_Y_ROW1: u8 = START_Y_ROW0 + GAP_Y;

        // In manual mode the cursor selects a preset; in Auto the highlighted
        // cell tracks the rail the chooser derived from the output setpoint.
        let selected: Option<usize> = match app.pd_control.mode {
            PdMode::Auto if app.pd_control.target_mv > 0 => {
                Some(nearest_preset_index(app.pd_control.target_mv) as usize)
            }
            PdMode::Auto => None,
            PdMode::Manual => Some(app.ui.pd_profile_index as usize),
        };

        for (idx, _volt_mv) in PD_PRESET_VOLTAGES_MV.iter().enumerate() {
            let row = idx / 3;
            let col = idx % 3;
            let x = START_X + (col as u8 * (BOX_W + GAP_X));
            let y = if row == 0 { START_Y_ROW0 } else { START_Y_ROW1 };
            let is_selected = selected == Some(idx);

            // Draw bordered box
            self.display.draw_line(x, y, x + BOX_W - 1, y); // top
            self.display
                .draw_line(x, y + BOX_H - 1, x + BOX_W - 1, y + BOX_H - 1); // bottom
            self.display.draw_line(x, y, x, y + BOX_H - 1); // left
            self.display
                .draw_line(x + BOX_W - 1, y, x + BOX_W - 1, y + BOX_H - 1); // right

            // Fill selected box with white pixels
            if is_selected {
                let mut ry = y + 1;
                while ry < y + BOX_H - 1 {
                    self.display.draw_line(x + 1, ry, x + BOX_W - 2, ry);
                    ry += 1;
                }
            }

            // Draw label centered in box. The selected box is filled, so its
            // label must be drawn inverted to stay readable.
            let label = PRESET_LABELS[idx];
            let label_w = (label.len() as u8) * FONT_W;
            let lx = x + (BOX_W - label_w) / 2;
            let ly = y + (BOX_H - 8) / 2; // 8 = font height
            if is_selected {
                self.display.draw_str_inverted(lx, ly, label);
            } else {
                self.display.draw_str(lx, ly, label);
            }
        }
    }

    fn draw_pd_footer(&mut self, app: &AppState) {
        // Row 48: measured input bus. The INA228 is the accurate source; the
        // ADC fallback is only flagged as missing when the INA228 is absent.
        let mut vin_buf = [0u8; 8];
        let vin = fmt_decimal(&mut vin_buf, app.telemetry.vin_mv);
        self.display.draw_str(0, 48, "Vin");
        self.display.draw_str(3 * FONT_W, 48, vin);
        self.display
            .draw_str(3 * FONT_W + vin.len() as u8 * FONT_W, 48, "V");

        if app.telemetry.ina_held {
            let mut iin_buf = [0u8; 8];
            let iin = fmt_decimal(&mut iin_buf, app.telemetry.iin_ma.unsigned_abs());
            self.display.draw_str(68, 48, "Iin");
            self.display.draw_str(68 + 3 * FONT_W, 48, iin);
            self.display
                .draw_str(68 + 3 * FONT_W + iin.len() as u8 * FONT_W, 48, "A");
        } else {
            self.display.draw_str(68, 48, "INA!");
        }

        // Row 57: manual/auto mode, chosen rail, region and (auto) policy.
        let ctrl = &app.pd_control;
        self.display.draw_str(0, 57, match ctrl.mode {
            PdMode::Auto => "AUTO",
            PdMode::Manual => "MAN",
        });

        // "No USB-PD" is about the *controller*, not the bus: the bus answers on
        // an XT90 session (both INA228s are live), but the TPS26750 is powered
        // from VBUS and never appears. Only a controller that was seen and then
        // dropped is a fault, and that is the LED's job to report.
        if !app.pd_seen {
            self.display.draw_str(30, 57, "NO PD BUS");
            return;
        }
        match ctrl.error {
            PdAutoError::NoCable => {
                self.display.draw_str(30, 57, "NO PD");
                return;
            }
            PdAutoError::NoRail => {
                self.display.draw_str(30, 57, "NO RAIL");
                return;
            }
            PdAutoError::None => {}
        }

        if ctrl.target_mv == 0 {
            return;
        }
        let mut rail_buf = [0u8; 6];
        let rail = fmt_int_volts(&mut rail_buf, ctrl.target_mv);
        self.display.draw_str(30, 57, rail);
        let region_x = 30 + rail.len() as u8 * FONT_W + FONT_W;
        let region = match ctrl.region {
            RailRegion::Buck => "BUCK",
            RailRegion::Boost => "BOOST",
            RailRegion::FallbackPower => "PWR",
            RailRegion::Unavailable => "",
        };
        self.display.draw_str(region_x, 57, region);

        match ctrl.mode {
            PdMode::Auto => {
                let policy = match ctrl.policy {
                    crate::state::AutoPolicy::Efficiency => "EFF",
                    crate::state::AutoPolicy::Power => "PWR",
                };
                self.display
                    .draw_str(DISPLAY_W - 3 * FONT_W, 57, policy);
            }
            // BTN2 in Manual requests the highest rail the source offers.
            PdMode::Manual if ctrl.max_request => {
                self.display
                    .draw_str(DISPLAY_W - 3 * FONT_W, 57, "MAX");
            }
            PdMode::Manual => {}
        }
    }

    /// Transient confirmation screen shown after a PD contract request.
    pub async fn draw_pd_contract_result(
        &mut self,
        i2c: &mut I2c<'_, Async, Master>,
        app: &AppState,
        title: &str,
        message: &str,
    ) -> Result<(), ()> {
        // Full redraw — completely different layout from the power screen.
        self.display.clear();
        self.draw_temp_header(app, "PD");

        self.display.draw_str(0, 22, title);
        self.display.draw_str(0, 34, message);

        self.display.draw_str(0, ROW_STATUS, "ENC:OK  BTN3:BACK");
        // clear() marks everything dirty → flush_partial sends all pages (equivalent to full flush).
        self.display.flush_partial(i2c).await
    }

    // ── Temperature header helpers ───────────────────────────────────────────

    /// Draw the header's left-side content: the latched fault label when one is
    /// active, otherwise the temperature badges.
    fn draw_header_label_or_temps(&mut self, app: &AppState) {
        if let Some(label) = app.supply.fault.label() {
            self.display.draw_str(COL_LABEL, ROW_HEADER, label);
        } else {
            let mut buf = [0u8; 20];
            let text = fmt_temps(
                &mut buf,
                app.telemetry.temp_conv_c,
                app.telemetry.temp_input_c,
            );
            self.display.draw_str(COL_LABEL, ROW_HEADER, text);
        }
    }

    /// Draw temperature values in the header zone (optionally a right-justified
    /// badge label) — or the latched fault label in place of temperatures.
    fn draw_temp_header(&mut self, app: &AppState, badge: &str) {
        self.draw_header_label_or_temps(app);
        if !badge.is_empty() {
            self.display.draw_str(92, ROW_HEADER, badge);
        }
    }

    /// Draw temperature values from AppState with a given badge label.
    fn draw_temp_header_for_screen(&mut self, app: &AppState, badge: &str) {
        self.draw_header_label_or_temps(app);
        self.display.draw_str(92, ROW_HEADER, badge);
        self.display
            .draw_line(0, ROW_DIVIDER, DISPLAY_W - 1, ROW_DIVIDER);
    }
}

impl Default for Ssd1306Ui {
    fn default() -> Self {
        Self::new()
    }
}
// ── Unit type ─────────────────────────────────────────────────────────────────

/// Unit suffix for the status line's setpoint readout.  Measurement values in
/// the telemetry grid carry their unit as a string literal instead.
#[derive(Clone, Copy)]
enum Unit {
    Voltage,
    Current,
}

impl Unit {
    fn symbol(self) -> &'static str {
        match self {
            Unit::Voltage => "V",
            Unit::Current => "A",
        }
    }
}

// ── Drawing helpers ───────────────────────────────────────────────────────────

/// Draw one measurement column: clear the column's value field, then draw
/// `value` + unit flush with the column's right edge so readings line up under
/// their headers and never overrun into the neighbouring column.
///
/// ```text
/// "Vout"        header, drawn separately on ROW_OUT_LABELS at x0
/// "  5.000 V"   this function, on ROW_OUT_VALUES, right-justified to `right`
/// ```
///
/// `invert` draws the value + unit in inverse video on a lit block of exactly
/// its own width — the same idiom the menus use for a selected row. Only the
/// text block is lit (not the whole column), so the digits stay readable and
/// the bar below keeps its own outline. The caller clears the field first
/// either way, so a shrink or a blink-off cannot leave pixels behind.
fn draw_column_value(
    d: &mut Ssd1306,
    x0: u8,
    right: u8,
    y: u8,
    millivalue: u32,
    unit: &str,
    invert: bool,
) {
    // Clear the field first: readings are right-justified, so a shorter string
    // would otherwise leave the previous leftmost digit lit (partial refresh
    // only pushes pages whose contents changed).
    d.fill_rect(x0, y, right.saturating_sub(x0), 8);

    let mut buf = [0u8; 8];
    let value = fmt_value(&mut buf, millivalue);
    let total_w = (value.len() + unit.len()) as u8 * FONT_W;
    let x = right.saturating_sub(total_w);
    if invert {
        // Glyph row only (7 px): the 8th row of the cell is the gap to the bar.
        d.fill_rect_on(x, y, total_w, 7);
        d.draw_str_inverted(x, y, value);
        d.draw_str_inverted(x + value.len() as u8 * FONT_W, y, unit);
    } else {
        d.draw_str(x, y, value);
        d.draw_str(x + value.len() as u8 * FONT_W, y, unit);
    }
}

/// Draw a bordered horizontal bar graph spanning `left..=right` (inclusive
/// border columns), inset vertically within the 8-px character cell:
///
/// ```text
/// y+1  ┌─────────────────────────────┐   ← top border (1 px)
/// y+2  │ ████████████░░░░░░░░░░░░░░░ │   ┐
/// y+3  │ ████████████░░░░░░░░░░░░░░░ │   │ fill (3 px)
/// y+4  │ ████████████░░░░░░░░░░░░░░░ │   ┘
/// y+5  └─────────────────────────────┘   ← bottom border (1 px)
/// ```
///
/// `range` is `(min_value, max_value)` in the same unit as `millivalue`.
/// Values outside the range are clamped so the bar always stays within its
/// borders.
fn draw_bar(d: &mut Ssd1306, left: u8, right: u8, y: u8, millivalue: u32, range: (u32, u32)) {
    let (min_v, max_v) = range;
    let top = y + BAR_OFFSET_TOP;
    let bot = y + BAR_OFFSET_BOT;
    let inner_w = right.saturating_sub(left).saturating_sub(1); // usable fill columns

    // Outline rectangle (4 lines)
    d.draw_line(left, top, right, top); // top border
    d.draw_line(left, bot, right, bot); // bottom border
    d.draw_line(left, top, left, bot); // left border
    d.draw_line(right, top, right, bot); // right border

    // Clear the interior before filling: `draw_line` only ever sets pixels, so
    // a falling reading would otherwise leave the previous, longer bar lit.
    // A rectangle fill (not a pixel loop) — this runs for every bar on every
    // frame, and the byte-wise fill is what makes the composer affordable.
    let inner_h = bot.saturating_sub(top).saturating_sub(1);
    d.fill_rect(left + 1, top + 1, inner_w, inner_h);

    // Filled portion: proportional to (value − min) / (max − min)
    let span = max_v.saturating_sub(min_v).max(1);
    let clamped = millivalue.clamp(min_v, max_v) - min_v;
    let fill_w = ((clamped as u64 * inner_w as u64) / span as u64) as u8;

    if fill_w > 0 {
        d.fill_rect_on(left + 1, top + 1, fill_w, inner_h);
    }
}

fn draw_percent_bar(d: &mut Ssd1306, y: u8, percent: u8) {
    let clamped = percent.min(100);
    d.draw_line(0, y, DISPLAY_W - 1, y);
    d.draw_line(0, y + 7, DISPLAY_W - 1, y + 7);
    d.draw_line(0, y, 0, y + 7);
    d.draw_line(DISPLAY_W - 1, y, DISPLAY_W - 1, y + 7);

    let fill_w = ((clamped as u16 * (DISPLAY_W - 2) as u16) / 100) as u8;
    if fill_w > 0 {
        d.fill_rect_on(1, y + 1, fill_w, 6);
    }
}

/// Draw a short string flush with the right edge of a row.
fn draw_str_right(d: &mut Ssd1306, y: u8, s: &str) {
    let x = DISPLAY_W.saturating_sub(s.len() as u8 * FONT_W);
    d.draw_str(x, y, s);
}

/// Draw a setpoint reading right-aligned on the status bar.
///
/// Setpoints are shown with a single fractional digit (`fmt_decimal_1`) — enough
/// to see a 100 mV / 100 mA step move, without the three-decimal clutter the
/// measurement channels need. Example: `"SET 30.0V"` flush with the right edge.
///
/// `invert` highlights the number and its unit (not the `SET ` caption) — this
/// is the 4-switch warning on the V-SET routes, where the field the user is
/// turning is the thing that has to draw the eye.
fn draw_setpoint_right(d: &mut Ssd1306, millivalue: u32, unit: Unit, invert: bool) {
    const PREFIX: &str = "SET ";
    // Widest possible "SET " + value + unit field: 4 + "10000.0" + 1 = 12 chars.
    const FIELD_W: u8 = 12 * FONT_W;
    let mut buf = [0u8; 8];
    let val = fmt_decimal_1(&mut buf, millivalue);
    let sym = unit.symbol();

    let total_w = (PREFIX.len() + val.len() + sym.len()) as u8 * FONT_W;
    let x = DISPLAY_W.saturating_sub(total_w);
    let value_x = x + PREFIX.len() as u8 * FONT_W;

    // Clear the fixed right-hand field first so a shrinking setpoint can't leave
    // parts of the previous one lit.
    d.fill_rect(DISPLAY_W - FIELD_W, ROW_STATUS, FIELD_W, 8);

    d.draw_str(x, ROW_STATUS, PREFIX);
    if invert {
        // Number + unit only, in inverse video; glyph row (7 px) tall.
        d.fill_rect_on(
            value_x,
            ROW_STATUS,
            (val.len() + sym.len()) as u8 * FONT_W,
            7,
        );
        d.draw_str_inverted(value_x, ROW_STATUS, val);
        d.draw_str_inverted(value_x + val.len() as u8 * FONT_W, ROW_STATUS, sym);
    } else {
        d.draw_str(value_x, ROW_STATUS, val);
        d.draw_str(value_x + val.len() as u8 * FONT_W, ROW_STATUS, sym);
    }
}

// ── Number formatting ─────────────────────────────────────────────────────────

/// Convert a milli-unit value to compact decimal notation.
///
/// ```text
/// 12_000  →  "12.000"
///    500  →   "0.500"
///    999  →   "0.999"
/// 99_999  →  "99.999"
/// ```
fn fmt_decimal(buf: &mut [u8; 8], millivalue: u32) -> &str {
    // The 8-byte buffer holds at most "9999.999" (4 int digits + '.' + 3 frac).
    // Saturate a larger reading (only reachable during a fault) rather than
    // dropping leading digits or writing past the buffer.
    let millivalue = millivalue.min(9_999_999);
    let int_part = millivalue / 1000;
    let frac_part = millivalue % 1000;
    let mut i = 0usize;

    // Integer digits – no leading zeros, but always at least one digit
    if int_part == 0 {
        buf[i] = b'0';
        i += 1;
    } else {
        // Collect digits right-to-left in a scratch buffer
        let mut tmp = [0u8; 4];
        let mut ti = tmp.len();
        let mut n = int_part;
        while n > 0 && ti > 0 {
            ti -= 1;
            tmp[ti] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        for &byte in &tmp[ti..] {
            buf[i] = byte;
            i += 1;
        }
    }

    buf[i] = b'.';
    i += 1;

    // Three fractional digits, always zero-padded
    buf[i] = b'0' + (frac_part / 100) as u8;
    i += 1;
    buf[i] = b'0' + ((frac_part / 10) % 10) as u8;
    i += 1;
    buf[i] = b'0' + (frac_part % 10) as u8;
    i += 1;

    core::str::from_utf8(&buf[..i]).unwrap_or("?.???")
}

/// Convert a milli-unit value to a **one-decimal** setpoint label, rounding to
/// the nearest tenth.
///
/// Setpoints only need enough resolution to show the active encoder step (100 mV
/// / 100 mA or 1 V / 1 A); measurements keep [`fmt_decimal`]'s three digits.
///
/// ```text
/// 30_000  →  "30.0"
///  3_750  →   "3.8"
///    999  →   "1.0"
/// 60_000  →  "60.0"
/// ```
fn fmt_decimal_1(buf: &mut [u8; 8], millivalue: u32) -> &str {
    // Saturate first (only reachable during a fault), then round half-up. Even at
    // the cap this yields "10000.0" — seven bytes, inside the 8-byte buffer.
    let tenths = (millivalue.min(9_999_999) + 50) / 100;

    let mut i = write_uint(buf, 0, tenths / 10);
    buf[i] = b'.';
    i += 1;
    buf[i] = b'0' + (tenths % 10) as u8;
    i += 1;

    core::str::from_utf8(&buf[..i]).unwrap_or("?.?")
}

/// Write `value` as decimal digits with no leading zeros (at least one digit).
/// Returns the next free index in `buf`.
fn write_uint(buf: &mut [u8], mut i: usize, value: u32) -> usize {
    if value == 0 {
        buf[i] = b'0';
        return i + 1;
    }
    let mut tmp = [0u8; 10];
    let mut ti = tmp.len();
    let mut n = value;
    while n > 0 && ti > 0 {
        ti -= 1;
        tmp[ti] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    for &byte in &tmp[ti..] {
        buf[i] = byte;
        i += 1;
    }
    i
}

/// Format a measurement to at most six characters, buying the extra integer
/// digits by dropping fractional ones.
///
/// The width budget is what the output columns provide — 42 px is seven
/// character cells, i.e. the value plus its unit symbol — so a 240 W reading
/// must render as `240.00` rather than `240.000` to stay inside its column.
///
/// ```text
/// 12_000   →  "12.000"
/// 99_999   →  "99.999"
/// 100_000  →  "100.00"
/// 240_000  →  "240.00"
/// 9_999_999 → "9999.9"
/// ```
fn fmt_value(buf: &mut [u8; 8], millivalue: u32) -> &str {
    let value = millivalue.min(9_999_999);
    if value < 100_000 {
        // Up to "99.999".
        return fmt_decimal(buf, value);
    }

    let mut i = write_uint(buf, 0, value / 1000);
    buf[i] = b'.';
    i += 1;
    let frac = value % 1000;
    if value < 1_000_000 {
        // Up to "999.99".
        buf[i] = b'0' + (frac / 100) as u8;
        i += 1;
        buf[i] = b'0' + ((frac / 10) % 10) as u8;
        i += 1;
    } else {
        // Up to "9999.9".
        buf[i] = b'0' + (frac / 100) as u8;
        i += 1;
    }

    core::str::from_utf8(&buf[..i]).unwrap_or("?.??")
}

/// Format a signed current reading to at most six characters.
///
/// A negative reading spends one character on the sign, so it drops a decimal
/// to stay within the same budget.
///
/// ```text
///     500  →  "0.500"
///    -500  →  "-0.50"
/// -20_000  →  "-20.00"
/// ```
fn fmt_signed_value(buf: &mut [u8; 8], milliunit: i32) -> &str {
    if milliunit >= 0 {
        return fmt_value(buf, milliunit as u32);
    }

    let magnitude = milliunit.unsigned_abs().min(9_999_999);
    let mut i = 0usize;
    buf[i] = b'-';
    i += 1;

    let frac = magnitude % 1000;
    i = write_uint(buf, i, magnitude / 1000);
    if magnitude < 1_000_000 {
        buf[i] = b'.';
        i += 1;
        buf[i] = b'0' + (frac / 100) as u8;
        i += 1;
        if magnitude < 100_000 {
            buf[i] = b'0' + ((frac / 10) % 10) as u8;
            i += 1;
        }
    }

    core::str::from_utf8(&buf[..i]).unwrap_or("-.--")
}

/// Format the input-to-output efficiency as a percentage.
///
/// `pin_mw` is the INA228 input power (signed) and `pout_mw` the ADC output
/// power. A non-positive input power means the ratio is undefined, and a reading
/// above unity is measurement error rather than a real result, so both are
/// called out instead of printing a misleading number.
///
/// The ratio itself comes from [`crate::sense::efficiency::tenths_pct`], the
/// same helper the sweep diagnostics use, so the console and the panel can
/// never disagree about what "efficiency" means.
///
/// ```text
///  (12_000,  10_500)  →  "87.5%"
///  (12_000,  12_060)  →  ">100%"
///  (      0,      0)  →  "--%"
/// ```
fn fmt_efficiency(buf: &mut [u8; 8], pin_mw: i32, pout_mw: u32) -> &str {
    let tenths = match crate::sense::efficiency::tenths_pct(pin_mw, pout_mw) {
        None => return "--%",
        Some(t) if t >= crate::sense::efficiency::ETA_UNITY_TENTHS => return ">100%",
        // `tenths_pct` cannot exceed unity here, so it always fits the buffer.
        Some(t) => t,
    };

    let mut i = write_uint(buf, 0, tenths / 10);
    buf[i] = b'.';
    i += 1;
    buf[i] = b'0' + (tenths % 10) as u8;
    i += 1;
    buf[i] = b'%';
    i += 1;

    core::str::from_utf8(&buf[..i]).unwrap_or("?.?%")
}

/// Format a millivolt value as a short integer-with-unit label, e.g.
/// `36000 → "36V"`, `5000 → "5V"`.
fn fmt_int_volts(buf: &mut [u8; 6], mv: u32) -> &str {
    let v = mv / 1000;
    let mut i = 0usize;
    if v >= 100 {
        buf[i] = b'0' + (v / 100) as u8;
        i += 1;
    }
    if v >= 10 {
        buf[i] = b'0' + ((v / 10) % 10) as u8;
        i += 1;
    }
    buf[i] = b'0' + (v % 10) as u8;
    i += 1;
    buf[i] = b'V';
    i += 1;
    core::str::from_utf8(&buf[..i]).unwrap_or("?V")
}

/// Format a clamped 0–100 percentage without a '%' suffix.
fn fmt_percent(buf: &mut [u8; 4], percent: u8) -> &str {    let percent = percent.min(100);
    let i = if percent == 100 {
        buf[0] = b'1';
        buf[1] = b'0';
        buf[2] = b'0';
        3
    } else if percent >= 10 {
        buf[0] = b'0' + percent / 10;
        buf[1] = b'0' + percent % 10;
        2
    } else {
        buf[0] = b'0' + percent;
        1
    };

    core::str::from_utf8(&buf[..i]).unwrap_or("?")
}

/// Format both temperatures as "T1:XX.0 T2:XX.0".
/// `temp_c` values are in degrees Celsius (i32).
fn fmt_temps(buf: &mut [u8; 20], t1: i32, t2: i32) -> &str {
    let mut i = 0usize;

    // "T1:" prefix
    buf[i] = b'T';
    i += 1;
    buf[i] = b'1';
    i += 1;
    buf[i] = b':';
    i += 1;

    // First temperature: handle negative values
    if t1 < 0 {
        buf[i] = b'-';
        i += 1;
    }
    // Cap the magnitude at 3 digits: this keeps the fixed 20-byte buffer from
    // overflowing for pathological readings (valid NTC temperatures are far
    // below 1000 °C; the failed-sensor sentinel is rendered by the fault label).
    let int1 = t1.unsigned_abs().min(999);
    // Integer part (no leading zeros, at least one digit)
    if int1 == 0 {
        buf[i] = b'0';
        i += 1;
    } else {
        let mut tmp = [0u8; 4];
        let mut ti = tmp.len();
        let mut n = int1;
        while n > 0 && ti > 0 {
            ti -= 1;
            tmp[ti] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        for &byte in &tmp[ti..] {
            buf[i] = byte;
            i += 1;
        }
    }
    buf[i] = b'.';
    i += 1;
    buf[i] = b'0';
    i += 1;

    // Space separator
    buf[i] = b' ';
    i += 1;

    // "T2:" prefix
    buf[i] = b'T';
    i += 1;
    buf[i] = b'2';
    i += 1;
    buf[i] = b':';
    i += 1;

    // Second temperature
    if t2 < 0 {
        buf[i] = b'-';
        i += 1;
    }
    let int2 = t2.unsigned_abs().min(999);
    if int2 == 0 {
        buf[i] = b'0';
        i += 1;
    } else {
        let mut tmp = [0u8; 4];
        let mut ti = tmp.len();
        let mut n = int2;
        while n > 0 && ti > 0 {
            ti -= 1;
            tmp[ti] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        for &byte in &tmp[ti..] {
            buf[i] = byte;
            i += 1;
        }
    }
    buf[i] = b'.';
    i += 1;
    buf[i] = b'0';
    i += 1;

    core::str::from_utf8(&buf[..i]).unwrap_or("T1:?.? T2:?.?")
}

/// Preset voltage labels for the PD screen.
const PRESET_LABELS: [&str; 6] = ["12V", "15V", "20V", "28V", "36V", "48V"];
