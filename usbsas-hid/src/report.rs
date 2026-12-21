//! HID report descriptor parsing, report decoding and translation to `uinput`
//! events. Descriptors and reports come from the device, which is untrusted.

use crate::uinput;
use std::{collections::BTreeMap, io::Error};

/// Number of physical buttons forwarded to the virtual device.
/// 1 is left click only, set 3 to add right click and wheel.
const FORWARDED_BUTTONS: usize = 1;

/// uinput code of each forwarded button, in HID declaration order.
const BUTTON_CODES: [u16; 3] = [uinput::BTN_LEFT, uinput::BTN_RIGHT, uinput::BTN_MIDDLE];

const _: () = assert!(FORWARDED_BUTTONS <= BUTTON_CODES.len());

const MAX_REPORT_COUNT: usize = 2048;

bitfield::bitfield! {
    struct ItemHdr([u8]);
    impl Debug;
    u8;
    bsize, _: 1, 0;
    btype, _: 3, 2;
    btag, _: 7, 4;

}

/// Read the data of a short item, `size` is its `bSize` field (0, 1, 2 or 4
/// bytes). `buffer` is the reversed descriptor.
fn get_item_value_u32(size: u8, buffer: &mut Vec<u8>) -> Result<u32, Error> {
    let len = match size {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => return Err(Error::other(format!("Invalid item size {size}"))),
    };
    let mut value = 0u32;
    for index in 0..len {
        let byte = buffer
            .pop()
            .ok_or_else(|| Error::other("Buffer too short"))?;
        value |= u32::from(byte) << (8 * index);
    }
    Ok(value)
}

/// Interpret the data of a short item as a signed value.
fn signed_item_value(value: u32, size: u8) -> i32 {
    match size {
        1 => i32::from(value as u8 as i8),
        2 => i32::from(value as u16 as i16),
        _ => value as i32,
    }
}

fn gen_space(indent: usize) -> String {
    "    ".repeat(indent)
}

fn parse_items_attr(value: u32) -> (CoordinateState,) {
    let coordstate = if value & 0b0000_0100 == 0 {
        CoordinateState::Abs
    } else {
        CoordinateState::Rel
    };
    (coordstate,)
}

fn parse_items_attr_to_str(value: u32) -> String {
    let mut specs = vec![];

    if value & 0b0000_0001 == 0 {
        specs.push("Data")
    } else {
        specs.push("Cst")
    }

    if value & 0b0000_0010 == 0 {
        specs.push("Array")
    } else {
        specs.push("Var")
    }

    if value & 0b0000_0100 == 0 {
        specs.push("Abs")
    } else {
        specs.push("Rel")
    }
    /*
    if value & 0b0000_1000 == 0 {
        specs.push("NoWrap")
    } else {
        specs.push("Wrap")
    }

    if value & 0b0001_0000 == 0 {
        specs.push("Lin")
    } else {
        specs.push("NonLin")
    }
     */
    specs.join(",")
}

/// Usages of the Generic Desktop page.
#[derive(Debug, Clone, std::cmp::PartialEq)]
pub enum HidUsageGenericDesktop {
    Pointer,
    Mouse,
    Reserved,
    Joystick,
    Game,
    Keyboard,
    Keypad,
    MultiAxisController,
    TabletPCSystemControls,
    X,
    Y,
    Z,
    Rx,
    Ry,
    Rz,
    Slider,
    Dial,
    Wheel,
    HatSwitch,
    CountedBuffer,
    ByteCount,
    MotionWakeup,
    Start,
    Select,
    Vx,
    Vy,
    Vz,

    Unknown(u16),
}

impl HidUsageGenericDesktop {
    fn from_value(value: u16) -> HidUsageGenericDesktop {
        match value {
            0x01 => HidUsageGenericDesktop::Pointer,
            0x02 => HidUsageGenericDesktop::Mouse,
            0x03 => HidUsageGenericDesktop::Reserved,
            0x04 => HidUsageGenericDesktop::Joystick,
            0x05 => HidUsageGenericDesktop::Game,
            0x06 => HidUsageGenericDesktop::Keyboard,
            0x07 => HidUsageGenericDesktop::Keypad,
            0x08 => HidUsageGenericDesktop::MultiAxisController,
            0x09 => HidUsageGenericDesktop::TabletPCSystemControls,
            0x30 => HidUsageGenericDesktop::X,
            0x31 => HidUsageGenericDesktop::Y,
            0x32 => HidUsageGenericDesktop::Z,
            0x33 => HidUsageGenericDesktop::Rx,
            0x34 => HidUsageGenericDesktop::Ry,
            0x35 => HidUsageGenericDesktop::Rz,
            0x36 => HidUsageGenericDesktop::Slider,
            0x37 => HidUsageGenericDesktop::Dial,
            0x38 => HidUsageGenericDesktop::Wheel,
            0x39 => HidUsageGenericDesktop::HatSwitch,
            0x3A => HidUsageGenericDesktop::CountedBuffer,
            0x3B => HidUsageGenericDesktop::ByteCount,
            0x3C => HidUsageGenericDesktop::MotionWakeup,
            0x3D => HidUsageGenericDesktop::Start,
            0x3E => HidUsageGenericDesktop::Select,
            0x40 => HidUsageGenericDesktop::Vx,
            0x41 => HidUsageGenericDesktop::Vy,
            0x42 => HidUsageGenericDesktop::Vz,
            value => HidUsageGenericDesktop::Unknown(value),
        }
    }
}

/// Usages of the Digitizer page.
#[derive(Debug, Clone, std::cmp::PartialEq)]
pub enum HidUsageDigitizer {
    Digitizer,
    Pen,
    LightPen,
    TouchScreen,
    TouchPad,
    WhiteBoard,
    CoordinateMeasuringMachine,
    ThreeDDigitizer,
    StereoPlotter,
    ArticulatedArm,
    Armature,
    MultiplePointDigitizer,
    FreeSpaceWand,
    Stylus,
    Puck,
    Finger,
    TipPressure,
    BarrelPressure,
    InRange,
    Touch,
    Untouch,
    Tap,
    Quality,
    DataValid,
    TransducerIndex,
    TabletFunctionKeys,
    ProgramChangeKeys,
    BatteryStrength,
    Invert,
    XTilt,
    YTilt,
    Azimuth,
    Altitude,
    Twist,
    TipSwitch,
    SecondaryTipSwitch,
    BarrelSwitch,
    Eraser,
    TabletPick,

    ContactIdentifier,
    DeviceMode,
    DeviceIdentifier,

    Unknown(u16),
}

impl HidUsageDigitizer {
    fn from_value(value: u16) -> HidUsageDigitizer {
        match value {
            0x01 => HidUsageDigitizer::Digitizer,
            0x02 => HidUsageDigitizer::Pen,
            0x03 => HidUsageDigitizer::LightPen,
            0x04 => HidUsageDigitizer::TouchScreen,
            0x05 => HidUsageDigitizer::TouchPad,
            0x06 => HidUsageDigitizer::WhiteBoard,
            0x07 => HidUsageDigitizer::CoordinateMeasuringMachine,
            0x08 => HidUsageDigitizer::ThreeDDigitizer,
            0x09 => HidUsageDigitizer::StereoPlotter,
            0x0A => HidUsageDigitizer::ArticulatedArm,
            0x0B => HidUsageDigitizer::Armature,
            0x0C => HidUsageDigitizer::MultiplePointDigitizer,
            0x0D => HidUsageDigitizer::FreeSpaceWand,
            0x20 => HidUsageDigitizer::Stylus,
            0x21 => HidUsageDigitizer::Puck,
            0x22 => HidUsageDigitizer::Finger,
            0x30 => HidUsageDigitizer::TipPressure,
            0x31 => HidUsageDigitizer::BarrelPressure,
            0x32 => HidUsageDigitizer::InRange,
            0x33 => HidUsageDigitizer::Touch,
            0x34 => HidUsageDigitizer::Untouch,
            0x35 => HidUsageDigitizer::Tap,
            0x36 => HidUsageDigitizer::Quality,
            0x37 => HidUsageDigitizer::DataValid,
            0x38 => HidUsageDigitizer::TransducerIndex,
            0x39 => HidUsageDigitizer::TabletFunctionKeys,
            0x3A => HidUsageDigitizer::ProgramChangeKeys,
            0x3B => HidUsageDigitizer::BatteryStrength,
            0x3C => HidUsageDigitizer::Invert,
            0x3D => HidUsageDigitizer::XTilt,
            0x3E => HidUsageDigitizer::YTilt,
            0x3F => HidUsageDigitizer::Azimuth,
            0x40 => HidUsageDigitizer::Altitude,
            0x41 => HidUsageDigitizer::Twist,
            0x42 => HidUsageDigitizer::TipSwitch,
            0x43 => HidUsageDigitizer::SecondaryTipSwitch,
            0x44 => HidUsageDigitizer::BarrelSwitch,
            0x45 => HidUsageDigitizer::Eraser,
            0x46 => HidUsageDigitizer::TabletPick,
            0x51 => HidUsageDigitizer::ContactIdentifier,
            0x52 => HidUsageDigitizer::DeviceMode,
            0x53 => HidUsageDigitizer::DeviceIdentifier,
            value => HidUsageDigitizer::Unknown(value),
        }
    }
}

/// Usage of a field, depending on its usage page.
#[derive(Debug, Clone, std::cmp::PartialEq)]
pub enum HidUsage {
    GenericDesktop(HidUsageGenericDesktop),
    Consumer(u16),
    Digitizer(HidUsageDigitizer),
    Unknown(u16),
}

/// HID usage pages (HID Usage Tables specification).
#[derive(Debug, Clone)]
pub enum HidUsagePage {
    GenericDesktopControls,
    SimulationControls,
    VRControls,
    SportControls,
    GameControls,
    GenericDeviceControls,
    KeyboardKeypad,
    LEDs,
    Button,
    Ordinal,
    Telephony,
    Consumer,
    Digitizer,
    Reserved,
    PIDPage,
    Unicode,
    Vendor,
    Unknown(u32),
}

impl HidUsagePage {
    fn from_value(value: u32) -> HidUsagePage {
        match value {
            0x01 => HidUsagePage::GenericDesktopControls,
            0x02 => HidUsagePage::SimulationControls,
            0x03 => HidUsagePage::VRControls,
            0x04 => HidUsagePage::SportControls,
            0x05 => HidUsagePage::GameControls,
            0x06 => HidUsagePage::GenericDeviceControls,
            0x07 => HidUsagePage::KeyboardKeypad,
            0x08 => HidUsagePage::LEDs,
            0x09 => HidUsagePage::Button,
            0x0A => HidUsagePage::Ordinal,
            0x0B => HidUsagePage::Telephony,
            0x0C => HidUsagePage::Consumer,
            0x0D => HidUsagePage::Digitizer,
            0x0E => HidUsagePage::Reserved,
            0x0F => HidUsagePage::PIDPage,
            0x10 => HidUsagePage::Unicode,
            0xFF00 => HidUsagePage::Vendor,
            value => HidUsagePage::Unknown(value),
        }
    }
}

/// Whether an axis is absolute (touch screen) or relative (mouse).
#[derive(Debug, Clone, PartialEq)]
pub enum CoordinateState {
    Abs,
    Rel,
}

/// Main items decoded.
#[derive(Debug, Clone, std::cmp::PartialEq)]
pub enum HidItemType {
    Input,
    Feature,
}

/// An INPUT or FEATURE item: `count` fields of `size` bits.
#[derive(Debug, Clone)]
pub struct HidItem {
    /// Position of the first field in the report, in bits
    pub offset: usize,
    pub usage_page: HidUsagePage,
    pub usage: Vec<HidUsage>,
    pub logical_min: i32,
    pub logical_max: i32,
    pub coordinatestate: CoordinateState,
    pub count: usize,
    pub size: u8,
    pub itemtype: HidItemType,
}

impl HidItem {
    /// Value of field `index` in a report, signed if the logical minimum is
    /// negative.
    pub fn get_value(&self, index: usize, buffer: &[u8]) -> Result<i32, Error> {
        if self.logical_min < 0 {
            match self.size {
                size @ 1..=8 => get_i8(
                    buffer,
                    ((self.offset + index * self.size as usize) / 8) as u32,
                    ((self.offset + index * self.size as usize) % 8) as u32,
                    size.into(),
                )
                .map(|value| value as i32),
                size @ 9..=16 => get_i16(
                    buffer,
                    ((self.offset + index * self.size as usize) / 8) as u32,
                    ((self.offset + index * self.size as usize) % 8) as u32,
                    size.into(),
                )
                .map(|value| value as i32),
                _ => Err(Error::other(format!("Unsupported size for {self:?}"))),
            }
        } else {
            match self.size {
                size @ 1..=8 => get_u8(
                    buffer,
                    ((self.offset + index * self.size as usize) / 8) as u32,
                    ((self.offset + index * self.size as usize) % 8) as u32,
                    size.into(),
                )
                .map(|value| value as i32),
                size @ 9..=16 => get_u16(
                    buffer,
                    ((self.offset + index * self.size as usize) / 8) as u32,
                    ((self.offset + index * self.size as usize) % 8) as u32,
                    size.into(),
                )
                .map(|value| value as i32),
                _ => Err(Error::other(format!("Unsupported size for {self:?}"))),
            }
        }
    }
}

/// Items of a report ID and its sizes, in bits, including the report ID byte.
/// Input and feature reports sharing an ID are distinct reports: their items
/// have their own offsets.
#[derive(Debug, Clone)]
pub struct Report {
    pub items: Vec<HidItem>,
    pub input_bits: usize,
    pub feature_bits: usize,
}

impl Report {
    fn new(report_id: u32) -> Report {
        let header = if report_id == 0 { 0 } else { 8 };
        Report {
            items: vec![],
            input_bits: header,
            feature_bits: header,
        }
    }
}

/// Reports by ID (0 if the device doesn't use report IDs). Not a `HashMap`:
/// it's built under seccomp, which doesn't allow `getrandom`.
pub type Reports = BTreeMap<u32, Report>;

/// Global items, saved by PUSH and restored by POP.
#[derive(Debug, Clone, Default)]
struct GlobalState {
    usage_page: Option<HidUsagePage>,
    logical_min: Option<i32>,
    logical_max: Option<i32>,
    report_size: Option<usize>,
    report_count: Option<usize>,
    report_id: u32,
}

/// Prefix of a long item (bTag 0xF, bType 3, bSize 2).
const LONG_ITEM_PREFIX: u8 = 0xFE;

/// Add an INPUT or FEATURE main item to its report.
fn add_data_item(
    reports: &mut Reports,
    globals: &GlobalState,
    usages: &[HidUsage],
    value: u32,
    itemtype: HidItemType,
    in_keyboard: bool,
) -> Result<(), Error> {
    let (Some(count), Some(size)) = (globals.report_count, globals.report_size) else {
        return Err(Error::other(format!(
            "Report size or Report count not set {:?}",
            (globals.report_count, globals.report_size)
        )));
    };
    if count > MAX_REPORT_COUNT {
        return Err(Error::other(format!("Strange report count {count:?}")));
    }
    if size > 32 {
        return Err(Error::other(format!("Strange report size {size:?}")));
    }

    let report = reports
        .entry(globals.report_id)
        .or_insert_with(|| Report::new(globals.report_id));
    let bits = match itemtype {
        HidItemType::Input => &mut report.input_bits,
        HidItemType::Feature => &mut report.feature_bits,
    };
    let offset = *bits;
    *bits += count * size;

    // Skip padding and constant fields (like the kernel does), and everything
    // declared by a keyboard
    if count == 0 || size == 0 || value & 0b1 != 0 || in_keyboard {
        return Ok(());
    }

    report.items.push(HidItem {
        offset,
        usage_page: globals
            .usage_page
            .clone()
            .ok_or_else(|| Error::other("No usage page"))?,
        usage: usages.to_vec(),
        logical_min: globals
            .logical_min
            .ok_or_else(|| Error::other("No logical min"))?,
        logical_max: globals
            .logical_max
            .ok_or_else(|| Error::other("No logical max"))?,
        coordinatestate: parse_items_attr(value).0,
        count,
        size: size as u8,
        itemtype,
    });
    Ok(())
}

/// Parse a HID report descriptor (`buffer` is reversed, the next item is at
/// its end). The device is untrusted: malformed descriptors are errors, never
/// panics.
pub fn parse_report(mut buffer: Vec<u8>) -> Result<Reports, Error> {
    let mut reports = Reports::new();
    let mut globals = GlobalState::default();
    let mut globals_stack: Vec<GlobalState> = vec![];
    let mut usages = vec![];
    // Open collections: whether each one is (inside) a keyboard collection
    let mut collections: Vec<bool> = vec![];
    let mut report_ids_used = false;

    while let Some(prefix) = buffer.pop() {
        if prefix == LONG_ITEM_PREFIX {
            // Long items are reserved, skip them
            let size = buffer
                .pop()
                .ok_or_else(|| Error::other("Buffer too short"))?;
            let _tag = buffer
                .pop()
                .ok_or_else(|| Error::other("Buffer too short"))?;
            let size = usize::from(size);
            if buffer.len() < size {
                return Err(Error::other("Buffer too short"));
            }
            buffer.truncate(buffer.len() - size);
            log::debug!("Skipped long item of {size} bytes");
            continue;
        }

        let item = ItemHdr([prefix]);
        let value = get_item_value_u32(item.bsize(), &mut buffer)?;
        let indent = collections.len();

        match (item.btype(), item.btag()) {
            // Main items
            (0, 0b1000) => {
                // INPUT
                let specs = parse_items_attr_to_str(value);
                log::debug!("{}INPUT({value}) ({specs})", gen_space(indent));
                add_data_item(
                    &mut reports,
                    &globals,
                    &usages,
                    value,
                    HidItemType::Input,
                    collections.last().copied().unwrap_or(false),
                )?;
                usages.clear();
            }
            (0, 0b1001) => {
                // OUTPUT
                log::debug!("{}OUTPUT({})", gen_space(indent), value);
                usages.clear();
            }
            (0, 0b1010) => {
                // COLLECTION
                let description = match value {
                    0x00 => "Physical".to_string(),
                    0x01 => "Application".to_string(),
                    0x02 => "Logical".to_string(),
                    0x03 => "Report".to_string(),
                    0x04 => "Named Array".to_string(),
                    0x05 => "Usage Switch".to_string(),
                    0x06 => "Usage Modified".to_string(),
                    value => format!("Unknown: {value}"),
                };
                log::debug!("{}Collection({})", gen_space(indent), description);
                let keyboard = collections.last().copied().unwrap_or(false)
                    || usages.iter().any(|usage| {
                        matches!(
                            usage,
                            HidUsage::GenericDesktop(
                                HidUsageGenericDesktop::Keyboard | HidUsageGenericDesktop::Keypad
                            )
                        )
                    });
                collections.push(keyboard);
                usages.clear();
            }
            (0, 0b1011) => {
                // FEATURE
                let specs = parse_items_attr_to_str(value);
                log::debug!("{}Feature({value:?}) ({specs})", gen_space(indent));
                add_data_item(
                    &mut reports,
                    &globals,
                    &usages,
                    value,
                    HidItemType::Feature,
                    collections.last().copied().unwrap_or(false),
                )?;
                usages.clear();
            }
            (0, 0b1100) => {
                // END_COLLECTION
                if item.bsize() != 0 {
                    return Err(Error::other("END_COLLECTION size must be 0"));
                };
                collections
                    .pop()
                    .ok_or_else(|| Error::other("END_COLLECTION without COLLECTION"))?;
                log::debug!("{}END_COLLECTION()", gen_space(collections.len()));
            }

            // Global items
            (1, 0b0000) => {
                // USAGE_PAGE
                let usage_page = HidUsagePage::from_value(value);
                log::debug!("{}Usage_Page({usage_page:?})", gen_space(indent));
                globals.usage_page = Some(usage_page);
            }
            (1, 0b0001) => {
                // LOGICAL_MINIMUM
                let value = signed_item_value(value, item.bsize());
                log::debug!("{}LOGICAL_MINIMUM({})", gen_space(indent), value);
                globals.logical_min = Some(value);
            }
            (1, 0b0010) => {
                // LOGICAL_MAXIMUM
                let value = signed_item_value(value, item.bsize());
                log::debug!("{}LOGICAL_MAXIMUM({})", gen_space(indent), value);
                globals.logical_max = Some(value);
            }
            (1, 0b0011) => {
                // PHYSICAL_MINIMUM
                let value = signed_item_value(value, item.bsize());
                log::debug!("{}PHYSICAL_MINIMUM({})", gen_space(indent), value);
            }
            (1, 0b0100) => {
                // PHYSICAL_MAXIMUM
                let value = signed_item_value(value, item.bsize());
                log::debug!("{}PHYSICAL_MAXIMUM({})", gen_space(indent), value);
            }
            (1, 0b0101) => {
                // UNIT_EXPONENT
                log::debug!("{}UNIT_EXPONENT({value})", gen_space(indent));
            }
            (1, 0b0110) => {
                // UNIT
                log::debug!("{}UNIT({value:#x})", gen_space(indent));
            }
            (1, 0b0111) => {
                // REPORT_SIZE
                log::debug!("{}REPORT_SIZE({})", gen_space(indent), value);
                globals.report_size = Some(value as usize);
            }
            (1, 0b1000) => {
                // REPORT_ID
                log::debug!("{}REPORT_ID({:?})", gen_space(indent), value);
                if value == 0 || value > u32::from(u8::MAX) {
                    return Err(Error::other(format!("Invalid report ID {value}")));
                }
                globals.report_id = value;
                report_ids_used = true;
            }
            (1, 0b1001) => {
                // REPORT_COUNT
                log::debug!("{}REPORT_COUNT({})", gen_space(indent), value);
                globals.report_count = Some(value as usize);
            }
            (1, 0b1010) => {
                // PUSH
                log::debug!("{}PUSH", gen_space(indent));
                globals_stack.push(globals.clone());
            }
            (1, 0b1011) => {
                // POP
                log::debug!("{}POP", gen_space(indent));
                globals = globals_stack
                    .pop()
                    .ok_or_else(|| Error::other("POP without PUSH"))?;
            }

            // Local items
            (2, 0b0000) => {
                // USAGE
                let (usage_page, id) = if item.bsize() == 3 {
                    (Some(HidUsagePage::from_value(value >> 16)), value as u16)
                } else {
                    (globals.usage_page.clone(), value as u16)
                };
                let usage = match usage_page {
                    Some(HidUsagePage::GenericDesktopControls) => {
                        HidUsage::GenericDesktop(HidUsageGenericDesktop::from_value(id))
                    }
                    Some(HidUsagePage::Consumer) => HidUsage::Consumer(id),
                    Some(HidUsagePage::Digitizer) => {
                        HidUsage::Digitizer(HidUsageDigitizer::from_value(id))
                    }
                    _ => HidUsage::Unknown(id),
                };
                log::debug!("{}Usage({:?})", gen_space(indent), usage);
                usages.push(usage);
            }
            (2, 0b0001) => {
                // USAGE_MINIMUM
                log::debug!("{}USAGE_MINIMUM({})", gen_space(indent), value);
            }
            (2, 0b0010) => {
                // USAGE_MAXIMUM
                log::debug!("{}USAGE_MAXIMUM({})", gen_space(indent), value);
            }

            (btype, btag) => {
                // Designators, strings, delimiters and reserved items aren't
                // needed to decode pointers
                log::debug!(
                    "{}Ignored item type {btype} tag {btag:#b} ({value})",
                    gen_space(indent)
                );
            }
        }
    }

    if !collections.is_empty() {
        return Err(Error::other("Unbalanced collections"));
    }

    reports.retain(|_, report| !report.items.is_empty());

    if report_ids_used && reports.contains_key(&0) {
        return Err(Error::other("Items declared before the first report ID"));
    }

    for (report_id, report) in reports.iter() {
        if !report.input_bits.is_multiple_of(8) {
            return Err(Error::other(format!(
                "Size of report {report_id} is not a multiple of 8"
            )));
        }
        log::debug!(
            "Report {report_id} input size: {}, feature size: {}",
            report.input_bits / 8,
            report.feature_bits.div_ceil(8)
        );
        for item in report.items.iter() {
            log::debug!("    {item:?}");
        }
    }

    Ok(reports)
}

fn get_u8(
    buffer: &[u8],
    mut byte_offset: u32,
    mut bit_offset: u32,
    length: u32,
) -> Result<u8, Error> {
    if length == 0 {
        return Err(Error::other("bad len"));
    }

    if length > 8 {
        return Err(Error::other("out of range"));
    }

    // Ensure that we stay within the vector
    if (buffer.len() as u32 * 8) < byte_offset * 8 + bit_offset + length {
        return Err(Error::other("out of range"));
    }

    byte_offset += bit_offset / 8;
    bit_offset %= 8;

    if bit_offset + length <= 8 {
        let mut copy: u8 = buffer[byte_offset as usize];
        // Clear the high bits
        copy <<= 8 - (bit_offset + length);
        copy >>= 8 - length;
        Ok(copy)
    } else {
        // The range of bits spans over 2 bytes (not more)
        // Copy the first byte
        let copy2: u8 = buffer[byte_offset as usize];

        // Now copy the second bytes
        let copy1: u8 = buffer[byte_offset as usize + 1];

        // Copy that into a bigger variable type
        let mut copy1_as_u16: u16 = copy1 as u16;

        // Shift 8 bits to the left, since these are the first 2 of 3 bytes
        copy1_as_u16 <<= 8;

        // Logical OR these two to get the original 2 bytes
        let mut result = copy1_as_u16 | (copy2 as u16);

        // From now on, process like the normal case above
        result <<= 16 - (bit_offset + length);
        result >>= 16 - length;
        Ok(result as u8)
    }
}

fn get_i8(
    buffer: &[u8],
    mut byte_offset: u32,
    mut bit_offset: u32,
    length: u32,
) -> Result<i8, Error> {
    if length == 0 {
        return Err(Error::other("bad len"));
    }

    if length > 8 {
        return Err(Error::other("out of range"));
    }

    // Ensure that we stay within the vector
    if (buffer.len() as u32 * 8) < byte_offset * 8 + bit_offset + length {
        return Err(Error::other("out of range"));
    }

    byte_offset += bit_offset / 8;
    bit_offset %= 8;

    if bit_offset + length <= 8 {
        let byte = buffer[byte_offset as usize];
        let mut value = byte;
        // Clear the high bits
        value <<= 8 - (bit_offset + length);
        value >>= 8 - length;
        if length < 8 && value & (1 << (length - 1)) != 0 {
            value |= 0xffu8.wrapping_shl(length);
        }
        Ok(value as i8)
    } else {
        // The range of bits spans over 2 bytes (not more)
        let byte2: u8 = buffer[byte_offset as usize];
        let byte1: u8 = buffer[byte_offset as usize + 1];

        let mut value: u16 = ((byte1 as u16) << 8) | (byte2 as u16);

        value <<= 16 - (bit_offset + length);
        value >>= 16 - length;
        if length < 8 && value & (1 << (length - 1)) != 0 {
            value |= 0xffffu16.wrapping_shl(length);
        }
        Ok(value as i8)
    }
}

fn get_i16(
    buffer: &[u8],
    mut byte_offset: u32,
    mut bit_offset: u32,
    length: u32,
) -> Result<i16, Error> {
    if length == 0 {
        return Err(Error::other("bad len"));
    };

    if length > 16 {
        return Err(Error::other("out of range"));
    }

    // Ensure that we stay within the vector
    if (buffer.len() as u32 * 8) < byte_offset * 8 + bit_offset + length {
        return Err(Error::other("out of range"));
    }

    byte_offset += bit_offset / 8;
    bit_offset %= 8;

    if bit_offset + length <= 8 {
        let byte = buffer[byte_offset as usize];
        let mut value = byte as u16;

        // Clear the high bits
        value <<= 16 - (bit_offset + length);
        value >>= 16 - length;
        if length < 16 && value & (1 << (length - 1)) != 0 {
            value |= 0xffffu16.wrapping_shl(length);
        }
        Ok(value as i16)
    } else if bit_offset + length <= 16 {
        let byte2 = buffer[byte_offset as usize] as u16;
        let byte1 = buffer[byte_offset as usize + 1] as u16;

        let mut value = (byte1 << 8) | byte2;

        // Clear the high bits
        value <<= 16 - (bit_offset + length);
        value >>= 16 - length;
        if length < 16 && value & (1 << (length - 1)) != 0 {
            value |= 0xffffu16.wrapping_shl(length);
        }
        Ok(value as i16)
    } else {
        // The range of bits spans over 3 bytes (not more)
        let byte3 = buffer[byte_offset as usize];
        let byte2 = buffer[byte_offset as usize + 1];
        let byte1 = buffer[byte_offset as usize + 2];

        let mut value = ((byte1 as u32) << 16) | ((byte2 as u32) << 8) | (byte3 as u32);

        value <<= 32 - (bit_offset + length);
        value >>= 32 - length;
        if length < 16 && value & (1 << (length - 1)) != 0 {
            value |= 0xffffffffu32.wrapping_shl(length);
        }
        Ok(value as i16)
    }
}

fn get_u16(
    buffer: &[u8],
    mut byte_offset: u32,
    mut bit_offset: u32,
    length: u32,
) -> Result<u16, Error> {
    if length == 0 {
        return Err(Error::other("bad len"));
    };

    if length > 16 {
        return Err(Error::other("out of range"));
    }
    // Ensure that we stay within the vector
    if (buffer.len() as u32 * 8) < byte_offset * 8 + bit_offset + length {
        return Err(Error::other("out of range"));
    }

    byte_offset += bit_offset / 8;
    bit_offset -= (bit_offset / 8) * 8;

    if bit_offset + length <= 8 {
        let byte = buffer[byte_offset as usize];
        let mut value = byte as u16;

        // Clear the high bits
        value <<= 16 - (bit_offset + length);
        value >>= 16 - length;
        Ok(value)
    } else if bit_offset + length <= 16 {
        let byte2 = buffer[byte_offset as usize] as u16;
        let byte1 = buffer[byte_offset as usize + 1] as u16;

        let mut value = (byte1 << 8) | byte2;

        // Clear the high bits
        value <<= 16 - (bit_offset + length);
        value >>= 16 - length;
        Ok(value)
    } else {
        // The range of bits spans over 3 bytes (not more)
        let byte3 = buffer[byte_offset as usize];
        let byte2 = buffer[byte_offset as usize + 1];
        let byte1 = buffer[byte_offset as usize + 2];

        let mut value = ((byte1 as u32) << 16) | ((byte2 as u32) << 8) | (byte3 as u32);

        value <<= 32 - (bit_offset + length);
        value >>= 32 - length;
        Ok(value as u16)
    }
}

/// Kind of pointer emulated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerKind {
    /// Relative pointer (mouse), reported with `REL_X`/`REL_Y`.
    Mouse,
    /// Absolute pointer (touch screen), reported with `ABS_X`/`ABS_Y`.
    Touchscreen,
}

/// What the physical device is able to report, deduced from its report
/// descriptor. It tells which capabilities the virtual device must declare.
#[derive(Debug)]
pub struct PointerProfile {
    pub kind: PointerKind,
    abs_x: Option<uinput::AbsRange>,
    abs_y: Option<uinput::AbsRange>,
    wheel: bool,
    buttons: usize,
}

impl PointerProfile {
    /// Walks the parsed input items looking for the axes and buttons we know
    /// how to translate.
    pub fn from_reports(reports: &Reports) -> Result<Self, Error> {
        let mut abs_x = None;
        let mut abs_y = None;
        let mut relative = false;
        let mut wheel = false;
        let mut buttons = 0;

        fn set_abs(axis: &mut Option<uinput::AbsRange>, item: &HidItem) {
            if item.logical_max <= item.logical_min {
                log::warn!("Ignoring absolute axis with empty range: {item:?}");
                return;
            }
            let range = uinput::AbsRange {
                min: item.logical_min,
                max: item.logical_max,
            };
            match axis {
                None => *axis = Some(range),
                Some(previous) => {
                    if previous.min != range.min || previous.max != range.max {
                        log::warn!(
                            "Ignoring conflicting absolute range {range:?}, keeping {previous:?}"
                        );
                    }
                }
            }
        }

        for report in reports.values() {
            for item in &report.items {
                if item.itemtype != HidItemType::Input {
                    continue;
                }
                match item.usage_page {
                    HidUsagePage::Button => {
                        if item.size == 1 {
                            buttons = buttons.max(item.count);
                        }
                    }
                    HidUsagePage::GenericDesktopControls => {
                        for usage in &item.usage {
                            match (usage, &item.coordinatestate) {
                                (
                                    HidUsage::GenericDesktop(HidUsageGenericDesktop::X),
                                    CoordinateState::Abs,
                                ) => set_abs(&mut abs_x, item),
                                (
                                    HidUsage::GenericDesktop(HidUsageGenericDesktop::Y),
                                    CoordinateState::Abs,
                                ) => set_abs(&mut abs_y, item),
                                (
                                    HidUsage::GenericDesktop(
                                        HidUsageGenericDesktop::X | HidUsageGenericDesktop::Y,
                                    ),
                                    CoordinateState::Rel,
                                ) => relative = true,
                                (
                                    HidUsage::GenericDesktop(HidUsageGenericDesktop::Wheel),
                                    CoordinateState::Rel,
                                ) => wheel = true,
                                _ => (),
                            }
                        }
                    }
                    _ => (),
                }
            }
        }

        let kind = match (abs_x, abs_y) {
            (Some(_), Some(_)) => {
                if relative {
                    log::warn!("Device reports both absolute and relative axes, using absolute");
                }
                PointerKind::Touchscreen
            }
            _ => {
                if !relative {
                    return Err(Error::other("Device has no supported pointer axis"));
                }
                PointerKind::Mouse
            }
        };

        Ok(PointerProfile {
            kind,
            abs_x,
            abs_y,
            wheel,
            buttons: buttons.min(FORWARDED_BUTTONS),
        })
    }

    /// Describes the virtual device matching this profile.
    pub fn device_builder(&self, vendor: u16, product: u16) -> uinput::VirtualDeviceBuilder {
        let mut builder = match self.kind {
            PointerKind::Mouse => {
                let mut builder = uinput::VirtualDeviceBuilder::new("HID mouse", vendor, product)
                    .prop(uinput::INPUT_PROP_POINTER)
                    .rel(uinput::REL_X)
                    .rel(uinput::REL_Y)
                    .key(uinput::BTN_LEFT);
                if self.wheel {
                    builder = builder.rel(uinput::REL_WHEEL).rel(uinput::REL_HWHEEL);
                }
                for code in BUTTON_CODES.iter().take(self.buttons).skip(1) {
                    builder = builder.key(*code);
                }
                builder
            }
            PointerKind::Touchscreen => {
                let mut builder =
                    uinput::VirtualDeviceBuilder::new("HID touchscreen", vendor, product)
                        .prop(uinput::INPUT_PROP_DIRECT)
                        .key(uinput::BTN_TOUCH)
                        .abs(uinput::ABS_MT_SLOT, uinput::AbsRange { min: 0, max: 1 })
                        .abs(
                            uinput::ABS_MT_TRACKING_ID,
                            uinput::AbsRange {
                                min: 0,
                                max: 0xffff,
                            },
                        );
                if let Some(range) = self.abs_x {
                    builder = builder.abs(uinput::ABS_MT_POSITION_X, range);
                }
                if let Some(range) = self.abs_y {
                    builder = builder.abs(uinput::ABS_MT_POSITION_Y, range);
                }
                builder
            }
        };

        if let Some(range) = self.abs_x {
            builder = builder.abs(uinput::ABS_X, range);
        }
        if let Some(range) = self.abs_y {
            builder = builder.abs(uinput::ABS_Y, range);
        }

        builder
    }
}

/// Find the report describing an input report received from the device. If
/// the device uses report IDs, it's the first byte of the report.
fn get_associated_report<'a>(buffer: &[u8], reports: &'a Reports) -> Result<&'a Report, Error> {
    let report_id = if reports.contains_key(&0) {
        0
    } else {
        u32::from(*buffer.first().ok_or_else(|| Error::other("Empty buffer"))?)
    };

    reports
        .get(&report_id)
        .ok_or_else(|| Error::other(format!("Unknown report ID {report_id}")))
}

/// HID report
#[derive(Debug)]
pub struct ReportState {
    rel_x: i32,
    rel_y: i32,
    wheel: i32,
    hwheel: i32,
    abs_x: Option<i32>,
    abs_y: Option<i32>,
    touch: Option<bool>,
    contact_active: bool,
    buttons: [Option<bool>; FORWARDED_BUTTONS],
    button_index: usize,
}

impl ReportState {
    fn new() -> ReportState {
        ReportState {
            rel_x: 0,
            rel_y: 0,
            wheel: 0,
            hwheel: 0,
            abs_x: None,
            abs_y: None,
            touch: None,
            contact_active: true,
            buttons: [None; FORWARDED_BUTTONS],
            button_index: 0,
        }
    }
}

/// Translates the decoded reports into `uinput` events.
pub struct EventTranslator {
    kind: PointerKind,
    touching: bool,
    tracking_id: i32,
    events: Vec<(u16, u16, i32)>,
}

impl EventTranslator {
    pub fn new(kind: PointerKind) -> EventTranslator {
        EventTranslator {
            kind,
            touching: false,
            tracking_id: 0,
            events: Vec::with_capacity(8),
        }
    }

    /// Events to emit for a decoded report (empty if nothing changed).
    pub fn translate(&mut self, state: &ReportState) -> &[(u16, u16, i32)] {
        self.events.clear();

        match self.kind {
            PointerKind::Mouse => {
                for (code, value) in [
                    (uinput::REL_X, state.rel_x),
                    (uinput::REL_Y, state.rel_y),
                    (uinput::REL_WHEEL, state.wheel),
                    (uinput::REL_HWHEEL, state.hwheel),
                ] {
                    if value != 0 {
                        self.events.push((uinput::EV_REL, code, value));
                    }
                }

                for (index, pressed) in state.buttons.iter().enumerate() {
                    if let Some(pressed) = pressed {
                        self.events.push((
                            uinput::EV_KEY,
                            BUTTON_CODES[index],
                            i32::from(*pressed),
                        ));
                    }
                }
            }
            PointerKind::Touchscreen => {
                // Some touch panels report the contact as a digitizer tip
                // switch, others as a plain button.
                let touching = state
                    .touch
                    .or_else(|| state.buttons.first().copied().flatten())
                    .unwrap_or(self.touching);

                // Slot 0 is the only contact we forward.
                self.events.push((uinput::EV_ABS, uinput::ABS_MT_SLOT, 0));

                if touching {
                    if !self.touching {
                        // A new contact needs a new tracking id.
                        self.tracking_id = (self.tracking_id + 1) & 0xffff;
                        self.events.push((
                            uinput::EV_ABS,
                            uinput::ABS_MT_TRACKING_ID,
                            self.tracking_id,
                        ));
                    }
                    // Coordinates are only meaningful while the surface is
                    // touched, a finger up keeps the last known position.
                    if let Some(value) = state.abs_x {
                        self.events
                            .push((uinput::EV_ABS, uinput::ABS_MT_POSITION_X, value));
                        self.events.push((uinput::EV_ABS, uinput::ABS_X, value));
                    }
                    if let Some(value) = state.abs_y {
                        self.events
                            .push((uinput::EV_ABS, uinput::ABS_MT_POSITION_Y, value));
                        self.events.push((uinput::EV_ABS, uinput::ABS_Y, value));
                    }
                } else if self.touching {
                    self.events
                        .push((uinput::EV_ABS, uinput::ABS_MT_TRACKING_ID, -1));
                }

                if touching != self.touching {
                    self.events
                        .push((uinput::EV_KEY, uinput::BTN_TOUCH, i32::from(touching)));
                    self.touching = touching;
                } else if self.events.len() == 1 {
                    self.events.clear();
                }
            }
        }

        &self.events
    }
}

/// Relative axes are reported as a signed offset around the center of their
/// logical range (which is 0 for the usual -127..127 mice).
fn relative_delta(item: &HidItem, value: i32) -> i32 {
    let center = (i64::from(item.logical_max) + i64::from(item.logical_min)) / 2;
    (i64::from(value) - center).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn parse_generic_desktop_control(
    state: &mut ReportState,
    item: &HidItem,
    buffer: &[u8],
) -> Result<(), Error> {
    if item.usage.len() < item.count {
        log::trace!("Item has less usages than fields: {item:?}");
    }
    for (index, usage) in item.usage.iter().take(item.count).enumerate() {
        match usage {
            HidUsage::GenericDesktop(HidUsageGenericDesktop::X) => {
                let value = item.get_value(index, buffer)?;
                log::trace!("value x {value}");
                match item.coordinatestate {
                    CoordinateState::Abs => {
                        if state.contact_active && state.abs_x.is_none() {
                            state.abs_x = Some(value);
                        }
                    }
                    CoordinateState::Rel => {
                        state.rel_x = state.rel_x.saturating_add(relative_delta(item, value))
                    }
                }
            }
            HidUsage::GenericDesktop(HidUsageGenericDesktop::Y) => {
                let value = item.get_value(index, buffer)?;
                log::trace!("value y {value}");
                match item.coordinatestate {
                    CoordinateState::Abs => {
                        if state.contact_active && state.abs_y.is_none() {
                            state.abs_y = Some(value);
                        }
                    }
                    CoordinateState::Rel => {
                        state.rel_y = state.rel_y.saturating_add(relative_delta(item, value))
                    }
                }
            }
            HidUsage::GenericDesktop(HidUsageGenericDesktop::Wheel) => {
                if let CoordinateState::Rel = item.coordinatestate {
                    let value = item.get_value(index, buffer)?;
                    state.wheel = state.wheel.saturating_add(relative_delta(item, value));
                }
            }
            usage => {
                log::trace!("Unsupported item {usage:?}");
            }
        };
    }
    Ok(())
}

fn parse_digitizer(state: &mut ReportState, item: &HidItem, buffer: &[u8]) -> Result<(), Error> {
    log::trace!("item {item:?}");
    for (index, usage) in item.usage.iter().take(item.count).enumerate() {
        log::trace!("item usage {usage:?}");
        match usage {
            HidUsage::Digitizer(HidUsageDigitizer::TipSwitch) => {
                if item.size != 1 {
                    continue;
                }
                let button_value = item.get_value(index, buffer)?;
                log::trace!("tip switch {index} {button_value}");
                let down = button_value != 0;
                state.contact_active = down;
                state.touch = Some(state.touch.unwrap_or(false) || down);
            }
            usage => {
                log::trace!("Unsupported item {usage:?}");
            }
        }
    }
    Ok(())
}

fn parse_button(state: &mut ReportState, item: &HidItem, buffer: &[u8]) -> Result<(), Error> {
    if item.size != 1 {
        return Ok(());
    }
    for index in 0..item.count {
        let button_value = item.get_value(index, buffer)?;
        if state.button_index < FORWARDED_BUTTONS {
            state.buttons[state.button_index] = Some(button_value & 1 != 0);
        }
        state.button_index += 1;
    }
    Ok(())
}

/// Decode an input report received from the device. Reports not matching the
/// descriptor (unknown ID, too short) are errors.
pub fn decode_report(buffer: &[u8], reports: &Reports) -> Result<ReportState, Error> {
    let report = get_associated_report(buffer, reports)?;
    let mut state = ReportState::new();
    for item in report
        .items
        .iter()
        .filter(|item| item.itemtype == HidItemType::Input)
    {
        match &item.usage_page {
            HidUsagePage::Button => parse_button(&mut state, item, buffer)?,
            HidUsagePage::GenericDesktopControls => {
                parse_generic_desktop_control(&mut state, item, buffer)?
            }
            HidUsagePage::Digitizer => parse_digitizer(&mut state, item, buffer)?,
            value => log::trace!("Unknown: {value:?}"),
        }
    }
    Ok(state)
}

/// Usages of the feature report switching a Windows touch screen mode.
const DEVICE_MODE_USAGES: [HidUsage; 2] = [
    HidUsage::Digitizer(HidUsageDigitizer::DeviceMode),
    HidUsage::Digitizer(HidUsageDigitizer::DeviceIdentifier),
];

/// Whether `report` is the device mode feature report.
pub fn is_device_mode_report(report: &Report) -> bool {
    match report.items.as_slice() {
        [item] => {
            item.itemtype == HidItemType::Feature && item.usage.starts_with(&DEVICE_MODE_USAGES)
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "hid_user_tests.rs"]
mod tests;
