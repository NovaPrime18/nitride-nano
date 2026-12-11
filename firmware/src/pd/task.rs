//! Dedicated USB-PD task: negotiates the input contract and polls both INA228s.
//!
//! # Why this is a task and not a step in the main loop
//!
//! The TPS26750 "Unique Address" protocol acknowledges a task 4CC by clearing
//! its command register, and [`Tps26750::wait_for_command_clear`] polls that
//! register for up to 1.5 s (`TASK_WAIT_TIMEOUT_MS` in the driver). Running the
//! policy from the main loop therefore stalled the 1 ms supply tick and the
//! 2 ms ADC tick for the whole of a contract change — and, because it held
//! `APP_STATE` across it, the OLED task could not even take its state snapshot,
//! so the display froze for as long as the controller took to answer. That is
//! the "PD contract gathering blocks the CPU" symptom.
//!
//! Split out here, the same policy costs the rest of the system at most one I2C
//! transaction of latency per executor poll (a healthy transaction is well under
//! a millisecond; the `i2c_pd_config` 20 ms timeout is the worst case on a bus
//! that does not answer).
//!
//! # The snapshot/publish contract
//!
//! This task must never hold `APP_STATE` across a bus transaction — doing so
//! would hand the whole stall back to every other user of the state. So it
//! works on a private clone:
//!
//! 1. clone `APP_STATE` (short lock),
//! 2. run [`PdManager::poll`] / [`PdManager::negotiate`] and the INA228 polls
//!    against that clone with **no** lock held,
//! 3. write back only the fields the PD path owns (see `publish` below).
//!
//! `AppState::supply.enabled` is deliberately *not* one of them. The PD path
//! parks the stage with [`crate::state::SupplyState::pd_park`] instead, so a
//! BTN2 press that lands during a (possibly 1.5 s) renegotiation is never
//! overwritten by the re-enable at the end of it.
//!
//! The task also runs the two INA228 monitors. They are on the PD bus, and on
//! this board that bus is pulled up from the always-on `+3V3` (a rework from
//! the original `+3V3_LDO`), so **both monitors answer on an XT90 session too**;
//! only the TPS26750 itself needs USB-C VBUS.

use crate::ulog;

use embassy_stm32::exti::ExtiInput;
use embassy_time::{Duration, Instant, Timer};

use crate::board;
use crate::control::sequencer::Stage;
use crate::drivers::tps26750::Tps26750;
use crate::pd::manager::PdManager;
use crate::runtime::{AppStateMutex, I2cBusMutex};
use crate::sense::ina_sense::InaSense;
use crate::state::AppState;

/// Poll period while the PD bus answers.
///
/// One INA228 update takes ~50 ms (`board::INA228_ADC_CONFIG`: three 1052 µs
/// conversions at AVG = 16), so this is the shortest period that still returns a
/// fresh sample every time — and it matches `board::UI_REFRESH_MS`, so every
/// display frame carries new monitor data. The PD policy itself does not need to
/// run faster than this.
const POLL_MS: u64 = board::INA228_POLL_MS;
/// Period after a poll that took too long (> [`SLOW_POLL_AFTER_MS`]): the bus is
/// struggling, so stop hammering it and let the control loop breathe.
const SLOW_POLL_MS: u64 = 2_000;
/// Period while nothing on the bus answers at all (no PD controller, no
/// monitors — e.g. an XT90 session before the `+3V3` pull-up rework). Kept slow
/// so a dead bus costs one timeout every 10 s instead of ten a second, and so
/// attaching a USB-C source later still brings the PD side up without a reboot.
const IDLE_POLL_MS: u64 = 10_000;
/// A gather longer than this is treated as a struggling bus (see [`SLOW_POLL_MS`]).
///
/// A healthy cycle spends ~1 ms on the policy, ~1 ms on the two monitors and at
/// most [`PARK_WAIT_MS`] waiting for the control loop, so this only trips when a
/// transaction is actually timing out (the 20 ms I2C2 timeout, several times
/// over) — which is exactly when the bus needs the backoff.
const SLOW_POLL_AFTER_MS: u64 = 60;
/// How long to give the 1 ms control loop to park the output before a request is
/// issued anyway. The loop only has to run one tick, so this is a stall guard,
/// not a normal wait.
const PARK_WAIT_MS: u64 = 25;

/// USB-PD policy, both INA228 monitors, and the TPS26750 IRQ line.
///
/// `tps`, `mgr`, `ina_in`, `ina_out` and `irq` are moved in from `main` after the
/// boot-time presence probes, so the self-test and the board-detect still see
/// the real devices.
#[embassy_executor::task]
pub async fn pd_task(
    app_state: &'static AppStateMutex,
    pd_bus: &'static I2cBusMutex,
    mut tps: Tps26750,
    mut mgr: PdManager,
    mut ina_in: InaSense,
    mut ina_out: InaSense,
    mut irq: ExtiInput<'static>,
) {
    ulog::info!("PD: gatherer task up (snapshot/publish, no lock across I2C)");

    // Set while a request is being held back because the control loop has not
    // parked the stage yet (see the park handshake), so that condition is logged
    // once per episode instead of once per cycle.
    let mut park_retry_logged = false;

    loop {
        let started = Instant::now();

        // ---------------------------------------------------------------
        // 1. Snapshot. One short lock; everything below runs on the clone.
        // ---------------------------------------------------------------
        // The UI's one-shot confirm is consumed *with* the snapshot, under the
        // same lock. Clearing it after the I2C work instead would let a fresh
        // press that lands during a (possibly 1.5 s) negotiation be cleared by
        // this cycle's publish.
        let mut view = {
            let mut app = app_state.lock().await;
            let view = app.clone();
            app.pd_control.renegotiate_request = false;
            view
        };

        // ---------------------------------------------------------------
        // 2. Plan: presence probe, interrupt drain, capability fetch, rail
        //    choice, contract mirror. All I2C, no `APP_STATE` held.
        // ---------------------------------------------------------------
        let mut i2c = pd_bus.lock().await;
        mgr.poll(&mut tps, &mut i2c, &mut view, &mut irq).await;
        // Release the bus before the park handshake: the handshake needs
        // `APP_STATE`, and the crate-wide lock order is "APP_STATE before a bus",
        // never the other way round.
        drop(i2c);

        // ---------------------------------------------------------------
        // 3. Park handshake. `poll` set `pd_park` if the output was on. Publish
        //    it, then wait for the control loop to walk the sequencer into
        //    `Disabling` — that is the tick that drives the converter-enable line
        //    and the DACs to their parked state, exactly as the old "run one
        //    supply tick before negotiate" did.
        // ---------------------------------------------------------------
        let mut parked_ok = true;
        if mgr.has_pending_request() && view.supply.pd_park {
            let mut app = app_state.lock().await;
            if !app.supply.pd_park {
                app.supply.pd_park = true;
            }
            drop(app);
            parked_ok = wait_for_park(app_state).await;
            if !parked_ok && !park_retry_logged {
                park_retry_logged = true;
                ulog::warn!(
                    "PD: control loop has not parked the output yet - holding the rail change back rather than switching the input under load (it retries every cycle)"
                );
            } else if parked_ok {
                park_retry_logged = false;
            }
        } else {
            park_retry_logged = false;
        }

        // ---------------------------------------------------------------
        // 4. Monitors and negotiation. The INA reads go first so the state the
        //    UI and the watchdog see is as fresh as possible across the rail
        //    change; the request itself can then take up to 1.5 s.
        // ---------------------------------------------------------------
        let mut i2c = pd_bus.lock().await;

        let mut ina_in_fresh = false;
        match ina_in.poll(&mut i2c).await {
            Some(r) => {
                view.telemetry.vin_mv = r.bus_mv;
                view.telemetry.iin_ma = r.current_ma;
                view.telemetry.pin_mw = r.power_mw;
                view.telemetry.ina_temp_c = r.die_temp_c;
                view.telemetry.ina_ok = true;
                ina_in_fresh = true;
            }
            None => {
                if !ina_in.is_present() {
                    // The monitor is gone (XT90 without the pull-up rework, a
                    // hot-unplugged part, or the boot probe never found it).
                    // `ina_ok` goes false immediately so nothing downstream treats a
                    // stale value as live evidence. The readings themselves are only
                    // cleared once the display hold has expired: for the first
                    // `INA228_DISPLAY_HOLD_MS` the screen still shows them (flagged
                    // `ina_held`), and every consumer of `iin_ma`/`pin_mw` already
                    // gates on `ina_ok`. `vin_mv` keeps the ADC divider value.
                    view.telemetry.ina_ok = false;
                    if !ina_in.held() {
                        view.telemetry.iin_ma = 0;
                        view.telemetry.pin_mw = 0;
                    }
                }
            }
        }

        match ina_out.poll(&mut i2c).await {
            Some(r) => {
                view.telemetry.out_ina = crate::state::OutInaTelemetry {
                    bus_mv: r.bus_mv,
                    current_ma: r.current_ma,
                    power_mw: r.power_mw,
                    die_temp_c: r.die_temp_c,
                    sample_seq: ina_out.seq(),
                    ok: true,
                    held: true,
                };
            }
            None => {
                if !ina_out.is_present() {
                    view.telemetry.out_ina.ok = false;
                }
            }
        }

        // Bus-health signal: everything this cycle did on the PD bus, *except*
        // `negotiate`. A contract change can legitimately sit in the TPS
        // command-register wait for 1.5 s and backing off for 2 s after it would
        // freeze the INA telemetry after every rail change — a working handshake
        // is not a sick bus. The park wait is included and is bounded by
        // `PARK_WAIT_MS`, well under the threshold.
        let gather_took = Instant::now().duration_since(started);

        // Never switch the input rail with the converter running: if the park
        // handshake could not confirm it (a long EEPROM step delaying the 1 ms
        // tick), leave the request queued and retry next cycle. `pd_park` stays
        // set, so the stage stays off in the meantime.
        if parked_ok {
            mgr.negotiate(&mut tps, &mut i2c, &view).await;
        }
        drop(i2c);

        // ---------------------------------------------------------------
        // 5. Publish the owned subset.
        // ---------------------------------------------------------------
        {
            let mut app = app_state.lock().await;
            publish(
                &mut app,
                &view,
                ina_in_fresh,
                ina_in.held(),
                ina_in.ever_answered(),
                ina_out.held(),
            );
        }

        // ---------------------------------------------------------------
        // 6. Cadence. A slow gather (a NACK storm, a bus held low) backs off so a
        //    struggling bus cannot dominate the executor; a slow negotiation is
        //    already rate-limited by its own command wait and just continues at
        //    the normal period.
        //
        //    A monitor that has answered at least once counts as "alive" even while
        //    its current reads are failing: otherwise three bad reads dropped this
        //    task to `IDLE_POLL_MS`, and a dropout during load then cost up to 10 s
        //    of blank telemetry *after* the bus had already recovered — which is
        //    what made the fallback look sticky. The `SLOW_POLL_AFTER_MS` branch
        //    still protects the executor if those retries are actually timing out
        //    rather than NACKing quickly.
        // ---------------------------------------------------------------
        let alive = mgr.is_present()
            || ina_in.is_present()
            || ina_out.is_present()
            || ina_in.ever_answered()
            || ina_out.ever_answered();
        let period = if !alive {
            Duration::from_millis(IDLE_POLL_MS)
        } else if gather_took.as_millis() > SLOW_POLL_AFTER_MS {
            Duration::from_millis(SLOW_POLL_MS)
        } else {
            Duration::from_millis(POLL_MS)
        };
        let elapsed = Instant::now().duration_since(started);
        if elapsed < period {
            Timer::after(period - elapsed).await;
        } else {
            // Never spin: even a cycle that overran its period yields here.
            Timer::after(Duration::from_millis(1)).await;
        }
    }
}

/// Wait until the output stage is out of its on/ramping states, i.e. the control
/// loop has run at least one tick since `pd_park` was published.
///
/// `Disabling` is the state the sequencer enters on that tick, and it has already
/// driven the converter-enable line and both DACs to their parked values by the
/// time it is visible, so it is sufficient evidence.
///
/// Returns false if [`PARK_WAIT_MS`] elapsed without that evidence: the caller
/// then holds the request back rather than switching the input rail under load.
/// The control loop ticks every 1 ms, so this only happens while the loop is
/// stuck in something long (an EEPROM flash step is the realistic case).
async fn wait_for_park(app_state: &AppStateMutex) -> bool {
    let deadline = Instant::now() + Duration::from_millis(PARK_WAIT_MS);
    loop {
        let parked = {
            let app = app_state.lock().await;
            matches!(app.supply.stage, Stage::Off | Stage::Disabling)
        };
        if parked {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        Timer::after(Duration::from_millis(1)).await;
    }
}

/// Write the fields the PD path owns from the working clone back into the shared
/// state.
///
/// Everything not named here belongs to someone else: `supply.enabled` (the
/// user), the ADC-side telemetry, the UI's mode/preset/highlight selection, the
/// sweep controller and the EEPROM snapshot. `supply.pd_park` is written because
/// the PD manager is its only author — see [`crate::state::SupplyState`].
fn publish(
    app: &mut AppState,
    view: &AppState,
    ina_in_fresh: bool,
    ina_in_held: bool,
    ina_in_seen: bool,
    ina_out_held: bool,
) {
    app.pd = view.pd;
    app.pd_present = view.pd_present;
    app.pd_seen = view.pd_seen;
    app.pd_caps = view.pd_caps;
    app.pd_cap_count = view.pd_cap_count;

    app.pd_control.error = view.pd_control.error;
    app.pd_control.target_mv = view.pd_control.target_mv;
    app.pd_control.region = view.pd_control.region;
    // `renegotiate_request` is *not* written here: the task consumes that edge
    // atomically with its snapshot, so a confirm that lands mid-cycle survives to
    // the next one.

    // Input-side contract limits (PD-owned; the design limits are restored when
    // no contract governs the input, which is what an XT90 feed gets).
    app.supply.input_current_cap_ma = view.supply.input_current_cap_ma;
    app.supply.input_power_cap_mw = view.supply.input_power_cap_mw;
    app.supply.pd_park = view.supply.pd_park;

    // Power-monitor telemetry. `vin_mv` is merged only when the input monitor
    // answered *in this cycle*: the clone may carry the contract voltage written
    // by the policy (or a stale reading), and neither may masquerade as a live
    // measurement. Without a reading the ADC divider owns that field.
    if ina_in_fresh {
        app.telemetry.vin_mv = view.telemetry.vin_mv;
    }
    app.telemetry.iin_ma = view.telemetry.iin_ma;
    app.telemetry.pin_mw = view.telemetry.pin_mw;
    app.telemetry.ina_temp_c = view.telemetry.ina_temp_c;
    app.telemetry.ina_ok = view.telemetry.ina_ok;
    app.telemetry.out_ina = view.telemetry.out_ina;

    // Display-only flags, recomputed every cycle from the device state machines
    // rather than carried in the clone: they are time-based, and a clone taken
    // before a `PARK_WAIT_MS` handshake can be a cycle old. `held` is "this
    // reading is still fit to show"; `ok` above stays the control/safety answer.
    app.telemetry.ina_held = ina_in_held;
    app.telemetry.ina_seen = ina_in_seen;
    app.telemetry.out_ina.held = ina_out_held;
}
