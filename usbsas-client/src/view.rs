//! Rendering of the interface.

use crate::{
    Device, FSTYPES, GUI, LANG, LANGS, Message, State, Status,
    components::{
        FOOT_SIZE, HEADER_SIZE, MENU_SIZE, OPT_SIZE, TXT_SIZE, button_numpad, health_dot,
        style_popup, style_primary, style_secondary,
    },
    health,
};
use ::time::OffsetDateTime;
use bytesize::ByteSize;
use iced::{
    Alignment, Color, ContentFit, Length,
    widget::{
        Checkbox, Column, Container, PickList, Row, Space, button, center, container, image,
        mouse_area, opaque, progress_bar, responsive, scrollable, stack,
        svg::{Handle, Svg},
        text,
    },
};
use sysinfo::System;
use usbsas_config::HealthCheck;
use usbsas_proto::common::{FileType, UsbDevice};
use usbsas_utils::log::Escaped;

/// Questions of the FAQ in display order: `faq_<id>` (question) and
/// `faqr_<id>` (answer) in the translations. Some are only displayed if the
/// configuration enables the feature they're about (see `GUI::faq`).
pub(crate) const FAQ: &[&str] = &[
    // about usbsas
    "what",
    "how",
    "antivirus",
    // before the transfer
    "devices",
    "detect",
    "encrypted",
    "which_device",
    "erase",
    "fstype",
    "partition",
    "userid",
    "pin",
    // during the transfer
    "analyzing",
    "unplug",
    // after the transfer
    "missing",
    "rejected",
    "protected",
    "source_clean",
    "source_modified",
    "error",
    "privacy",
    // tools
    "tools",
    "wipe",
];

/// Name coming from a device (or an error that may contain one), untrusted:
/// line breaks, control and bidirectional characters are escaped.
fn escaped(name: &str) -> String {
    Escaped(name).to_string()
}

/// Title and description of a USB device.
fn usb_names(usb: &UsbDevice) -> (String, String) {
    (
        escaped(&usb.description),
        escaped(&format!("{} - {}", usb.manufacturer, usb.serial)),
    )
}

impl GUI {
    /// iced view function. The window is made of a top menu (tools, FAQ,
    /// language, hostname), a body depending on the current `State`, a
    /// button bar (cancel / ok) and a footer (version, health indicator). The
    /// popup of the health checks is displayed over it.
    pub fn view(&self) -> iced::Element<'_, Message> {
        let logo = Container::new(
            Svg::new(Handle::from_memory(include_bytes!(
                "../resources/img/usbsas-logo-b.svg"
            )))
            .content_fit(ContentFit::Contain),
        );

        let mut button_tools = button(self.i18n_txt("tools"));
        let mut button_faq = button(self.i18n_txt("faq"));

        match &self.state {
            State::Init | State::DevSelect => {
                button_tools = button_tools.on_press(Message::Tools);
                button_faq = button_faq.on_press(Message::Faq);
            }
            _ => (),
        }

        let upper_right = {
            let hostname_txt = text(System::host_name().unwrap_or("unknown".into()))
                .color(Color::BLACK)
                .size(TXT_SIZE);
            if let Some(path) = &self.config.menu_img {
                Container::new(
                    Row::new()
                        .push(image(path))
                        .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                        .push(hostname_txt)
                        .align_y(Alignment::Center),
                )
            } else {
                Container::new(hostname_txt)
            }
        };

        let menu = Container::new(
            Column::new()
                .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                .push(
                    Row::new()
                        .height(70)
                        .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                        .push(logo)
                        .push(Space::new().width(Length::Fill).height(Length::Fill))
                        .push(
                            text(self.config.window_title.clone().unwrap_or("USBSAS".into()))
                                .color(Color::BLACK)
                                .size(MENU_SIZE),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fill))
                        .push(button_tools)
                        .push(Space::new().width(Length::Fixed(5.0)).height(Length::Fill))
                        .push(button_faq)
                        .push(Space::new().width(Length::Fixed(5.0)).height(Length::Fill))
                        .push(
                            PickList::new(LANGS, Some(self.lang.clone()), Message::LangSelect)
                                .text_shaping(text::Shaping::Advanced),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fill))
                        .push(upper_right)
                        .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                        .align_y(Alignment::Center),
                )
                .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0))),
        )
        .style(container::rounded_box);

        let main = match &self.state {
            State::Sandbox | State::Connect | State::Init | State::Reload => {
                let txt = if self.comm.is_some() {
                    self.i18n_txt("init")
                } else {
                    self.i18n_txt("loading")
                };
                let pane = if self.comm.is_some() {
                    Container::new(
                        Svg::new(Handle::from_memory(include_bytes!(
                            "../resources/img/init.svg"
                        )))
                        .content_fit(ContentFit::Contain),
                    )
                } else {
                    // Still waiting for usbsas: show loading spinner
                    Container::new(self.spinner.view())
                }
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center);
                let column = Column::new()
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(30.0)))
                    .push(pane)
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        text(txt)
                            .size(MENU_SIZE)
                            .width(Length::Fill)
                            .align_x(Alignment::Center),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(30.0)));
                Container::new(
                    Row::new()
                        .push(Space::new().width(Length::Fixed(30.0)).height(Length::Fill))
                        .push(column)
                        .push(Space::new().width(Length::Fixed(30.0)).height(Length::Fill)),
                )
            }
            State::Error(msg) => {
                let color_red = iced::Color {
                    r: 1.0,
                    g: 0.0,
                    b: 0.0,
                    a: 1.0,
                };
                let col = Column::new()
                    .push(
                        text(self.i18n_txt("error"))
                            .size(HEADER_SIZE)
                            .color(color_red),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(text(escaped(msg)));
                Container::new(col)
            }
            State::Tools => {
                let mut col = Column::new();
                if self.comm.is_some() {
                    col = col
                        .push(
                            button(
                                Column::new()
                                    .push(text(self.i18n_txt("wipe_secure")).size(HEADER_SIZE))
                                    .push(text(self.i18n_txt("wipe_secure_desc")).size(TXT_SIZE)),
                            )
                            .width(Length::Fill)
                            .style(style_secondary)
                            .on_press(Message::Wipe(false)),
                        )
                        .push(
                            button(
                                Column::new()
                                    .push(text(self.i18n_txt("wipe_quick")).size(HEADER_SIZE))
                                    .push(text(self.i18n_txt("wipe_quick_desc")).size(TXT_SIZE)),
                            )
                            .width(Length::Fill)
                            .style(style_secondary)
                            .on_press(Message::Wipe(true)),
                        )
                        .push(
                            button(
                                Column::new()
                                    .push(text(self.i18n_txt("diskimg")).size(HEADER_SIZE))
                                    .push(text(self.i18n_txt("diskimg_desc")).size(TXT_SIZE)),
                            )
                            .width(Length::Fill)
                            .style(style_secondary)
                            .on_press(Message::DiskImg),
                        );
                };
                col = col.push(
                    button(text(self.i18n_txt("sysinfo")).size(HEADER_SIZE))
                        .width(Length::Fill)
                        .style(style_secondary)
                        .on_press(Message::SysInfo),
                );
                Container::new(scrollable(col))
            }
            State::Faq => {
                let mut col = Column::new();
                for (question, answer) in self.faq() {
                    col = col
                        .push(
                            Row::new()
                                .push(
                                    text(question)
                                        .size(HEADER_SIZE)
                                        .width(Length::FillPortion(2)),
                                )
                                .push(
                                    Space::new()
                                        .width(Length::Fixed(15.0))
                                        .height(Length::Shrink),
                                )
                                .push(text(answer).size(HEADER_SIZE).width(Length::FillPortion(4))),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(30.0)));
                }
                Container::new(scrollable(col))
            }
            State::SysInfo => {
                let mut col = Column::new().width(Length::Fill);
                // System
                let uptime_txt = match System::uptime() {
                    Ok(uptime) => {
                        let mut minutes = uptime.div_euclid(60);
                        let seconds = uptime - 60 * minutes;
                        let mut hours = minutes.div_euclid(60);
                        minutes -= hours * 60;
                        let days = hours.div_euclid(24);
                        hours -= days * 24;
                        format!(
                            "up {days} day(s), {hours:2} hour(s), {minutes:2} minute(s), {seconds:2} second(s)"
                        )
                    }
                    Err(_) => "can't get uptime".into(),
                };
                col = col
                    .push(text("System").size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(7.0)))
                    .push(
                        Row::new()
                            .width(Length::Fill)
                            .push(text("Hostname").width(Length::FillPortion(1)))
                            .push(
                                text(System::host_name().unwrap_or("unknown".into()))
                                    .width(Length::FillPortion(4)),
                            ),
                    )
                    .push(
                        Row::new()
                            .width(Length::Fill)
                            .push(text("Time").width(Length::FillPortion(1)))
                            .push(
                                text(if let Ok(time) = time::OffsetDateTime::now_local() {
                                    format!(
                                        "{:2}:{:2}:{:2} - {:2} {} {:4}",
                                        time.hour(),
                                        time.minute(),
                                        time.second(),
                                        time.day(),
                                        time.month(),
                                        time.year()
                                    )
                                } else {
                                    "unknown".into()
                                })
                                .width(Length::FillPortion(4)),
                            ),
                    )
                    .push(
                        Row::new()
                            .width(Length::Fill)
                            .push(text("Uptime").width(Length::FillPortion(1)))
                            .push(text(uptime_txt).width(Length::FillPortion(4))),
                    )
                    .push(
                        Row::new()
                            .width(Length::Fill)
                            .push(text("Load average").width(Length::FillPortion(1)))
                            .push(
                                text(match System::load_average() {
                                    Ok(lavg) => format!("{}%", lavg.one),
                                    Err(_) => "can't get load average".into(),
                                })
                                .width(Length::FillPortion(4)),
                            ),
                    )
                    .push(
                        Row::new()
                            .width(Length::Fill)
                            .push(text("Memory").width(Length::FillPortion(1)))
                            .push(
                                text(match System::new_all() {
                                    Ok(system) => {
                                        format!(
                                            "used: {:5}, free: {:5}, total: {:5}",
                                            ByteSize(system.used_memory()),
                                            ByteSize(system.available_memory()),
                                            ByteSize(system.total_memory())
                                        )
                                    }
                                    Err(_) => "can't get mem info".into(),
                                })
                                .width(Length::FillPortion(4)),
                            ),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(20.0)));

                // Storage
                if let Ok(disks) = sysinfo::Disks::new_with_refreshed_list() {
                    col = col
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(20.0)))
                        .push(text("Storage").size(HEADER_SIZE))
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                        .push(
                            Container::new(
                                Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                            )
                            .style(container::dark),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(7.0)))
                        .push(
                            Row::new()
                                .push(Space::new().width(Length::FillPortion(9)))
                                .push(text("Used").width(Length::FillPortion(2)))
                                .push(text("Free").width(Length::FillPortion(2)))
                                .push(text("Total").width(Length::FillPortion(2))),
                        );

                    for disk in &disks {
                        col = col.push(
                            Row::new()
                                .width(Length::Fill)
                                .push(
                                    text(format!("{}", disk.name().to_string_lossy()))
                                        .width(Length::FillPortion(4)),
                                )
                                .push(
                                    text(format!("{}", disk.mount_point().to_string_lossy()))
                                        .width(Length::FillPortion(4)),
                                )
                                .push(
                                    text(format!("{}", disk.file_system().to_string_lossy()))
                                        .width(Length::FillPortion(1)),
                                )
                                .push(
                                    text(format!(
                                        "{}",
                                        ByteSize(disk.total_space() - disk.available_space())
                                    ))
                                    .width(Length::FillPortion(2)),
                                )
                                .push(
                                    text(format!("{}", ByteSize(disk.available_space())))
                                        .width(Length::FillPortion(2)),
                                )
                                .push(
                                    text(format!("{}", ByteSize(disk.total_space())))
                                        .width(Length::FillPortion(2)),
                                ),
                        )
                    }
                }

                // Network
                //
                if let Ok(networks) = sysinfo::Networks::new_with_refreshed_list() {
                    col = col
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(20.0)))
                        .push(text("Network").size(HEADER_SIZE))
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                        .push(
                            Container::new(
                                Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                            )
                            .style(container::dark),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(7.0)));
                    // HashMap -> BTreeMap to have a sorted list
                    for (name, data) in &networks
                        .iter()
                        .map(|(a, b)| (a.to_str().unwrap_or("unknown"), b))
                        .collect::<std::collections::BTreeMap<&str, &sysinfo::NetworkData>>()
                    {
                        col = col.push({
                            let mut row = Row::new()
                                .push(text(name.to_string()).width(Length::FillPortion(1)));
                            let mut nets = data.ip_networks().to_vec();
                            nets.sort();
                            for ip in nets {
                                row = row.push(
                                    text(format!("{}/{}", ip.addr, ip.prefix))
                                        .width(Length::FillPortion(3)),
                                );
                            }
                            row
                        });
                    }
                };
                Container::new(scrollable(col))
            }
            State::UserID => Container::new(
                text(self.i18n_txt("idreq"))
                    .size(MENU_SIZE)
                    .align_x(Alignment::Center)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .height(Length::Fill),
            ),
            State::DownloadPin => {
                let pin_txt = if let Some(pin) = &self.download_pin {
                    pin
                } else {
                    ""
                };
                let mut col = Column::new()
                    .push(text(self.i18n_txt("askdlpin")).size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(20.0)))
                    .push(
                        Row::new()
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .push(
                                text(pin_txt)
                                    .size(MENU_SIZE)
                                    .align_x(Alignment::Center)
                                    .align_y(Alignment::Center),
                            )
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(1.0))),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(25.0)));

                let row_789 = Row::new()
                    .push(button_numpad("7", Message::UserInput(7)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("8", Message::UserInput(8)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("9", Message::UserInput(9)));
                let row_456 = Row::new()
                    .push(button_numpad("4", Message::UserInput(4)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("5", Message::UserInput(5)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("6", Message::UserInput(6)));
                let row_123 = Row::new()
                    .push(button_numpad("1", Message::UserInput(1)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("2", Message::UserInput(2)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("3", Message::UserInput(3)));
                let row_0 = Row::new()
                    .push(button_numpad("❌", Message::ClearInput(true)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("0", Message::UserInput(0)))
                    .push(Space::new().width(Length::Fixed(10.0)).height(Length::Fill))
                    .push(button_numpad("◀", Message::ClearInput(false)))
                    .align_y(Alignment::Center);

                let digits = Row::new()
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                    .push(
                        Column::new()
                            .push(row_789)
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(row_456)
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(row_123)
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(row_0)
                            .align_x(Alignment::Center),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(1.0)));

                col = col.push(digits.height(Length::FillPortion(4))).push(
                    Space::new()
                        .width(Length::Fill)
                        .height(Length::FillPortion(1)),
                );

                Container::new(col)
            }
            State::DevSelect => {
                let mut src_devices = Column::new();
                let mut dst_devices = Column::new();
                for (id, device) in self.devices.iter() {
                    if device.is_src() {
                        let (title, description) = match device {
                            Device::Usb(usb) => usb_names(usb),
                            Device::Network(net) => (net.title.clone(), net.description.clone()),
                            Device::Command(cmd) => (cmd.title.clone(), cmd.description.clone()),
                            Device::LocalDir(dir) => (dir.title.clone(), dir.description.clone()),
                        };
                        src_devices = src_devices.push(
                            button(
                                Column::new()
                                    .push(text(title).size(HEADER_SIZE))
                                    .push(text(description).size(TXT_SIZE)),
                            )
                            .width(Length::Fill)
                            .style(if self.src_id == Some(*id) {
                                style_primary
                            } else {
                                style_secondary
                            })
                            .on_press(Message::SrcSelect(*id)),
                        );
                    }
                    if device.is_dst() {
                        let (title, description) = match device {
                            Device::Usb(usb) => usb_names(usb),
                            Device::Network(net) => (net.title.clone(), net.description.clone()),
                            Device::Command(cmd) => (cmd.title.clone(), cmd.description.clone()),
                            Device::LocalDir(_) => unimplemented!(),
                        };
                        dst_devices = dst_devices.push(
                            button(
                                Column::new()
                                    .push(text(title).size(HEADER_SIZE))
                                    .push(text(description).size(TXT_SIZE)),
                            )
                            .width(Length::Fill)
                            .style(if self.dst_id == Some(*id) {
                                style_primary
                            } else {
                                style_secondary
                            })
                            .on_press(Message::DstSelect(*id)),
                        );
                    }
                }
                Container::new(
                    Column::new()
                        .push(
                            Row::new()
                                .push(
                                    text(self.i18n_txt("source"))
                                        .size(HEADER_SIZE)
                                        .width(Length::Fill)
                                        .align_x(Alignment::Center),
                                )
                                .push(
                                    Space::new()
                                        .width(Length::Fixed(10.0))
                                        .height(Length::Shrink),
                                )
                                .push(
                                    text(self.i18n_txt("destination"))
                                        .size(HEADER_SIZE)
                                        .width(Length::Fill)
                                        .align_x(Alignment::Center),
                                ),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(20.0)))
                        .push(
                            Row::new()
                                .push(scrollable(src_devices.width(Length::Fill)))
                                .push(
                                    Space::new()
                                        .width(Length::Fixed(10.0))
                                        .height(Length::Shrink),
                                )
                                .push(scrollable(dst_devices.width(Length::Fill))),
                        ),
                )
            }
            State::PartSelect(parts) => {
                let col = Column::new()
                    .height(Length::Fill)
                    .push(text(self.i18n_txt("select_part")).size(HEADER_SIZE))
                    .push(
                        Space::new()
                            .width(Length::Fixed(20.0))
                            .height(Length::Fixed(20.0)),
                    )
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(
                        Space::new()
                            .width(Length::Fixed(20.0))
                            .height(Length::Fixed(20.0)),
                    )
                    .push(
                        Row::new()
                            .push(
                                text(self.i18n_txt("name"))
                                    .size(HEADER_SIZE)
                                    .width(Length::Fill),
                            )
                            .push(
                                text(self.i18n_txt("type"))
                                    .size(HEADER_SIZE)
                                    .width(Length::Fill),
                            )
                            .push(
                                text(self.i18n_txt("size"))
                                    .size(HEADER_SIZE)
                                    .width(Length::Fill),
                            ),
                    )
                    .push(
                        Space::new()
                            .width(Length::Fixed(20.0))
                            .height(Length::Fixed(10.0)),
                    );
                let mut parts_col = Column::new();
                for (index, part) in parts.iter().enumerate() {
                    parts_col = parts_col
                        .push(
                            button(
                                Row::new()
                                    .push(
                                        text(escaped(&part.name_str))
                                            .size(TXT_SIZE)
                                            .width(Length::Fill),
                                    )
                                    .push(
                                        text(escaped(&part.type_str))
                                            .size(TXT_SIZE)
                                            .width(Length::Fill),
                                    )
                                    .push(
                                        text(ByteSize(part.size).to_string())
                                            .size(TXT_SIZE)
                                            .width(Length::Fill),
                                    ),
                            )
                            .style(button::secondary)
                            .on_press(Message::PartSelect(index.try_into().unwrap_or(0))),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(5.0)));
                }
                Container::new(col.push(scrollable(parts_col)))
            }
            State::ReadDir(files) => {
                let all_selected = if files.is_empty() {
                    false
                } else {
                    files.iter().all(|x| self.selected.contains(&x.path))
                };
                let mut back_button =
                    button(text("⬅").shaping(text::Shaping::Advanced).size(HEADER_SIZE))
                        .style(button::text);
                if self.current_dir != "/" {
                    back_button = back_button.on_press(Message::PreviousDir);
                }
                let mut file_column = Column::new()
                    .push(text(self.i18n_txt("src_files")).size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                if let Some(path) = &self.max_depth_warning {
                    file_column = file_column
                        .push(
                            text(format!(
                                "⚠ {} ({})",
                                self.i18n_txt("max_depth_reached"),
                                escaped(path.trim_start_matches('/'))
                            ))
                            .size(TXT_SIZE)
                            .shaping(text::Shaping::Advanced)
                            .style(text::danger),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                }
                file_column = file_column.push(
                    Row::new()
                        .push(Checkbox::new(all_selected).on_toggle(|check| {
                            if check {
                                Message::SelectAll(
                                    files
                                        .iter()
                                        .map(|x| x.path.clone())
                                        .collect::<Vec<String>>(),
                                )
                            } else {
                                Message::UnselectAll(
                                    files
                                        .iter()
                                        .map(|x| x.path.clone())
                                        .collect::<Vec<String>>(),
                                )
                            }
                        }))
                        .push(
                            Space::new()
                                .width(Length::Fixed(10.0))
                                .height(Length::Shrink),
                        )
                        .push(back_button)
                        .push(Space::new().width(Length::Fill).height(Length::Shrink))
                        .align_y(Alignment::Center),
                );
                let mut selected_col = Column::new()
                    .push(text(self.i18n_txt("selected_files")).size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(40.0)));

                let mut file_list = Column::new();

                for file in files {
                    let datetime = match OffsetDateTime::from_unix_timestamp(file.timestamp) {
                        Ok(dt) => format!(
                            "{:02}/{:02}/{:4} {:02}:{:02}",
                            dt.day(),
                            u8::from(dt.month()),
                            dt.year(),
                            dt.hour(),
                            dt.minute()
                        ),
                        _ => "-".into(),
                    };
                    let mut file_row = Row::new()
                        .push(Checkbox::new(self.selected.contains(&file.path)).on_toggle(
                            |check| {
                                if check {
                                    Message::SelectFile(file.path.clone())
                                } else {
                                    Message::UnSelectFile(file.path.clone())
                                }
                            },
                        ))
                        .align_y(Alignment::Center);
                    let path = if let Some(stripped) = file.path.strip_prefix(&self.current_dir) {
                        stripped
                    } else {
                        &file.path
                    };
                    let (icon, message) = match FileType::try_from(file.ftype) {
                        Ok(FileType::Directory) => ("📁", Message::ReadDir(file.path.clone())),
                        Ok(_) => ("📄", Message::SelectFile(file.path.clone())),
                        _ => continue,
                    };
                    file_row = file_row
                        .push(
                            button(
                                Row::new()
                                    .push(
                                        text(icon).shaping(text::Shaping::Advanced).size(TXT_SIZE),
                                    )
                                    .push(
                                        Space::new()
                                            .width(Length::Fixed(5.0))
                                            .height(Length::Shrink),
                                    )
                                    .push(
                                        text(escaped(path.trim_start_matches('/')))
                                            .size(TXT_SIZE)
                                            .shaping(text::Shaping::Advanced)
                                            .width(Length::Fill),
                                    ),
                            )
                            .style(button::text)
                            .on_press(message),
                        )
                        .push(
                            Space::new()
                                .width(Length::Fixed(5.0))
                                .height(Length::Shrink),
                        )
                        .push(text(ByteSize(file.size).to_string()).size(TXT_SIZE))
                        .push(
                            Space::new()
                                .width(Length::Fixed(5.0))
                                .height(Length::Shrink),
                        )
                        .push(text(datetime).size(TXT_SIZE))
                        .push(
                            Space::new()
                                .width(Length::Fixed(12.0))
                                .height(Length::Shrink),
                        );
                    file_list = file_list.push(file_row).push(
                        Space::new()
                            .width(Length::Shrink)
                            .height(Length::Fixed(2.0)),
                    );
                }
                file_column = file_column.push(scrollable(file_list));

                let mut selected_list = Column::new().width(Length::Fill);
                for file in &self.selected {
                    selected_list = selected_list.push(
                        Row::new()
                            .push(
                                text(escaped(file))
                                    .shaping(text::Shaping::Advanced)
                                    .size(TXT_SIZE),
                            )
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(2.0)))
                            .push(
                                button(text("🗑").shaping(text::Shaping::Advanced).size(TXT_SIZE))
                                    .style(button::text)
                                    .on_press(Message::UnSelectFile(file.clone())),
                            ),
                    );
                }
                selected_col = selected_col.push(scrollable(selected_list).anchor_bottom());

                Container::new(
                    Row::new()
                        .push(file_column.width(Length::Fill))
                        .push(
                            Space::new()
                                .width(Length::Fixed(20.0))
                                .height(Length::Fixed(10.0)),
                        )
                        .push(selected_col.width(Length::Fill)),
                )
            }
            State::Wait(txt) => Container::new(
                Row::new()
                    .push(
                        text("⏳")
                            .size(TXT_SIZE)
                            .shaping(text::Shaping::Advanced)
                            .align_y(Alignment::Center),
                    )
                    .push(text(self.i18n_txt(txt))),
            ),
            State::Wipe(_) => {
                let mut col = Column::new()
                    .height(Length::Fill)
                    .push(text(self.i18n_txt("selectwipe")).size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));

                for (id, dev) in self.devices.iter().filter(|(_, dev)| dev.is_dst()) {
                    if let Device::Usb(usb) = dev {
                        let (title, description) = usb_names(usb);
                        let btn_txt = format!("{title}\n{description}");
                        col = col.push(
                            button(text(btn_txt).size(TXT_SIZE))
                                .width(Length::Fill)
                                .style(if self.dst_id == Some(*id) {
                                    style_primary
                                } else {
                                    style_secondary
                                })
                                .on_press(Message::DstSelect(*id)),
                        );
                    };
                }
                Container::new(col)
            }
            State::DiskImg => {
                let mut col = Column::new()
                    .height(Length::Fill)
                    .push(text(self.i18n_txt("selectdiskimg")).size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                for (id, dev) in self.devices.iter().filter(|(_, dev)| dev.is_src()) {
                    if let Device::Usb(usb) = dev {
                        let (title, description) = usb_names(usb);
                        let btn_txt = format!("{title}\n{description}");
                        col = col.push(
                            button(text(btn_txt).size(TXT_SIZE))
                                .width(Length::Fill)
                                .style(if self.src_id == Some(*id) {
                                    style_primary
                                } else {
                                    style_secondary
                                })
                                .on_press(Message::SrcSelect(*id)),
                        );
                    };
                }
                Container::new(col)
            }
            State::Status(status) => {
                let title = if let Some(title) = &self.status_title {
                    self.i18n_txt(title)
                } else {
                    self.i18n_txt("transferring")
                };
                let mut col = Column::new()
                    .push(text(title).size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                let mut col_messages = Column::new();
                for step in &self.steps {
                    let mut row = Row::new().push(
                        text(if step.done { "✅" } else { "⏳" })
                            .size(TXT_SIZE)
                            .shaping(text::Shaping::Advanced)
                            .align_y(Alignment::Center),
                    );
                    row = row
                        .push(
                            Space::new()
                                .width(Length::Fixed(5.0))
                                .height(Length::Shrink),
                        )
                        .push(
                            text(self.i18n_txt(step.status.as_str_name()))
                                .size(TXT_SIZE)
                                .align_y(Alignment::Center),
                        );
                    // The progress received is the one of the current step
                    if !step.done
                        && let Status::Progress(progress) = status
                        && progress.status == i32::from(step.status)
                        && progress.total != 0
                    {
                        row = row
                            .push(
                                Space::new()
                                    .width(Length::Fixed(10.0))
                                    .height(Length::Fixed(1.0)),
                            )
                            .push(progress_bar(
                                0.0..=100.0,
                                progress.current as f32 * 100.0 / progress.total as f32,
                            ));
                    };
                    col_messages = col_messages
                        .push(row)
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                }
                if let Status::Error(err) = status {
                    col_messages = col_messages.push(
                        text(format!("❌ {}", escaped(err)))
                            .size(TXT_SIZE)
                            .shaping(text::Shaping::Advanced),
                    );
                };
                col = col.push(scrollable(col_messages).anchor_bottom());
                Container::new(col)
            }
            State::Done => {
                let mut row = Row::new();
                let mut col = Column::new()
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(15.0)))
                    .push(text(self.i18n_txt("report")).size(HEADER_SIZE))
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                    .push(
                        Container::new(Space::new().width(Length::Fill).height(Length::Fixed(1.0)))
                            .style(container::dark),
                    )
                    .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));

                let mut col_mess = Column::new();
                for step in &self.steps {
                    let row = Row::new().push(
                        text(format!("✅ {}", self.i18n_txt(step.status.as_str_name())))
                            .size(TXT_SIZE)
                            .shaping(text::Shaping::Advanced),
                    );
                    col_mess = col_mess
                        .push(row)
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                }
                col = col.push(scrollable(col_mess));
                // Display report
                let mut col_report = Column::new();
                if let Some(report) = &self.report {
                    let color_red = iced::Color {
                        r: 1.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    };
                    if !report.errors.is_empty() {
                        col_report = col_report
                            .push(text(self.i18n_txt("errors")).size(HEADER_SIZE))
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(
                                Container::new(
                                    Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                                )
                                .style(container::dark),
                            )
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                        for fname in &report.errors {
                            col_report = col_report
                                .push(text(escaped(fname)).color(color_red).size(TXT_SIZE));
                        }
                    }
                    if !report.filtered.is_empty() {
                        col_report = col_report
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(15.0)))
                            .push(text(self.i18n_txt("filtered")).size(HEADER_SIZE))
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(
                                Container::new(
                                    Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                                )
                                .style(container::dark),
                            )
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                        for fname in &report.filtered {
                            col_report = col_report.push(
                                text(escaped(fname.trim_start_matches('/')))
                                    .size(TXT_SIZE)
                                    .color(color_red),
                            );
                        }
                    }
                    if !report.depth_exceeded.is_empty() {
                        col_report = col_report
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(15.0)))
                            .push(text(self.i18n_txt("depth_exceeded")).size(HEADER_SIZE))
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(
                                Container::new(
                                    Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                                )
                                .style(container::dark),
                            )
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                        for fname in &report.depth_exceeded {
                            col_report = col_report.push(
                                text(escaped(fname.trim_start_matches('/')))
                                    .size(TXT_SIZE)
                                    .color(color_red),
                            );
                        }
                    }
                    if !report.rejected.is_empty() {
                        col_report = col_report
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(15.0)))
                            .push(text(self.i18n_txt("rejected")).size(HEADER_SIZE))
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(
                                Container::new(
                                    Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                                )
                                .style(container::dark),
                            )
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                        for fname in &report.rejected {
                            col_report = col_report
                                .push(text(escaped(fname)).size(TXT_SIZE).color(color_red));
                        }
                    }
                }
                row = row
                    .push(col)
                    .push(Space::new().width(Length::Fixed(20.0)).height(Length::Fill))
                    .push(scrollable(col_report));
                let mut col2 = Column::new().push(row);
                if self
                    .devices
                    .iter()
                    .filter(|(id, dev)| {
                        matches!(dev, Device::Usb(_))
                            && (self.src_id == Some(*(*id)) || self.dst_id == Some(*(*id)))
                    })
                    .count()
                    > 0
                {
                    col2 = col2
                        .push(
                            Container::new(
                                Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                            )
                            .style(container::dark),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                        .push(
                            text(self.i18n_txt("rm_devs"))
                                .size(HEADER_SIZE)
                                .width(Length::Fill)
                                .align_x(Alignment::Center),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                        .push(
                            Container::new(
                                Space::new().width(Length::Fill).height(Length::Fixed(1.0)),
                            )
                            .style(container::dark),
                        )
                        .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)));
                }
                Container::new(col2)
            }
        };

        let mut button_row = Row::new();
        if let State::DevSelect | State::Wipe(_) | State::DownloadPin = &self.state
            && let Some(dst_id) = self.dst_id
            && let Some(Device::Usb(_)) = self.devices.get(&dst_id)
        {
            button_row = button_row
                .push(
                    Space::new()
                        .width(Length::Fixed(10.0))
                        .height(Length::Fixed(OPT_SIZE)),
                )
                .push(
                    text(format!("{}: ", self.i18n_txt("fstype")))
                        .size(OPT_SIZE)
                        .align_y(Alignment::Center),
                )
                .push(
                    PickList::new(FSTYPES, Some(self.fstype), Message::FsTypeSelect)
                        .text_size(OPT_SIZE),
                );
        };
        let mut button_ok = if let State::Done = &self.state {
            button(self.i18n_txt("reset"))
        } else {
            button(self.i18n_txt("next"))
        };
        let mut button_nok = if let State::Error(_) = &self.state {
            button(self.i18n_txt("reset")).style(button::danger)
        } else {
            button(self.i18n_txt("cancel")).style(button::danger)
        };

        match self.state {
            State::Status(_)
            | State::Tools
            | State::PartSelect(_)
            | State::Faq
            | State::UserID
            | State::Wait(_) => button_nok = button_nok.on_press(Message::Nok),
            State::Wipe(_) => {
                if self.dst_id.is_some() {
                    button_ok = button_ok.on_press(Message::Ok);
                }
                button_nok = button_nok.on_press(Message::Nok);
            }
            State::DiskImg => {
                if self.src_id.is_some() {
                    button_ok = button_ok.on_press(Message::Ok);
                }
                button_nok = button_nok.on_press(Message::Nok);
            }
            State::DevSelect => {
                if self.src_id.is_some() && self.dst_id.is_some() {
                    button_ok = button_ok.on_press(Message::Ok)
                }
                if self.src_id.is_some() || self.dst_id.is_some() {
                    button_nok = button_nok.on_press(Message::Nok);
                }
            }
            State::ReadDir(_) => {
                if !self.selected.is_empty() {
                    button_ok = button_ok.on_press(Message::Ok);
                }
                button_nok = button_nok.on_press(Message::Nok);
            }
            State::Done => {
                button_ok = button_ok.on_press(Message::Ok);
            }
            State::Reload => (),
            State::Error(_) => {
                button_nok = button_nok.on_press(Message::Nok);
            }
            _ => {
                button_nok = button_nok.on_press(Message::Nok);
                button_ok = button_ok.on_press(Message::Ok);
            }
        };

        if let Some(id) = &self.userid {
            button_row = button_row
                .push(
                    Space::new()
                        .width(Length::Fixed(10.0))
                        .height(Length::Fixed(OPT_SIZE)),
                )
                .push(
                    text(format!("👤 {id}"))
                        .shaping(text::Shaping::Advanced)
                        .size(HEADER_SIZE)
                        .align_y(Alignment::Center),
                )
        };
        button_row = button_row.push(
            Row::new()
                .push(Space::new().width(Length::Fill).height(Length::Shrink))
                .push(button_nok)
                .push(
                    Space::new()
                        .width(Length::Fixed(20.0))
                        .height(Length::Shrink),
                )
                .push(button_ok)
                .push(
                    Space::new()
                        .width(Length::Fixed(40.0))
                        .height(Length::Shrink),
                )
                .align_y(Alignment::Center),
        );
        let button_bar = Container::new(if matches!(self.state, State::Init | State::Connect) {
            Row::new()
        } else {
            button_row
        });

        let mut footer = Row::new()
            .height(30)
            .push(Space::new().width(Length::Fill).height(Length::Shrink))
            .push(text(format!("{}: {}", self.i18n_txt("version"), self.version)).size(FOOT_SIZE));
        if let Some(health) = &self.health {
            footer = footer.push(Space::new().width(Length::Fixed(10.0))).push(
                button(
                    Row::new()
                        .push(health_dot(health::overall(health), 8.0))
                        .push(Space::new().width(Length::Fixed(4.0)))
                        .push(text(self.i18n_txt("health")).size(FOOT_SIZE))
                        .align_y(Alignment::Center),
                )
                .padding([2, 6])
                .style(button::text)
                .on_press(Message::HealthPopup(true)),
            );
        }
        let footer = Container::new(
            footer
                .push(Space::new().width(Length::Fill).height(Length::Shrink))
                .align_y(Alignment::Center),
        );

        let body = Column::new()
            .push(menu)
            .push(Space::new().width(Length::Fill).height(Length::Fixed(40.0)))
            .push(
                Row::new()
                    .push(Space::new().width(Length::Fixed(40.0)).height(Length::Fill))
                    .push(
                        Column::new()
                            .push(main.height(Length::Fill))
                            .push(Space::new().width(Length::Fill).height(Length::Fixed(10.0)))
                            .push(button_bar),
                    )
                    .push(Space::new().width(Length::Fixed(40.0)).height(Length::Fill)),
            )
            .push(Space::new().width(Length::Fill).height(Length::Fixed(5.0)))
            .push(footer);
        let window = Container::new(body)
            .width(Length::Fill)
            .height(Length::Fill);
        if self.health_popup
            && let Some(health) = &self.health
        {
            // clicking outside of the popup closes it
            stack![
                window,
                opaque(
                    mouse_area(
                        center(responsive(move |size| {
                            center(opaque(self.health_popup(health, size.height))).into()
                        }))
                        .style(|_| container::Style {
                            background: Some(Color::from_rgba(0.0, 0.0, 0.0, 0.6).into()),
                            ..Default::default()
                        })
                    )
                    .on_press(Message::HealthPopup(false))
                )
            ]
            .into()
        } else {
            window.into()
        }
    }

    /// Popup detailing the results of the health checks, in a window of
    /// height `window_height`.
    fn health_popup<'a>(
        &'a self,
        health: &'a [health::Check],
        window_height: f32,
    ) -> Container<'a, Message> {
        // The checks scroll if they don't fit in the window, the title and
        // the button stay visible: space left around the popup, and taken by
        // its padding, title, button and spacing
        const MARGIN: f32 = 20.0;
        const CHROME: f32 = 40.0 + 30.0 + 40.0 + 2.0 * 15.0;
        let mut checks = Column::new().spacing(15);
        for check in health {
            let id = health::id(&check.check);
            let mut title = self.i18n_txt(&format!("health_{id}")).to_string();
            if let HealthCheck::Net(interface) = &check.check {
                title = format!("{title} {interface}");
            }
            let result = if check.level == health::Level::Ok {
                "ok"
            } else {
                "nok"
            };
            let mut texts = Column::new()
                .spacing(4)
                .push(text(title).size(TXT_SIZE))
                .push(text(self.i18n_txt(&format!("health_{id}_{result}"))).size(OPT_SIZE));
            for detail in &check.details {
                texts = texts.push(text(format!("• {detail}")).size(OPT_SIZE));
            }
            checks = checks.push(
                Row::new()
                    .spacing(10)
                    .push(health_dot(check.level, 14.0))
                    .push(texts),
            );
        }
        match health::overall(health) {
            health::Level::Ok => (),
            health::Level::Warning => {
                checks = checks.push(text(self.i18n_txt("health_warning")).size(OPT_SIZE));
            }
            health::Level::Danger => {
                checks = checks.push(text(self.i18n_txt("health_contact")).size(OPT_SIZE));
            }
        }
        let col = Column::new()
            .spacing(15)
            .push(text(self.i18n_txt("health_title")).size(HEADER_SIZE))
            .push(
                Container::new(scrollable(checks).spacing(10).height(Length::Shrink))
                    .max_height((window_height - 2.0 * MARGIN - CHROME).max(100.0)),
            )
            .push(
                Row::new().push(Space::new().width(Length::Fill)).push(
                    button(text(self.i18n_txt("close")))
                        .style(style_primary)
                        .on_press(Message::HealthPopup(false)),
                ),
            );
        Container::new(col)
            .padding(20)
            .max_width(500)
            .style(style_popup)
    }

    /// Questions and answers of the FAQ in the current language: the
    /// built-in ones that apply to this station's configuration, then the
    /// ones of the configuration file.
    pub(crate) fn faq(&self) -> Vec<(&str, &str)> {
        let conf = &self.config;
        let analysis = conf
            .analyzer
            .as_ref()
            .is_some_and(|an| an.analyze_usb || an.analyze_net || an.analyze_cmd);
        let lang = match self.lang {
            LANG::EN => "en",
            LANG::FR => "fr",
            LANG::SL => "sl",
        };
        FAQ.iter()
            .filter(|id| match **id {
                "analyzing" | "rejected" | "protected" => analysis,
                "pin" => conf.source_network.is_some(),
                // the files leave the station or are kept on it
                "privacy" => {
                    analysis
                        || conf.networks.is_some()
                        || conf.command.is_some()
                        || conf.post_copy.is_some()
                        || conf.keep_tmp_files == Some(true)
                }
                _ => true,
            })
            .map(|id| {
                (
                    self.i18n_txt(&format!("faq_{id}")),
                    self.i18n_txt(&format!("faqr_{id}")),
                )
            })
            .chain(
                conf.faq
                    .iter()
                    .flatten()
                    .filter(|entry| entry.lang.as_deref().is_none_or(|l| l == lang))
                    .map(|entry| (entry.question.as_str(), entry.answer.as_str())),
            )
            .collect()
    }

    /// Translation of the key `txt` (case insensitive) in the current
    /// language.
    pub fn i18n_txt(&self, txt: &str) -> &str {
        self.i18n
            .get(&self.lang)
            .expect("get lang")
            .get(&txt.to_lowercase())
            .unwrap_or_else(|| panic!("get txt: {txt}"))
    }
}
