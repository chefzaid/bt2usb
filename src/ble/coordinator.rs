//! Pure, I/O-free coordination logic for the multi-connection BLE manager.
//!
//! This is the **functional core** of the BLE subsystem: it owns the
//! connection-slot state machine and the decisions the coordinator makes in
//! response to UI commands and slot-worker events. Those decisions are returned
//! as data ([`Action`]s) which the async loop in `ble::coordinator_loop`
//! executes through its imperative shell (`ble::multi_conn` in firmware,
//! `sim_ble` in Renode).
//!
//! Because this module is free of SoftDevice / Embassy / USB types, it compiles
//! and runs on the host and is exercised directly by unit tests (it is in the
//! pure-core layer, see docs/architecture.md#module-layers-and-dependency-rules).
//! It is generic over the BLE address type so tests can substitute a trivial
//! stand-in for `nrf_softdevice::ble::Address`.

use heapless::{String, Vec};

/// Maximum simultaneous BLE connections ([`crate::config::BLE_MAX_CONNECTIONS`]).
pub const MAX_CONNECTIONS: usize = crate::config::BLE_MAX_CONNECTIONS;

/// Lightweight error tag surfaced to the UI (no dynamic allocation).
///
/// On the embedded target this is re-exported as `BleErrorTag`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ErrorTag {
    ScanFailed,
    ConnectFailed,
    HidNotFound,
    NotifyFailed,
    StorageFailed,
    /// A pairing's bond names an identity address the store cannot keep (not
    /// public or random static), so neither the device nor its new keys were
    /// stored; or the device's own address has a reserved type and nothing
    /// was stored.
    BondRefused,
    ManagementFailed,
    ReportMapReadFailed,
    ReportMapTooLarge,
    ReportMapInvalid,
    /// A connection the user chose had no keys for the device, and pairing
    /// with it did not encrypt the link, which stayed up.
    PairingFailed,
    /// The link would not encrypt with the keys the bridge holds for the
    /// device, so the device no longer has them: it was reset or paired
    /// again elsewhere. Retrying with the same keys cannot succeed.
    KeysRejected,
    /// The bridge holds no keys for a device it was reconnecting: a newer
    /// pairing evicted them, its pairing was not saved, or it paired without
    /// bonding. A background reconnect never pairs, so it cannot succeed.
    KeysMissing,
    /// A device that connected was new or changed, and saving it to flash
    /// failed: the bridge keeps it, with its keys, only until power-off.
    NotPersisted,
}

impl ErrorTag {
    /// The error a slot reports when securing a new link or discovering its
    /// HID service fails. A link that dropped meanwhile failed to connect, as
    /// if it had never come up, which a background reconnect retries; on a
    /// link still up the step's own error stands. A verdict on the keys
    /// stands either way: a peer often drops the link once it refuses them.
    pub fn for_failed_setup(self, link_up: bool) -> Self {
        match self {
            Self::KeysRejected | Self::KeysMissing => self,
            _ if link_up => self,
            _ => Self::ConnectFailed,
        }
    }

    /// Whether another attempt with the same keys cannot succeed, so a slot
    /// that fails with this error stops reconnecting to the device.
    pub fn needs_new_pairing(self) -> bool {
        matches!(self, Self::KeysRejected | Self::KeysMissing)
    }

    /// Every tag, for tests that check each one.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 14] = [
        Self::ScanFailed,
        Self::ConnectFailed,
        Self::HidNotFound,
        Self::NotifyFailed,
        Self::StorageFailed,
        Self::BondRefused,
        Self::ManagementFailed,
        Self::ReportMapReadFailed,
        Self::ReportMapTooLarge,
        Self::ReportMapInvalid,
        Self::PairingFailed,
        Self::KeysRejected,
        Self::KeysMissing,
        Self::NotPersisted,
    ];
}

/// Minimal device identity the coordinator needs.
///
/// Generic over the address type `A` so host tests don't depend on the
/// embedded `Address` type. On the embedded target `DiscoveredDevice` is a type
/// alias for `DeviceInfo<Address>`.
///
/// `Debug`/`PartialEq` are derived with the usual bounds, so they only require
/// `A: Debug`/`A: PartialEq` where actually used (e.g. host tests); the embedded
/// `Address` never needs them.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DeviceInfo<A> {
    pub address: A,
    pub name: String<32>,
    pub rssi: i8,
}

/// Lifecycle state of one connection slot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Empty,
    /// Reserved for an explicit user connection (may pair).
    Connecting,
    /// Reserved for a background reconnect (never pairs).
    Retrying,
    /// Established HID link.
    Connected,
}

/// One connection slot.
#[derive(Clone)]
struct Slot<A> {
    address: Option<A>,
    name: String<32>,
    state: SlotState,
    /// The number of the attempt the slot's worker serves; 0 for a free slot.
    attempt: u32,
}

impl<A> Slot<A> {
    const fn empty() -> Self {
        Self {
            address: None,
            name: String::new(),
            state: SlotState::Empty,
            attempt: 0,
        }
    }

    fn is_occupied(&self) -> bool {
        self.state != SlotState::Empty
    }
}

/// The connection-slot state machine.
///
/// Each reservation gets an attempt number, which the slot's worker carries
/// on every event it reports for it. An event whose number is not the slot's
/// current one comes from an attempt the coordinator has since replaced or
/// ended, and the reducers ignore it: the coordinator handles UI commands
/// before queued worker events, so a selection can replace a background
/// reconnect whose Connected, Error or link-loss report is already queued.
pub struct ConnManager<A> {
    slots: [Slot<A>; MAX_CONNECTIONS],
    /// The number given to the latest reservation.
    last_attempt: u32,
}

impl<A: Clone + PartialEq> Default for ConnManager<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Clone + PartialEq> ConnManager<A> {
    pub const fn new() -> Self {
        Self {
            slots: [const { Slot::empty() }; MAX_CONNECTIONS],
            last_attempt: 0,
        }
    }

    /// A new attempt number. Numbers wrap but skip 0, which no event
    /// carries, so an event can never match a free slot.
    fn next_attempt(&mut self) -> u32 {
        self.last_attempt = self.last_attempt.wrapping_add(1).max(1);
        self.last_attempt
    }

    /// First slot that is neither connected nor connecting.
    pub fn find_empty_slot(&self) -> Option<usize> {
        self.slots.iter().position(|s| !s.is_occupied())
    }

    /// Number of slots with an established (connected) link.
    pub fn active_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.state == SlotState::Connected)
            .count()
    }

    /// Number of slots that are connected or mid-connect.
    pub fn occupied_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_occupied()).count()
    }

    /// Is the given slot index connected or mid-connect?
    pub fn is_slot_occupied(&self, slot: usize) -> bool {
        self.slots.get(slot).is_some_and(Slot::is_occupied)
    }

    /// Identity currently reserved by a slot, including background retries.
    pub fn slot_address(&self, slot: usize) -> Option<&A> {
        self.slots.get(slot).and_then(|s| s.address.as_ref())
    }

    /// The number of the attempt a slot serves; 0, which no event carries,
    /// for a free or out-of-range slot.
    pub fn slot_attempt(&self, slot: usize) -> u32 {
        self.slots.get(slot).map_or(0, |s| s.attempt)
    }

    /// Whether an event numbered `attempt` comes from the attempt `slot`
    /// currently serves, rather than from one since replaced or ended.
    fn is_current(&self, slot: usize, attempt: u32) -> bool {
        self.slots
            .get(slot)
            .is_some_and(|s| s.is_occupied() && s.attempt == attempt)
    }

    /// Mark a slot as connecting (reserved) for the given device, on a
    /// connection the user asked for. Returns the attempt's number.
    pub fn reserve_slot(&mut self, slot: usize, device: &DeviceInfo<A>) -> u32 {
        let attempt = self.next_attempt();
        self.set_slot(slot, device, attempt, SlotState::Connecting);
        attempt
    }

    /// Mark a slot as reserved for a background reconnect to the given device
    /// at power-up. Returns the attempt's number.
    pub fn reserve_retry(&mut self, slot: usize, device: &DeviceInfo<A>) -> u32 {
        let attempt = self.next_attempt();
        self.set_slot(slot, device, attempt, SlotState::Retrying);
        attempt
    }

    /// Mark a slot as fully connected for the given device, keeping the
    /// number of the attempt that connected it; a slot connected without a
    /// reservation gets a new one. Returns the number.
    pub fn connect_slot(&mut self, slot: usize, device: &DeviceInfo<A>) -> u32 {
        let attempt = match self.slot_attempt(slot) {
            0 => self.next_attempt(),
            attempt => attempt,
        };
        self.set_slot(slot, device, attempt, SlotState::Connected);
        attempt
    }

    fn set_slot(&mut self, slot: usize, device: &DeviceInfo<A>, attempt: u32, state: SlotState) {
        if let Some(entry) = self.slots.get_mut(slot) {
            *entry = Slot {
                address: Some(device.address.clone()),
                name: device.name.clone(),
                state,
                attempt,
            };
        }
    }

    /// Clear a slot.
    pub fn disconnect_slot(&mut self, slot: usize) {
        if let Some(entry) = self.slots.get_mut(slot) {
            *entry = Slot::empty();
        }
    }

    /// Whether a slot is reconnecting a saved device in the background, at
    /// power-up or after its link dropped, and has no link up yet.
    pub fn is_reconnecting(&self) -> bool {
        self.slots.iter().any(|s| s.state == SlotState::Retrying)
    }

    /// Names of all connected (not merely connecting) devices, in slot order.
    pub fn get_connected_names(&self) -> LinkNames {
        let mut names = Vec::new();
        for slot in &self.slots {
            if slot.state == SlotState::Connected {
                let _ = names.push(slot.name.clone());
            }
        }
        names
    }
}

/// The UI event that reports the links now up: `Connected` with each
/// connected device's name, or, when none is, `Reconnecting` while a slot
/// reconnects a saved device in the background and `Disconnected` otherwise.
pub fn link_state<A: Clone + PartialEq>(manager: &ConnManager<A>) -> UiEvent {
    if manager.active_count() > 0 {
        UiEvent::Connected(manager.get_connected_names())
    } else if manager.is_reconnecting() {
        UiEvent::Reconnecting
    } else {
        UiEvent::Disconnected
    }
}

/// The names of the devices whose links are up, in slot order.
pub type LinkNames = Vec<String<32>, MAX_CONNECTIONS>;

/// UI-facing events the coordinator wants emitted.
#[derive(Clone, PartialEq, Debug)]
pub enum UiEvent {
    Connected(LinkNames),
    /// No link is up, and a slot is reconnecting a saved device.
    Reconnecting,
    Disconnected,
    Error(ErrorTag),
}

/// Side effects the imperative shell must perform, as data.
#[derive(Clone, PartialEq, Debug)]
pub enum Action<A> {
    /// Tell a slot worker to disconnect.
    DisconnectSlot(usize),
    /// Tell a slot worker to connect to a device, numbering its events with
    /// `attempt`.
    ConnectSlot {
        slot: usize,
        device: DeviceInfo<A>,
        attempt: u32,
    },
    /// Persist a newly connected device (+ its bond) to flash.
    PersistDevice(DeviceInfo<A>),
    /// Drop the keys of any pairing made with the device at this address that
    /// the store has not saved: its attempt ended with no link up, so nothing
    /// will save them. Saved keys stay.
    DiscardUnsavedBond(A),
    /// Emit a UI event.
    Emit(UiEvent),
}

// ─── Reducers ──────────────────────────────────────────────────────────────
//
// Each takes the current manager state (sometimes mutating it the same way the
// live system would) and returns the actions the shell should execute.

/// Decide what must happen before a new scan starts: if every slot is busy we
/// free them all so the user can pick a fresh device.
pub fn plan_start_scan<A: Clone + PartialEq>(
    manager: &ConnManager<A>,
) -> Vec<Action<A>, MAX_CONNECTIONS> {
    if manager.occupied_count() >= MAX_CONNECTIONS {
        plan_disconnect(manager)
    } else {
        Vec::new()
    }
}

/// Decide how to handle a connect request for `devices[index]`, reserving a
/// slot on success.
///
/// `same_peer` says whether two addresses belong to one peripheral: equal, or
/// both resolved by one bonded peer's identity key, which takes the
/// SoftDevice on the firmware. A slot already holding the selected peer is
/// used instead of a second one.
pub fn plan_connect<A: Clone + PartialEq>(
    manager: &mut ConnManager<A>,
    devices: &[DeviceInfo<A>],
    index: usize,
    same_peer: impl Fn(&A, &A) -> bool,
) -> Vec<Action<A>, 1> {
    let mut actions = Vec::new();

    let Some(device) = devices.get(index) else {
        let _ = actions.push(Action::Emit(UiEvent::Error(ErrorTag::ConnectFailed)));
        return actions;
    };

    let held = manager.slots.iter().enumerate().find(|(_, slot)| {
        slot.is_occupied()
            && slot
                .address
                .as_ref()
                .is_some_and(|address| same_peer(address, &device.address))
    });
    if let Some((slot, held)) = held {
        match held.state {
            SlotState::Connected => {
                // Selecting an established peer must finish the UI's Connecting
                // state even though no new worker operation (or flash write) is
                // necessary.
                let _ = actions.push(Action::Emit(UiEvent::Connected(
                    manager.get_connected_names(),
                )));
            }
            SlotState::Retrying => {
                // A background reconnect reports nothing until it succeeds, which
                // it never does for a peer that rejects the keys it holds, so
                // waiting for it would leave the UI on Connecting for good. The
                // selection becomes a connection the user asked for, which may
                // pair and reports its failure. The worker keeps a link or an
                // attempt already under way for the device, and goes back to the
                // background reconnect if the connection fails while it still
                // holds the device's keys.
                let attempt = manager.reserve_slot(slot, device);
                let _ = actions.push(Action::ConnectSlot {
                    slot,
                    device: device.clone(),
                    attempt,
                });
            }
            // A connection the user asked for still owns its slot and will
            // publish its own success or error; never report it as established
            // prematurely.
            SlotState::Connecting | SlotState::Empty => {}
        }
        return actions;
    }

    let Some(slot) = manager.find_empty_slot() else {
        let _ = actions.push(Action::Emit(UiEvent::Error(ErrorTag::ConnectFailed)));
        return actions;
    };

    let attempt = manager.reserve_slot(slot, device);
    let _ = actions.push(Action::ConnectSlot {
        slot,
        device: device.clone(),
        attempt,
    });
    actions
}

/// Disconnect every occupied slot (user pressed "disconnect").
pub fn plan_disconnect<A: Clone + PartialEq>(
    manager: &ConnManager<A>,
) -> Vec<Action<A>, MAX_CONNECTIONS> {
    let mut actions = Vec::new();
    for slot in 0..MAX_CONNECTIONS {
        if manager.is_slot_occupied(slot) {
            let _ = actions.push(Action::DisconnectSlot(slot));
        }
    }
    actions
}

// The reducers for slot-worker events live in a child module, which can read
// the slots' private state as this module does.
#[path = "coordinator_events.rs"]
mod events;
pub use events::*;

#[cfg(test)]
#[path = "coordinator_tests.rs"]
mod tests;
