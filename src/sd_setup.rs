//! SoftDevice setup shared by the firmware (`main.rs`) and the on-board
//! self-test (`selftest.rs`), so both bring the BLE stack up identically.

use crate::config;
use defmt::{info, warn};
use embassy_nrf::interrupt::{InterruptExt, Priority};
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_nrf::{interrupt, Peripherals};
use embassy_time::{Duration, Instant};
use nrf_softdevice::{SocEvent, Softdevice};

/// Initialize nRF52840 peripherals with interrupt priorities safe for the
/// SoftDevice (which reserves 0, 1, and 4) and 3.3 V REG0 output for boards
/// powered from 5 V via VDDH.
pub fn init_peripherals() -> Peripherals {
    let mut nrf_config = embassy_nrf::config::Config::default();
    nrf_config.gpiote_interrupt_priority = Priority::P2;
    nrf_config.time_interrupt_priority = Priority::P2;
    // A board that feeds 5 V into VDDH runs VDD from REG0, whose erased UICR
    // REGOUT0 means 1.8 V: too low for the OLED. Ask for 3.3 V; `init` writes
    // it once and resets. Boards in normal-voltage mode ignore the register.
    nrf_config.dcdc.reg0_voltage = Some(embassy_nrf::config::Reg0Voltage::_3V3);
    let p = embassy_nrf::init(nrf_config);
    // embassy-nrf only lowers GPIOTE and time-driver priorities; lower the
    // remaining application peripheral interrupts explicitly.
    interrupt::USBD.set_priority(Priority::P2);
    interrupt::TWISPI0.set_priority(Priority::P2);
    p
}

/// Run the SoftDevice event loop and forward USB power SoC events to the
/// software VBUS detector (the SoftDevice owns POWER once enabled).
#[embassy_executor::task]
pub async fn softdevice_task(sd: &'static Softdevice, vbus: &'static SoftwareVbusDetect) -> ! {
    sd.run_with_callback(|event| match event {
        SocEvent::PowerUsbDetected => vbus.detected(true),
        SocEvent::PowerUsbRemoved => vbus.detected(false),
        SocEvent::PowerUsbPowerReady => vbus.ready(),
        _ => {}
    })
    .await
}

/// The link count as the SoftDevice's `u8` connection and role counts.
const LINKS: u8 = {
    assert!(config::BLE_MAX_CONNECTIONS <= u8::MAX as usize);
    config::BLE_MAX_CONNECTIONS as u8
};

/// The ATT MTU each link offers in the MTU exchange.
pub(crate) const ATT_MTU: u16 = 64;

/// Bytes the vendored `nrf-softdevice` gives `sd_ble_evt_get` for one event,
/// set by its `evt-max-size-256` feature in `Cargo.toml`.
const BLE_EVT_BUFFER: usize = 256;

// Nordic's `BLE_EVT_LEN_MAX(ATT_MTU)` (S140 `ble.h`): the longest event at this
// MTU, a primary service discovery response carrying one service for every 4
// bytes of an MTU-sized ATT PDU (132 bytes at 64). A peer chooses that count,
// and the vendored event loop panics on an event longer than its buffer, so
// the build fails instead if the MTU outgrows the buffer.
const _: () = {
    use core::mem::{offset_of, size_of};
    use nrf_softdevice::raw;
    // Bindgen lays each C union out as a struct whose members all sit at
    // offset 0, so the event's offset is the sum of the enclosing structs'.
    let services = offset_of!(raw::ble_evt_t, evt)
        + offset_of!(raw::ble_gattc_evt_t, params)
        + offset_of!(raw::ble_gattc_evt_prim_srvc_disc_rsp_t, services);
    let longest = services + (ATT_MTU as usize - 1) / 4 * size_of::<raw::ble_gattc_service_t>();
    assert!(longest <= BLE_EVT_BUFFER);
};

/// SoftDevice configuration: [`config::BLE_MAX_CONNECTIONS`] central links
/// (keyboard + mouse), no advertising or peripheral role. The RAM this needs is logged by
/// `Softdevice::enable` ("softdevice RAM: N bytes") and must fit below
/// `ORIGIN(RAM)` in `memory_sd.x`.
pub fn softdevice_config() -> nrf_softdevice::Config {
    nrf_softdevice::Config {
        clock: Some(nrf_softdevice::raw::nrf_clock_lf_cfg_t {
            source: nrf_softdevice::raw::NRF_CLOCK_LF_SRC_RC as u8,
            rc_ctiv: 16,
            rc_temp_ctiv: 2,
            accuracy: nrf_softdevice::raw::NRF_CLOCK_LF_ACCURACY_500_PPM as u8,
        }),
        conn_gap: Some(nrf_softdevice::raw::ble_gap_conn_cfg_t {
            conn_count: LINKS,
            event_length: config::BLE_CONN_EVENT_LENGTH,
        }),
        conn_gatt: Some(nrf_softdevice::raw::ble_gatt_conn_cfg_t { att_mtu: ATT_MTU }),
        gap_role_count: Some(nrf_softdevice::raw::ble_gap_cfg_role_count_t {
            adv_set_count: 0,          // we don't advertise
            periph_role_count: 0,      // we don't act as peripheral
            central_role_count: LINKS, // one central role per link
            central_sec_count: LINKS,
            _bitfield_1: nrf_softdevice::raw::ble_gap_cfg_role_count_t::new_bitfield_1(0),
        }),
        ..Default::default()
    }
}

/// Scratch buffer for `sequential-storage` on the SoftDevice flash driver.
///
/// The map writes item data to flash straight from the buffer it is given,
/// including when garbage collection moves items, and `nrf_softdevice::Flash`
/// refuses a source that is not word aligned in RAM
/// (`FlashError::BufferMisaligned`). A plain `[u8; N]` has alignment 1, so
/// whether a save succeeded would depend on where the compiler placed it.
#[repr(C, align(4))]
pub struct FlashBuffer<const N: usize>(pub [u8; N]);

impl<const N: usize> FlashBuffer<N> {
    pub const fn new() -> Self {
        Self([0; N])
    }
}

/// How long [`request_hfxo`] waits for the crystal to run. The HFXO normally
/// starts in well under a millisecond; the bound only keeps a board whose
/// crystal never starts from hanging at boot.
const HFXO_START_TIMEOUT: Duration = Duration::from_millis(50);

/// Request the high-frequency crystal oscillator (HFXO) for as long as the
/// firmware runs, and wait until it is running. Returns false if the
/// SoftDevice refused the request or the crystal was not running within
/// [`HFXO_START_TIMEOUT`]; either is logged.
///
/// The USB peripheral clocks from the HFXO and does not start it, and
/// `embassy-nrf` leaves the high-frequency clock on the internal oscillator
/// (`HfclkSource::Internal` in its default `Config`). With the SoftDevice
/// enabled, the CLOCK peripheral is the SoftDevice's: it runs the crystal only
/// around radio activity unless the application asks for it with
/// `sd_clock_hfclk_request`, so without the request USB would lose its clock
/// whenever the radio is idle. The request is never released. Must run after
/// `Softdevice::enable` and before USB starts; it polls without yielding, so
/// it delays nothing else.
pub fn request_hfxo() -> bool {
    use nrf_softdevice::raw;
    let started = Instant::now();
    // SAFETY: plain SoftDevice SVC, valid once the SoftDevice is enabled.
    if unsafe { raw::sd_clock_hfclk_request() } != raw::NRF_SUCCESS {
        warn!("HFXO request refused; USB may fail while the radio is idle");
        return false;
    }
    loop {
        let elapsed = started.elapsed();
        let mut running: u32 = 0;
        // SAFETY: plain SoftDevice SVC; `running` outlives the call that writes it.
        if unsafe { raw::sd_clock_hfclk_is_running(&mut running) } == raw::NRF_SUCCESS
            && running != 0
        {
            info!("HFXO running after {} us", elapsed.as_micros());
            return true;
        }
        if elapsed > HFXO_START_TIMEOUT {
            warn!(
                "HFXO not running after {} ms; USB may fail while the radio is idle",
                HFXO_START_TIMEOUT.as_millis()
            );
            return false;
        }
    }
}

/// Turn on the SoftDevice's USB power SoC events and read the current USB
/// regulator state.
///
/// The SoftDevice owns the POWER peripheral, and it only reports
/// `PowerUsbDetected` / `PowerUsbPowerReady` / `PowerUsbRemoved` once each is
/// explicitly enabled; without this, `softdevice_task` never sees them and the
/// software VBUS detector stays frozen at its boot value, so an unplug/replug
/// is never noticed. Returns `(vbus_detected, power_ready)` for seeding the
/// detector. Must run after `Softdevice::enable`.
pub fn enable_usb_power_events() -> (bool, bool) {
    use nrf_softdevice::raw;
    // SAFETY: plain SoftDevice SVCs, valid once the SoftDevice is enabled.
    let ok = unsafe {
        raw::sd_power_usbdetected_enable(1) == raw::NRF_SUCCESS
            && raw::sd_power_usbremoved_enable(1) == raw::NRF_SUCCESS
            && raw::sd_power_usbpwrrdy_enable(1) == raw::NRF_SUCCESS
    };
    if !ok {
        warn!("failed to enable USB power events; assuming VBUS present");
        return (true, true);
    }
    let mut status: u32 = 0;
    // SAFETY: plain SoftDevice SVC; `status` outlives the call that writes it.
    if unsafe { raw::sd_power_usbregstatus_get(&mut status) } != raw::NRF_SUCCESS {
        warn!("failed to read USB power status; assuming VBUS present");
        return (true, true);
    }
    // USBREGSTATUS: bit 0 = VBUSDETECT, bit 1 = OUTPUTRDY.
    let detected = status & 0b01 != 0;
    let ready = status & 0b10 != 0;
    info!("USB power: vbus={} ready={}", detected, ready);
    (detected, ready)
}
