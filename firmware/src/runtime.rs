//! Shared resources between Embassy tasks.
//!
//! Lock-ordering contract (load-bearing, do not change):
//! `APP_STATE` is always taken **before** an I2C bus mutex when both are needed
//! (e.g. the UI task's snapshot-then-render, and the PD task's park handshake).
//! The two I2C buses are independent and must **never** be held at the same
//! time — PD traffic and UI traffic never share a peripheral, so nesting them
//! would only invite a deadlock against the UI task.
//!
//! The PD task additionally never *holds* `APP_STATE` across a bus transaction:
//! it clones the state, does the I2C work on the clone, then publishes the
//! PD-owned subset (see `pd::task`). A TPS26750 contract change can wait up to
//! 1.5 s in its command register, and holding the mutex across that would stall
//! the 1 ms control loop and freeze the display — the exact symptom the split
//! exists to remove.

use embassy_stm32::i2c::{I2c, Master};
use embassy_stm32::mode::Async;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use static_cell::StaticCell;

use crate::state::AppState;

pub type AppStateMutex = Mutex<CriticalSectionRawMutex, AppState>;
pub type I2cBusMutex = Mutex<CriticalSectionRawMutex, I2c<'static, Async, Master>>;

/// Global application state, initialised once in `main`.
pub static APP_STATE: StaticCell<AppStateMutex> = StaticCell::new();
/// rev3 UI bus, hardware I2C4 (`SCL=PC6`, `SDA=PB7`) — SSD1306 OLED and, when
/// JP4/JP5 are bridged (pads 2–3), the CAT24C512 TPS26750 config EEPROM.
pub static I2C_UI_BUS: StaticCell<I2cBusMutex> = StaticCell::new();
/// rev3 PD bus, hardware I2C2 (`SCL=PC4`, `SDA=PA8`) — TPS26750 USB-PD
/// controller and both INA228 power monitors (U9 input, U12 output).
///
/// Owned by `pd::task`. Its pull-ups were reworked from the TPS26750's
/// `+3V3_LDO` onto the always-on `+3V3`, so the bus (and both monitors) is live
/// on an XT90 session too; only the controller needs USB-C VBUS.
pub static I2C_PD_BUS: StaticCell<I2cBusMutex> = StaticCell::new();
