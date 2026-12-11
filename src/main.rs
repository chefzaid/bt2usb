//! # bt2usb - Bluetooth-to-USB HID Bridge
//!
//! Firmware for the **nRF52840** that acts as a BLE Central, connecting to
//! Bluetooth HID peripherals (keyboards, mice) and re-transmitting their
//! reports over USB through a PC monitor hub so the PC sees a standard wired HID device.
//!
//! ## Architecture
//!
//! ```text
//! +-------------------+   BLE HID reports   +---------------------+   USB HID reports   +----------------+
//! | BT Keyboard/Mouse | ------------------> | nRF52840 (firmware) | ------------------> | PC Monitor Hub |
//! +-------------------+                     +---------------------+                     +----------------+
//!                                                                                              |
//!                                                                                              | USB upstream
//!                                                                                              v
//!                                                                                        +-----------+
//!                                                                                        |    PC     |
//!                                                                                        +-----------+
//!                                                   ^
//!                                                   |
//!                                         SSD1306 OLED + 3 buttons
//! ```
//!
//! ## Async tasks (Embassy)
//!
//! | Task                     | Responsibility                                        |
//! |--------------------------|-------------------------------------------------------|
//! | `sd_setup::softdevice_task` | Runs the SoftDevice event loop; forwards USB VBUS  |
//! | `ble_task`               | BLE coordinator: scan, slot orchestration, flash save |
//! | `ble_slot_task` (×2)     | Per-slot connect/secure + HID notification loop       |
//! | `usb_device_task`        | USB enumeration and endpoint servicing                |
//! | `hid_writer_task`        | Dispatches aggregate state to independent USB workers |
//! | `ui::display::task`      | OLED rendering, initialization and fault recovery     |
//! | `ui::buttons::task` (×3) | Per-button debounced GPIO watcher (UP, DOWN, SELECT)  |
//! | `ui::status_led::task`   | Status LED pattern driver (P0.13, active low)         |
//!
//! The UI state machine runs in `main`, reacting to button and BLE events and
//! publishing the latest view to the display task without waiting for I2C.

#![no_std]
#![no_main]

mod ble;
mod config;
mod diagnostics;
mod hid;
mod power;
mod power_logic;
mod sd_setup;
mod stack;
mod stack_logic;
mod storage;
mod ui;
mod usb;

use defmt::{info, unwrap, warn};
use defmt_rtt as _; // global logger
use panic_probe as _; // panic handler → defmt

use embassy_executor::Spawner;
use embassy_nrf::{bind_interrupts, peripherals, twim};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, TrySendError};

use crate::ble::coordinator::MAX_CONNECTIONS;
use crate::ble::multi_conn::{self, SlotCommand, SlotEvent};
use crate::ble::slot_worker;
use crate::ble::{BleCommand, BleEvent};
use crate::hid::delivery::HidEvent;
use crate::power::PowerManager;
use crate::ui::controller::UiController;
use crate::ui::ButtonEvent;
use crate::usb::hid_device;
use embassy_time::{Duration, Instant, Ticker};

/// BLE HID reports → USB HID writer.
static HID_REPORT_CHANNEL: Channel<CriticalSectionRawMutex, HidEvent, 16> = Channel::new();

/// UI → BLE commands (scan, connect, disconnect).
static BLE_CMD_CHANNEL: Channel<CriticalSectionRawMutex, BleCommand, 4> = Channel::new();

/// BLE → UI events (device found, connected, error).
static BLE_EVENT_CHANNEL: Channel<CriticalSectionRawMutex, BleEvent, 8> = Channel::new();

/// Coordinator -> BLE slot command channels, one per link, indexed by slot.
static BLE_SLOT_CMD_CHANNELS: [Channel<CriticalSectionRawMutex, SlotCommand, 2>; MAX_CONNECTIONS] =
    [const { Channel::new() }; MAX_CONNECTIONS];

/// BLE slot workers -> coordinator event channel.
static BLE_SLOT_EVENT_CHANNEL: Channel<CriticalSectionRawMutex, SlotEvent, 8> = Channel::new();

bind_interrupts!(struct TwimIrqs {
    TWISPI0 => twim::InterruptHandler<peripherals::TWISPI0>;
});

#[embassy_executor::task]
async fn ble_task(sd: &'static nrf_softdevice::Softdevice) -> ! {
    multi_conn::ble_task(
        sd,
        &BLE_CMD_CHANNEL.receiver(),
        &BLE_EVENT_CHANNEL.sender(),
        &BLE_SLOT_CMD_CHANNELS.each_ref().map(Channel::sender),
        &BLE_SLOT_EVENT_CHANNEL.receiver(),
    )
    .await
}

/// One connection worker per link; `main` spawns one for each slot, with that
/// slot's command channel.
#[embassy_executor::task(pool_size = MAX_CONNECTIONS)]
async fn ble_slot_task(
    slot: usize,
    commands: &'static Channel<CriticalSectionRawMutex, SlotCommand, 2>,
    sd: &'static nrf_softdevice::Softdevice,
) -> ! {
    slot_worker::connection_slot_task(
        slot,
        sd,
        &commands.receiver(),
        &BLE_SLOT_EVENT_CHANNEL.sender(),
        &HID_REPORT_CHANNEL.sender(),
    )
    .await
}

#[embassy_executor::task]
async fn usb_device_task(device: embassy_usb::UsbDevice<'static, hid_device::UsbDriver>) -> ! {
    hid_device::run_usb_device(device).await
}

#[embassy_executor::task]
async fn hid_writer_task(
    keyboard: embassy_usb::class::hid::HidWriter<'static, hid_device::UsbDriver, 8>,
    mouse: embassy_usb::class::hid::HidWriter<'static, hid_device::UsbDriver, 8>,
    consumer: embassy_usb::class::hid::HidWriter<'static, hid_device::UsbDriver, 8>,
) -> ! {
    hid_device::hid_writer_task(keyboard, mouse, consumer, &HID_REPORT_CHANNEL.receiver()).await
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    info!(
        "bt2usb firmware starting: version {=str}, commit {=str}, {=str} build, DEFMT_LOG={=str}",
        diagnostics::FIRMWARE_VERSION,
        diagnostics::SOURCE_COMMIT,
        diagnostics::BUILD_PROFILE,
        diagnostics::LOG_FILTER
    );
    // Before anything deepens the stack: from here an overflow faults and is
    // reported instead of overwriting the statics below the stack.
    stack::enable_guard_logged();
    stack::log_previous_overflow();
    // Read and clear the reset causes while the POWER peripheral is still
    // ours: once enabled, the SoftDevice restricts it.
    let resets = embassy_nrf::pac::POWER.resetreas();
    let reasons = diagnostics::ResetReasons::from_register(resets.read().0);
    resets.write_value(embassy_nrf::pac::power::regs::Resetreas(reasons.bits()));
    info!("reset reason: {}", reasons);

    let p = sd_setup::init_peripherals();

    let sd = nrf_softdevice::Softdevice::enable(&sd_setup::softdevice_config());
    // USB clocks from the crystal, which the SoftDevice otherwise runs only
    // around radio events.
    sd_setup::request_hfxo();

    let (vbus_detected, usb_power_ready) = sd_setup::enable_usb_power_events();
    let usb = hid_device::init(p.USBD, vbus_detected, usb_power_ready);
    // Spawn the SoftDevice task with the VBUS detector so it can forward USB
    // power SoC events to the USB stack.
    spawner.spawn(unwrap!(sd_setup::softdevice_task(sd, usb.vbus)));
    info!("SoftDevice started");
    spawner.spawn(unwrap!(usb_device_task(usb.device)));
    spawner.spawn(unwrap!(hid_writer_task(
        usb.keyboard_writer,
        usb.mouse_writer,
        usb.consumer_writer,
    )));
    info!("USB HID device started");

    for (slot, commands) in BLE_SLOT_CMD_CHANNELS.iter().enumerate() {
        spawner.spawn(unwrap!(ble_slot_task(slot, commands, sd)));
    }
    spawner.spawn(unwrap!(ble_task(sd)));
    info!("BLE task started");

    let twi = ui::display::new_twim(p.TWISPI0, TwimIrqs, p.P0_26, p.P0_27);
    spawner.spawn(unwrap!(ui::display::task(twi)));
    spawner.spawn(unwrap!(ui::buttons::task(p.P0_11.into(), ButtonEvent::Up)));
    spawner.spawn(unwrap!(ui::buttons::task(
        p.P0_12.into(),
        ButtonEvent::Down
    )));
    spawner.spawn(unwrap!(ui::buttons::task(
        p.P0_24.into(),
        ButtonEvent::Select
    )));
    spawner.spawn(unwrap!(ui::status_led::task(p.P0_13.into())));
    info!("UI and isolated OLED tasks started");

    let mut ui = UiController::<nrf_softdevice::ble::Address>::new();
    ui.state.reset_reasons = reasons;
    let mut power = PowerManager::new();
    let mut stack_reported = 0;
    let mut counter_report = diagnostics::CounterReport::new();
    let mut housekeeping = Ticker::every(Duration::from_secs(1));
    let mut last_display_on = power.display_on();
    ui::display::publish(&ui.state, last_display_on);

    loop {
        // Prioritize bus power and maintenance; display work is in another
        // task and cannot prevent this loop from draining BLE events.
        let action = embassy_futures::select::select4(
            hid_device::suspend_signal().wait(),
            housekeeping.next(),
            ui::buttons::receive(),
            BLE_EVENT_CHANNEL.receive(),
        )
        .await;
        let publish_display = match action {
            embassy_futures::select::Either4::First(suspended) => {
                power.set_usb_suspended(suspended);
                true
            }
            embassy_futures::select::Either4::Second(_) => {
                power.tick();
                let (used, total) = stack::high_water();
                if used > stack_reported {
                    stack_reported = used;
                    info!("stack high-water: {} of {} bytes", used, total);
                }
                let counts = diagnostics::COUNTERS.snapshot();
                if let Some(counts) = counter_report.poll(Instant::now().as_millis(), counts) {
                    info!("diagnostics: {}", counts);
                }
                let prev_dots = ui.state.scan_dots;
                let timed_out = ui.tick(Instant::now().as_millis(), power.display_on());
                if timed_out {
                    warn!("management request got no reply; result unknown");
                }
                timed_out || ui.state.scan_dots != prev_dots
            }
            embassy_futures::select::Either4::Third(button) => {
                let was_off = !power.display_on();
                power.activity();
                // First press only wakes the screen. USB suspend still wins.
                if !was_off {
                    if let Some(command) = ui.button(button, Instant::now().as_millis()) {
                        // Never deadlock UI and BLE by awaiting a full command
                        // channel while BLE is awaiting a full event channel.
                        if let Err(TrySendError::Full(command)) = BLE_CMD_CHANNEL.try_send(command)
                        {
                            ui.command_not_sent(&command);
                        }
                    }
                }
                true
            }
            embassy_futures::select::Either4::Fourth(event) => {
                if let Some(connected) = event.link_up() {
                    power.set_ble_connected(connected);
                }
                ui.event(event);
                true
            }
        };
        let display_on = power.display_on();
        if publish_display || display_on != last_display_on {
            last_display_on = display_on;
            ui::display::publish(&ui.state, display_on);
        }
        ui::status_led::publish(ui::status_led_logic::pattern(
            power.usb_suspended(),
            power.ble_connected(),
        ));
    }
}
