//! Unit tests of hid-user: report descriptor parsing, report decoding and
//! translation to uinput events. The descriptors and reports come from the
//! device, they must never make the driver panic.

use super::*;
use std::os::unix::io::RawFd;

/// Parse a descriptor given in device order.
fn parse(descriptor: &[u8]) -> Result<Reports, Error> {
    let mut buffer = descriptor.to_vec();
    buffer.reverse();
    parse_report(buffer)
}

/// Boot protocol mouse of the HID specification (appendix E.10): 3 buttons,
/// 5 bits of padding, relative X and Y on 8 bits. No report ID.
const BOOT_MOUSE: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x03, //     Usage Maximum (3)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x03, //     Report Count (3)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x05, //     Report Size (5)
    0x81, 0x01, //     Input (Cnst)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x06, //     Input (Data, Var, Rel)
    0xC0, //       End Collection
    0xC0, //     End Collection
];

/// Single touch screen, report ID 2. A feature item comes before the inputs:
/// it must not shift their offsets.
const TOUCHSCREEN: &[u8] = &[
    0x05, 0x0D, // Usage Page (Digitizer)
    0x09, 0x04, // Usage (Touch Screen)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x02, //   Report ID (2)
    0x09, 0x22, //   Usage (Finger)
    0xA1, 0x02, //   Collection (Logical)
    0x09, 0x55, //     Usage (Contact Count Maximum)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x0A, //     Logical Maximum (10)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0xB1, 0x02, //     Feature (Data, Var, Abs)
    0x09, 0x42, //     Usage (Tip Switch)
    0x25, 0x01, //     Logical Maximum (1)
    0x75, 0x01, //     Report Size (1)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x95, 0x07, //     Report Count (7)
    0x81, 0x03, //     Input (Cnst, Var)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x26, 0xFF, 0x0F, // Logical Maximum (4095)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x09, 0x31, //     Usage (Y)
    0x81, 0x02, //     Input (Data, Var, Abs)
    0xC0, //       End Collection
    0xC0, //     End Collection
];

/// Boot protocol keyboard of the HID specification (appendix E.6).
const BOOT_KEYBOARD: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
    0x05, 0x07, //   Usage Page (Key Codes)
    0x19, 0xE0, //   Usage Minimum (224)
    0x29, 0xE7, //   Usage Maximum (231)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x08, //   Report Count (8)
    0x81, 0x02, //   Input (Data, Var, Abs)
    0x95, 0x01, //   Report Count (1)
    0x75, 0x08, //   Report Size (8)
    0x81, 0x01, //   Input (Cnst)
    0x95, 0x05, //   Report Count (5)
    0x75, 0x01, //   Report Size (1)
    0x05, 0x08, //   Usage Page (LEDs)
    0x19, 0x01, //   Usage Minimum (1)
    0x29, 0x05, //   Usage Maximum (5)
    0x91, 0x02, //   Output (Data, Var, Abs)
    0x95, 0x01, //   Report Count (1)
    0x75, 0x03, //   Report Size (3)
    0x91, 0x01, //   Output (Cnst)
    0x95, 0x06, //   Report Count (6)
    0x75, 0x08, //   Report Size (8)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x65, //   Logical Maximum (101)
    0x05, 0x07, //   Usage Page (Key Codes)
    0x19, 0x00, //   Usage Minimum (0)
    0x29, 0x65, //   Usage Maximum (101)
    0x81, 0x00, //   Input (Data, Array)
    0xC0, //     End Collection
];

/// Keyboard (report ID 1) and mouse (report ID 2) on the same interface, like
/// wireless receivers.
const COMBO: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x01, //   Report ID (1)
    0x05, 0x07, //   Usage Page (Key Codes)
    0x19, 0xE0, //   Usage Minimum (224)
    0x29, 0xE7, //   Usage Maximum (231)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x08, //   Report Count (8)
    0x81, 0x02, //   Input (Data, Var, Abs)
    0xC0, //     End Collection
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x02, //   Report ID (2)
    0x05, 0x09, //   Usage Page (Button)
    0x19, 0x01, //   Usage Minimum (1)
    0x29, 0x03, //   Usage Maximum (3)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x95, 0x03, //   Report Count (3)
    0x75, 0x01, //   Report Size (1)
    0x81, 0x02, //   Input (Data, Var, Abs)
    0x95, 0x01, //   Report Count (1)
    0x75, 0x05, //   Report Size (5)
    0x81, 0x01, //   Input (Cnst)
    0x05, 0x01, //   Usage Page (Generic Desktop)
    0x09, 0x30, //   Usage (X)
    0x09, 0x31, //   Usage (Y)
    0x15, 0x81, //   Logical Minimum (-127)
    0x25, 0x7F, //   Logical Maximum (127)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x02, //   Report Count (2)
    0x81, 0x06, //   Input (Data, Var, Rel)
    0xC0, //     End Collection
];

/// Device mode feature report of Windows touch screens (report ID 3).
const DEVICE_MODE: &[u8] = &[
    0x05, 0x0D, // Usage Page (Digitizer)
    0x09, 0x0E, // Usage (Device Configuration)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x03, //   Report ID (3)
    0x09, 0x23, //   Usage (Device Settings)
    0xA1, 0x02, //   Collection (Logical)
    0x09, 0x52, //     Usage (Device Mode)
    0x09, 0x53, //     Usage (Device Identifier)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x0A, //     Logical Maximum (10)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x02, //     Report Count (2)
    0xB1, 0x02, //     Feature (Data, Var, Abs)
    0xC0, //       End Collection
    0xC0, //     End Collection
];

fn usages(item: &HidItem) -> Vec<HidUsage> {
    item.usage.clone()
}

// Item values

#[test]
fn item_values() {
    let mut buffer = vec![];
    assert_eq!(get_item_value_u32(0, &mut buffer).unwrap(), 0);

    // Little endian, read from the end of the reversed buffer
    let mut buffer = vec![0xAA, 0x12];
    assert_eq!(get_item_value_u32(1, &mut buffer).unwrap(), 0x12);
    assert_eq!(buffer, [0xAA]);

    let mut buffer = vec![0x12, 0x34];
    assert_eq!(get_item_value_u32(2, &mut buffer).unwrap(), 0x1234);
    assert!(buffer.is_empty());

    // bSize 3 is 4 bytes
    let mut buffer = vec![0x12, 0x34, 0x56, 0x78];
    assert_eq!(get_item_value_u32(3, &mut buffer).unwrap(), 0x1234_5678);

    let mut buffer = vec![0x12];
    assert!(get_item_value_u32(2, &mut buffer).is_err());
    let mut buffer = vec![0x12, 0x34, 0x56];
    assert!(get_item_value_u32(3, &mut buffer).is_err());
    assert!(get_item_value_u32(4, &mut vec![0; 8]).is_err());
}

#[test]
fn signed_item_values() {
    assert_eq!(signed_item_value(0, 0), 0);
    assert_eq!(signed_item_value(0x81, 1), -127);
    assert_eq!(signed_item_value(0x7F, 1), 127);
    assert_eq!(signed_item_value(0x0FFF, 2), 4095);
    assert_eq!(signed_item_value(0xFFFF, 2), -1);
    assert_eq!(signed_item_value(0xFFFF_FFFF, 3), -1);
    assert_eq!(signed_item_value(0x7FFF_FFFF, 3), i32::MAX);
}

// Bit fields of reports

#[test]
fn unsigned_bit_fields() {
    assert_eq!(get_u8(&[0b1010_1100], 0, 2, 3).unwrap(), 0b011);
    assert_eq!(get_u8(&[0xFF], 0, 0, 8).unwrap(), 0xFF);
    assert_eq!(get_u8(&[0x00, 0x42], 1, 0, 8).unwrap(), 0x42);
    // Over 2 bytes
    assert_eq!(get_u8(&[0xF0, 0x0F], 0, 4, 8).unwrap(), 0xFF);
    assert_eq!(get_u8(&[0x80, 0x01], 0, 7, 2).unwrap(), 0b11);
    // bit offset >= 8
    assert_eq!(get_u8(&[0x00, 0x42], 0, 8, 8).unwrap(), 0x42);

    assert_eq!(get_u16(&[0x34, 0x12], 0, 0, 16).unwrap(), 0x1234);
    assert_eq!(get_u16(&[0x0F], 0, 0, 4).unwrap(), 0xF);
    assert_eq!(get_u16(&[0xFF, 0x0F], 0, 0, 12).unwrap(), 0xFFF);
    // Over 3 bytes
    assert_eq!(get_u16(&[0x40, 0x23, 0x01], 0, 4, 16).unwrap(), 0x1234);
}

#[test]
fn signed_bit_fields() {
    assert_eq!(get_i8(&[0xFB], 0, 0, 8).unwrap(), -5);
    assert_eq!(get_i8(&[0x05], 0, 0, 8).unwrap(), 5);
    assert_eq!(get_i8(&[0xE0], 0, 4, 4).unwrap(), -2);
    assert_eq!(get_i8(&[0x70], 0, 4, 4).unwrap(), 7);
    assert_eq!(get_i8(&[0xF0, 0x0F], 0, 4, 8).unwrap(), -1);
    assert_eq!(get_i8(&[0x80, 0x00], 0, 7, 2).unwrap(), 1);
    assert_eq!(get_i8(&[0x80, 0x01], 0, 7, 2).unwrap(), -1);

    assert_eq!(get_i16(&[0x00, 0x80], 0, 0, 16).unwrap(), i16::MIN);
    assert_eq!(get_i16(&[0xFF, 0x7F], 0, 0, 16).unwrap(), i16::MAX);
    assert_eq!(get_i16(&[0xFF, 0x0F], 0, 0, 12).unwrap(), -1);
    assert_eq!(get_i16(&[0xFF, 0x07], 0, 0, 12).unwrap(), 2047);
    assert_eq!(get_i16(&[0x0E], 0, 0, 4).unwrap(), -2);
    assert_eq!(get_i16(&[0xF0, 0xFF, 0x0F], 0, 4, 16).unwrap(), -1);
}

#[test]
fn bit_fields_out_of_range() {
    assert!(get_u8(&[], 0, 0, 1).is_err());
    assert!(get_u8(&[0], 0, 4, 8).is_err());
    assert!(get_u8(&[0], 1, 0, 1).is_err());
    assert!(get_u8(&[0], 0, 0, 0).is_err());
    assert!(get_u8(&[0, 0], 0, 0, 9).is_err());
    assert!(get_i8(&[0], 0, 1, 8).is_err());
    assert!(get_u16(&[0, 0], 0, 1, 16).is_err());
    assert!(get_u16(&[0, 0, 0], 0, 0, 17).is_err());
    assert!(get_i16(&[0, 0], 0, 0, 0).is_err());
    assert!(get_i16(&[0], 0, 0, 9).is_err());
}

#[test]
fn item_get_value() {
    let item = |logical_min, size| HidItem {
        offset: 8,
        usage_page: HidUsagePage::GenericDesktopControls,
        usage: vec![],
        logical_min,
        logical_max: 127,
        coordinatestate: CoordinateState::Rel,
        count: 3,
        size,
        itemtype: HidItemType::Input,
    };
    let buffer = [0x00, 0xFF, 0x01, 0x80];
    // Signed if the logical minimum is negative
    assert_eq!(item(-127, 8).get_value(0, &buffer).unwrap(), -1);
    assert_eq!(item(-127, 8).get_value(1, &buffer).unwrap(), 1);
    assert_eq!(item(-127, 8).get_value(2, &buffer).unwrap(), -128);
    assert_eq!(item(0, 8).get_value(0, &buffer).unwrap(), 255);
    assert_eq!(item(0, 8).get_value(2, &buffer).unwrap(), 128);
    assert_eq!(item(0, 16).get_value(0, &buffer).unwrap(), 0x01FF);
    assert_eq!(item(-1, 16).get_value(1, &[0; 3]).ok(), None);
    // Past the end of the report
    assert!(item(0, 8).get_value(3, &buffer).is_err());
    // Unsupported sizes
    assert!(item(0, 24).get_value(0, &[0; 8]).is_err());
}

// Descriptors

#[test]
fn parse_boot_mouse() {
    let reports = parse(BOOT_MOUSE).unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[&0];
    assert_eq!(report.input_bits, 24);
    // The padding isn't kept
    assert_eq!(report.items.len(), 2);

    let buttons = &report.items[0];
    assert!(matches!(buttons.usage_page, HidUsagePage::Button));
    assert_eq!((buttons.offset, buttons.count, buttons.size), (0, 3, 1));

    let axes = &report.items[1];
    assert!(matches!(
        axes.usage_page,
        HidUsagePage::GenericDesktopControls
    ));
    assert_eq!((axes.offset, axes.count, axes.size), (8, 2, 8));
    assert_eq!(axes.coordinatestate, CoordinateState::Rel);
    assert_eq!((axes.logical_min, axes.logical_max), (-127, 127));
    assert_eq!(
        usages(axes),
        [
            HidUsage::GenericDesktop(HidUsageGenericDesktop::X),
            HidUsage::GenericDesktop(HidUsageGenericDesktop::Y)
        ]
    );

    let profile = PointerProfile::from_reports(&reports).unwrap();
    assert_eq!(profile.kind, PointerKind::Mouse);
    assert_eq!(profile.buttons, FORWARDED_BUTTONS);
    assert!(!profile.wheel);
}

#[test]
fn decode_boot_mouse() {
    let reports = parse(BOOT_MOUSE).unwrap();

    let state = decode_report(&[0x01, 0x05, 0xFB], &reports).unwrap();
    assert_eq!((state.rel_x, state.rel_y), (5, -5));
    assert_eq!(state.buttons[0], Some(true));

    // Right click isn't forwarded
    let state = decode_report(&[0x02, 0x00, 0x00], &reports).unwrap();
    assert_eq!(state.buttons[0], Some(false));

    // Short report: dropped, not decoded with stale bytes
    assert!(decode_report(&[0x01, 0x05], &reports).is_err());
    assert!(decode_report(&[], &reports).is_err());
}

#[test]
fn parse_touchscreen() {
    let reports = parse(TOUCHSCREEN).unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[&2];
    // Report ID, tip switch, padding, X, Y
    assert_eq!(report.input_bits, 8 + 1 + 7 + 16 + 16);
    assert_eq!(report.feature_bits, 8 + 8);

    let inputs: Vec<_> = report
        .items
        .iter()
        .filter(|item| item.itemtype == HidItemType::Input)
        .collect();
    assert_eq!(inputs.len(), 3);
    // Not shifted by the feature item
    assert_eq!(inputs[0].offset, 8);
    assert_eq!(inputs[1].offset, 16);
    assert_eq!(inputs[2].offset, 32);
    assert_eq!(inputs[1].logical_max, 4095);

    let profile = PointerProfile::from_reports(&reports).unwrap();
    assert_eq!(profile.kind, PointerKind::Touchscreen);
    let abs_x = profile.abs_x.unwrap();
    assert_eq!((abs_x.min, abs_x.max), (0, 4095));
    assert!(profile.abs_y.is_some());
}

#[test]
fn decode_touchscreen() {
    let reports = parse(TOUCHSCREEN).unwrap();

    let state = decode_report(&[0x02, 0x01, 0x34, 0x02, 0x78, 0x06], &reports).unwrap();
    assert_eq!(state.touch, Some(true));
    assert_eq!((state.abs_x, state.abs_y), (Some(0x234), Some(0x678)));

    // Finger up: the coordinates aren't used
    let state = decode_report(&[0x02, 0x00, 0x34, 0x02, 0x78, 0x06], &reports).unwrap();
    assert_eq!(state.touch, Some(false));
    assert_eq!((state.abs_x, state.abs_y), (None, None));

    // Unknown report ID
    assert!(decode_report(&[0x05, 0x01, 0x34, 0x02, 0x78, 0x06], &reports).is_err());
}

#[test]
fn parse_keyboard() {
    // Nothing kept: it isn't a pointer
    let reports = parse(BOOT_KEYBOARD).unwrap();
    assert!(reports.is_empty());
    assert!(PointerProfile::from_reports(&reports).is_err());
}

#[test]
fn parse_combo() {
    // Only the mouse is kept, even though the report ID comes after the
    // keyboard usage
    let reports = parse(COMBO).unwrap();
    assert_eq!(reports.keys().collect::<Vec<_>>(), [&2]);
    assert_eq!(
        PointerProfile::from_reports(&reports).unwrap().kind,
        PointerKind::Mouse
    );

    // Single report with an ID: the ID is the first byte of the reports
    let state = decode_report(&[0x02, 0x01, 0x05, 0xFB], &reports).unwrap();
    assert_eq!((state.rel_x, state.rel_y), (5, -5));
    assert_eq!(state.buttons[0], Some(true));

    // Keystrokes are dropped
    assert!(decode_report(&[0x01, 0x04, 0x00, 0x00], &reports).is_err());
}

#[test]
fn parse_device_mode() {
    let reports = parse(DEVICE_MODE).unwrap();
    let report = &reports[&3];
    assert_eq!(report.feature_bits, 8 + 16);
    assert!(is_device_mode_report(report));
    assert!(PointerProfile::from_reports(&reports).is_err());

    assert!(!is_device_mode_report(&parse(TOUCHSCREEN).unwrap()[&2]));

    // A feature with no usage isn't the device mode
    let mut report = report.clone();
    report.items[0].usage.clear();
    assert!(!is_device_mode_report(&report));
    report.items[0].usage = vec![HidUsage::Digitizer(HidUsageDigitizer::DeviceMode)];
    assert!(!is_device_mode_report(&report));
}

/// Mouse descriptor with `prefix` items before its axes.
fn mouse_with(prefix: &[u8]) -> Vec<u8> {
    let mut descriptor = vec![0x05, 0x01, 0x09, 0x02, 0xA1, 0x01];
    descriptor.extend_from_slice(prefix);
    descriptor.extend_from_slice(&[
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x02, 0x81,
        0x06, 0xC0,
    ]);
    descriptor
}

#[test]
fn parse_ignored_items() {
    // Designator index, string index, delimiters (local) and a reserved main
    // item: ignored, previously panics
    for item in [
        &[0x39, 0x01][..],
        &[0x79, 0x01],
        &[0xA9, 0x01],
        &[0xA8],
        &[0xD1, 0x00],
        &[0xF5, 0x00],
        &[0xFC],
    ] {
        let reports = parse(&mouse_with(item)).unwrap_or_else(|err| panic!("{item:x?}: {err}"));
        assert_eq!(reports[&0].items.len(), 1);
    }

    // Long items are skipped
    assert!(parse(&mouse_with(&[0xFE, 0x02, 0x10, 0xAA, 0xBB])).is_ok());
    assert!(parse(&[0xFE, 0x04, 0x10, 0xAA, 0xBB]).is_err());
    assert!(parse(&[0xFE, 0x04]).is_err());
}

#[test]
fn parse_push_pop() {
    let reports = parse(&[
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x09, 0x02, // Usage (Mouse)
        0xA1, 0x01, // Collection (Application)
        0xA4, //       Push
        0x05, 0x09, //   Usage Page (Button)
        0x15, 0x00, //   Logical Minimum (0)
        0x25, 0x01, //   Logical Maximum (1)
        0x95, 0x01, //   Report Count (1)
        0x75, 0x01, //   Report Size (1)
        0x81, 0x02, //   Input (Data, Var, Abs)
        0x95, 0x07, //   Report Count (7)
        0x81, 0x01, //   Input (Cnst)
        0xB4, //       Pop
        0x09, 0x30, // Usage (X)
        0x09, 0x31, // Usage (Y)
        0x15, 0x81, // Logical Minimum (-127)
        0x25, 0x7F, // Logical Maximum (127)
        0x75, 0x08, // Report Size (8)
        0x95, 0x02, // Report Count (2)
        0x81, 0x06, // Input (Data, Var, Rel)
        0xC0, //     End Collection
    ])
    .unwrap();
    let items = &reports[&0].items;
    assert!(matches!(items[0].usage_page, HidUsagePage::Button));
    // Usage page restored by POP
    assert!(matches!(
        items[1].usage_page,
        HidUsagePage::GenericDesktopControls
    ));
    assert_eq!(
        usages(&items[1])[0],
        HidUsage::GenericDesktop(HidUsageGenericDesktop::X)
    );

    // Restored globals are unset
    assert!(
        parse(&[
            0x05, 0x01, 0xA4, 0x75, 0x08, 0x95, 0x01, 0xB4, 0x09, 0x30, 0x81, 0x02
        ])
        .is_err()
    );
    // POP without PUSH
    assert!(parse(&[0xB4]).is_err());
}

#[test]
fn parse_usages() {
    let first_usages = |descriptor: &[u8]| usages(&parse(descriptor).unwrap()[&0].items[0]);
    let input = [0x15, 0x00, 0x25, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02];

    // Extended usage: the usage page is in the high 16 bits
    let mut descriptor = vec![0x05, 0x09, 0x0B, 0x30, 0x00, 0x01, 0x00];
    descriptor.extend_from_slice(&input);
    assert_eq!(
        first_usages(&descriptor),
        [HidUsage::GenericDesktop(HidUsageGenericDesktop::X)]
    );

    // 0x0130 isn't X (0x30)
    let mut descriptor = vec![0x05, 0x01, 0x0A, 0x30, 0x01];
    descriptor.extend_from_slice(&input);
    assert_eq!(
        first_usages(&descriptor),
        [HidUsage::GenericDesktop(HidUsageGenericDesktop::Unknown(
            0x130
        ))]
    );

    // Usages are local: cleared by every main item, including OUTPUT
    let mut descriptor = vec![
        0x05, 0x01, 0x09, 0x30, 0x75, 0x08, 0x95, 0x01, 0x91, 0x02, 0x09, 0x31,
    ];
    descriptor.extend_from_slice(&input);
    assert_eq!(
        first_usages(&descriptor),
        [HidUsage::GenericDesktop(HidUsageGenericDesktop::Y)]
    );
}

#[test]
fn parse_values() {
    // Size 0 items have a 0 value
    let reports = parse(&[
        0x05, 0x01, 0x09, 0x30, 0x14, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02,
    ])
    .unwrap();
    assert_eq!(reports[&0].items[0].logical_min, 0);

    // More than 255 fields
    let reports = parse(&[
        0x05, 0x01, 0x09, 0x30, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x96, 0x2C, 0x01, 0x81, 0x02,
        0x95, 0x04, 0x81, 0x01,
    ])
    .unwrap();
    assert_eq!(reports[&0].items[0].count, 300);
    assert_eq!(reports[&0].input_bits, 304);
}

#[test]
fn parse_errors() {
    for (descriptor, reason) in [
        (&[0xC0][..], "END_COLLECTION without COLLECTION"),
        (&[0xA1, 0x01], "unbalanced collection"),
        (&[0xC1, 0x00], "END_COLLECTION with data"),
        (&[0x85, 0x00], "report ID 0"),
        (&[0x86, 0x00, 0x01], "report ID > 255"),
        (&[0x05, 0x01, 0x81, 0x02], "no report size and count"),
        (
            &[0x05, 0x01, 0x75, 0x21, 0x95, 0x01, 0x81, 0x02],
            "report size > 32",
        ),
        (
            &[0x05, 0x01, 0x75, 0x01, 0x96, 0x01, 0x08, 0x81, 0x02],
            "report count > 2048",
        ),
        (
            &[0x05, 0x01, 0x15, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02],
            "no logical maximum",
        ),
        (
            &[0x15, 0x00, 0x25, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02],
            "no usage page",
        ),
        (
            &[
                0x05, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02,
            ],
            "report not a multiple of 8 bits",
        ),
        (
            &[
                0x05, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0x85, 0x01,
                0x81, 0x02,
            ],
            "items before the first report ID",
        ),
        (&[0x05], "truncated item"),
        (&[0x27, 0x00, 0x00], "truncated 4 bytes item"),
    ] {
        assert!(parse(descriptor).is_err(), "{reason}");
    }
}

#[test]
fn parse_report_id_reused() {
    // Items of a report ID declared in two collections stay in one report
    let reports = parse(&[
        0x05, 0x01, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, // globals
        0x85, 0x01, 0x09, 0x30, 0x81, 0x06, // report 1: X
        0x85, 0x02, 0x09, 0x30, 0x81, 0x06, // report 2: X
        0x85, 0x01, 0x09, 0x31, 0x81, 0x06, // report 1: Y
    ])
    .unwrap();
    let report = &reports[&1];
    assert_eq!(report.input_bits, 24);
    assert_eq!(report.items[1].offset, 16);

    let state = decode_report(&[0x01, 0x03, 0xFD], &reports).unwrap();
    assert_eq!((state.rel_x, state.rel_y), (3, -3));
}

// Decoding

#[test]
fn relative_delta_extreme_ranges() {
    let item = |logical_min, logical_max| HidItem {
        offset: 0,
        usage_page: HidUsagePage::GenericDesktopControls,
        usage: vec![],
        logical_min,
        logical_max,
        coordinatestate: CoordinateState::Rel,
        count: 1,
        size: 8,
        itemtype: HidItemType::Input,
    };
    assert_eq!(relative_delta(&item(-127, 127), -5), -5);
    // Unsigned range: centered
    assert_eq!(relative_delta(&item(0, 254), 130), 3);
    // No overflow on hostile ranges
    assert_eq!(relative_delta(&item(i32::MAX, i32::MAX), 0), -i32::MAX);
    assert_eq!(relative_delta(&item(i32::MIN, i32::MIN), 0), i32::MAX);
}

#[test]
fn relative_accumulation_saturates() {
    // X declared many times with a hostile range
    let mut descriptor = vec![
        0x05, 0x01, 0x17, 0x00, 0x00, 0x00, 0x80, 0x27, 0x00, 0x00, 0x00, 0x80, 0x75, 0x08, 0x95,
        0x08,
    ];
    descriptor.extend([0x09, 0x30].repeat(8));
    descriptor.extend([0x81, 0x06]);
    let reports = parse(&descriptor).unwrap();
    let state = decode_report(&[0; 8], &reports).unwrap();
    assert_eq!(state.rel_x, i32::MAX);
}

#[test]
fn profile_wheel_and_axes() {
    let mut descriptor = BOOT_MOUSE.to_vec();
    // Usage (Wheel) and 3 axes
    let pos = descriptor
        .windows(2)
        .position(|w| w == [0x09, 0x31])
        .unwrap();
    descriptor.splice(pos + 2..pos + 2, [0x09, 0x38]);
    let pos = descriptor
        .windows(2)
        .position(|w| w == [0x95, 0x02])
        .unwrap();
    descriptor[pos + 1] = 0x03;

    let reports = parse(&descriptor).unwrap();
    assert!(PointerProfile::from_reports(&reports).unwrap().wheel);
    let state = decode_report(&[0x00, 0x01, 0x02, 0xFF], &reports).unwrap();
    assert_eq!((state.rel_x, state.rel_y, state.wheel), (1, 2, -1));

    // No axis
    let reports = parse(&[
        0x05, 0x09, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
    ])
    .unwrap();
    assert!(PointerProfile::from_reports(&reports).is_err());
}

// Events

#[test]
fn mouse_events() {
    let mut translator = EventTranslator::new(PointerKind::Mouse);
    let reports = parse(BOOT_MOUSE).unwrap();

    let state = decode_report(&[0x01, 0x05, 0xFB], &reports).unwrap();
    assert_eq!(
        translator.translate(&state),
        [
            (uinput::EV_REL, uinput::REL_X, 5),
            (uinput::EV_REL, uinput::REL_Y, -5),
            (uinput::EV_KEY, uinput::BTN_LEFT, 1),
        ]
    );

    let state = decode_report(&[0x00, 0x00, 0x00], &reports).unwrap();
    assert_eq!(
        translator.translate(&state),
        [(uinput::EV_KEY, uinput::BTN_LEFT, 0)]
    );
}

#[test]
fn touchscreen_events() {
    let mut translator = EventTranslator::new(PointerKind::Touchscreen);
    let reports = parse(TOUCHSCREEN).unwrap();
    let mut translate = |report: &[u8]| {
        translator
            .translate(&decode_report(report, &reports).unwrap())
            .to_vec()
    };

    // Finger down
    assert_eq!(
        translate(&[0x02, 0x01, 0x10, 0x00, 0x20, 0x00]),
        [
            (uinput::EV_ABS, uinput::ABS_MT_SLOT, 0),
            (uinput::EV_ABS, uinput::ABS_MT_TRACKING_ID, 1),
            (uinput::EV_ABS, uinput::ABS_MT_POSITION_X, 0x10),
            (uinput::EV_ABS, uinput::ABS_X, 0x10),
            (uinput::EV_ABS, uinput::ABS_MT_POSITION_Y, 0x20),
            (uinput::EV_ABS, uinput::ABS_Y, 0x20),
            (uinput::EV_KEY, uinput::BTN_TOUCH, 1),
        ]
    );
    // Move
    assert_eq!(
        translate(&[0x02, 0x01, 0x11, 0x00, 0x21, 0x00]),
        [
            (uinput::EV_ABS, uinput::ABS_MT_SLOT, 0),
            (uinput::EV_ABS, uinput::ABS_MT_POSITION_X, 0x11),
            (uinput::EV_ABS, uinput::ABS_X, 0x11),
            (uinput::EV_ABS, uinput::ABS_MT_POSITION_Y, 0x21),
            (uinput::EV_ABS, uinput::ABS_Y, 0x21),
        ]
    );
    // Finger up
    assert_eq!(
        translate(&[0x02, 0x00, 0x11, 0x00, 0x21, 0x00]),
        [
            (uinput::EV_ABS, uinput::ABS_MT_SLOT, 0),
            (uinput::EV_ABS, uinput::ABS_MT_TRACKING_ID, -1),
            (uinput::EV_KEY, uinput::BTN_TOUCH, 0),
        ]
    );
    // Nothing changes
    assert!(translate(&[0x02, 0x00, 0x11, 0x00, 0x21, 0x00]).is_empty());
    // New contact, new tracking ID
    assert!(translate(&[0x02, 0x01, 0x11, 0x00, 0x21, 0x00]).contains(&(
        uinput::EV_ABS,
        uinput::ABS_MT_TRACKING_ID,
        2
    )));
}

// Robustness

/// xorshift64, deterministic.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, max: usize) -> usize {
        (self.next() % max as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

/// Mutated and random descriptors and reports: errors are fine, panics (and
/// overflows, checked in tests) aren't.
#[test]
fn hostile_descriptors_and_reports() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let seeds = [BOOT_MOUSE, TOUCHSCREEN, BOOT_KEYBOARD, COMBO, DEVICE_MODE];
    let mut parsed = 0;

    for round in 0..20_000 {
        let mut descriptor = if round % 10 == 0 {
            let len = rng.below(64);
            rng.bytes(len)
        } else {
            seeds[rng.below(seeds.len())].to_vec()
        };
        for _ in 0..=rng.below(4) {
            if descriptor.is_empty() {
                break;
            }
            let pos = rng.below(descriptor.len());
            match rng.below(4) {
                0 => descriptor[pos] = rng.next() as u8,
                1 => descriptor[pos] ^= 1 << rng.below(8),
                2 => descriptor.truncate(pos),
                _ => descriptor.insert(pos, rng.next() as u8),
            }
        }

        let Ok(reports) = parse(&descriptor) else {
            continue;
        };
        parsed += 1;

        let kind = match PointerProfile::from_reports(&reports) {
            Ok(profile) => profile.kind,
            Err(_) => PointerKind::Mouse,
        };
        let mut translator = EventTranslator::new(kind);
        for _ in 0..8 {
            let len = rng.below(16);
            let mut report = rng.bytes(len);
            if let (Some(first), Some(id)) = (report.first_mut(), reports.keys().next()) {
                *first = *id as u8;
            }
            if let Ok(state) = decode_report(&report, &reports) {
                translator.translate(&state);
            }
            for report in reports.values() {
                is_device_mode_report(report);
            }
        }
    }
    // The mutations keep many descriptors valid
    assert!(parsed > 1000, "{parsed}");
}

// Sandbox

#[test]
fn sandbox_uinput_ioctls() {
    use usbsas_sandbox::hiduser;
    for (ours, sandbox) in [
        (uinput::UI_DEV_CREATE, hiduser::UI_DEV_CREATE),
        (uinput::UI_DEV_SETUP, hiduser::UI_DEV_SETUP),
        (uinput::UI_ABS_SETUP, hiduser::UI_ABS_SETUP),
        (uinput::UI_SET_EVBIT, hiduser::UI_SET_EVBIT),
        (uinput::UI_SET_KEYBIT, hiduser::UI_SET_KEYBIT),
        (uinput::UI_SET_RELBIT, hiduser::UI_SET_RELBIT),
        (uinput::UI_SET_ABSBIT, hiduser::UI_SET_ABSBIT),
        (uinput::UI_SET_PROPBIT, hiduser::UI_SET_PROPBIT),
    ] {
        assert_eq!(u64::from(ours), sandbox);
    }
}

/// Everything the virtual device can declare is allowed by the seccomp
/// filter, which is applied before the device is created.
#[test]
fn sandbox_allows_pointer_capabilities() {
    use usbsas_sandbox::hiduser;
    let range = uinput::AbsRange { min: 0, max: 100 };
    for kind in [PointerKind::Mouse, PointerKind::Touchscreen] {
        let profile = PointerProfile {
            kind,
            abs_x: Some(range),
            abs_y: Some(range),
            wheel: true,
            buttons: BUTTON_CODES.len(),
        };
        let builder = profile.device_builder(0x1234, 0x5678);
        for key in &builder.keys {
            assert!(hiduser::UINPUT_KEYS.contains(key), "{key:#x}");
        }
        for rel in &builder.rels {
            assert!(hiduser::UINPUT_RELS.contains(rel), "{rel:#x}");
        }
        for (abs, _) in &builder.abs {
            assert!(hiduser::UINPUT_ABS.contains(abs), "{abs:#x}");
        }
        for prop in &builder.props {
            assert!(hiduser::UINPUT_PROPS.contains(prop), "{prop:#x}");
        }
    }
    for evtype in [
        uinput::EV_SYN,
        uinput::EV_KEY,
        uinput::EV_REL,
        uinput::EV_ABS,
    ] {
        assert!(hiduser::UINPUT_EV_TYPES.contains(&evtype));
    }
}

/// Run `f` in a child process under the seccomp filter of hid-user, with
/// `/dev/null` as the HID and uinput devices. Returns its wait status.
fn sandboxed(f: impl FnOnce(RawFd)) -> libc::c_int {
    use std::os::unix::io::AsRawFd;
    let device = std::fs::File::open("/dev/null").unwrap();
    let uinput = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .unwrap();
    match unsafe { libc::fork() } {
        -1 => panic!("fork: {}", Error::last_os_error()),
        0 => {
            if usbsas_sandbox::hiduser::seccomp(device.as_raw_fd(), uinput.as_raw_fd()).is_err() {
                unsafe { libc::_exit(2) };
            }
            let uinput_fd = uinput.as_raw_fd();
            let ok =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(uinput_fd))).is_ok();
            // Closing the uinput device must be allowed too
            drop(uinput);
            unsafe { libc::_exit(if ok { 0 } else { 3 }) };
        }
        pid => {
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
            status
        }
    }
}

fn assert_exited(status: libc::c_int) {
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "status {status:#x}, signal {}",
        libc::WTERMSIG(status)
    );
}

fn assert_killed(status: libc::c_int) {
    assert!(
        libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS,
        "status {status:#x}"
    );
}

fn ioctl(fd: RawFd, request: u32, value: libc::c_int) -> libc::c_int {
    unsafe { libc::ioctl(fd, request as _, value) }
}

/// The descriptor is parsed and the reports decoded under seccomp: they
/// must not need a syscall the filter doesn't allow.
#[test]
fn sandboxed_parsing() {
    assert_exited(sandboxed(|_| {
        let mut rng = Rng(0x1234_5678_9ABC_DEF0);
        for descriptor in [BOOT_MOUSE, TOUCHSCREEN, BOOT_KEYBOARD, COMBO, DEVICE_MODE] {
            for round in 0..200 {
                let mut descriptor = descriptor.to_vec();
                if round > 0 {
                    let pos = rng.below(descriptor.len());
                    descriptor[pos] = rng.next() as u8;
                }
                let Ok(reports) = parse(&descriptor) else {
                    continue;
                };
                for report in reports.values() {
                    is_device_mode_report(report);
                }
                let kind = PointerProfile::from_reports(&reports)
                    .map(|profile| profile.kind)
                    .unwrap_or(PointerKind::Touchscreen);
                let mut translator = EventTranslator::new(kind);
                let len = rng.below(16);
                if let Ok(state) = decode_report(&rng.bytes(len), &reports) {
                    translator.translate(&state);
                }
            }
        }
    }));
}

/// Creating a pointer is allowed (`/dev/null` answers ENOTTY instead of the
/// filter killing the process), and events can be written.
#[test]
fn sandbox_allows_pointer_creation() {
    assert_exited(sandboxed(|fd| {
        for (request, code) in [
            (uinput::UI_SET_EVBIT, uinput::EV_SYN),
            (uinput::UI_SET_EVBIT, uinput::EV_KEY),
            (uinput::UI_SET_EVBIT, uinput::EV_REL),
            (uinput::UI_SET_EVBIT, uinput::EV_ABS),
            (uinput::UI_SET_KEYBIT, uinput::BTN_LEFT),
            (uinput::UI_SET_KEYBIT, uinput::BTN_TOUCH),
            (uinput::UI_SET_RELBIT, uinput::REL_WHEEL),
            (uinput::UI_SET_ABSBIT, uinput::ABS_MT_TRACKING_ID),
            (uinput::UI_SET_PROPBIT, uinput::INPUT_PROP_DIRECT),
            (uinput::UI_DEV_CREATE, 0),
        ] {
            assert_eq!(ioctl(fd, request, code.into()), -1);
            assert_eq!(Error::last_os_error().raw_os_error(), Some(libc::ENOTTY));
        }
        assert_eq!(
            unsafe { libc::write(fd, [0u8; 24].as_ptr().cast(), 24) },
            24
        );
    }));
}

/// A compromised hid-user can't declare keyboard keys or other event types,
/// nor open anything.
#[test]
fn sandbox_forbids_keyboard() {
    const KEY_A: libc::c_int = 30;
    const EV_MSC: libc::c_int = 4;
    assert_killed(sandboxed(|fd| {
        ioctl(fd, uinput::UI_SET_KEYBIT, KEY_A);
    }));
    assert_killed(sandboxed(|fd| {
        ioctl(fd, uinput::UI_SET_EVBIT, EV_MSC);
    }));
    assert_killed(sandboxed(|_| {
        // Only on the uinput device
        ioctl(1, uinput::UI_SET_KEYBIT, uinput::BTN_LEFT.into());
    }));
    assert_killed(sandboxed(|_| {
        let _ = std::fs::OpenOptions::new().write(true).open("/dev/uinput");
    }));
}
