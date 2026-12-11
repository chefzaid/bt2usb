//! The bridge's one BLE security handler: bond storage for the SoftDevice,
//! and the answer to a peripheral's connection parameter request.
//!
//! [`Bonder`] keeps the bonds loaded from flash and those made since boot,
//! finds a bonded peer's keys when a link is encrypted again, notes a link
//! whose peer refused them, and replaces only the bonding peer's own record
//! on a new pairing. The pure
//! [`bond_table`](crate::ble::bond_table)
//! keeps a new pairing apart from the saved devices' keys until the store
//! saves it, so the keys in RAM follow the store's records. Its
//! `conn_param_update_request` bounds a peripheral's request through the pure
//! [`conn_params`] policy (docs/adr/0016-bounded-peer-connection-parameters.md).
//! Every connection slot shares the one instance returned by [`bonder`].

use core::cell::RefCell;

use crate::ble::bond_table::{BondTable, Inserted, LinkFlags, BOND_SLOTS};
use crate::ble::conn_params::{self, ConnParamLimits, ConnParams};
use crate::config::{self, BLE_MAX_CONNECTIONS, MAX_PAIRED_DEVICES};
use crate::storage::{irk_present, is_identity_address, BondInfo};
use defmt::{info, warn};
use embassy_sync::blocking_mutex::raw::ThreadModeRawMutex;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use heapless::Vec;
use nrf_softdevice::ble::security::{IoCapabilities, SecurityHandler};
use nrf_softdevice::ble::{
    Address, Connection, EncryptionInfo, IdentityKey, MasterId, SecurityMode,
};
use nrf_softdevice::raw;

/// What the bridge grants when a peripheral asks to change the connection
/// parameters: the configured interval range (or, for a peripheral that asks
/// only for slower intervals, its fastest one up to 30 ms), a bounded latency,
/// and a supervision timeout no longer than the one each link is opened with.
const PEER_CONN_PARAM_LIMITS: ConnParamLimits = ConnParamLimits {
    min_interval: config::BLE_CONN_INTERVAL_MIN,
    max_interval: config::BLE_CONN_INTERVAL_MAX,
    slow_request_max_interval: config::BLE_PEER_MAX_CONN_INTERVAL,
    max_latency: config::BLE_MAX_PERIPHERAL_LATENCY,
    min_supervision_timeout: config::BLE_MIN_SUP_TIMEOUT,
    max_supervision_timeout: config::BLE_SUP_TIMEOUT,
};

/// Whether `key` belongs to the device at `address`, as
/// `IdentityKey::is_match` decides, except that an all-zero IRK, which the
/// vendored crate stores for a peer that distributed no identity key, resolves
/// no private address ([`irk_present`]). Every match of a bond against an
/// address goes through it.
pub(crate) fn key_matches(key: &IdentityKey, address: Address) -> bool {
    (irk_present(&key.as_raw().id_info.irk) || key.addr == address) && key.is_match(address)
}

/// Whether a security mode encrypts the link. Signed modes authenticate
/// individual writes but do not encrypt the link, so they cannot protect
/// incoming HID notifications.
pub(crate) fn encrypts(mode: SecurityMode) -> bool {
    matches!(
        mode,
        SecurityMode::JustWorks | SecurityMode::Mitm | SecurityMode::LescMitm
    )
}

/// One flag per connection, by peer address.
type Flags = BlockingMutex<ThreadModeRawMutex, RefCell<LinkFlags<Address, BLE_MAX_CONNECTIONS>>>;

pub(crate) struct Bonder {
    /// The saved devices' keys and those of pairings not saved yet.
    peers: BlockingMutex<ThreadModeRawMutex, RefCell<BondTable<BondInfo, BOND_SLOTS>>>,
    /// Links whose pairing named an identity the store refuses, until
    /// [`Self::take_refused`] reports them.
    refused: Flags,
    /// Links that stayed unencrypted after the stored keys were sent, until
    /// [`Self::take_keys_rejected`] reports them.
    keys_rejected: Flags,
}

impl Bonder {
    const fn new() -> Self {
        Self {
            peers: BlockingMutex::new(RefCell::new(BondTable::new())),
            refused: BlockingMutex::new(RefCell::new(LinkFlags::new())),
            keys_rejected: BlockingMutex::new(RefCell::new(LinkFlags::new())),
        }
    }

    /// Whether two addresses belong to one peer: they are equal, or one
    /// bond's identity key matches both, whatever private addresses the peer
    /// used ([`key_matches`]).
    pub(crate) fn same_peer(&self, a: Address, b: Address) -> bool {
        a == b
            || self.peers.lock(|peers| {
                peers
                    .borrow()
                    .iter()
                    .any(|bond| key_matches(&bond.peer_id, a) && key_matches(&bond.peer_id, b))
            })
    }

    /// Whether the pairing on the link to `address` was refused, forgetting
    /// the refusal.
    pub(crate) fn take_refused(&self, address: Address) -> bool {
        self.refused.lock(|flags| flags.borrow_mut().take(address))
    }

    /// Whether the peer at `address` refused the stored keys since the last
    /// call: the link's security was updated without encryption.
    pub(crate) fn take_keys_rejected(&self, address: Address) -> bool {
        self.keys_rejected
            .lock(|flags| flags.borrow_mut().take(address))
    }

    /// Hold exactly the store's bonds, all saved.
    pub(crate) fn load_bonds(&self, bonds: &Vec<BondInfo, MAX_PAIRED_DEVICES>) {
        let saved = self.peers.lock(|peers| {
            let mut peers = peers.borrow_mut();
            peers.load(bonds.iter().copied(), |held, bond| {
                held.peer_id.addr == bond.peer_id.addr
            });
            peers.saved_len()
        });
        info!("Loaded {} BLE bonds into security handler", saved);
    }

    pub(crate) fn bond_for_address(&self, address: Address) -> Option<BondInfo> {
        self.peers.lock(|peers| {
            peers
                .borrow()
                .iter()
                .find(|p| key_matches(&p.peer_id, address))
                .copied()
        })
    }

    pub(crate) fn forget(&self, address: Address) {
        self.peers.lock(|peers| {
            peers
                .borrow_mut()
                .forget(|bond| key_matches(&bond.peer_id, address));
        });
    }

    /// Drop exactly `bond`, leaving any other entry in the table untouched.
    pub(crate) fn forget_bond(&self, bond: &BondInfo) {
        self.peers.lock(|peers| {
            peers.borrow_mut().forget(|kept| kept == bond);
        });
    }

    /// Drop the keys of the device the store evicted, by its identity address.
    pub(crate) fn forget_identity(&self, identity: Address) {
        self.peers.lock(|peers| {
            peers
                .borrow_mut()
                .forget(|bond| bond.peer_id.addr == identity);
        });
    }

    /// The store saved `bond`: a later failed connection no longer discards it.
    pub(crate) fn mark_saved(&self, bond: &BondInfo) {
        self.peers.lock(|peers| {
            peers.borrow_mut().mark_saved(bond);
        });
    }

    /// Drop the keys and any pending refusal flag of a pairing with `address`
    /// that the store never saved, because its attempt ended first. Saved keys
    /// stay.
    pub(crate) fn discard_unsaved(&self, address: Address) {
        self.peers.lock(|peers| {
            peers
                .borrow_mut()
                .discard_unsaved(|bond| key_matches(&bond.peer_id, address));
        });
        self.refused.lock(|flags| {
            flags.borrow_mut().take(address);
        });
    }

    pub(crate) fn clear(&self) {
        self.peers.lock(|peers| peers.borrow_mut().clear());
        self.refused.lock(|flags| flags.borrow_mut().clear());
        self.keys_rejected.lock(|flags| flags.borrow_mut().clear());
    }
}

impl SecurityHandler for Bonder {
    fn io_capabilities(&self) -> IoCapabilities {
        IoCapabilities::None
    }

    fn can_bond(&self, _conn: &Connection) -> bool {
        true
    }

    fn on_bonded(
        &self,
        conn: &Connection,
        master_id: MasterId,
        key: EncryptionInfo,
        peer_id: IdentityKey,
    ) {
        let link = conn.peer_address();
        // Pairing starts only on a link opened for it, so this does not
        // happen; if it ever did, a background link must not replace a bond.
        if !conn.may_pair() {
            warn!("Bond refused: this link was not opened for pairing");
            return;
        }
        self.refused.lock(|flags| {
            flags.borrow_mut().take(link);
        });
        // The peer chose its identity address. The store refuses one that is
        // not public or random static (a reload would refuse the whole store),
        // so keep no such bond: it would only displace a valid one here.
        // `CoordinatorIo::persist` reports the refusal when the link is saved.
        if !is_identity_address(peer_id.addr) {
            warn!("Bond refused: identity address is not public or random static");
            self.refused.lock(|flags| flags.borrow_mut().set(link));
            return;
        }
        let bond = BondInfo {
            master_id,
            key,
            peer_id,
        };
        // MasterId is not a peer identity (LE Secure Connections can use the
        // same all-zero EDIV/RAND for multiple peers). Re-pairing replaces only
        // this peer's keys and must not overwrite another keyboard's bond. A
        // new peer is held unsaved, beside every saved device's keys, until
        // the store saves it.
        let inserted = self.peers.lock(|peers| {
            peers.borrow_mut().insert(bond, |held| {
                held.peer_id.addr == peer_id.addr || key_matches(&held.peer_id, link)
            })
        });
        if inserted == Inserted::AddedAfterDroppingUnsaved {
            warn!("Bond table full - dropped the oldest unsaved pairing");
        }
    }

    fn get_key(&self, conn: &Connection, master_id: MasterId) -> Option<EncryptionInfo> {
        self.peers.lock(|peers| {
            peers.borrow().iter().find_map(|p| {
                (p.master_id == master_id && key_matches(&p.peer_id, conn.peer_address()))
                    .then_some(p.key)
            })
        })
    }

    fn get_peripheral_key(&self, conn: &Connection) -> Option<(MasterId, EncryptionInfo)> {
        self.peers.lock(|peers| {
            peers.borrow().iter().find_map(|p| {
                key_matches(&p.peer_id, conn.peer_address()).then_some((p.master_id, p.key))
            })
        })
    }

    fn on_security_update(&self, conn: &Connection, mode: SecurityMode) {
        info!("BLE security mode updated: {}", mode);
        // `sd_ble_gap_encrypt` reports its result only through this update,
        // so one that leaves the link unencrypted is the peer refusing the
        // keys sent: it has none for this bridge any more.
        if !encrypts(mode) {
            warn!("peer refused the stored keys");
            self.keys_rejected
                .lock(|flags| flags.borrow_mut().set(conn.peer_address()));
        }
    }

    fn conn_param_update_request(
        &self,
        _conn: &Connection,
        requested: raw::ble_gap_conn_params_t,
    ) -> raw::ble_gap_conn_params_t {
        let asked = ConnParams {
            min_interval: requested.min_conn_interval,
            max_interval: requested.max_conn_interval,
            latency: requested.slave_latency,
            supervision_timeout: requested.conn_sup_timeout,
        };
        let granted = conn_params::bound_request(asked, &PEER_CONN_PARAM_LIMITS);
        if granted == asked {
            info!("peer connection parameters granted: {}", granted);
        } else if conn_params::interval_within_request(asked, granted) {
            info!(
                "peer asked for connection parameters {}; granting {}",
                asked, granted
            );
        } else {
            // Some peripherals disconnect when the interval is outside the
            // range they asked for; the compatibility baseline needs to see it.
            warn!(
                "peer asked for connection parameters {}; granting {}, outside its interval range",
                asked, granted
            );
        }
        raw::ble_gap_conn_params_t {
            min_conn_interval: granted.min_interval,
            max_conn_interval: granted.max_interval,
            slave_latency: granted.latency,
            conn_sup_timeout: granted.supervision_timeout,
        }
    }
}

/// The single BLE bonder/security handler, shared by every connection slot.
///
/// Every caller runs on the thread-mode Embassy executor (the SoftDevice event
/// task, the coordinator task, and the slot workers), which
/// [`ThreadModeRawMutex`] enforces without `unsafe`.
pub(crate) fn bonder() -> &'static Bonder {
    static BONDER: Bonder = Bonder::new();
    &BONDER
}
