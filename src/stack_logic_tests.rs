//! Host tests for the pure stack guard placement, MPU register encoding,
//! overflow detection, and crash-record codec (`src/stack_logic.rs`).

use super::*;

const RECORD: OverflowRecord = OverflowRecord {
    stack_pointer: 0x2000_DFC8,
    guard_base: 0x2000_D000,
    guard_top: 0x2000_E000,
    pc: None,
};

#[test]
fn an_overflow_record_survives_encoding() {
    assert_eq!(OverflowRecord::decode(RECORD.encode()), Some(RECORD));
    let with_pc = OverflowRecord {
        pc: Some(0x0003_1238),
        ..RECORD
    };
    assert_eq!(OverflowRecord::decode(with_pc.encode()), Some(with_pc));
    // A PC of 0 is still a PC.
    let pc_zero = OverflowRecord {
        pc: Some(0),
        ..RECORD
    };
    assert_eq!(OverflowRecord::decode(pc_zero.encode()), Some(pc_zero));
}

#[test]
fn an_overflow_record_has_a_fixed_layout() {
    let words = RECORD.encode();
    assert_eq!(
        words[..5],
        [0x5354_4B4E, 0x2000_DFC8, 0x2000_D000, 0x2000_E000, 0]
    );
    assert_eq!(words[5], check_word(&words));
    assert_eq!(
        OverflowRecord {
            pc: Some(7),
            ..RECORD
        }
        .encode()[0],
        0x5354_4B50
    );
    assert_eq!(
        std::format!("{RECORD}"),
        "stack overflow: stack pointer 0x2000dfc8, guard 0x2000d000..0x2000e000, PC not stacked"
    );
    let with_pc = OverflowRecord {
        pc: Some(0x0003_1238),
        ..RECORD
    };
    assert_eq!(
        std::format!("{with_pc}"),
        "stack overflow: stack pointer 0x2000dfc8, guard 0x2000d000..0x2000e000, PC 0x00031238"
    );
}

#[test]
fn anything_but_an_intact_record_decodes_to_none() {
    assert_eq!(OverflowRecord::decode([0; OVERFLOW_RECORD_WORDS]), None);
    assert_eq!(
        OverflowRecord::decode([u32::MAX; OVERFLOW_RECORD_WORDS]),
        None
    );
    let with_pc = OverflowRecord {
        pc: Some(0x0003_1238),
        ..RECORD
    }
    .encode();
    for words in [RECORD.encode(), with_pc] {
        for index in 0..OVERFLOW_RECORD_WORDS {
            for bit in [0, 13, 31] {
                let mut changed = words;
                changed[index] ^= 1 << bit;
                assert_eq!(
                    OverflowRecord::decode(changed),
                    None,
                    "word {index} bit {bit}"
                );
            }
        }
    }
    // Two swapped words are caught too, which a plain XOR would miss.
    let mut swapped = RECORD.encode();
    swapped.swap(1, 2);
    assert_eq!(OverflowRecord::decode(swapped), None);
}

#[test]
fn a_record_without_a_pc_must_store_zero_for_it() {
    let mut words = RECORD.encode();
    words[4] = 0x1234;
    words[5] = check_word(&words);
    assert_eq!(OverflowRecord::decode(words), None);
}

#[test]
fn a_record_with_an_empty_guard_is_refused() {
    let empty = OverflowRecord {
        guard_top: RECORD.guard_base,
        ..RECORD
    };
    assert_eq!(OverflowRecord::decode(empty.encode()), None);
}

#[test]
fn the_guard_starts_at_the_first_aligned_address_above_the_statics() {
    let guard = StackGuard::place(0x2000_6E24, 4096).unwrap();
    assert_eq!(guard.base(), 0x2000_7000);
    assert_eq!(guard.top(), 0x2000_8000);
    assert_eq!(guard.size(), 4096);
    // An end already on the boundary keeps it.
    assert_eq!(
        StackGuard::place(0x2000_7000, 4096).unwrap().base(),
        0x2000_7000
    );
}

#[test]
fn only_power_of_two_sizes_of_at_least_32_bytes_are_regions() {
    for size in [0, 1, 16, 31, 48, 3000, 4097] {
        assert_eq!(StackGuard::place(0x2000_0000, size), None, "{size}");
    }
    for size in [32, 64, 1024, 4096] {
        assert!(StackGuard::place(0x2000_0000, size).is_some(), "{size}");
    }
}

#[test]
fn a_region_past_the_address_space_is_refused() {
    assert_eq!(StackGuard::place(0xFFFF_F001, 4096), None);
    assert_eq!(StackGuard::place(0xFFFF_F000, 4096), None);
    assert!(StackGuard::place(0xFFFF_E000, 4096).is_some());
}

#[test]
fn the_guard_holds_its_own_bytes_only() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    assert!(guard.contains(0x2000_7000));
    assert!(guard.contains(0x2000_7FFF));
    assert!(!guard.contains(0x2000_8000));
    assert!(!guard.contains(0x2000_6FFF));
}

#[test]
fn the_guard_is_below_only_addresses_above_its_top() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    assert!(guard.below(0x2003_FFF0));
    assert!(guard.below(0x2000_8004));
    assert!(!guard.below(0x2000_8000));
    assert!(!guard.below(0x2000_7FE0));
    assert!(!guard.below(0x2000_6F00));
}

/// `CFSR` of a refused data access with `MMFAR` valid.
const REFUSED_ACCESS: u32 = CFSR_DACCVIOL | CFSR_MMARVALID;

#[test]
fn a_frame_at_or_under_the_guard_top_is_an_overflow() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    assert!(
        guard.is_overflow(0x2000_7FE0, CFSR_MSTKERR, 0),
        "a frame pushed into the guard"
    );
    assert!(
        guard.is_overflow(0x2000_8000, 0, 0),
        "an emulator that left the stack pointer at the top"
    );
    assert!(
        guard.is_overflow(0x2000_6F00, 0, 0),
        "a frame that stepped over the guard"
    );
}

#[test]
fn a_refused_access_in_the_guard_is_an_overflow_wherever_the_frame_is() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    // A 44-byte push from 0x2000_8028 faults at 0x2000_7FFC while its
    // fault's frame fits at 0x2000_8008.
    assert!(guard.is_overflow(0x2000_8008, REFUSED_ACCESS, 0x2000_7FFC));
    assert!(guard.is_overflow(0x2000_8008, REFUSED_ACCESS, 0x2000_7000));
    assert!(
        !guard.is_overflow(0x2000_8008, REFUSED_ACCESS, 0x2000_8000),
        "refused above the guard"
    );
    assert!(
        !guard.is_overflow(0x2000_8008, CFSR_DACCVIOL, 0x2000_7FFC),
        "MMFAR not valid"
    );
    assert!(
        !guard.is_overflow(0x2000_8008, CFSR_MMARVALID, 0x2000_7FFC),
        "not a data access"
    );
}

#[test]
fn other_faults_above_the_guard_are_not_overflows() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    // panic-probe's `udf` (CFSR.UNDEFINSTR) with stack to spare.
    assert!(!guard.is_overflow(0x2003_F000, 1 << 16, 0));
    assert!(!guard.is_overflow(0x2000_8008, 0, 0x2000_7FFC));
}

#[test]
fn a_frame_whose_push_faulted_holds_no_pc() {
    assert!(frame_stacked(0));
    assert!(frame_stacked(REFUSED_ACCESS));
    assert!(frame_stacked(1 << 16));
    assert!(!frame_stacked(CFSR_MSTKERR));
    assert!(!frame_stacked(CFSR_STKERR));
    assert!(!frame_stacked(CFSR_MSTKERR | REFUSED_ACCESS));
}

#[test]
fn the_type_register_gives_the_region_count() {
    // The nRF52840's MPU_TYPE: eight regions, unified.
    assert_eq!(mpu_regions(0x0000_0800), 8);
    assert_eq!(mpu_regions(0), 0);
    assert_eq!(mpu_regions(0xFFFF_00FF), 0);
    assert_eq!(mpu_regions(0x00FF_FF00), 0xFF);
}

#[test]
fn only_the_enable_bit_turns_a_region_on() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    assert!(region_enabled(guard.rasr()));
    assert!(region_enabled(1));
    assert!(!region_enabled(0));
    assert!(!region_enabled(guard.rasr() & !1));
}

#[test]
fn the_registers_describe_a_no_access_execute_never_region() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    assert_eq!(guard.rbar(), 0x2000_7000);
    // XN, TEX=0 C=1 B=1, AP=0, SIZE=11 (2^12 bytes), ENABLE.
    assert_eq!(guard.rasr(), 0x1003_0017);
    let smallest = StackGuard::place(0x2000_7000, 32).unwrap();
    assert_eq!(smallest.rasr(), 0x1003_0009);
    assert_eq!(MPU_CTRL, 0b101);
}

#[test]
fn read_back_registers_must_match_the_guard() {
    let guard = StackGuard::place(0x2000_7000, 4096).unwrap();
    let (rbar, rasr) = (guard.rbar(), guard.rasr());
    assert!(guard.is_programmed(MPU_CTRL, rbar, rasr));
    // The low five bits are not address bits.
    assert!(guard.is_programmed(MPU_CTRL, rbar | 0x10, rasr));
    assert!(!guard.is_programmed(0, rbar, rasr), "MPU off");
    assert!(
        !guard.is_programmed(MPU_CTRL | (1 << 1), rbar, rasr),
        "on in HardFault"
    );
    assert!(!guard.is_programmed(MPU_CTRL, rbar + 4096, rasr), "moved");
    assert!(
        !guard.is_programmed(MPU_CTRL, rbar, rasr & !1),
        "region off"
    );
}
