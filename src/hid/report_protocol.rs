//! HID Report Protocol parser.
//!
//! Classifies input report IDs using HID usage pages and application
//! collections. This is metadata for routing, not a field-layout decoder:
//! NKRO keyboards, packed fields and high-resolution axes still require a
//! descriptor-driven translator before their payloads can be forwarded.
//!
//! ## HID Report Descriptor Structure
//!
//! A Report Descriptor is a sequence of items that describe the
//! format of HID reports. Key items:
//! - Usage Page: Category of usages (keyboard, mouse, consumer, etc.)
//! - Usage: Specific function within a page
//! - Report ID: Identifies which report follows (if multiple)
//! - Report Size: Bits per field
//! - Report Count: Number of fields
//! - Input/Output/Feature: Direction of the report
//!
//! ## Limitations
//!
//! This implementation handles common cases but not the full HID spec:
//! - At most one report ID is retained for each supported kind
//! - Collection and global-state nesting are bounded to 16 levels
//! - Delimiter alternatives are unsupported and rejected

use heapless::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ReportKind {
    Keyboard,
    Mouse,
    Consumer,
}

/// Direction of a HID report, from a Report Reference descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ReportType {
    Input,
    Output,
    Feature,
    Other(u8),
}

impl From<u8> for ReportType {
    fn from(value: u8) -> Self {
        match value {
            1 => ReportType::Input,
            2 => ReportType::Output,
            3 => ReportType::Feature,
            other => ReportType::Other(other),
        }
    }
}

/// Parsed HID **Report Reference** descriptor (UUID `0x2908`).
///
/// Each HID Report characteristic (`0x2A4D`) carries one of these, identifying
/// which report ID and direction its notifications belong to. On a multi-report
/// device this is how we tell a keyboard report characteristic from a consumer
/// one — their notification payloads carry no report-ID prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ReportReference {
    pub report_id: u8,
    pub report_type: ReportType,
}

impl ReportReference {
    /// Parse the 2-byte descriptor value (`[report_id, report_type]`).
    pub fn parse(data: &[u8]) -> Option<Self> {
        let &[report_id, report_type] = data else {
            return None;
        };
        Some(Self {
            report_id,
            report_type: ReportType::from(report_type),
        })
    }

    /// `true` for input reports (the only ones we subscribe to for notifications).
    pub fn is_input(&self) -> bool {
        self.report_type == ReportType::Input
    }
}

/// Usage page codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum UsagePage {
    /// Generic Desktop (mouse, keyboard, joystick).
    GenericDesktop,
    /// Keyboard/Keypad.
    Keyboard,
    /// LEDs.
    Led,
    /// Button.
    Button,
    /// Consumer Control.
    Consumer,
    /// Unknown/unsupported.
    Unknown(u16),
}

impl From<u16> for UsagePage {
    fn from(code: u16) -> Self {
        match code {
            0x01 => UsagePage::GenericDesktop,
            0x07 => UsagePage::Keyboard,
            0x08 => UsagePage::Led,
            0x09 => UsagePage::Button,
            0x0C => UsagePage::Consumer,
            other => UsagePage::Unknown(other),
        }
    }
}

/// Generic Desktop usage codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DesktopUsage {
    Pointer,
    Mouse,
    Keyboard,
    X,
    Y,
    Wheel,
    Unknown(u16),
}

impl From<u16> for DesktopUsage {
    fn from(code: u16) -> Self {
        match code {
            0x01 => DesktopUsage::Pointer,
            0x02 => DesktopUsage::Mouse,
            0x06 => DesktopUsage::Keyboard,
            0x30 => DesktopUsage::X,
            0x31 => DesktopUsage::Y,
            0x38 => DesktopUsage::Wheel,
            other => DesktopUsage::Unknown(other),
        }
    }
}

/// Parsed HID descriptor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HidDescriptor {
    /// Does this device have a keyboard report?
    pub has_keyboard: bool,
    /// Does this device have a mouse report?
    pub has_mouse: bool,
    /// Does this device have consumer control?
    pub has_consumer: bool,
    /// Report ID for keyboard input, when present.
    pub keyboard_report_id: Option<u8>,
    /// Report ID for mouse input, when present.
    pub mouse_report_id: Option<u8>,
    /// Report ID for consumer input, when present.
    pub consumer_report_id: Option<u8>,
}

impl HidDescriptor {
    pub fn has_report_ids(&self) -> bool {
        self.keyboard_report_id.is_some()
            || self.mouse_report_id.is_some()
            || self.consumer_report_id.is_some()
    }

    /// A map that numbers no reports and whose only input is a keyboard. Its
    /// reports carry no ID prefix, and every one of them, including the LED
    /// output report, belongs to the keyboard.
    pub fn is_unnumbered_keyboard_only(&self) -> bool {
        !self.has_report_ids() && self.has_keyboard && !self.has_mouse && !self.has_consumer
    }

    /// Whether the report a GATT Report Reference names by `report_id` is the
    /// keyboard's: the map gives that ID the keyboard kind, or the map is
    /// [unnumbered and keyboard-only](Self::is_unnumbered_keyboard_only).
    pub fn is_keyboard_report(&self, report_id: u8) -> bool {
        self.report_kind_for_id(report_id) == Some(ReportKind::Keyboard)
            || self.is_unnumbered_keyboard_only()
    }

    pub fn report_kind_for_id(&self, report_id: u8) -> Option<ReportKind> {
        // A report containing fields for multiple kinds cannot be translated
        // by any one of the fixed-layout decoders. Never choose one by order.
        let mut found = None;
        for (id, kind) in [
            (self.keyboard_report_id, ReportKind::Keyboard),
            (self.mouse_report_id, ReportKind::Mouse),
            (self.consumer_report_id, ReportKind::Consumer),
        ] {
            if id == Some(report_id) {
                if found.is_some() {
                    return None;
                }
                found = Some(kind);
            }
        }
        found
    }

    /// Parse a HID Report Descriptor.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let mut desc = HidDescriptor::default();

        // Only routing metadata is retained. In particular, do not multiply
        // untrusted Report Size/Count values: no field offsets are used here.
        let mut globals = GlobalState::default();
        let mut global_stack: Vec<GlobalState, 16> = Vec::new();
        let mut collections: Vec<Application, 16> = Vec::new();
        let mut application = Application::default();
        let mut usage = None;
        let mut saw_numbered = false;
        let mut saw_unnumbered = false;
        let mut seen_ids: Vec<(u8, u8), 16> = Vec::new();

        let mut i = 0;
        while let Some(&prefix) = data.get(i) {
            // Long items have a length and tag byte before their payload. The
            // payload must never be interpreted as a sequence of short items.
            if prefix == 0xFE {
                let length = *data.get(i + 1)? as usize;
                let end = i.checked_add(3)?.checked_add(length)?;
                data.get(i..end)?;
                i = end;
                continue;
            }
            let tag = (prefix >> 4) & 0x0F;
            let item_type = (prefix >> 2) & 0x03;
            let size = match prefix & 0x03 {
                0 => 0,
                1 => 1,
                2 => 2,
                3 => 4,
                _ => 0,
            };

            // A short item's data must end within the descriptor.
            let item_data = data.get(i + 1..i + 1 + size)?;

            let value: u32 = match *item_data {
                [] => 0,
                [b0] => b0 as u32,
                [b0, b1] => u16::from_le_bytes([b0, b1]) as u32,
                [b0, b1, b2, b3] => u32::from_le_bytes([b0, b1, b2, b3]),
                _ => 0,
            };

            match item_type {
                // Main items
                0 => {
                    match tag {
                        // Input
                        0x08 => {
                            if size == 0 {
                                return None;
                            }
                            // Constant padding does not identify an input.
                            if value & 0x01 == 0 {
                                let kind = if application.present {
                                    application.kind
                                } else {
                                    field_kind(globals.usage_page, usage)
                                };
                                if let Some(kind) = kind {
                                    desc.note_present(kind);
                                    if globals.report_id == 0 {
                                        saw_unnumbered = true;
                                    } else {
                                        saw_numbered = true;
                                        record_id_kind(&mut seen_ids, globals.report_id, kind)?;
                                    }
                                }
                            }
                        }
                        // Collection
                        0x0A => {
                            if size != 1 {
                                return None;
                            }
                            collections.push(application).ok()?;
                            if value == 0x01 {
                                application = Application {
                                    present: true,
                                    kind: usage.and_then(application_kind),
                                };
                            }
                        }
                        // End Collection
                        0x0C => {
                            if size != 0 {
                                return None;
                            }
                            application = collections.pop()?;
                        }
                        _ => {}
                    }
                    // Per HID spec, Local items (Usage, Usage Min/Max, etc.) only
                    // apply to the next Main item. Reset after each Main item to
                    // prevent stale usage values from affecting subsequent items.
                    usage = None;
                }
                // Global items
                1 => {
                    match tag {
                        // Usage Page
                        0x00 => {
                            if size == 0 {
                                return None;
                            }
                            globals.usage_page = u16::try_from(value).ok()?;
                        }
                        // Report ID
                        0x08 => {
                            if size != 1 || value == 0 {
                                return None;
                            }
                            globals.report_id = value as u8;
                        }
                        // Push/Pop restore the global metadata, including ID.
                        0x0A if size == 0 => global_stack.push(globals).ok()?,
                        0x0B if size == 0 => globals = global_stack.pop()?,
                        0x0A | 0x0B => return None,
                        _ => {}
                    }
                }
                // Local items: Usage (tag 0x00).
                2 if tag == 0x00 => {
                    if size == 0 {
                        return None;
                    }
                    if usage.is_none() {
                        // A 32-bit Usage carries its own page in the upper half.
                        // Keep the first Usage for a Collection's identity.
                        let page = if size == 4 {
                            (value >> 16) as u16
                        } else {
                            globals.usage_page
                        };
                        usage = Some((page, value as u16));
                    }
                }
                // Alternative usage sets need a field-layout decoder.
                2 if tag == 0x0A => return None,
                // Reserved short item type (prefix != 0xFE long item).
                3 => return None,
                _ => {}
            }

            i += 1 + size;
        }

        if !collections.is_empty() || !global_stack.is_empty() || (saw_numbered && saw_unnumbered) {
            return None;
        }

        // Assign each pure (single-kind) report ID first so a mixed report ID
        // can never steal another kind's slot. If every numbered report was
        // mixed, populate its kinds so `has_report_ids()` stays true while
        // `report_kind_for_id(id)` returns `None`.
        for &(id, mask) in &seen_ids {
            if mask.count_ones() == 1 {
                desc.set_kind_id_if_none(mask, id);
            }
        }
        if !desc.has_report_ids() {
            if let Some(&(id, mask)) = seen_ids.first() {
                desc.set_kind_id_if_none(mask, id);
            }
        }

        if desc.has_keyboard || desc.has_mouse || desc.has_consumer {
            Some(desc)
        } else {
            #[cfg(feature = "defmt")]
            defmt::debug!("HID descriptor: no recognized usages found");
            None
        }
    }

    fn note_present(&mut self, kind: ReportKind) {
        match kind {
            ReportKind::Keyboard => self.has_keyboard = true,
            ReportKind::Mouse => self.has_mouse = true,
            ReportKind::Consumer => self.has_consumer = true,
        }
    }

    fn set_kind_id_if_none(&mut self, mask: u8, id: u8) {
        for (bit, slot) in [
            (1 << 0, &mut self.keyboard_report_id),
            (1 << 1, &mut self.mouse_report_id),
            (1 << 2, &mut self.consumer_report_id),
        ] {
            if mask & bit != 0 && slot.is_none() {
                *slot = Some(id);
            }
        }
    }
}

fn record_id_kind(seen: &mut Vec<(u8, u8), 16>, id: u8, kind: ReportKind) -> Option<()> {
    let bit = 1u8 << (kind as u8);
    if let Some((_, mask)) = seen.iter_mut().find(|(seen_id, _)| *seen_id == id) {
        *mask |= bit;
        return Some(());
    }
    seen.push((id, bit)).ok()
}

#[derive(Clone, Copy, Default)]
struct GlobalState {
    usage_page: u16,
    report_id: u8,
}

#[derive(Clone, Copy, Default)]
struct Application {
    present: bool,
    kind: Option<ReportKind>,
}

fn application_kind((page, usage): (u16, u16)) -> Option<ReportKind> {
    match (UsagePage::from(page), usage) {
        (UsagePage::GenericDesktop, usage) => match DesktopUsage::from(usage) {
            DesktopUsage::Mouse => Some(ReportKind::Mouse),
            DesktopUsage::Keyboard => Some(ReportKind::Keyboard),
            _ => None,
        },
        (UsagePage::Consumer, 0x01) => Some(ReportKind::Consumer),
        _ => None,
    }
}

fn field_kind(page: u16, usage: Option<(u16, u16)>) -> Option<ReportKind> {
    let (page, usage) = usage.unwrap_or((page, 0));
    match UsagePage::from(page) {
        UsagePage::Keyboard => Some(ReportKind::Keyboard),
        UsagePage::Consumer => Some(ReportKind::Consumer),
        UsagePage::GenericDesktop
            if matches!(
                DesktopUsage::from(usage),
                DesktopUsage::Pointer | DesktopUsage::Mouse
            ) =>
        {
            Some(ReportKind::Mouse)
        }
        _ => None,
    }
}
