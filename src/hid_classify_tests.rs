//! Host tests: report classification without a Report Map, by conventional
//! report ID (1, 2, 3) or by payload length (`classify_report`), and with a
//! report-ID prefix on the GATT value (`classify_notification`).

use super::hid::report_protocol::{HidDescriptor, ReportKind};
use super::hid::*;

#[test]
fn classify_report_by_id_keyboard() {
    let data = [0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
    let report = classify_report(1, &data);
    assert!(report.is_some());
    assert!(report.unwrap().is_keyboard());
}

#[test]
fn classify_report_by_id_mouse() {
    let data = [0x01, 0x10, 0x20, 0x00];
    let report = classify_report(2, &data);
    assert!(report.is_some());
    assert!(report.unwrap().is_mouse());
}

#[test]
fn classify_report_by_id_consumer() {
    let data = [0xE9, 0x00]; // Volume Up
    let report = classify_report(3, &data);
    assert!(report.is_some());
    assert!(report.unwrap().is_consumer());
}

#[test]
fn classify_report_by_length_keyboard() {
    let data = [0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
    let report = classify_report(0, &data); // Unknown ID
    assert!(report.is_some());
    assert!(report.unwrap().is_keyboard());
}

#[test]
fn classify_report_rejects_keyboard_with_nonzero_reserved_byte() {
    // 8-byte report-protocol payloads can otherwise look like boot keyboards.
    let data = [0x02, 0x01, 0x05, 0xFB, 0x01, 0x00, 0x00, 0x00];
    let report = classify_report(0, &data);
    assert!(report.is_none());
}

#[test]
fn classify_report_by_length_mouse_3_bytes() {
    let data = [0x01, 0x10, 0x20];
    let report = classify_report(0, &data);
    assert!(report.is_some());
    assert!(report.unwrap().is_mouse());
}

#[test]
fn classify_report_by_length_mouse_4_bytes() {
    let data = [0x01, 0x10, 0x20, 0x05];
    let report = classify_report(0, &data);
    assert!(report.is_some());
    assert!(report.unwrap().is_mouse());
}

#[test]
fn classify_report_by_length_consumer() {
    let data = [0xE9, 0x00]; // Valid consumer usage
    let report = classify_report(0, &data);
    assert!(report.is_some());
    assert!(report.unwrap().is_consumer());
}

#[test]
fn classify_report_2_byte_zero_is_consumer_release() {
    // 2 bytes [0x00, 0x00] = consumer release event (usage 0)
    let data = [0x00, 0x00];
    let report = classify_report(0, &data);
    assert!(report.is_some());
    assert!(report.unwrap().is_consumer());
}

#[test]
fn classify_report_invalid_2_byte_not_consumer() {
    // 2 bytes but usage code too high (>=0x1000)
    let data = [0x00, 0x10]; // 0x1000
    let report = classify_report(0, &data);
    assert!(report.is_none());
}

#[test]
fn classify_report_unknown_length() {
    let data = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07]; // 7 bytes - no known report
    let report = classify_report(0, &data);
    assert!(report.is_none());
}

#[test]
fn classify_report_empty_data() {
    let report = classify_report(0, &[]);
    assert!(report.is_none());
}

#[test]
fn classify_report_single_byte() {
    let report = classify_report(0, &[0x01]);
    assert!(report.is_none());
}

#[test]
fn classify_notification_with_report_id_prefix_keyboard() {
    let data = [1, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
    let report = classify_notification(&data);
    assert!(matches!(report, Some(HidReport::Keyboard(_))));
}

#[test]
fn classify_notification_with_report_id_prefix_mouse() {
    let data = [2, 0x01, 0x10, 0x20, 0x00];
    let report = classify_notification(&data);
    assert!(matches!(report, Some(HidReport::Mouse(_))));
}

#[test]
fn classify_notification_with_report_id_prefix_consumer_release() {
    let data = [3, 0x00, 0x00];
    let report = classify_notification(&data);
    assert!(matches!(report, Some(HidReport::Consumer(_))));
}

#[test]
fn classify_notification_prefers_direct_parse() {
    let data = [0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
    let report = classify_notification(&data);
    assert!(matches!(report, Some(HidReport::Keyboard(_))));
}

/// A keyboard Usage Page and one Input: a descriptor `parse` accepts.
const VALID_DESCRIPTOR: [u8; 4] = [0x05, 0x07, 0x81, 0x02];

fn parse_descriptor_with(suffix: &[u8]) -> Option<HidDescriptor> {
    let mut bytes = std::vec::Vec::from(VALID_DESCRIPTOR);
    bytes.extend_from_slice(suffix);
    HidDescriptor::parse(&bytes)
}

#[test]
fn short_item_data_past_the_end_is_rejected() {
    assert!(HidDescriptor::parse(&VALID_DESCRIPTOR).is_some());
    for truncated in [
        &[0x05][..],                   // Usage Page missing its data byte
        &[0x06, 0x01][..],             // two-byte Usage Page with one byte
        &[0x0B, 0x01, 0x00, 0x07][..], // 32-bit Usage with three bytes
    ] {
        assert!(parse_descriptor_with(truncated).is_none(), "{truncated:?}");
    }
}

#[test]
fn items_with_the_wrong_data_size_are_rejected() {
    for suffix in [
        &[0x80][..],                   // Input without data
        &[0xA0, 0xC0][..],             // Collection without data
        &[0xA2, 0x01, 0x00, 0xC0][..], // Collection with two data bytes
        &[0xA1, 0x00, 0xC1, 0x00][..], // End Collection with data
        &[0xA5, 0x00, 0xB4][..],       // global Push with data
        &[0xA4, 0xB5, 0x00][..],       // global Pop with data
        &[0x04][..],                   // Usage Page without data
        &[0x08][..],                   // Local Usage without data
        &[0xFC][..],                   // reserved short item type 3
    ] {
        assert!(parse_descriptor_with(suffix).is_none(), "{suffix:?}");
    }
}

#[test]
fn mixed_numbered_and_mixed_kind_ids_do_not_misroute() {
    // Report ID 1 = Keyboard; Report ID 2 = Keyboard + Consumer (mixed).
    let mixed_second = [
        0x05, 0x07, 0x85, 0x01, 0x81, 0x02, // ID 1: Keyboard
        0x85, 0x02, 0x81, 0x02, // ID 2: Keyboard
        0x05, 0x0C, 0x81, 0x02, // ID 2: Consumer
    ];
    let desc = HidDescriptor::parse(&mixed_second).unwrap();
    assert_eq!(desc.report_kind_for_id(1), Some(ReportKind::Keyboard));
    assert_eq!(desc.report_kind_for_id(2), None);
    // Mixing unnumbered and numbered inputs in one descriptor is rejected.
    let unnumbered_then_numbered = [
        0x05, 0x07, 0x81, 0x02, // unnumbered Keyboard
        0x05, 0x0C, 0x85, 0x02, 0x81, 0x02, // numbered Consumer
    ];
    assert!(HidDescriptor::parse(&unnumbered_then_numbered).is_none());
}
