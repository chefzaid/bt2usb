//! Power management — tracks activity and drives the device power state.
//!
//! This board is **bus-powered** through the monitor's USB hub, not battery
//! powered, so the aggressive low-power modes are intentionally *not* used:
//! - We keep requesting a short BLE connection interval (7.5–15 ms, see
//!   `config::BLE_CONN_INTERVAL_MIN`/`MAX`) for low HID latency rather than
//!   relaxing it to save a few mA that wall power makes irrelevant.
//! - We never enter System-OFF: it would drop USB enumeration and the BLE links,
//!   which must stay up for the monitor hub. The Embassy executor already idles
//!   the CPU (WFE / System-ON-Idle) automatically between events.
//!
//! What this module *does* do is keep the power state — and thus the OLED
//! auto-off — accurate to real activity, **including live HID traffic**, not
//! just button presses and connect/disconnect events (see [`note_hid_activity`]).
//! The state-transition policy is the pure, host-tested [`crate::power_logic`].

use crate::config;
use crate::power_logic::{self, next_power_state};
use core::sync::atomic::{AtomicBool, Ordering};
use defmt::info;
use embassy_time::Instant;

pub use crate::power_logic::PowerState;

/// Inactivity timeout before the power state drops to `Idle`. `LowPower`
/// follows after more than twice this with no BLE link, or at once when the USB
/// bus is suspended (see [`crate::power_logic::next_power_state`]).
const IDLE_TIMEOUT_SECS: u64 = 60;

/// Set whenever a HID report flows from a BLE device to the USB host, so the
/// power manager counts real typing/mousing as activity (and keeps the OLED on)
/// even though those reports never pass through the UI loop. Drained once per
/// [`PowerManager::tick`].
static HID_ACTIVITY: AtomicBool = AtomicBool::new(false);

/// Record HID traffic as activity. Called from the BLE→USB report path
/// ([`crate::usb::hid_device::hid_writer_task`]); cheap and lock-free so it's
/// safe on the hot path.
pub fn note_hid_activity() {
    HID_ACTIVITY.store(true, Ordering::Relaxed);
}

/// Power manager tracks activity and manages sleep modes.
pub struct PowerManager {
    state: PowerState,
    last_activity: Instant,
    ble_connected: bool,
    usb_suspended: bool,
}

impl Default for PowerManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerManager {
    /// Create a new power manager.
    pub fn new() -> Self {
        Self {
            state: PowerState::Active,
            last_activity: Instant::now(),
            ble_connected: false,
            usb_suspended: false,
        }
    }

    /// Record activity (keypress, mouse move, button press).
    pub fn activity(&mut self) {
        self.last_activity = Instant::now();
        // Activity never overrides a USB suspend; only the resume event does.
        self.update_state_with_elapsed(0);
    }

    /// Update BLE connection state.
    pub fn set_ble_connected(&mut self, connected: bool) {
        self.ble_connected = connected;
        if connected {
            self.activity();
        } else {
            self.update_state_with_elapsed(self.last_activity.elapsed().as_secs());
        }
    }

    /// Update USB suspend state from USB bus events.
    pub fn set_usb_suspended(&mut self, suspended: bool) {
        if self.usb_suspended == suspended {
            return;
        }

        self.usb_suspended = suspended;
        info!("Power: usb_suspended={}", suspended);

        if suspended {
            let elapsed = self.last_activity.elapsed().as_secs();
            self.update_state_with_elapsed(elapsed);
        } else {
            self.activity();
        }
    }

    /// Whether the USB bus is suspended.
    pub fn usb_suspended(&self) -> bool {
        self.usb_suspended
    }

    /// Whether at least one BLE link is up.
    pub fn ble_connected(&self) -> bool {
        self.ble_connected
    }

    /// Check if display should be on.
    ///
    /// USB suspend always blanks the panel to honor suspend current limits;
    /// otherwise screen blanking is governed solely by `SCREEN_AUTO_OFF_*`
    /// so disabling auto-off (or setting a longer timeout than `LowPower`)
    /// is never overridden by idle power state transitions.
    pub fn display_on(&self) -> bool {
        let base_display_on = !self.usb_suspended;
        let idle_secs = self.last_activity.elapsed().as_secs();
        power_logic::screen_should_be_on(
            base_display_on,
            config::SCREEN_AUTO_OFF_ENABLED,
            idle_secs,
            config::SCREEN_AUTO_OFF_TIMEOUT_SECS,
        )
    }

    /// Periodic tick - call every ~1 second.
    pub fn tick(&mut self) {
        // Fold in any HID traffic since the last tick so live typing/mousing
        // counts as activity (keeps the screen on, holds the Active state).
        if HID_ACTIVITY.swap(false, Ordering::Relaxed) {
            self.activity();
        } else {
            let elapsed = self.last_activity.elapsed().as_secs();
            self.update_state_with_elapsed(elapsed);
        }
    }

    fn update_state_with_elapsed(&mut self, elapsed_secs: u64) {
        let new_state = next_power_state(
            elapsed_secs,
            self.usb_suspended,
            self.ble_connected,
            IDLE_TIMEOUT_SECS,
        );

        if new_state != self.state {
            info!("Power: {:?} -> {:?}", self.state, new_state);
            self.state = new_state;
        }
    }
}
