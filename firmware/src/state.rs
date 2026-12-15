//! Shared runtime state between tasks.

use crate::board;
use crate::drivers::tps26750::SourceCapability;

/// Output stage operating mode: which control loop drives the converter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupplyMode {
    Off,
    Cv,
    Cc,
}

/// Latched hardware fault. Set by [`crate::control::supply::SupplyController`];
/// cleared from the UI (BTN2 on the main screen).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    OverCurrent,
    OverVoltage,
    OverPower,
    OverTemp,
    /// Input-bus overcurrent from the input INA228 (beyond the PD contract cap).
    InputOverCurrent,
    /// Input-bus overvoltage from the input INA228.
    InputOverVoltage,
    /// rev3: `CNV-EN-LOADEN` was raised but `Vsense_REG_OUT` never reached the
    /// setpoint inside `board::OUTPUT_RAMP_TIMEOUT_MS` — the converter did not
    /// start, or it cannot deliver the requested output.
    OutputNotReached,
    /// rev3: `PWR_G` was asserted but the output INA228 did not confirm the load
    /// switch closed (no load current, output collapsed, or the monitor itself is
    /// not answering). See `board::OUTPUT_SWITCH_*`.
    OutputSwitchFailed,
    /// rev3: at enable time the output node sat above
    /// `board::VOUT_START_MAX_PCT` of the setpoint and never bled down inside
    /// `board::OUTPUT_BLEED_TIMEOUT_MS` — an external source (or a battery)
    /// is holding the output above what the sequencer will start into. Raise
    /// the setpoint above that voltage or remove the source.
    OutputAboveSetpoint,
    /// The boot self-test (`src/preflight.rs`) reported a `[FAIL]`, so the
    /// converter enable is refused until the hardware is fixed. The failing
    /// checks are named in the boot log; see `board::PREFLIGHT_BLOCK_ENABLE`.
    PreflightFailed,
    /// rev3: the output-current sense chain is not plausible. Either the
    /// converter is delivering meaningful power (judged from the input INA228)
    /// while **both** the LT8390A's `ISMON` and the output INA228 read little or
    /// no current, or U12 reads current that `ISMON` does not.
    ///
    /// Both current paths share the `R96` taps; `ISMON` additionally goes through
    /// the `U7` range mux. A dead mux, an open tap or a shorted `C71` therefore
    /// blinds the CC loop *and* the software over-current trip while the stage
    /// keeps delivering power. The stage is switched off and the enable refused
    /// until the fault is cleared, so it cannot run unprotected at 30 V / 5 A.
    /// See [`crate::board::SENSE_OPEN_MIN_PIN_MW`] and friends.
    SenseOpen,
    // TODO(dead-code): reserved for a "user switched the output off" state, but the
    // UI toggles `SupplyState::enabled` directly instead of raising a fault. Never
    // constructed or matched anywhere.
    // UserOff,
}

impl Fault {
    /// Short display label for the OLED header, replacing the temperature badges
    /// while a fault is latched. Returns `None` when no fault prevents turn-on.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Fault::None => None,
            Fault::OverCurrent => Some("OVERCURRENT"),
            Fault::OverVoltage => Some("OVERVOLTAGE"),
            Fault::OverPower => Some("OVERPOWER"),
            Fault::OverTemp => Some("OVERTEMP"),
            Fault::InputOverCurrent => Some("IN OCP"),
            Fault::InputOverVoltage => Some("IN OVP"),
            Fault::OutputNotReached => Some("OUTPUT FAIL"),
            Fault::OutputSwitchFailed => Some("SWITCH FAIL"),
            Fault::OutputAboveSetpoint => Some("OUT TOO HIGH"),
            Fault::PreflightFailed => Some("SELF-TEST"),
            Fault::SenseOpen => Some("SENSE OPEN"),
        }
    }
}

/// USB-PD connection state machine, driven by [`crate::pd::manager::PdManager`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdState {
    NoCable,
    Negotiating,
    ContractActive,
    // TODO(dead-code): no PD error path currently transitions into this state;
    // failures are only logged via defmt. Preserved for future error reporting.
    // Fault,
}

/// How the PD input rail is chosen: manually from the preset list, or
/// automatically from the output setpoint by [`crate::pd::auto_track`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdMode {
    Manual,
    Auto,
}

/// Optimisation target for Auto-tracking PD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoPolicy {
    /// Stay outside the LT8390A 4-switch buck-boost region; fall back to the
    /// most capable rail only when no clean rail can supply the requested power.
    Efficiency,
    /// Always pick the rail that can deliver the most power, accepting 4-switch
    /// losses when the closest rail sits near Vout.
    Power,
}

/// Which LT8390A operating region a chosen rail is expected to produce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailRegion {
    Buck,
    Boost,
    /// Efficiency-first policy had to fall back to a rail that does not clear
    /// the 4-switch band because the clean options could not supply the power.
    FallbackPower,
    Unavailable,
}

/// Why Auto-tracking could not produce a rail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdAutoError {
    None,
    NoCable,
    NoRail,
}

/// PD rail-selection state shared with the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdControl {
    pub mode: PdMode,
    pub policy: AutoPolicy,
    /// Rail currently requested (0 when none).
    pub target_mv: u32,
    pub region: RailRegion,
    pub error: PdAutoError,
    /// Set by the UI when the user changes the mode/preset/policy; the PD
    /// manager consumes it and renegotiates once.
    ///
    /// Consumed **atomically with the PD task's state snapshot** (cleared while
    /// the same lock that produced the snapshot is still held), so a confirm
    /// pressed while a long renegotiation is in flight is seen by the next cycle
    /// instead of being cleared by the current one.
    pub renegotiate_request: bool,
    /// One-shot "MAX" request: ignore the preset and ask for the highest rail the
    /// source offers (highest EPR PDO when EPR is available, else the highest SPR
    /// fixed PDO). Set by BTN2 in Manual mode; cleared once the manager plans it.
    pub max_request: bool,
}

impl Default for PdControl {
    fn default() -> Self {
        Self {
            mode: PdMode::Manual,
            policy: AutoPolicy::Efficiency,
            target_mv: 0,
            region: RailRegion::Unavailable,
            error: PdAutoError::NoCable,
            renegotiate_request: false,
            max_request: false,
        }
    }
}

/// USB-PD contract preset voltages in millivolts.
pub const PD_PRESET_VOLTAGES_MV: [u32; 6] = [12_000, 15_000, 20_000, 28_000, 36_000, 48_000];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuScreen {
    Main,
    /// Dedicated output-voltage editor, one stop in the BTN3 cycle.
    ///
    /// The Main screen's VSET mode (a single click of the encoder button) edits
    /// the same field; this screen exists because BTN3 is the discovery path —
    /// the whole setpoint cycle is Main → V-SET → I-LIM → PD → CFG → Main.
    CvSetpoint,
    CcLimit,
    PdContract,
    Settings,
    EepromFlash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepMode {
    Fine,
    Coarse,
}

/// One entry in the fullscreen CFG (Settings) list.
///
/// Adding an option is a four-step change: a new variant here, its label in
/// [`CfgItem::label`], an activation arm in `ui::menu::cfg_activate`, and the
/// element appended to [`CFG_ITEMS`].
///
/// `PD CONTRACT` is deliberately *not* an entry: that screen already has its own
/// stop in the BTN3 screen cycle (Main → V-SET → I-LIM → PD → CFG → Main).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfgItem {
    EepromWrite,
    CalStaircase,
    CalRamp,
    PerfStaircase,
    PerfRamp,
    CcSweep,
    NvsDump,
    CalClear,
}

impl CfgItem {
    /// Display label for the CFG list row. Must stay within the 128 px panel at
    /// the list's x offset (21 characters max) — keep it short.
    pub fn label(self) -> &'static str {
        match self {
            CfgItem::EepromWrite => "EEPROM WRITE",
            CfgItem::CalStaircase => "CAL STAIRCASE",
            CfgItem::CalRamp => "CAL RAMP",
            CfgItem::PerfStaircase => "PERF STAIRCASE",
            CfgItem::PerfRamp => "PERF RAMP",
            CfgItem::CcSweep => "CC SWEEP 5.5-10A",
            CfgItem::NvsDump => "NVS DUMP",
            CfgItem::CalClear => "CAL CLEAR",
        }
    }
}

/// Fullscreen CFG list contents, in display order.
pub const CFG_ITEMS: [CfgItem; 8] = [
    CfgItem::EepromWrite,
    CfgItem::CalStaircase,
    CfgItem::CalRamp,
    CfgItem::PerfStaircase,
    CfgItem::PerfRamp,
    CfgItem::CcSweep,
    CfgItem::NvsDump,
    CfgItem::CalClear,
];

/// Number of CFG rows that fit on screen at once; the list scrolls when
/// [`CFG_ITEMS`] grows past this.
pub const CFG_VISIBLE_ROWS: u8 = 4;

/// What a calibration run does with the CV metrology servo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RunMode {
    /// Servo frozen: the log is the raw map (fit input).
    #[default]
    Cal = 0,
    /// Servo enabled on the staircase: the log is the closed-loop result.
    Perf = 1,
}

impl RunMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Cal),
            1 => Some(Self::Perf),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cal => "CAL",
            Self::Perf => "PERF",
        }
    }
}

/// The shape of a calibration run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RunProfile {
    /// 1 V steps from 5 V to 56 V and back, with a settle + measure window.
    #[default]
    Staircase = 0,
    /// Preamble step to 5 V, then a continuous up/down ramp.
    Ramp = 1,
    /// CC staircase: 5.5 A → 10.0 A in 0.1 A steps, output held in CC. Logs
    /// the raw CC code and the U12 current for the initial map fit.
    CcStaircase = 2,
}

impl RunProfile {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Staircase),
            1 => Some(Self::Ramp),
            2 => Some(Self::CcStaircase),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Staircase => "STAIR",
            Self::Ramp => "RAMP",
            Self::CcStaircase => "CC STAIR",
        }
    }
}

/// What the CFG entry armed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SweepAction {
    #[default]
    Run,
    /// Dump the newest NVS run as CSV over CDC-ACM.
    Dump,
    /// Erase the stored calibration fit (revert to compiled/analytic).
    CalClear,
}

/// Terminal result of the last run/dump/clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SweepOutcome {
    #[default]
    None,
    Complete,
    Aborted,
    Fault,
    NoU12,
    SaveFailed,
    Dumped,
    DumpFailed,
    NoRun,
    CalCleared,
}

impl SweepOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Complete => "DONE",
            Self::Aborted => "ABORT",
            Self::Fault => "FAULT",
            Self::NoU12 => "NO U12",
            Self::SaveFailed => "SAVE ERR",
            Self::Dumped => "DUMPED",
            Self::DumpFailed => "DUMP ERR",
            Self::NoRun => "NO RUN",
            Self::CalCleared => "CAL CLR",
        }
    }
}

/// Progress of the USB dump half of the sweep state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum DumpState {
    #[default]
    Idle = 0,
    /// Waiting for a host to open the CDC port.
    Waiting = 1,
    /// Streaming records.
    Active = 2,
    Done = 3,
    NoRun = 4,
    /// The host disconnected mid-dump, or a write failed.
    Failed = 5,
}

impl DumpState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Waiting,
            2 => Self::Active,
            3 => Self::Done,
            4 => Self::NoRun,
            5 => Self::Failed,
            _ => Self::Idle,
        }
    }

    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Waiting => "WAIT USB",
            Self::Active => "DUMPING",
            Self::Done => "DUMPED",
            Self::NoRun => "NO RUN",
            Self::Failed => "DUMP ERR",
        }
    }
}

/// Lifecycle of a CFG calibration/utility action.
///
/// `Armed` is entered by selecting the entry in the CFG list (which returns to
/// the Main screen); the encoder button confirms. `Saving` is the blocking NVS
/// write after the output has parked. `Done` is dismissed by any button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepPhase {
    Off,
    Armed,
    Running,
    Saving,
    Done,
}

/// User-visible run state, mirrored from `control::sweep::SweepController`.
///
/// The controller owns the `Instant`-based timing and the RAM record buffer;
/// only the values the UI/log needs live here, so the OLED task can render from
/// a plain `AppState` clone.
#[derive(Clone, Copy, Debug)]
pub struct SweepState {
    pub phase: SweepPhase,
    pub action: SweepAction,
    pub mode: RunMode,
    pub profile: RunProfile,
    /// 0-based staircase point (0..103); 0 on the ramp.
    pub point: u16,
    /// Staircase steps the run intended (0 on the ramp).
    pub points: u16,
    /// 0..100, for the bottom line.
    pub progress: u8,
    /// Setpoint currently commanded, for the ramp display.
    pub v_now_mv: u32,
    pub direction_up: bool,
    /// Records captured so far in this run.
    pub samples: u16,
    /// Set by the UI when the encoder button confirms an armed action; consumed
    /// by the controller/main loop on the next tick.
    pub start_request: bool,
    /// Set by the UI when the encoder button confirms `CAL CLEAR`.
    pub cal_clear_request: bool,
    pub dump_state: DumpState,
    pub outcome: SweepOutcome,
    /// NVS run sequence of the saved run (0 until saved).
    pub run_seq: u32,
}

impl Default for SweepState {
    fn default() -> Self {
        Self {
            phase: SweepPhase::Off,
            action: SweepAction::Run,
            mode: RunMode::Cal,
            profile: RunProfile::Staircase,
            point: 0,
            points: 0,
            progress: 0,
            v_now_mv: 0,
            direction_up: true,
            samples: 0,
            start_request: false,
            cal_clear_request: false,
            dump_state: DumpState::Idle,
            outcome: SweepOutcome::None,
            run_seq: 0,
        }
    }
}

/// Output-side reading from the U12 INA228 on the output-return shunt R96.
///
/// This is the *authoritative* output telemetry when it is live: it measures the
/// true load current and the output bus voltage at ~16 Hz. The MCU ADC path
/// (`vout_mv` / `iout_ma`) stays in service as the **fast** path because the
/// supply tick runs at 1 ms and cannot wait for a 50 ms conversion — the
/// output-switch sequencer, sag detection and the over-current backstop all use
/// the ADC values. See [`Telemetry::display_vout_mv`] and friends for the
/// "which one does the user see" decision, which lives in one place.
#[derive(Clone, Copy, Debug, Default)]
pub struct OutInaTelemetry {
    /// Output bus voltage at the connector side of F2.
    pub bus_mv: u32,
    /// Load current; positive is current delivered to the load.
    pub current_ma: i32,
    /// `bus_mv * current_ma`.
    pub power_mw: i32,
    /// INA228 die temperature.
    pub die_temp_c: i32,
    /// Monotonic sequence number of the last successful U12 read.
    ///
    /// The shared telemetry is republished at the PD task's cadence, so the same
    /// reading stays visible for several 1 ms supply ticks. The CV servo uses
    /// this counter to tell a genuinely new sample from the previous one: it may
    /// consume each sample at most once, which is what makes a "measure, correct,
    /// measure again" loop safe with a 50 ms converter.
    pub sample_seq: u32,
    /// True while the most recent U12 reads are succeeding.
    pub ok: bool,
    /// True while `bus_mv`/`current_ma`/`power_mw` above are still fit to *show*:
    /// [`Self::ok`], or the monitor went quiet less than
    /// [`crate::board::INA228_DISPLAY_HOLD_MS`] ago — in which case those fields
    /// hold its last good sample.
    ///
    /// This is a display distinction only. The control and safety paths
    /// (`control::supply`, `control::sequencer`, `ui::led`) key on [`Self::ok`],
    /// so a monitor that has stopped answering is never taken as live evidence.
    /// The screen's V/I/P readout uses `held` — and so does the badge that names
    /// its source — so a burst of bus errors does not blank the readout.
    pub held: bool,
}

/// Filtered analog telemetry snapshot shared with the UI and control loop.
///
/// Output-side fields (`vout_mv`, `iout_ma`, `pout_mw`) come from the MCU ADCs;
/// the input-side fields (`vin_mv`, `iin_ma`, `pin_mw`, `ina_temp_c`) are
/// refreshed from the input INA228 U9 when it is present, with the ADC's Vbus
/// reading as the fallback for `vin_mv`. `out_ina` carries the output INA228 U12.
#[derive(Clone, Copy, Debug)]
pub struct Telemetry {
    pub vin_mv: u32,
    /// Input-bus voltage from the PA7 ADC divider alone, independent of the
    /// input INA228. `vin_mv` prefers U9 when it is live; this field always
    /// carries the analog path, for the BTN3 debug display.
    pub vin_adc_mv: u32,
    pub vout_mv: u32,
    pub iout_ma: u32,
    pub pout_mw: u32,
    pub temp_conv_c: i32,
    pub temp_input_c: i32,
    /// Input current from the INA228 (positive = flowing into the converter).
    pub iin_ma: i32,
    /// Input power from the INA228.
    pub pin_mw: i32,
    /// INA228 die temperature.
    pub ina_temp_c: i32,
    /// True while the most recent input INA228 reads are succeeding.
    pub ina_ok: bool,
    /// True while `iin_ma`/`pin_mw`/`vin_mv` are still fit to *show*: [`Self::ina_ok`],
    /// or the monitor went quiet less than
    /// [`crate::board::INA228_DISPLAY_HOLD_MS`] ago (the fields then hold its last
    /// good sample). Display only — see [`OutInaTelemetry::held`].
    pub ina_held: bool,
    /// True once the input INA228 has answered at least once since boot.
    ///
    /// Distinguishes "this board has no input monitor" (an un-reworked XT90
    /// session, where `XT90` is the honest label) from "the monitor was there and
    /// has stopped answering" (a fault, which must not read `XT90`).
    pub ina_seen: bool,
    /// Output power monitor (U12) reading; see [`OutInaTelemetry`].
    pub out_ina: OutInaTelemetry,
}

impl Telemetry {
    /// Output voltage the user should see: the output INA228 while it is live (or
    /// went quiet only moments ago), else the ADC divider on `Vsense_REG_OUT`.
    pub fn display_vout_mv(&self) -> u32 {
        if self.out_ina.held {
            self.out_ina.bus_mv
        } else {
            self.vout_mv
        }
    }

    /// Output current the user should see: the output INA228 while it is live (or
    /// went quiet only moments ago), else the ISMON-derived ADC value.
    pub fn display_iout_ma(&self) -> u32 {
        if self.out_ina.held {
            self.out_ina.current_ma.unsigned_abs()
        } else {
            self.iout_ma
        }
    }

    /// Output power the user should see, matching [`Self::display_vout_mv`] and
    /// [`Self::display_iout_ma`] so the efficiency ratio stays consistent.
    pub fn display_pout_mw(&self) -> u32 {
        if self.out_ina.held {
            self.out_ina.power_mw.unsigned_abs()
        } else {
            self.pout_mw
        }
    }
}

impl AppState {
    /// True when the screen's output V/I/P values must come from the MCU ADC
    /// path: either the BTN3 debug override is active, or U12 is not fit to
    /// show (the normal fallback). The OLED's source badge uses the same
    /// predicate, so the label can never disagree with the numbers.
    pub fn screen_output_adc(&self) -> bool {
        self.ui.adc_display || !self.telemetry.out_ina.held
    }

    /// Input-bus voltage for the OLED: the PA7 ADC divider in the BTN3 debug
    /// source, otherwise the normal INA-preferred [`Telemetry::vin_mv`].
    pub fn screen_vin_mv(&self) -> u32 {
        if self.ui.adc_display {
            self.telemetry.vin_adc_mv
        } else {
            self.telemetry.vin_mv
        }
    }

    /// Output voltage for the OLED. [`Telemetry::display_vout_mv`] already
    /// covers the INA/fallback choice; the debug override forces the ADC side.
    pub fn screen_vout_mv(&self) -> u32 {
        if self.ui.adc_display {
            self.telemetry.vout_mv
        } else {
            self.telemetry.display_vout_mv()
        }
    }

    /// Output current for the OLED (see [`Self::screen_vout_mv`]).
    pub fn screen_iout_ma(&self) -> u32 {
        if self.ui.adc_display {
            self.telemetry.iout_ma
        } else {
            self.telemetry.display_iout_ma()
        }
    }

    /// Output power for the OLED (see [`Self::screen_vout_mv`]).
    pub fn screen_pout_mw(&self) -> u32 {
        if self.ui.adc_display {
            self.telemetry.pout_mw
        } else {
            self.telemetry.display_pout_mw()
        }
    }

    /// True while a voltage setpoint is being edited.
    ///
    /// The dedicated `CvSetpoint` screen and Main's VSET mode render the same
    /// field and must behave identically; this is their shared predicate.
    pub fn editing_vset(&self) -> bool {
        self.ui.screen == MenuScreen::CvSetpoint
            || (self.ui.screen == MenuScreen::Main && self.ui.vset_mode)
    }

    /// The input rail the LT8390A is actually working from.
    ///
    /// The committed PD rail when one has been negotiated, otherwise the
    /// measured input bus (an XT90/DC feed, or no source at all — in which case
    /// the caller's band test sees 0 V and stays quiet). Using the negotiated
    /// rail rather than `screen_vin_mv()` keeps the notifier steady while the
    /// source re-rates: during a renegotiation the measured bus can dip to 5 V,
    /// which would otherwise flash a warning on and off.
    pub fn rail_in_force_mv(&self) -> u32 {
        if self.pd_control.target_mv > 0 {
            self.pd_control.target_mv
        } else {
            self.screen_vin_mv()
        }
    }

    /// Is the configured output setpoint sitting in the LT8390A's 4-switch
    /// buck-boost band?
    ///
    /// Drives the OLED notifier. The test is against the *setpoint* (what the
    /// user asked for), not the live reading, so the warning is already there
    /// while the output is parked and before it is enabled. The edges are the
    /// same ones Auto-tracking uses to pick a rail, so the panel and the chooser
    /// agree; see [`crate::pd::auto_track::in_four_switch_band`].
    pub fn vset_in_four_switch_band(&self) -> bool {
        crate::pd::auto_track::in_four_switch_band(
            self.rail_in_force_mv(),
            self.supply.v_set_mv,
        )
    }

    /// Is anything on the USB-PD bus answering?
    ///
    /// Historically this meant "USB-C VBUS is present": the PD bus
    /// (`I2C2`) and its pull-ups were powered from the TPS26750's own internal
    /// LDO (`+3V3_LDO`), so an XT90/DC feed meant no PD bus at all. On this
    /// board the pull-ups have been reworked onto the always-on `+3V3`, so the
    /// bus and **both INA228s answer on an XT90 session too**; only the
    /// TPS26750 itself stays absent, because it is powered from VBUS.
    ///
    /// So: this is "the power monitors are usable", not "USB-C is attached".
    /// Use [`Self::pd_present`] / [`Self::pd_seen`] for the controller, and
    /// [`Self::pd_bus_alive`] only where the *monitors* are what matters (the
    /// sequencer's switch verification, the LED's "INA missing" code).
    pub fn pd_bus_alive(&self) -> bool {
        self.pd_present || self.telemetry.ina_ok || self.telemetry.out_ina.ok
    }
}

impl Default for Telemetry {
    fn default() -> Self {
        Self {
            vin_mv: 0,
            vin_adc_mv: 0,
            vout_mv: 0,
            iout_ma: 0,
            pout_mw: 0,
            temp_conv_c: 25,
            temp_input_c: 25,
            iin_ma: 0,
            pin_mw: 0,
            ina_temp_c: 25,
            ina_ok: false,
            ina_held: false,
            ina_seen: false,
            out_ina: OutInaTelemetry::default(),
        }
    }
}

/// CV metrology-servo phase, published for the run log and the OLED.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CvServoState {
    /// Not steering: the static map holds the output.
    #[default]
    Idle,
    /// Settling, then one or more model-based corrections.
    Acquire,
    /// Slow drift removal after acquisition.
    Track,
}

impl CvServoState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Acquire => "acq",
            Self::Track => "track",
        }
    }

    pub fn code(self) -> u16 {
        match self {
            Self::Idle => 0,
            Self::Acquire => 1,
            Self::Track => 2,
        }
    }
}

/// Phase of the CC metrology servo (the U12 current trim in CC mode).
/// Deliberately the same shape as [`CvServoState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CcServoState {
    /// Not steering: the static CC map (plus its offset) commands the limit.
    #[default]
    Idle,
    /// Settling, then one or more model-based corrections.
    Acquire,
    /// Slow drift removal after acquisition.
    Track,
}

impl CcServoState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Acquire => "acq",
            Self::Track => "track",
        }
    }

    pub fn code(self) -> u16 {
        match self {
            Self::Idle => 0,
            Self::Acquire => 1,
            Self::Track => 2,
        }
    }
}

/// Setpoints, slew state, and caps for the programmable output stage.
#[derive(Clone, Copy, Debug)]
pub struct SupplyState {
    /// The *effective* regulation mode. In normal operation the controller
    /// follows the hardware's CV↔CC crossover automatically (see
    /// `board::CC_AUTO_*`), so this changes with the load and always matches the
    /// OLED badge. It is also the mode the CC/OCP policy is evaluated in.
    pub mode: SupplyMode,
    /// User override from BTN1: force CV and arm the over-current trip instead
    /// of accepting the automatic CC crossover. With a load still above the
    /// I-LIM setpoint the controller latches [`Fault::OverCurrent`] and clears
    /// this flag, so recovery returns to the normal automatic behaviour.
    /// Ignored while a CAL/PERF sweep owns the mode.
    pub cv_force: bool,
    /// The *user's* intent: the output should be on. Only the input/UI path and
    /// the fault latches clear this. A PD rail change does **not** touch it —
    /// see [`Self::pd_park`].
    pub enabled: bool,
    /// The USB-PD path has temporarily parked the output to change the input
    /// rail (see [`crate::pd::manager::PdManager`]).
    ///
    /// Deliberately separate from [`Self::enabled`], because the PD manager runs
    /// in its own task: a renegotiation can wait up to 1.5 s for the TPS26750
    /// command register, and an `enabled = false` / `enabled = true` round trip
    /// over that window would overwrite a BTN2 press that landed in between.
    /// With this flag the user's intent is never lost: the stage is held off
    /// while `pd_park` is set and resumes as soon as it clears (and `enabled` is
    /// still true).
    pub pd_park: bool,
    pub v_set_mv: u32,
    pub i_set_ma: u32,
    pub fault: Fault,
    pub input_power_cap_mw: u32,
    pub input_current_cap_ma: u32,
    /// Detected operating loop: true while the LT8390A is current-limiting
    /// (output at/below the setpoint and the measured current at the commanded
    /// limit). This is set by [`crate::control::supply`] each tick and is the
    /// raw hardware verdict behind the automatic [`Self::mode`] tracking; the
    /// mode has the hysteresis/debounce, so this can lead it by a few ticks.
    pub cc_active: bool,
    /// rev3: where the three-pin power-up sequence currently is. Published by the
    /// sequencer in [`crate::control::sequencer`] and rendered on the OLED.
    pub stage: crate::control::sequencer::Stage,
    /// rev3: CC sense range currently commanded on the `High-Gain` pin. Latched
    /// while the output is running (a range change is a ×10 step in CC loop gain),
    /// so `i_set_ma` wanting the other range is deferred to the next disable.
    pub cc_range: crate::board::CcRange,
    /// Raw CV DAC code currently programmed (post-slew). Published for the
    /// sweep log so the CV calibration fit can pair a code with the measured
    /// output it actually produced.
    pub dac_cv_code: u16,
    /// Raw CC DAC code currently programmed, for `supply:` diagnostics.
    pub dac_cc_code: u16,
    /// Accumulated CV servo trim, in DAC codes (positive raises the output).
    pub cv_trim_lsb: i16,
    /// Current CV servo phase.
    pub cv_servo: CvServoState,
    /// Accumulated CC servo trim, in CC DAC codes (positive raises the current
    /// limit). Only nonzero while the CC servo is actively steering.
    pub cc_trim_lsb: i16,
    /// Current CC servo phase.
    pub cc_servo: CcServoState,
}

impl Default for SupplyState {
    fn default() -> Self {
        Self {
            // Boot in automatic CV: the LT8390A regulates voltage until the load
            // asks for more than the I-LIM setpoint, then the controller follows
            // it into CC and back to CV as the load changes. BTN1 switches to a
            // forced CV (over-current-armed) mode instead. `Off` is reserved for
            // the sweep/service paths that deliberately park the stage.
            mode: SupplyMode::Cv,
            cv_force: false,
            enabled: false,
            pd_park: false,
            v_set_mv: 30_000,
            i_set_ma: 5_000,
            fault: Fault::None,
            input_power_cap_mw: board::POWER_MAX_MW,
            // Input-bus backstop only (see `control::supply`): the design max
            // until a PD contract narrows it, and restored to this whenever the
            // contract goes away so an XT90 feed gets the full design current.
            input_current_cap_ma: board::IIN_MAX_MA as u32,
            cc_active: false,
            stage: crate::control::sequencer::Stage::Off,
            cc_range: crate::board::CcRange::LowGain,
            dac_cv_code: board::DAC_MAX_CODE,
            dac_cc_code: 0,
            cv_trim_lsb: 0,
            cv_servo: CvServoState::Idle,
            cc_trim_lsb: 0,
            cc_servo: CcServoState::Idle,
        }
    }
}

/// Menu/navigation state for the OLED UI.
#[derive(Clone, Copy, Debug)]
pub struct UiState {
    pub screen: MenuScreen,
    pub editing: bool,
    /// Main-screen VSET mode: set by a single encoder-button click, cleared by
    /// another click or by leaving Main with BTN3. While set, encoder rotation
    /// trims `v_set` and the status line shows `>V-SET` + the setpoint instead of
    /// the efficiency readout. The [`MenuScreen::CvSetpoint`] screen edits the
    /// same field and is the BTN3 route to it; both can never be active at once
    /// because entering either one clears the other.
    pub vset_mode: bool,
    pub pd_profile_index: u8,
    pub encoder_step_mode: StepMode,
    /// Debug display override, toggled by holding BTN3 for
    /// [`crate::board::BTN3_LONG_PRESS_MS`]: show the analog readings the MCU
    /// has instead of the INA228s — Vin from the PA7 divider, Vout from the PA0
    /// divider, Iout from ISMON, and their product. The output INA228 U12 is
    /// bypassed for Vout/Iout/Pout; the input INA228 U9 is bypassed for Vin.
    /// The header's source badge reads `ADC` while it is set.
    ///
    /// Display only — control, protection and logging keep using the same
    /// telemetry fields they always do. `Iin` has no analog input-current path,
    /// so it (and the derived efficiency) stay INA-based.
    pub adc_display: bool,
    /// Selected row in the fullscreen CFG list.
    pub cfg_index: u8,
    /// First CFG row currently visible (viewport top); keeps the highlight in
    /// view as the list scrolls.
    pub cfg_scroll: u8,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            screen: MenuScreen::Main,
            editing: false,
            vset_mode: false,
            pd_profile_index: 0,
            encoder_step_mode: StepMode::Fine,
            adc_display: false,
            cfg_index: 0,
            cfg_scroll: 0,
        }
    }
}

/// Immutable snapshot of the EEPROM flashing workflow, for display on the OLED.
///
/// Kept separate from the workflow itself so the UI task never has to touch the
/// loader state machine directly.
#[derive(Clone, Copy, Debug)]
pub struct EepromUiSnapshot {
    pub title: &'static str,
    pub message: &'static str,
    pub progress_percent: u8,
    /// Loader is actively writing/verifying. Drives the status LED's activity
    /// pulse while the flash screen is open.
    pub busy: bool,
    /// The last flash attempt failed. Drives the status LED's EEPROM error code.
    pub failed: bool,
}

impl Default for EepromUiSnapshot {
    fn default() -> Self {
        Self {
            title: "EEPROM FLASH",
            message: "",
            progress_percent: 0,
            busy: false,
            failed: false,
        }
    }
}

/// Root shared state, guarded by the `APP_STATE` mutex in [`crate::runtime`].
#[derive(Clone)]
pub struct AppState {
    pub supply: SupplyState,
    pub telemetry: Telemetry,
    pub ui: UiState,
    pub pd: PdState,
    /// TPS26750 presence, published by [`crate::pd::manager::PdManager`]'s
    /// watchdog. False until the controller first answers, and again after it is
    /// declared lost. Read by the status LED (and available to the UI).
    pub pd_present: bool,
    /// The TPS26750 has answered at least once since reset.
    ///
    /// Needed to tell the two "no controller" cases apart, which used to be
    /// indistinguishable from the bus alone: an XT90/DC session (the controller
    /// is powered from USB-C VBUS, so it is absent *by design*) versus a
    /// controller that was running and dropped off the bus (a real fault).
    /// Only the second one is worth a `PD CTRL LOST` blink code.
    pub pd_seen: bool,
    /// Parsed source capabilities from the PD controller (max 7 SPR + 7 EPR PDOs
    /// would overflow the Rx Source Capabilities register; 13 covers what fits).
    pub pd_caps: [SourceCapability; 13],
    pub pd_cap_count: u8,
    /// Manual/auto rail selection state, owned by the UI and the PD manager.
    pub pd_control: PdControl,
    // TODO(dead-code): written nowhere and read nowhere — encoder deltas are passed
    // directly from the main loop into `ui::input::InputHandler::poll` instead.
    // pub encoder_delta: i16,
    pub eeprom_ui: EepromUiSnapshot,
    /// CFG "Output V sweep" lifecycle/progress, rendered on the Main screen's
    /// bottom line while not [`SweepPhase::Off`].
    pub sweep: SweepState,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            supply: SupplyState::default(),
            telemetry: Telemetry::default(),
            ui: UiState::default(),
            pd: PdState::NoCable,
            pd_present: false,
            pd_seen: false,
            pd_caps: [SourceCapability::EMPTY; 13],
            pd_cap_count: 0,
            pd_control: PdControl::default(),
            eeprom_ui: EepromUiSnapshot::default(),
            sweep: SweepState::default(),
        }
    }
}
