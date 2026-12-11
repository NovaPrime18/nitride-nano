//! Menu model: maps [`InputEvent`]s to [`AppState`] mutations per screen.
//!
//! Navigation: Main → V-SET → CcLimit → PdContract → Settings, then BTN3 unwinds
//! back to Main. Settings (`CFG`) is a fullscreen scrollable list of
//! [`CFG_ITEMS`]: encode-turn moves the highlight, the encoder button (or BTN1)
//! activates the entry, BTN3 returns to Main. The list opens the EEPROM flash
//! screen or arms the output-voltage sweep.
//!
//! Main-screen controls:
//! - **BTN1** forces CV and arms the over-current trip (a load still above I-LIM
//!   latches `OVERCURRENT`). Without it the supply follows the load
//!   automatically, CV ↔ CC, so there is no manual CC selection.
//! - **BTN2** enables/disables the converter; while a fault is latched the first
//!   press clears the latch and keeps the output off, so recovery stays a
//!   deliberate two-step action. The setpoint screens share that rule
//!   ([`toggle_output`]).
//! - **BTN3** moves on to the V-SET screen and clears VSET mode. Holding it for
//!   [`crate::board::BTN3_LONG_PRESS_MS`] instead toggles the analog debug
//!   display (Vin and the output V/I/P) between the INA228 monitors and the MCU
//!   ADC path; the output source badge reads `ADC` while it is forced. The short
//!   press is deferred to release in [`crate::ui::input`] so the two gestures
//!   cannot both fire.
//! - **Encoder single click** toggles VSET mode: while on, the status line reads
//!   `>V-SET` + `v_set`, the header shows Fine/Coarse, and encoder rotation trims
//!   the setpoint with the active step. Rotation is ignored outside VSET mode.
//!   This is the quick path; the same field is also reachable as its own screen
//!   with BTN3 (see [`MenuScreen::CvSetpoint`]).
//! - **Encoder double click** toggles Fine/Coarse while VSET mode is on. The
//!   single click is deferred by [`crate::board::ENC_DOUBLE_CLICK_MS`] so the two
//!   gestures never overlap (see [`crate::ui::input`]).
//!
//! The setpoint screens (V-SET and I-LIM) share one input shape: encoder
//! rotation trims the value with the active step, the encoder button toggles
//! Fine/Coarse, BTN2 toggles the output without leaving the screen, and BTN3
//! moves on down the cycle (restoring the fine step on the way out).
//!
//! The sweep is a mode of the Main screen: selecting it returns to Main in
//! [`SweepPhase::Armed`] and the bottom line prompts for the encoder button.
//! While armed/running the Main screen's input is owned by the sweep: the encoder
//! single click starts it, and any other button press (including a double click)
//! cancels and parks the output. [`SweepPhase::Done`] is dismissed by any button.
//! Encoder rotation is ignored in every non-`Off` sweep phase.
//!
//! On the PD screen, BTN1 toggles Auto-tracking PD, BTN2 switches its
//! efficiency/power policy, the encoder steps presets in manual mode, and the
//! encoder button confirms.

use crate::board;
use crate::state::{
    AppState, AutoPolicy, CfgItem, DumpState, Fault, MenuScreen, PdMode, RunMode, RunProfile,
    StepMode, SupplyMode, SweepAction, SweepOutcome, SweepPhase, CFG_ITEMS, CFG_VISIBLE_ROWS,
    PD_PRESET_VOLTAGES_MV,
};
use crate::ui::input::InputEvent;

/// Dispatch one input event according to the active screen.
pub fn apply_input(app: &mut AppState, ev: InputEvent) {
    // Global debug gesture: a BTN3 hold toggles the analog debug display (Vin
    // plus the output V/I/P) between the INA228 monitors and the MCU ADC path.
    // It is handled before the screen dispatch so it works everywhere (including
    // a running sweep) and never also performs BTN3's short-press navigation.
    if ev == InputEvent::Btn3Long {
        app.ui.adc_display = !app.ui.adc_display;
        crate::ulog::info!(
            "ui: analog display source -> {}",
            if app.ui.adc_display {
                "ADC (BTN3 debug)"
            } else {
                "INA/auto"
            }
        );
        return;
    }

    match app.ui.screen {
        MenuScreen::Main => {
            // A pending/running/finished sweep owns the Main screen's input.
            if app.sweep.phase != SweepPhase::Off {
                handle_sweep_input(app, ev);
                return;
            }
            match ev {
                InputEvent::Btn3 => {
                    // Move on to V-SET; leaving Main always clears VSET mode (the
                    // screen owns the same field from here on) and restores the
                    // fine step, so the editor is entered precise.
                    app.ui.vset_mode = false;
                    app.ui.encoder_step_mode = StepMode::Fine;
                    app.ui.screen = MenuScreen::CvSetpoint;
                }
                InputEvent::Btn1 => {
                    // Normal operation follows the load automatically (CV when
                    // unloaded, CC once the I-LIM ceiling is reached). BTN1
                    // overrides that: force CV and arm the over-current trip, so
                    // a load still above I-LIM latches OVERCURRENT instead of
                    // settling into CC. Pressing it again returns to automatic
                    // tracking. The badge always reflects `mode`, so forcing CV
                    // is visible even while the output is off.
                    app.supply.cv_force = !app.supply.cv_force;
                    app.supply.mode = SupplyMode::Cv;
                }
                InputEvent::Btn2 => toggle_output(app),
                InputEvent::EncBtn => {
                    // Single click: toggle VSET mode. Turning it off restores the
                    // fine step, so re-entering always starts precise.
                    app.ui.vset_mode = !app.ui.vset_mode;
                    if !app.ui.vset_mode {
                        app.ui.encoder_step_mode = StepMode::Fine;
                    }
                }
                InputEvent::EncDoubleClick => {
                    // Only meaningful while editing; ignored on the bare Main
                    // screen.
                    if app.ui.vset_mode {
                        app.ui.encoder_step_mode = match app.ui.encoder_step_mode {
                            StepMode::Fine => StepMode::Coarse,
                            StepMode::Coarse => StepMode::Fine,
                        };
                    }
                }
                InputEvent::EncTurn(d) => {
                    // Only VSET mode trims the setpoint; a stray turn on the bare
                    // Main screen must not perturb an applied output.
                    if app.ui.vset_mode {
                        let step = voltage_step(app.ui.encoder_step_mode);
                        nudge_vset(app, d, step);
                    }
                }
                // Handled globally at the top of `apply_input`.
                InputEvent::Btn3Long => {}
            }
        }
        MenuScreen::CvSetpoint => {
            // The BTN3 route to the same field VSET mode edits on Main. Same
            // input shape as the I-LIM screen below: turn trims, encoder button
            // steps Fine/Coarse, BTN2 toggles the output, BTN3 moves on.
            let step = voltage_step(app.ui.encoder_step_mode);
            if let InputEvent::EncTurn(d) = ev {
                nudge_vset(app, d, step);
            }
            if ev == InputEvent::Btn2 {
                // Output on/off without leaving the screen, so a setpoint can be
                // dialled in and applied without walking back to Main.
                toggle_output(app);
            }
            if ev == InputEvent::EncBtn {
                app.ui.encoder_step_mode = match app.ui.encoder_step_mode {
                    StepMode::Fine => StepMode::Coarse,
                    StepMode::Coarse => StepMode::Fine,
                };
            }
            if ev == InputEvent::Btn3 {
                app.ui.encoder_step_mode = StepMode::Fine; // Reset on exit
                app.ui.screen = MenuScreen::CcLimit; // Move to the next setting
            }
        }
        MenuScreen::CcLimit => {
            let step = match app.ui.encoder_step_mode {
                StepMode::Fine => 100u32,     // 100 mA per click
                StepMode::Coarse => 1_000u32, // 1 A per click
            };
            adjust_current_dynamic(app, ev, step);
            if ev == InputEvent::Btn2 {
                // Output on/off without leaving the screen (see Main's BTN2).
                toggle_output(app);
            }
            if ev == InputEvent::EncBtn {
                app.ui.encoder_step_mode = match app.ui.encoder_step_mode {
                    StepMode::Fine => StepMode::Coarse,
                    StepMode::Coarse => StepMode::Fine,
                };
            }
            if ev == InputEvent::Btn3 {
                app.ui.encoder_step_mode = StepMode::Fine; // Reset on exit
                app.ui.screen = MenuScreen::PdContract; // Move to the next setting
            }
        }
        MenuScreen::PdContract => match ev {
            InputEvent::EncTurn(d) => {
                // Only manual mode steps through the preset grid; in Auto the
                // rail is derived from the output setpoint. `d` is in detents,
                // so a fast flick moves several cells and wraps. Moving off MAX
                // leaves MAX mode.
                if app.pd_control.mode == PdMode::Manual && d != 0 {
                    let n = PD_PRESET_VOLTAGES_MV.len() as i32;
                    let next = (app.ui.pd_profile_index as i32 + d as i32).rem_euclid(n);
                    app.ui.pd_profile_index = next as u8;
                    app.pd_control.max_request = false;
                }
            }
            InputEvent::Btn1 => {
                // Toggle Auto-tracking PD on/off (leaving Manual drops MAX).
                app.pd_control.mode = match app.pd_control.mode {
                    PdMode::Manual => PdMode::Auto,
                    PdMode::Auto => PdMode::Manual,
                };
                app.pd_control.max_request = false;
                app.pd_control.renegotiate_request = true;
            }
            InputEvent::Btn2 => {
                match app.pd_control.mode {
                    // Manual: MAX — request the highest rail the source offers
                    // (highest EPR PDO when EPR is available, else the highest
                    // SPR PDO).
                    PdMode::Manual => {
                        app.pd_control.max_request = true;
                        app.pd_control.renegotiate_request = true;
                    }
                    // Auto: flip the efficiency/power policy.
                    PdMode::Auto => {
                        app.pd_control.policy = match app.pd_control.policy {
                            AutoPolicy::Efficiency => AutoPolicy::Power,
                            AutoPolicy::Power => AutoPolicy::Efficiency,
                        };
                        app.pd_control.renegotiate_request = true;
                    }
                }
            }
            InputEvent::Btn3 => {
                app.ui.screen = MenuScreen::Settings;
            }
            InputEvent::EncBtn => {
                // Confirm: request the selected preset (manual) or re-evaluate
                // the derived rail (auto).
                app.pd_control.renegotiate_request = true;
            }
            // The double click is a Main-screen gesture only.
            InputEvent::EncDoubleClick => {}
            // Handled globally at the top of `apply_input`.
            InputEvent::Btn3Long => {}
        },
        MenuScreen::Settings => match ev {
            InputEvent::EncTurn(d) => cfg_move_selection(app, d),
            InputEvent::EncBtn | InputEvent::Btn1 => cfg_activate(app),
            InputEvent::Btn3 => {
                app.ui.screen = MenuScreen::Main;
            }
            InputEvent::Btn2 | InputEvent::EncDoubleClick => {}
            // Handled globally at the top of `apply_input`.
            InputEvent::Btn3Long => {}
        },
        MenuScreen::EepromFlash => match ev {
            InputEvent::Btn2 | InputEvent::Btn3 => {
                app.ui.screen = MenuScreen::Main;
            }
            _ => {}
        },
    }
}

/// Encoder step for the output-voltage setpoint, in millivolts per detent.
///
/// 100 mV / 1 V, matching the I-LIM screen's 100 mA / 1 A: fine enough to land
/// on a target rail, coarse enough to cross the whole 3–56 V span quickly.
fn voltage_step(mode: StepMode) -> u32 {
    match mode {
        StepMode::Fine => 100,     // 100 mV per click
        StepMode::Coarse => 1_000, // 1 V per click
    }
}

/// Toggle the output, honouring the fault latch.
///
/// Shared by every screen with an output toggle (Main, V-SET, I-LIM) so the
/// "two deliberate presses" recovery rule holds everywhere: while a fault is
/// latched a press clears the latch **only** and keeps the output off, so
/// clearing a fault can never also switch the converter on. Setting `enabled`
/// outright on a latched fault would leave it asserted, and the first press on
/// Main — the one that clears the latch — would then enable the output as a side
/// effect.
fn toggle_output(app: &mut AppState) {
    if app.supply.fault != Fault::None {
        app.supply.fault = Fault::None;
        app.supply.enabled = false;
    } else {
        app.supply.enabled = !app.supply.enabled;
    }
    if !app.supply.enabled {
        // A deliberate disable (or fault recovery) returns the supply to its
        // normal automatic CV↔CC tracking; the forced-CV override is a property
        // of the run, not a persistent setting.
        app.supply.cv_force = false;
        app.supply.mode = SupplyMode::Cv;
    }
}

/// Nudge the output-voltage setpoint by one encoder detent.
///
/// Shared by the [`MenuScreen::CvSetpoint`] screen and Main's VSET mode so the two
/// routes to the same field cannot drift apart. The setpoint is clamped to
/// [`board::VSET_MIN_MV`] … [`board::VOUT_MAX_MV`]: below the floor the converter
/// cannot regulate (the rev3 sequencer would time out in `Ramping` and latch
/// `Fault::OutputNotReached`), and above the ceiling the CV map has no code.
///
/// One step per delivered event, like the I-LIM setpoint: the input poll already
/// batches a fast flick into a single event, and a setpoint that jumps by however
/// hard the knob was spun is hard to land.
fn nudge_vset(app: &mut AppState, detents: i16, step_mv: u32) {
    if detents > 0 {
        app.supply.v_set_mv = (app.supply.v_set_mv + step_mv).min(board::VOUT_MAX_MV);
    } else if detents < 0 {
        app.supply.v_set_mv = app.supply.v_set_mv.saturating_sub(step_mv);
    }
    app.supply.v_set_mv = app
        .supply
        .v_set_mv
        .clamp(board::VSET_MIN_MV, board::VOUT_MAX_MV);
}

/// Encoder-turn handler for the I-LIM screen; ignores all other events.
///
/// The settable span is [`board::CC_SET_MIN_MA`] … [`board::CC_SET_MAX_MA`], the
/// union of both CC sense ranges. The *active* range can lag the setpoint while
/// the output is running (see `control::supply`), so the per-range clamp is
/// applied where the DAC is programmed, not here — clamping the setpoint to the
/// active range would trap the knob inside the current range.
fn adjust_current_dynamic(app: &mut AppState, ev: InputEvent, step: u32) {
    match ev {
        InputEvent::EncTurn(d) => {
            if d > 0 {
                app.supply.i_set_ma = (app.supply.i_set_ma + step).min(board::CC_SET_MAX_MA);
            } else {
                app.supply.i_set_ma = app.supply.i_set_ma.saturating_sub(step);
            }
            app.supply.i_set_ma = app
                .supply
                .i_set_ma
                .clamp(board::CC_SET_MIN_MA, board::CC_SET_MAX_MA);
        }
        _ => {}
    }
}

/// Main-screen input while a CFG sweep is armed, running, or finished.
///
/// The encoder button on [`SweepPhase::Armed`] starts the sweep (the controller
/// consumes `start_request` on the next supply tick). Any other button press
/// cancels an armed/running sweep and parks the output, or dismisses the
/// completed state. Encoder rotation is ignored so a stray turn cannot perturb
/// an armed or running sweep.
fn handle_sweep_input(app: &mut AppState, ev: InputEvent) {
    match (app.sweep.phase, ev) {
        (SweepPhase::Armed, InputEvent::EncBtn) => match app.sweep.action {
            SweepAction::Run => app.sweep.start_request = true,
            SweepAction::Dump => {
                crate::usb::request_dump();
                app.sweep.phase = SweepPhase::Running;
                app.sweep.dump_state = DumpState::Waiting;
                app.sweep.outcome = SweepOutcome::None;
            }
            SweepAction::CalClear => {
                // Erasing the cal pages changes the map under the output; park
                // first so the change cannot step the load.
                app.supply.enabled = false;
                app.sweep.cal_clear_request = true;
                app.sweep.phase = SweepPhase::Running;
                app.sweep.outcome = SweepOutcome::None;
            }
        },
        (_, InputEvent::EncTurn(_)) => {}
        // Abort a run: clear the phase and park. The controller notices on its
        // next tick, saves the partial log, and switches to `Saving`/`Done`.
        // A dump or a cal-clear is short and finishes on its own; ignore input.
        (SweepPhase::Running, _) => {
            if app.sweep.action == SweepAction::Run {
                app.sweep.phase = SweepPhase::Off;
                app.sweep.start_request = false;
                app.supply.enabled = false;
            }
        }
        (SweepPhase::Armed, _) => {
            app.sweep.phase = SweepPhase::Off;
            app.sweep.start_request = false;
            app.sweep.cal_clear_request = false;
            app.supply.enabled = false;
        }
        (SweepPhase::Done, _) => {
            app.sweep.phase = SweepPhase::Off;
            app.sweep.action = SweepAction::Run;
            app.sweep.dump_state = DumpState::Idle;
        }
        // The main loop is inside the blocking NVS write here; input will be
        // handled after `Done` is published.
        (SweepPhase::Saving, _) => {}
        // The caller only routes here when the phase is not `Off`.
        (SweepPhase::Off, _) => {}
    }
}

/// Move the CFG list highlight by one encoder detent, wrapping at both ends and
/// scrolling the viewport to keep the selection visible.
fn cfg_move_selection(app: &mut AppState, delta: i16) {
    let count = CFG_ITEMS.len() as u8;
    if count == 0 || delta == 0 {
        return;
    }

    let current = app.ui.cfg_index.min(count - 1);
    let next = if delta > 0 {
        (current + 1) % count
    } else if current == 0 {
        count - 1
    } else {
        current - 1
    };
    app.ui.cfg_index = next;

    if next < app.ui.cfg_scroll {
        app.ui.cfg_scroll = next;
    } else if next >= app.ui.cfg_scroll.saturating_add(CFG_VISIBLE_ROWS) {
        app.ui.cfg_scroll = next.saturating_sub(CFG_VISIBLE_ROWS) + 1;
    }
}

/// Activate the highlighted CFG list entry.
fn cfg_activate(app: &mut AppState) {
    let item = CFG_ITEMS
        .get(app.ui.cfg_index as usize)
        .copied()
        .unwrap_or(CFG_ITEMS[0]);

    match item {
        CfgItem::EepromWrite => {
            app.ui.screen = MenuScreen::EepromFlash;
        }
        CfgItem::CalStaircase | CfgItem::CalRamp | CfgItem::PerfStaircase | CfgItem::PerfRamp => {
            let (mode, profile) = match item {
                CfgItem::CalStaircase => (RunMode::Cal, RunProfile::Staircase),
                CfgItem::CalRamp => (RunMode::Cal, RunProfile::Ramp),
                CfgItem::PerfStaircase => (RunMode::Perf, RunProfile::Staircase),
                _ => (RunMode::Perf, RunProfile::Ramp),
            };
            app.sweep.action = SweepAction::Run;
            app.sweep.mode = mode;
            app.sweep.profile = profile;
            app.sweep.phase = SweepPhase::Armed;
            app.sweep.point = 0;
            app.sweep.points = 0;
            app.sweep.progress = 0;
            app.sweep.samples = 0;
            app.sweep.start_request = false;
            app.sweep.outcome = SweepOutcome::None;
            app.sweep.run_seq = 0;
            app.ui.screen = MenuScreen::Main;
        }
        CfgItem::CcSweep => {
            // CC calibration staircase: 5.5 A → 10.0 A in 0.1 A steps. The
            // controller forces CC, freezes the CC servo, and logs each point's
            // raw CC code and U12 current for the initial map fit.
            app.sweep.action = SweepAction::Run;
            app.sweep.mode = RunMode::Cal;
            app.sweep.profile = RunProfile::CcStaircase;
            app.sweep.phase = SweepPhase::Armed;
            app.sweep.point = 0;
            app.sweep.points = 0;
            app.sweep.progress = 0;
            app.sweep.samples = 0;
            app.sweep.start_request = false;
            app.sweep.outcome = SweepOutcome::None;
            app.sweep.run_seq = 0;
            app.ui.screen = MenuScreen::Main;
        }
        CfgItem::NvsDump => {
            app.sweep.action = SweepAction::Dump;
            app.sweep.phase = SweepPhase::Armed;
            app.sweep.dump_state = DumpState::Idle;
            app.sweep.outcome = SweepOutcome::None;
            app.ui.screen = MenuScreen::Main;
        }
        CfgItem::CalClear => {
            app.sweep.action = SweepAction::CalClear;
            app.sweep.phase = SweepPhase::Armed;
            app.sweep.outcome = SweepOutcome::None;
            app.ui.screen = MenuScreen::Main;
        }
    }
}
