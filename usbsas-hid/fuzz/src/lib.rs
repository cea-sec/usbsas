//! Fuzz target of `hid-user`: a HID device sends its report descriptor, then
//! reports, translated to `uinput` events.
//!
//! Besides panics, it checks that fields are inside their report and have the
//! value found by a naive decoder, and that events sent are the ones of a
//! pointer, declared by the virtual device.

#[path = "../../src/test_descriptors.rs"]
#[rustfmt::skip]
mod descriptors;

use usbsas_hid::{
    report::{
        EventTranslator, HidItem, HidItemType, PointerProfile, Reports, decode_report,
        is_device_mode_report, parse_report,
    },
    uinput::{self, VirtualDeviceBuilder},
};

/// `hid-user` refuses larger descriptors.
const MAX_DESCRIPTOR: usize = 4095;

/// What was done, to check that the target does something.
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    /// The descriptor is valid
    pub parsed: bool,
    /// The device is a supported pointer
    pub pointer: bool,
    /// Reports decoded
    pub reports: usize,
    /// Events sent
    pub events: usize,
}

/// Input of the target: size of the reports (up to 63 bytes), number of reports
/// (up to 15), reports, then the descriptor. It's the last one so that its size
/// can change without moving the reports.
pub fn run(data: &[u8]) -> Summary {
    let mut summary = Summary::default();
    let [size, count, data @ ..] = data else {
        return summary;
    };
    let size = usize::from(size % 64);
    let (sent, descriptor) = data.split_at((size * usize::from(count % 16)).min(data.len()));

    let mut descriptor = descriptor[..descriptor.len().min(MAX_DESCRIPTOR)].to_vec();
    descriptor.reverse();
    let Ok(reports) = parse_report(descriptor) else {
        return summary;
    };
    summary.parsed = true;
    check_layout(&reports);
    for report in reports.values() {
        is_device_mode_report(report);
    }

    let Ok(profile) = PointerProfile::from_reports(&reports) else {
        return summary;
    };
    summary.pointer = true;
    let device = profile.device_builder(0x1234, 0x5678);
    check_device(&device);

    let mut translator = EventTranslator::new(profile.kind);
    let mut touching = 0;
    for sent in sent.chunks(size.max(1)) {
        let mut report = sent.to_vec();
        // Mostly the ID of a report of the descriptor
        if !reports.contains_key(&0) && report[0] < 0xf0 {
            let index = usize::from(report[0]) % reports.len();
            report[0] = *reports.keys().nth(index).unwrap() as u8;
        }
        check_values(&reports, &report);
        let Ok(state) = decode_report(&report, &reports) else {
            continue;
        };
        summary.reports += 1;
        let events = translator.translate(&state);
        summary.events += events.len();
        check_events(&device, events, &mut touching);
    }
    summary
}

/// Items follow each other and are inside their report.
fn check_layout(reports: &Reports) {
    for (id, report) in reports {
        assert!(*id <= 0xff);
        let header = if *id == 0 { 0 } else { 8 };
        let (mut input, mut feature) = (header, header);
        for item in &report.items {
            let next = match item.itemtype {
                HidItemType::Input => &mut input,
                HidItemType::Feature => &mut feature,
            };
            assert!(item.offset >= *next, "overlapping items");
            *next = item.offset + item.count * usize::from(item.size);
        }
        assert!(input <= report.input_bits);
        assert!(feature <= report.feature_bits);
    }
}

/// Decode a field bit by bit. `None` if it's not supported or not in the report.
fn naive_value(item: &HidItem, index: usize, report: &[u8]) -> Option<i32> {
    let size = usize::from(item.size);
    if !(1..=16).contains(&size) {
        return None;
    }
    let start = item.offset + index * size;
    let mut value = 0;
    for i in 0..size {
        let bit = start + i;
        value |= i32::from(report.get(bit / 8)? >> (bit % 8) & 1) << i;
    }
    if item.logical_min < 0 && value >> (size - 1) != 0 {
        value -= 1 << size;
    }
    Some(value)
}

fn check_values(reports: &Reports, report: &[u8]) {
    let id = if reports.contains_key(&0) {
        0
    } else {
        report[0].into()
    };
    let Some(description) = reports.get(&id) else {
        return;
    };
    for item in &description.items {
        // A few after the last one of the report, to check they are refused
        for index in 0..item.count.min(8 * report.len() + 2) {
            assert_eq!(
                item.get_value(index, report).ok(),
                naive_value(item, index, report),
                "field {index} of {item:?}"
            );
        }
    }
}

/// The virtual device is a pointer the kernel accepts.
fn check_device(device: &VirtualDeviceBuilder) {
    for key in &device.keys {
        assert!(
            [uinput::BTN_LEFT, uinput::BTN_TOUCH].contains(key),
            "key {key:#x}"
        );
    }
    for (code, range) in &device.abs {
        assert!(range.min < range.max, "axis {code:#x}: {range:?}");
    }
}

fn check_events(device: &VirtualDeviceBuilder, events: &[(u16, u16, i32)], touching: &mut i32) {
    for (evtype, code, value) in events {
        let declared = match *evtype {
            uinput::EV_KEY => device.keys.contains(code),
            uinput::EV_REL => device.rels.contains(code),
            uinput::EV_ABS => device.abs.iter().any(|(abs, _)| abs == code),
            _ => false,
        };
        assert!(declared, "undeclared event {evtype:#x} {code:#x}");
        if *evtype == uinput::EV_KEY {
            assert!([0, 1].contains(value));
            if *code == uinput::BTN_TOUCH {
                assert_ne!(value, touching, "touch state repeated");
                *touching = *value;
            }
        }
    }
}

/// An input: a few reports, and a descriptor.
fn seed(reports: &[&[u8]], descriptor: &[u8]) -> Vec<u8> {
    let size = reports[0].len();
    assert!(reports.iter().all(|report| report.len() == size));
    [
        &[size as u8, reports.len() as u8],
        &*reports.concat(),
        descriptor,
    ]
    .concat()
}

/// The seeds, with their name.
pub fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    use descriptors::*;
    vec![
        // Moves, with and without the button
        ("boot_mouse", seed(&[&[1, 5, 0xfb], &[0, 0, 1]], BOOT_MOUSE)),
        // Finger down, moved, up
        (
            "touchscreen",
            seed(
                &[
                    &[0, 1, 0x34, 0x02, 0x10, 0x01],
                    &[0, 1, 0x35, 0x02, 0x11, 0x01],
                    &[0, 0, 0x35, 0x02, 0x11, 0x01],
                ],
                TOUCHSCREEN,
            ),
        ),
        ("boot_keyboard", seed(&[&[0; 8]], BOOT_KEYBOARD)),
        ("combo", seed(&[&[0, 1, 5, 0xfb, 1, 0, 0, 0]], COMBO)),
        ("device_mode", seed(&[&[0; 8]], DEVICE_MODE)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_seed(name: &str) -> Summary {
        let seeds = seeds();
        run(&seeds.iter().find(|seed| seed.0 == name).unwrap().1)
    }

    #[test]
    fn seeds_are_valid() {
        for (name, seed) in seeds() {
            assert!(run(&seed).parsed, "{name}");
        }
        for name in ["boot_mouse", "touchscreen", "combo"] {
            let summary = run_seed(name);
            assert!(summary.pointer && summary.reports > 0, "{name} {summary:?}");
            assert!(summary.events > 0, "{name} {summary:?}");
        }
        assert!(!run_seed("boot_keyboard").pointer);
    }

    #[test]
    fn invalid_inputs() {
        for data in [&[][..], &[1], &[63, 15], &[0, 0, 0xff], &[63, 15, 1, 2, 3]] {
            run(data);
        }
    }

    #[test]
    fn naive_values() {
        let mut descriptor = descriptors::BOOT_MOUSE.to_vec();
        descriptor.reverse();
        let reports = parse_report(descriptor).unwrap();
        let axes = &reports[&0].items[1];
        assert_eq!(naive_value(axes, 0, &[0, 5, 0xfb]), Some(5));
        assert_eq!(naive_value(axes, 1, &[0, 5, 0xfb]), Some(-5));
        assert_eq!(naive_value(axes, 1, &[0, 5]), None);
    }
}
