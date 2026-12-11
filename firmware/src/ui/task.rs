//! Embassy task driving the OLED at [`crate::board::UI_REFRESH_MS`] intervals.
//!
//! # The panel is initialised exactly once
//!
//! The SSD1306 init sequence starts with display-off (`0xAE`) and ends with
//! display-on (`0xAF`) after clearing the controller's GDDRAM, so *running it
//! again on a live panel is a visible off/on flash*. The old task ran it on a
//! schedule after the first success ("power-on wake-up" rounds), and again on
//! every single failed frame. Combined with the PD path's long blocking
//! renegotiation — which starved this task — that is what made the display look
//! like it was being re-initialised every time the PD contract changed.
//!
//! So the policy here is:
//!
//! * wait until the panel **ACKs** (a one-command NOP probe; harmless, and it
//!   cannot disturb a panel that is already configured),
//! * then send the init sequence **once**,
//! * then only ever *repaint*.
//!
//! The single exception is a panel that has genuinely stopped taking frames:
//! `RESYNC_AFTER_FAILED_FRAMES` consecutive failed flushes (~240 ms at the
//! refresh period) earn one re-init. A single truncated flush — the panel
//! NACKing a chunk while its rail dips during a rail change, a bus hiccup — is
//! repaired by repainting, not by blanking the panel.
//!
//! # Locking
//!
//! The `APP_STATE` lock is dropped before `I2C_UI_BUS` is taken
//! (snapshot-then-render), which keeps the critical section short and follows
//! the crate-wide lock order documented in [`crate::runtime`].

use crate::ulog;

use embassy_time::{Duration, Instant, Timer};

use crate::board;
use crate::drivers::ssd1306_ui::Ssd1306Ui;
use crate::runtime::{AppStateMutex, I2cBusMutex};
use crate::state::MenuScreen;

/// Spacing between ACK probes inside one bring-up attempt.
///
/// A panel that is still inside its power-on reset does not answer; the probe is
/// one byte and never disturbs a working panel, so a handful of them covers the
/// window without touching the init sequence.
const PROBE_INTERVAL_MS: u64 = 10;
/// Probes per bring-up attempt (~80 ms) before backing off.
const PROBE_TRIES: u8 = 8;
/// First delay between bring-up attempts while the panel does not answer.
const RETRY_FIRST_MS: u64 = 500;
/// Ceiling for that backoff, so an absent panel costs one probe burst every 5 s
/// instead of dominating the UI bus.
const RETRY_MAX_MS: u64 = 5_000;

/// Consecutive failed frames before the panel is re-initialised.
///
/// One failure is a glitch and is repaired by a full repaint; three in a row at
/// [`crate::board::UI_REFRESH_MS`] is a panel that is not listening any more.
const RESYNC_AFTER_FAILED_FRAMES: u8 = 3;

/// Render loop: clones the shared state, then renders the active screen.
///
/// Draw errors are not swallowed: a frame that did not make it out means the
/// panel or the bus is unhappy, so the loop repaints the whole screen on the next
/// pass (and escalates to one re-init if that keeps failing) instead of leaving
/// a partially written frame on the panel.
#[embassy_executor::task]
pub async fn ui_task(app_state: &'static AppStateMutex, i2c_bus: &'static I2cBusMutex) {
    let mut ui = Ssd1306Ui::new();
    let period = Duration::from_millis(board::UI_REFRESH_MS);

    // One-shot bring-up. A missing or slow panel must not panic the power-supply
    // firmware, so a failure here just leaves the task in its retry loop.
    let mut display_ready = bring_up(&mut ui, i2c_bus).await;
    if display_ready {
        ulog::info!("Display init OK (one-shot)");
    } else {
        ulog::error!("SSD1306 not answering; running headless, will retry");
    }

    let mut next = Instant::now();
    let mut retry_ms = RETRY_FIRST_MS;
    let mut next_retry = Instant::now() + Duration::from_millis(retry_ms);
    // Resync the panel on the very first paint (covers soft-reset cursor garbage
    // when the panel wasn't power-cycled) and again on every screen change, so
    // no stale pixels from the previous layout survive into the next one.
    let mut last_screen: Option<MenuScreen> = None;
    // Consecutive failed frames (see `RESYNC_AFTER_FAILED_FRAMES`).
    let mut failed_frames: u8 = 0;
    // Rate limit for the "frame overran the refresh period" diagnostic below.
    let mut next_frame_warn = Instant::now();

    loop {
        Timer::at(next).await;
        next += period;

        if !display_ready {
            // Backoff while the panel does not answer. Each attempt probes first
            // and only then (once) runs the init sequence; a failed attempt never
            // sent init commands to a panel that was not there.
            if Instant::now() >= next_retry {
                display_ready = bring_up(&mut ui, i2c_bus).await;
                if display_ready {
                    ulog::info!("Display init OK");
                    retry_ms = RETRY_FIRST_MS;
                    last_screen = None;
                } else {
                    retry_ms = (retry_ms * 2).min(RETRY_MAX_MS);
                }
                next_retry = Instant::now() + Duration::from_millis(retry_ms);
                // Don't try to catch up on the refresh cadence after a long
                // bring-up attempt.
                next = Instant::now() + period;
            }
            continue;
        }

        let app = app_state.lock().await.clone();
        if last_screen != Some(app.ui.screen) {
            ui.invalidate();
            last_screen = Some(app.ui.screen);
        }
        let mut i2c = i2c_bus.lock().await;

        let frame_started = Instant::now();
        let result = match app.ui.screen {
            MenuScreen::EepromFlash => {
                ui.draw_eeprom_screen(
                    &mut i2c,
                    &app,
                    app.eeprom_ui.title,
                    app.eeprom_ui.message,
                    app.eeprom_ui.progress_percent,
                )
                .await
            }
            MenuScreen::PdContract => ui.draw_pd_contract_screen(&mut i2c, &app).await,
            MenuScreen::Settings => ui.draw_cfg_screen(&mut i2c, &app).await,
            _ => ui.draw_power_screen(&mut i2c, &app).await,
        };
        drop(i2c);

        // If a frame cannot be rendered inside the refresh period, say so (rate
        // limited) and break the time down: `draw` is MCU time spent composing
        // the 128x64 model, `flush` is the I2C transfer to the panel. That
        // separates "the screen is too expensive to draw" from "the bus is
        // slow", which need very different fixes.
        let frame_us = Instant::now().duration_since(frame_started).as_micros() as u32;
        if frame_us / 1000 > board::UI_REFRESH_MS as u32 && Instant::now() >= next_frame_warn {
            next_frame_warn = Instant::now() + Duration::from_secs(5);
            let flush_us = ui.last_flush_us();
            ulog::warn!(
                "Display frame {} ms (draw {} ms + flush {} ms) with a {} ms refresh period - running at the frame rate, not the period",
                frame_us / 1000,
                (frame_us.saturating_sub(flush_us)) / 1000,
                flush_us / 1000,
                board::UI_REFRESH_MS
            );
        }

        match result {
            Ok(()) => failed_frames = 0,
            Err(()) => {
                failed_frames = failed_frames.saturating_add(1);
                // The flush aborted part-way, so whole pages are stale in the
                // model as well as on the panel: repaint from scratch next tick.
                ui.invalidate();
                last_screen = None;
                if failed_frames >= RESYNC_AFTER_FAILED_FRAMES {
                    failed_frames = 0;
                    ulog::warn!(
                        "Display stopped taking frames ({} in a row); re-initialising the panel once",
                        RESYNC_AFTER_FAILED_FRAMES
                    );
                    display_ready = false;
                    retry_ms = RETRY_FIRST_MS;
                    next_retry = Instant::now() + Duration::from_millis(retry_ms);
                }
            }
        }

        // If the frame overran the period, start the next one immediately rather
        // than adding a whole period on top of it. The cadence then degrades to
        // the frame rate (which is the fastest this panel can go) instead of
        // `frame + period`, which is what made a 85 ms frame look like a 145 ms
        // refresh. Resyncing `next` to now keeps the bookkeeping honest without
        // accumulating a backlog.
        if Instant::now() > next {
            next = Instant::now();
        }
    }
}

/// Bring the panel up **once**: probe until it ACKs, then run the init sequence.
///
/// Returns true when the panel is initialised. A false return means it never
/// acknowledged (not fitted, not seated, or held in reset), and no init commands
/// were sent — so the next attempt still starts from a clean panel.
async fn bring_up(ui: &mut Ssd1306Ui, i2c_bus: &'static I2cBusMutex) -> bool {
    for attempt in 0..PROBE_TRIES {
        let acked = {
            let mut i2c = i2c_bus.lock().await;
            ui.probe(&mut i2c).await
        };
        if acked {
            // The panel answers, so its power-on reset is over: send the
            // sequence exactly once, and never again on a working panel.
            let mut i2c = i2c_bus.lock().await;
            return ui.init(&mut i2c).await.is_ok();
        }
        if attempt + 1 < PROBE_TRIES {
            Timer::after(Duration::from_millis(PROBE_INTERVAL_MS)).await;
        }
    }
    false
}
