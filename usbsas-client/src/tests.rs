//! Unit tests of the client logic, without the graphical interface: messages
//! are given to `GUI::update` and the tasks it returns are run until there is
//! nothing left to do, the requests being answered by a fake usbsas server
//! listening on a Unix socket.

use super::*;
use iced::futures::StreamExt;
use iced_runtime::{Action, task::into_stream};
use proto::{
    common::{
        FileType, Network, PartitionInfo, ResponseStatus, Status as ProtoStatus, UsbDevice,
        device::Device as Dev,
    },
    usbsas::{
        ResponseInitTransfer, ResponseOpenPartition, ResponsePartitions, ResponseReadDir,
        ResponseReport, ResponseSelectFiles, ResponseUserId, ResponseWipe, request::Msg,
    },
};
use std::{
    collections::{BTreeSet, VecDeque},
    fs::File,
    os::{fd::OwnedFd, unix::net::UnixListener},
    path::{Path, PathBuf},
    sync::Mutex as StdMutex,
    thread::{self, JoinHandle},
};
use usbsas_comm::{ComRpUsbsas, Comm, ProtoRespCommon, ProtoRespUsbsas};
use usbsas_config::HealthCheck;

// Fake usbsas server

/// How the fake server answers, shared with the test to change it during the
/// session.
#[derive(Default)]
struct Server {
    devices: Vec<proto::common::Device>,
    /// `None`: no user identified yet
    userid: Option<String>,
    init_error: Option<String>,
    partitions: Vec<PartitionInfo>,
    /// Content of the directories
    dirs: HashMap<String, Vec<FileInfo>>,
    /// Directories at the maximum depth
    max_depth: Vec<String>,
    /// Statuses sent once an operation starts, the last one should be AllDone
    statuses: Vec<ProtoStatus>,
    report: Option<TransferReport>,
    /// Requests received
    log: Vec<String>,
}

type Shared = Arc<StdMutex<Server>>;

/// Small pages and chunks, so that the client has to request several
const PAGE_SIZE: usize = 64;

/// Send `statuses`. If the last one isn't AllDone, the server stops (closing
/// the connection).
fn send_statuses(comm: &mut ComRpUsbsas, statuses: &[ProtoStatus]) -> std::io::Result<()> {
    for (i, status) in statuses.iter().enumerate() {
        let done = *status == ProtoStatus::AllDone;
        comm.status(i as u64, statuses.len() as u64, done, *status)?;
    }
    if statuses.last() != Some(&ProtoStatus::AllDone) {
        return Err(std::io::Error::other("server stopped"));
    }
    Ok(())
}

fn serve(listener: UnixListener, server: Shared) {
    let Ok((stream, _)) = listener.accept() else {
        return;
    };
    let mut comm: ComRpUsbsas = Comm::new(
        File::from(OwnedFd::from(stream.try_clone().unwrap())),
        File::from(OwnedFd::from(stream)),
    );
    let mut encoded_report = None;
    while let Ok(req) = comm.recv_req() {
        let mut server = server.lock().unwrap();
        let res = match req {
            Msg::Devices(_) => {
                server.log.push("devices".into());
                comm.devices(proto::usbsas::ResponseDevices {
                    devices: server.devices.clone(),
                })
            }
            Msg::UserId(_) => {
                server.log.push("userid".into());
                match server.userid.clone() {
                    Some(userid) => comm.userid(ResponseUserId { userid }),
                    None => comm.error("no user"),
                }
            }
            Msg::InitTransfer(req) => {
                server.log.push(format!(
                    "inittransfer {} {} {:?} {:?}",
                    req.source, req.destination, req.fstype, req.pin
                ));
                let src = server
                    .devices
                    .iter()
                    .find(|dev| dev.id == req.source)
                    .and_then(|dev| dev.device.clone());
                if let Some(err) = server.init_error.clone() {
                    comm.error(err)
                } else {
                    comm.inittransfer(ResponseInitTransfer {})
                        .and_then(|_| match src {
                            // the download starts right away
                            Some(Dev::Network(_)) => send_statuses(&mut comm, &server.statuses),
                            _ => Ok(()),
                        })
                }
            }
            Msg::Partitions(_) => {
                server.log.push("partitions".into());
                comm.partitions(ResponsePartitions {
                    partitions: server.partitions.clone(),
                })
            }
            Msg::OpenPartition(req) => {
                server.log.push(format!("openpartition {}", req.index));
                comm.openpartition(ResponseOpenPartition {})
            }
            Msg::ReadDir(req) => {
                server
                    .log
                    .push(format!("readdir {} {}", req.path, req.index));
                match server.dirs.get(&req.path) {
                    Some(entries) => {
                        let page =
                            proto::files::ResponseReadDir::page(entries, req.index, PAGE_SIZE)
                                .unwrap();
                        comm.readdir(ResponseReadDir {
                            filesinfo: page.filesinfo,
                            total: page.total,
                            max_depth_reached: server.max_depth.contains(&req.path),
                        })
                    }
                    None => comm.error("no such directory"),
                }
            }
            Msg::SelectFiles(req) => {
                let mut selected = req.selected.clone();
                selected.sort();
                server.log.push(format!("selectfiles {selected:?}"));
                comm.selectfiles(ResponseSelectFiles {
                    selected_size: 42,
                    received: req.selected.len() as u64,
                })
                .and_then(|_| send_statuses(&mut comm, &server.statuses))
            }
            Msg::Report(req) => {
                server.log.push(format!("report {}", req.offset));
                let encoded = encoded_report
                    .get_or_insert_with(|| ResponseReport::encode_report(server.report.as_ref()));
                comm.report(ResponseReport::chunk(encoded, req.offset, PAGE_SIZE).unwrap())
            }
            Msg::Wipe(req) => {
                server.log.push(format!(
                    "wipe {} {} {:?}",
                    req.id,
                    req.quick,
                    FsType::try_from(req.fstype).unwrap()
                ));
                comm.wipe(ResponseWipe {})
                    .and_then(|_| send_statuses(&mut comm, &server.statuses))
            }
            Msg::ImgDisk(req) => {
                server.log.push(format!("imgdisk {}", req.id));
                comm.imgdisk(proto::usbsas::ResponseImgDisk {})
                    .and_then(|_| send_statuses(&mut comm, &server.statuses))
            }
            Msg::End(_) => {
                server.log.push("end".into());
                let _ = comm.end();
                break;
            }
            Msg::GetAttr(_) => comm.error("unexpected"),
        };
        if res.is_err() {
            break;
        }
    }
}

fn usb(id: u64, is_src: bool, is_dst: bool) -> proto::common::Device {
    proto::common::Device {
        device: Some(Dev::Usb(UsbDevice {
            busnum: 1,
            devnum: id as u32,
            manufacturer: "Manufacturer".into(),
            description: format!("Key {id}"),
            is_src,
            is_dst,
            ..Default::default()
        })),
        id,
    }
}

fn network(id: u64, is_src: bool, is_dst: bool) -> proto::common::Device {
    proto::common::Device {
        device: Some(Dev::Network(Network {
            url: "http://127.0.0.1:8042/api".into(),
            title: format!("Net {id}"),
            is_src,
            is_dst,
            ..Default::default()
        })),
        id,
    }
}

fn file(path: &str, ftype: FileType) -> FileInfo {
    FileInfo {
        path: path.into(),
        ftype: ftype.into(),
        size: 10,
        timestamp: 0,
    }
}

fn report(transfer_id: &str) -> TransferReport {
    TransferReport {
        title: format!("transfer_20251201120000000_{transfer_id}"),
        datetime: "20251201120000000".into(),
        transfer_id: transfer_id.into(),
        status: "success".into(),
        // large enough to be sent in several chunks
        file_names: (0..10).map(|i| format!("/dir/file_{i}.txt")).collect(),
        ..Default::default()
    }
}

/// Server with a source and a destination USB device, a single partition
/// with `/a.txt` and `/dir` (holding 10 files), and an operation reading the
/// source then writing the destination.
fn server() -> Server {
    let mut dir: Vec<FileInfo> = (0..10)
        .map(|i| file(&format!("/dir/file_{i}.txt"), FileType::Regular))
        .collect();
    dir.push(file("/dir/sub", FileType::Directory));
    Server {
        devices: vec![usb(1, true, false), usb(2, false, true)],
        userid: Some("alice".into()),
        partitions: vec![PartitionInfo {
            size: 1 << 20,
            start: 2048,
            ptype: 0xb,
            name_str: "KEY".into(),
            type_str: "FAT".into(),
        }],
        dirs: HashMap::from([
            (
                "/".into(),
                vec![
                    file("/a.txt", FileType::Regular),
                    file("/dir", FileType::Directory),
                ],
            ),
            ("/dir".into(), dir),
            ("/dir/sub".into(), vec![]),
        ]),
        statuses: vec![
            ProtoStatus::ReadSrc,
            ProtoStatus::WriteDst,
            ProtoStatus::AllDone,
        ],
        report: Some(report("0123abcd")),
        ..Default::default()
    }
}

// Client

/// Client connected (or connecting) to a fake server, in a temporary
/// directory.
struct Client {
    gui: GUI,
    server: Shared,
    thread: Option<JoinHandle<()>>,
    dir: tempfile::TempDir,
}

impl Client {
    /// Client with the configuration `config` (`REPORTS` replaced by the
    /// report directory), the server isn't started.
    fn with_config(server: Server, config: &str) -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let reports = dir.path().join("reports").display().to_string();
        let config = conf_parse(&config.replace("REPORTS", &reports)).unwrap();
        let socket = dir.path().join("usbsas.sock").display().to_string();
        Client {
            gui: GUI::build(config, socket, false, false),
            server: Arc::new(StdMutex::new(server)),
            thread: None,
            dir,
        }
    }

    /// Client connected to a server answering as `server`.
    fn new(server: Server) -> Self {
        let mut client = Self::with_config(
            server,
            "[report]\nwrite_dest = false\nwrite_local = \"REPORTS\"\n",
        );
        client.start_server();
        client.run(Message::Tick(Instant::now()));
        assert!(matches!(client.gui.state, State::Init));
        client
    }

    fn start_server(&mut self) {
        // left by the previous server
        let _ = fs::remove_file(&self.gui.socket_path);
        let listener = UnixListener::bind(&self.gui.socket_path).unwrap();
        let server = self.server.clone();
        self.thread = Some(thread::spawn(move || serve(listener, server)));
    }

    /// Give `message` to the client, then the messages produced by the tasks
    /// it returns, until there is nothing left to do.
    fn run(&mut self, message: Message) {
        let mut queue = VecDeque::from([message]);
        while let Some(message) = queue.pop_front() {
            for message in run_task(self.gui.update(message)) {
                queue.push_back(message);
            }
        }
    }

    fn tick(&mut self) {
        self.run(Message::Tick(Instant::now()));
    }

    /// Requests received by the server, cleared.
    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.server.lock().unwrap().log)
    }

    fn server(&self) -> std::sync::MutexGuard<'_, Server> {
        self.server.lock().unwrap()
    }

    fn reports(&self) -> PathBuf {
        self.dir.path().join("reports")
    }

    /// Select USB source 1 and destination 2 and open the partition.
    fn open_source(&mut self) {
        self.tick();
        assert!(matches!(self.gui.state, State::DevSelect));
        self.run(Message::SrcSelect(1));
        self.run(Message::DstSelect(2));
        self.run(Message::Ok);
        assert!(
            matches!(self.gui.state, State::ReadDir(ref files) if files.len() == 2),
            "{:?}",
            self.gui.state
        );
    }

    /// End the session (`Nok` or `Ok` once done): `End` is sent and the
    /// client waits for the next server.
    fn reset(&mut self) {
        self.run(Message::Reset);
        assert!(matches!(self.gui.state, State::Connect));
        assert!(self.gui.comm.is_none());
        assert_eq!(self.log().last().map(String::as_str), Some("end"));
        self.join();
    }

    fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

/// Messages produced by `task`, which must be done in 10 seconds.
fn run_task(task: Task<Message>) -> Vec<Message> {
    let Some(stream) = into_stream(task) else {
        return Vec::new();
    };
    let actions = smol::block_on(stream.collect::<Vec<_>>().or(async {
        Timer::after(Duration::from_secs(10)).await;
        panic!("task blocked");
    }));
    actions
        .into_iter()
        .filter_map(|action| match action {
            Action::Output(message) => Some(message),
            _ => None,
        })
        .collect()
}

fn step(status: ProtoStatus, done: bool) -> Step {
    Step { status, done }
}

fn status(status: ProtoStatus, current: u64, total: u64, done: bool) -> ResponseStatus {
    ResponseStatus {
        current,
        total,
        done,
        status: status.into(),
    }
}

fn selected(gui: &GUI) -> Vec<&str> {
    let mut selected: Vec<&str> = gui.selected.iter().map(String::as_str).collect();
    selected.sort();
    selected
}

// Connection and devices

#[test]
fn connect_waits_for_server() {
    let mut client = Client::with_config(Server::default(), "");
    assert!(matches!(client.gui.state, State::Connect));
    client.tick();
    client.tick();
    assert!(matches!(client.gui.state, State::Connect));
    client.start_server();
    client.tick();
    assert!(matches!(client.gui.state, State::Init));
    client.reset();
}

#[test]
fn sandbox_on_first_tick() {
    let gui = GUI::build(conf_parse("").unwrap(), "/nonexistent".into(), true, false);
    assert!(matches!(gui.state, State::Sandbox));
}

#[test]
fn devices_polling() {
    let mut client = Client::new(Server {
        devices: vec![network(10, false, true)],
        ..server()
    });
    // only a network: still waiting for a USB device
    client.tick();
    assert!(matches!(client.gui.state, State::Init));
    assert_eq!(client.gui.devices.len(), 1);
    client.server().devices.push(usb(1, true, true));
    client.tick();
    assert!(matches!(client.gui.state, State::DevSelect));
    assert_eq!(client.gui.devices.len(), 2);
    // unplugged
    client.server().devices.truncate(1);
    client.tick();
    assert!(matches!(client.gui.state, State::Init));
    assert_eq!(client.log(), ["devices"; 3]);

    // requests don't pile up while the server is slow to answer
    let pending = client.gui.update(Message::Devices);
    assert!(client.gui.polling);
    assert!(into_stream(client.gui.update(Message::Devices)).is_none());
    assert!(into_stream(client.gui.update(Message::Tick(Instant::now()))).is_none());
    for message in run_task(pending) {
        client.run(message);
    }
    assert!(!client.gui.polling);
    assert_eq!(client.log(), ["devices"]);
    client.reset();
}

#[test]
fn devices_without_device_skipped() {
    let devices = devices_from_proto(vec![
        usb(1, true, false),
        proto::common::Device {
            device: None,
            id: 2,
        },
        network(3, false, true),
    ]);
    assert_eq!(devices.keys().copied().collect::<Vec<_>>(), [1, 3]);
}

#[test]
fn source_destination_selection() {
    let mut client = Client::new(Server {
        devices: vec![
            usb(1, true, true),
            usb(2, true, true),
            network(3, true, false),
            network(4, false, true),
        ],
        ..server()
    });
    client.tick();
    let gui = &mut client.gui;
    let _ = gui.update(Message::SrcSelect(1));
    let _ = gui.update(Message::DstSelect(2));
    assert_eq!((gui.src_id, gui.dst_id), (Some(1), Some(2)));
    // the same device can't be both
    let _ = gui.update(Message::SrcSelect(2));
    assert_eq!((gui.src_id, gui.dst_id), (Some(2), None));
    let _ = gui.update(Message::DstSelect(2));
    assert_eq!((gui.src_id, gui.dst_id), (None, Some(2)));
    // network to network isn't supported
    let _ = gui.update(Message::DstSelect(4));
    let _ = gui.update(Message::SrcSelect(3));
    assert_eq!((gui.src_id, gui.dst_id), (Some(3), None));
    let _ = gui.update(Message::DstSelect(4));
    assert_eq!((gui.src_id, gui.dst_id), (None, Some(4)));
    let _ = gui.update(Message::SrcSelect(1));
    assert_eq!((gui.src_id, gui.dst_id), (Some(1), Some(4)));
    // Nok clears the selection
    let _ = gui.update(Message::Nok);
    assert_eq!((gui.src_id, gui.dst_id), (None, None));
    assert!(matches!(gui.state, State::DevSelect));
    // Ok without both does nothing
    let _ = gui.update(Message::SrcSelect(1));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::DevSelect));
    assert_eq!(client.log(), ["devices", "userid"]);
    client.reset();
}

// Transfers

#[test]
fn usb_transfer() {
    let mut client = Client::new(server());
    client.open_source();
    assert_eq!(
        client.log(),
        [
            "devices",
            "userid",
            "inittransfer 1 2 Some(0) None",
            "partitions",
            "openpartition 0",
            "readdir / 0",
        ]
    );
    assert_eq!(client.gui.userid.as_deref(), Some("alice"));
    assert_eq!(client.gui.current_dir, "/");

    // browse: the listing comes in several pages
    client.run(Message::ReadDir("/dir".into()));
    assert!(matches!(client.gui.state, State::ReadDir(ref files) if files.len() == 11));
    assert_eq!(client.gui.current_files.len(), 11);
    assert!(client.log().len() > 2);
    client.run(Message::SelectFile("/dir/file_3.txt".into()));
    client.run(Message::PreviousDir);
    assert_eq!(client.gui.current_dir, "/");
    client.run(Message::SelectFile("/a.txt".into()));
    client.log();

    // copy, status, report
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Done));
    let log = client.log();
    assert_eq!(log[0], r#"selectfiles ["/a.txt", "/dir/file_3.txt"]"#);
    assert!(log[1..].iter().all(|line| line.starts_with("report ")));
    assert!(log.len() > 2, "report in a single chunk: {log:?}");
    assert_eq!(
        client.gui.steps,
        [
            step(ProtoStatus::ReadSrc, true),
            step(ProtoStatus::WriteDst, true),
            step(ProtoStatus::AllDone, true)
        ]
    );
    assert_eq!(client.gui.report, Some(report("0123abcd")));

    // report saved locally
    let path = client
        .reports()
        .join("usbsas_report_20251201120000000_0123abcd.json");
    let saved: serde_json::Value = serde_json::from_reader(File::open(path).unwrap()).unwrap();
    assert_eq!(saved, serde_json::to_value(report("0123abcd")).unwrap());

    // Ok: end of the session, everything is cleared for the next one
    let generation = client.gui.generation;
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Connect));
    assert_eq!(client.gui.generation, generation + 1);
    assert_eq!(client.log(), ["end"]);
    assert!(client.gui.selected.is_empty());
    assert!(client.gui.report.is_none());
    assert!(client.gui.userid.is_none());
    assert!(client.gui.steps.is_empty());
    assert_eq!((client.gui.src_id, client.gui.dst_id), (None, None));
    client.join();
}

#[test]
fn usb_transfer_fstype() {
    let mut client = Client::new(server());
    client.run(Message::FsTypeSelect(FsType::Exfat));
    client.open_source();
    assert!(client.log().contains(&format!(
        "inittransfer 1 2 Some({}) None",
        FsType::Exfat as i32
    )));
    client.reset();
    assert_eq!(client.gui.fstype, FsType::Ntfs);
}

#[test]
fn several_partitions() {
    let mut partitions = server().partitions;
    partitions.push(PartitionInfo {
        start: 4096,
        name_str: "OTHER".into(),
        ..partitions[0].clone()
    });
    let mut client = Client::new(Server {
        partitions,
        ..server()
    });
    client.tick();
    client.run(Message::SrcSelect(1));
    client.run(Message::DstSelect(2));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::PartSelect(ref parts) if parts.len() == 2));
    client.log();
    client.run(Message::PartSelect(1));
    assert!(matches!(client.gui.state, State::ReadDir(_)));
    assert_eq!(client.log()[0], "openpartition 1");
    client.reset();
}

#[test]
fn network_source() {
    let mut client = Client::new(Server {
        devices: vec![network(3, true, false), usb(2, false, true)],
        statuses: vec![
            ProtoStatus::DlSrc,
            ProtoStatus::WriteDst,
            ProtoStatus::AllDone,
        ],
        ..server()
    });
    client.tick();
    client.run(Message::SrcSelect(3));
    client.run(Message::DstSelect(2));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::DownloadPin));
    for digit in [1, 2, 3, 4] {
        client.run(Message::UserInput(digit));
    }
    client.run(Message::ClearInput(false));
    assert_eq!(client.gui.download_pin.as_deref(), Some("123"));
    client.run(Message::ClearInput(true));
    assert_eq!(client.gui.download_pin, None);
    for digit in [9, 0, 5] {
        client.run(Message::UserInput(digit));
    }
    client.log();
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Done));
    let log = client.log();
    assert_eq!(log[0], r#"inittransfer 3 2 Some(0) Some("905")"#);
    assert!(log[1..].iter().all(|line| line.starts_with("report ")));
    assert_eq!(client.gui.steps[0].status, ProtoStatus::DlSrc);
    client.reset();
    assert_eq!(client.gui.download_pin, None);
}

#[test]
fn user_identification() {
    let mut client = Client::new(Server {
        userid: None,
        ..server()
    });
    client.tick();
    client.run(Message::SrcSelect(1));
    client.run(Message::DstSelect(2));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::UserID));
    // asked again on each tick
    client.tick();
    assert!(matches!(client.gui.state, State::UserID));
    assert_eq!(client.log(), ["devices", "userid", "userid"]);
    // once identified, the transfer goes on
    client.server().userid = Some("bob".into());
    client.tick();
    assert!(matches!(client.gui.state, State::ReadDir(_)));
    assert_eq!(client.gui.userid.as_deref(), Some("bob"));
    assert_eq!(
        client.log()[..2],
        ["userid", "inittransfer 1 2 Some(0) None"]
    );
    client.reset();
}

#[test]
fn user_identification_cancelled() {
    let mut client = Client::new(Server {
        userid: None,
        ..server()
    });
    client.tick();
    client.run(Message::SrcSelect(1));
    client.run(Message::DstSelect(2));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::UserID));
    client.run(Message::Nok);
    assert!(matches!(client.gui.state, State::Init));
    assert_eq!((client.gui.src_id, client.gui.dst_id), (None, None));
    client.reset();
}

#[test]
fn errors_end_the_session() {
    let mut client = Client::new(Server {
        init_error: Some("can't open the device".into()),
        ..server()
    });
    client.tick();
    client.run(Message::SrcSelect(1));
    client.run(Message::DstSelect(2));
    client.run(Message::Ok);
    assert!(
        matches!(client.gui.state, State::Error(ref err) if err.contains("can't open the device")),
        "{:?}",
        client.gui.state
    );
    assert!(!client.gui.busy);
    client.log();
    // Nok ends the session
    client.run(Message::Nok);
    assert!(matches!(client.gui.state, State::Connect));
    assert_eq!(client.log(), ["end"]);
    client.join();
}

#[test]
fn readdir_error() {
    let mut client = Client::new(server());
    client.open_source();
    client.run(Message::ReadDir("/missing".into()));
    assert!(matches!(client.gui.state, State::Error(ref err) if err.contains("no such directory")));
    client.reset();
}

#[test]
fn server_gone_during_status() {
    let mut client = Client::new(Server {
        // the server stops without AllDone
        statuses: vec![ProtoStatus::ReadSrc],
        ..server()
    });
    client.open_source();
    client.run(Message::SelectFile("/a.txt".into()));
    client.run(Message::Ok);
    assert!(
        matches!(client.gui.state, State::Status(Status::Error(_))),
        "{:?}",
        client.gui.state
    );
    // the step that failed is still in progress
    assert_eq!(client.gui.steps, [step(ProtoStatus::ReadSrc, false)]);
    client.run(Message::Nok);
    assert!(matches!(client.gui.state, State::Connect));
    client.join();
}

// Tools

#[test]
fn wipe() {
    let mut client = Client::new(Server {
        devices: vec![usb(2, false, true)],
        statuses: vec![
            ProtoStatus::Wipe,
            ProtoStatus::WriteDst,
            ProtoStatus::AllDone,
        ],
        report: None,
        ..server()
    });
    client.tick();
    client.run(Message::Tools);
    client.run(Message::Wipe(false));
    client.run(Message::FsTypeSelect(FsType::Fat));
    client.run(Message::DstSelect(2));
    client.log();
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Done));
    assert_eq!(client.gui.status_title.as_deref(), Some("wipe_title"));
    assert_eq!(client.log(), ["wipe 2 false Fat", "report 0"]);
    // displayed in the order they were received, not in the enum's order
    assert_eq!(
        client.gui.steps,
        [
            step(ProtoStatus::Wipe, true),
            step(ProtoStatus::WriteDst, true),
            step(ProtoStatus::AllDone, true)
        ]
    );
    assert!(client.gui.report.is_none());
    assert_eq!(fs::read_dir(client.reports()).unwrap().count(), 0);
    client.reset();
    assert!(client.gui.status_title.is_none());
}

#[test]
fn wipe_without_device() {
    let mut client = Client::new(server());
    client.run(Message::Wipe(true));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Wipe(true)));
    client.run(Message::Nok);
    assert!(matches!(client.gui.state, State::Init));
    assert!(client.log().is_empty());
    client.reset();
}

#[test]
fn disk_image() {
    let mut client = Client::new(Server {
        statuses: vec![ProtoStatus::DiskImg, ProtoStatus::AllDone],
        report: Some(report("img")),
        ..server()
    });
    client.tick();
    client.run(Message::DiskImg);
    client.run(Message::SrcSelect(1));
    client.log();
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Done));
    assert_eq!(client.log()[0], "imgdisk 1");
    assert_eq!(client.gui.status_title.as_deref(), Some("diskimg"));
    assert!(
        client
            .reports()
            .join("usbsas_report_20251201120000000_img.json")
            .exists()
    );
    client.reset();
}

// Reports

#[test]
fn report_file_name_from_server() {
    // the name can't be a path
    let mut client = Client::new(Server {
        report: Some(TransferReport {
            datetime: "../../2025".into(),
            ..report("../x/y z")
        }),
        ..server()
    });
    client.open_source();
    client.run(Message::SelectFile("/a.txt".into()));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Done));
    let names: Vec<String> = fs::read_dir(client.reports())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["usbsas_report_______2025____x_y_z.json"]);
    assert!(!client.dir.path().join("x").exists());
    client.reset();
}

#[test]
fn report_directory_created() {
    let client = Client::with_config(
        server(),
        "[report]\nwrite_dest = false\nwrite_local = \"REPORTS\"\n",
    );
    assert!(client.reports().is_dir());
}

#[test]
fn report_not_written_without_write_local() {
    let mut client = Client::with_config(server(), "");
    client.start_server();
    client.tick();
    client.open_source();
    client.run(Message::SelectFile("/a.txt".into()));
    client.run(Message::Ok);
    assert!(matches!(client.gui.state, State::Done));
    assert!(!client.reports().exists());
    client.reset();
}

// Sessions

#[test]
fn stale_responses_dropped() {
    let mut client = Client::new(server());
    client.tick();
    // a request of the session is in flight when it's reset
    let pending = client.gui.update(Message::UserID);
    assert!(client.gui.busy);
    let old = client.gui.generation;
    client.reset();
    assert!(!client.gui.busy);
    client.start_server();
    client.tick();
    // its response, and statuses of the old session, are dropped
    client.run(Message::Response(old, Response::UserId(Ok("old".into()))));
    client.run(Message::Response(
        old,
        Response::InitTransfer(Err("old error".into())),
    ));
    assert!(client.gui.userid.is_none());
    assert!(matches!(client.gui.state, State::Init));
    client.gui.state = State::Status(Status::init());
    client.run(Message::Status(old, Status::Error("old".into())));
    assert!(matches!(
        client.gui.state,
        State::Status(Status::Progress(_))
    ));
    drop(pending);
    client.gui.state = State::Init;
    client.reset();
}

#[test]
fn reset_done_of_older_reset_ignored() {
    let mut client = Client::new(server());
    let first = client.gui.reset();
    let second = client.gui.reset();
    // the first one ends the session
    for message in run_task(first) {
        client.run(message);
    }
    assert!(matches!(client.gui.state, State::Init));
    for message in run_task(second) {
        client.run(message);
    }
    assert!(matches!(client.gui.state, State::Connect));
    client.join();
}

#[test]
fn busy_ignores_requests() {
    let mut client = Client::new(server());
    client.open_source();
    client.log();
    // double click on a directory
    let pending = client.gui.update(Message::ReadDir("/dir".into()));
    assert!(client.gui.busy);
    for message in [
        Message::ReadDir("/dir".into()),
        Message::Ok,
        Message::PreviousDir,
        Message::ListFiles,
        Message::UserID,
    ] {
        assert!(into_stream(client.gui.update(message)).is_none());
    }
    for message in run_task(pending) {
        client.run(message);
    }
    assert!(!client.gui.busy);
    assert!(
        client
            .log()
            .iter()
            .all(|line| line.starts_with("readdir /dir"))
    );
    client.reset();
}

#[test]
fn requests_without_connection() {
    let mut client = Client::with_config(server(), "");
    client.gui.state = State::DevSelect;
    client.run(Message::UserID);
    assert!(matches!(client.gui.state, State::Error(ref err) if err == "not connected"));
}

#[test]
fn drop_ends_the_session() {
    let mut client = Client::new(server());
    let Client { gui, thread, .. } = &mut client;
    let gui = std::mem::replace(
        gui,
        GUI::build(conf_parse("").unwrap(), "/nonexistent".into(), false, false),
    );
    drop(gui);
    thread.take().unwrap().join().unwrap();
    assert_eq!(client.log(), ["end"]);
}

// File selection

/// Client browsing `/dir` (`/dir/file_0.txt`... `/dir/file_9.txt`,
/// `/dir/sub`).
fn browsing_dir() -> Client {
    let mut client = Client::new(server());
    client.open_source();
    client.run(Message::ReadDir("/dir".into()));
    client
}

#[test]
fn select_all_files_selects_directory() {
    let mut client = browsing_dir();
    let files = client.gui.current_files.clone();
    for file in &files[..10] {
        client.run(Message::SelectFile(file.clone()));
        assert!(!client.gui.selected.contains("/dir"));
    }
    client.run(Message::SelectFile("/dir/sub".into()));
    assert!(client.gui.selected.contains("/dir"));
    assert_eq!(client.gui.selected.len(), 12);
    // unselecting one unselects the directory
    client.run(Message::UnSelectFile("/dir/file_0.txt".into()));
    assert!(!client.gui.selected.contains("/dir"));
    assert_eq!(client.gui.selected.len(), 10);
    client.reset();
}

#[test]
fn select_all_unselect_all() {
    let mut client = browsing_dir();
    let files = client.gui.current_files.clone();
    client.run(Message::SelectAll(files.clone()));
    assert_eq!(client.gui.selected.len(), 12);
    assert!(client.gui.selected.contains("/dir"));
    client.run(Message::UnselectAll(files));
    assert!(client.gui.selected.is_empty());
    client.reset();
}

#[test]
fn selected_directory_selects_its_content() {
    let mut client = Client::new(server());
    client.open_source();
    client.run(Message::SelectFile("/dir".into()));
    client.run(Message::ReadDir("/dir".into()));
    assert_eq!(client.gui.selected.len(), 12);
    // unselecting a file unselects its parents
    client.run(Message::UnSelectFile("/dir/file_5.txt".into()));
    assert!(!client.gui.selected.contains("/dir"));
    assert_eq!(client.gui.selected.len(), 10);
    client.reset();
}

#[test]
fn unselect_directory_unselects_its_content() {
    let mut client = browsing_dir();
    client.gui.selected = [
        "/",
        "/dir",
        "/dir/sub",
        "/dir/sub/x",
        "/dir/file_1.txt",
        "/dirx",
        "/a.txt",
    ]
    .iter()
    .map(|path| path.to_string())
    .collect();
    client.run(Message::UnSelectFile("/dir".into()));
    // "/dirx" isn't in "/dir"
    assert_eq!(selected(&client.gui), ["/a.txt", "/dirx"]);
    client.reset();
}

#[test]
fn previous_dir() {
    let mut client = Client::new(server());
    client.open_source();
    client.run(Message::ReadDir("/dir/sub".into()));
    assert_eq!(client.gui.current_dir, "/dir/sub");
    for parent in ["/dir", "/", "/"] {
        client.run(Message::PreviousDir);
        assert_eq!(client.gui.current_dir, parent);
    }
    client.reset();
}

#[test]
fn empty_directory_not_selected() {
    let mut client = Client::new(server());
    client.open_source();
    client.run(Message::ReadDir("/dir/sub".into()));
    assert!(client.gui.current_files.is_empty());
    assert!(client.gui.selected.is_empty());
    client.reset();
}

#[test]
fn max_depth_reached() {
    let mut client = Client::new(Server {
        max_depth: vec!["/dir".into()],
        ..server()
    });
    client.open_source();
    // the user stays in the current directory, warned
    client.run(Message::ReadDir("/dir".into()));
    assert_eq!(client.gui.current_dir, "/");
    assert_eq!(client.gui.max_depth_warning.as_deref(), Some("/dir"));
    // opening another directory clears the warning
    client.run(Message::ReadDir("/".into()));
    assert!(client.gui.max_depth_warning.is_none());
    client.reset();
}

// Display

/// Texts displayed by the client.
fn displayed(gui: &GUI) -> Vec<String> {
    use iced::advanced::{
        renderer::Headless,
        widget::{Id, Operation},
    };
    use iced_runtime::user_interface::{Cache, UserInterface};

    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn text(&mut self, _id: Option<&Id>, _bounds: iced::Rectangle, text: &str) {
            self.0.push(text.into());
        }
    }

    let mut renderer = smol::block_on(<iced::Renderer as Headless>::new(
        iced::Font::DEFAULT,
        16.into(),
        Some("tiny-skia"),
    ))
    .unwrap();
    let mut ui: UserInterface<'_, Message, iced::Theme, iced::Renderer> = UserInterface::build(
        gui.view(),
        iced::Size::new(1280.0, 1024.0),
        Cache::new(),
        &mut renderer,
    );
    let mut texts = Texts(vec![]);
    ui.operate(&renderer, &mut texts);
    texts.0
}

/// Names of the source (devices, partitions, files) can't alter how they're
/// displayed.
#[test]
fn names_escaped() {
    const NAME: &str = "evil\u{202e}gpj.\n\u{1b}[2J";
    const ESCAPED: &str = "evil\\u{202e}gpj.\\n\\u{1b}[2J";
    let path = format!("/{NAME}");

    let mut client = Client::new(server());
    let gui = &mut client.gui;
    gui.devices = [(1, true), (2, false)]
        .map(|(id, is_src)| {
            let device = Device::Usb(UsbDevice {
                manufacturer: NAME.into(),
                description: NAME.into(),
                serial: NAME.into(),
                is_src,
                is_dst: !is_src,
                ..Default::default()
            });
            (id, device)
        })
        .into_iter()
        .collect();
    gui.selected.insert(path.clone());
    gui.max_depth_warning = Some(path.clone());
    gui.report = Some(TransferReport {
        errors: vec![path.clone()],
        filtered: vec![path.clone()],
        depth_exceeded: vec![path.clone()],
        rejected: vec![path.clone()],
        ..report("0")
    });

    // With the number of names displayed
    for (state, count) in [
        (State::DevSelect, 6),
        (State::Wipe(true), 3),
        (State::DiskImg, 3),
        (
            State::PartSelect(vec![PartitionInfo {
                name_str: NAME.into(),
                type_str: NAME.into(),
                ..Default::default()
            }]),
            2,
        ),
        // The file, the selected one and the warning
        (State::ReadDir(vec![file(&path, FileType::Regular)]), 3),
        (State::Status(Status::Error(NAME.into())), 1),
        (State::Error(NAME.into()), 1),
        (State::Done, 4),
    ] {
        gui.state = state;
        let texts = displayed(gui).join("|");
        let state = &gui.state;
        assert_eq!(texts.matches("evil").count(), count, "{state:?}: {texts:?}");
        assert_eq!(
            texts.matches(ESCAPED).count(),
            count,
            "{state:?}: {texts:?}"
        );
    }
}

// Translations

/// Keys used by the interface: literals and the keys built from states.
fn i18n_keys() -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for source in [
        include_str!("lib.rs"),
        include_str!("update.rs"),
        include_str!("view.rs"),
    ] {
        for (pattern, end) in [
            ("i18n_txt(\"", '"'),
            ("State::Wait(\"", '"'),
            ("status_title = Some(\"", '"'),
        ] {
            for part in source.split(pattern).skip(1) {
                keys.insert(part.split(end).next().unwrap().to_string());
            }
        }
    }
    for id in view::FAQ {
        keys.insert(format!("faq_{id}"));
        keys.insert(format!("faqr_{id}"));
    }
    let net = HealthCheck::Net("eth0".into());
    for id in HealthCheck::ALL.iter().chain([&net]).map(health::id) {
        keys.insert(format!("health_{id}"));
        keys.insert(format!("health_{id}_ok"));
        keys.insert(format!("health_{id}_nok"));
    }
    for status in 0.. {
        let Ok(status) = ProtoStatus::try_from(status) else {
            break;
        };
        keys.insert(status.as_str_name().to_lowercase());
    }
    keys
}

#[test]
fn translations() {
    let gui = GUI::build(conf_parse("").unwrap(), "/nonexistent".into(), false, false);
    let keys = i18n_keys();
    assert!(keys.len() > 50, "{keys:?}");
    for lang in LANGS {
        let translations = &gui.i18n[lang];
        for key in &keys {
            assert!(translations.contains_key(key), "{lang:?}: no '{key}'");
        }
        // every translation has the keys of the others
        for other in LANGS {
            for key in gui.i18n[other].keys() {
                assert!(translations.contains_key(key), "{lang:?}: no '{key}'");
            }
        }
    }
    // the questions displayed are all the questions translated
    for key in gui.i18n[&LANG::EN].keys() {
        if let Some(id) = key.strip_prefix("faq_").or(key.strip_prefix("faqr_")) {
            assert!(view::FAQ.contains(&id), "'{key}' not in view::FAQ");
        }
    }
}

/// Ids (`view::FAQ`) of the built-in questions of the FAQ displayed with the
/// configuration `config`.
fn faq_ids(config: &str) -> Vec<&'static str> {
    let gui = GUI::build(
        conf_parse(config).unwrap(),
        "/nonexistent".into(),
        false,
        false,
    );
    let faq = gui.faq();
    view::FAQ
        .iter()
        .copied()
        .filter(|id| {
            let question = &gui.i18n[&LANG::EN][&format!("faq_{id}")];
            faq.iter().any(|(q, _)| q == question)
        })
        .collect()
}

#[test]
fn faq() {
    // without the optional features, their questions are hidden
    let optional = ["pin", "analyzing", "rejected", "protected", "privacy"];
    let ids = faq_ids("");
    assert_eq!(ids.len(), view::FAQ.len() - optional.len());
    assert!(!ids.iter().any(|id| optional.contains(id)), "{ids:?}");

    let analyzer = "[analyzer]\nurl = \"https://127.0.0.1/scan\"\nanalyze_net = false\n";
    let ids = faq_ids(&format!(
        "{analyzer}analyze_usb = true\nanalyze_cmd = false\n"
    ));
    for id in ["analyzing", "rejected", "protected", "privacy"] {
        assert!(ids.contains(&id), "{id}");
    }
    // analyzer configured but nothing analyzed
    let ids = faq_ids(&format!(
        "{analyzer}analyze_usb = false\nanalyze_cmd = false\n"
    ));
    assert!(!ids.contains(&"rejected") && !ids.contains(&"privacy"));

    let ids = faq_ids(
        "[source_network]\ndescription = \"d\"\nlongdescr = \"l\"\nurl = \"https://127.0.0.1/dl\"\n",
    );
    assert!(ids.contains(&"pin") && !ids.contains(&"privacy"));
    assert!(faq_ids("keep_tmp_files = true").contains(&"privacy"));
    assert!(!faq_ids("keep_tmp_files = false").contains(&"privacy"));

    // questions of the configuration last, in their language
    let config = "[[faq]]\nquestion = \"Contact?\"\nanswer = \"Ext. 1234\"\n\
        [[faq]]\nquestion = \"Contact ?\"\nanswer = \"Poste 1234\"\nlang = \"fr\"\n";
    let mut gui = GUI::build(
        conf_parse(config).unwrap(),
        "/nonexistent".into(),
        false,
        false,
    );
    assert_eq!(gui.faq().last(), Some(&("Contact?", "Ext. 1234")));
    assert!(!gui.faq().iter().any(|(q, _)| *q == "Contact ?"));
    gui.lang = LANG::FR;
    let faq = gui.faq();
    assert_eq!(
        faq[faq.len() - 2..],
        [("Contact?", "Ext. 1234"), ("Contact ?", "Poste 1234")]
    );
    assert_eq!(faq[0].0, gui.i18n[&LANG::FR]["faq_what"]);
}

#[test]
fn config_lang() {
    for (lang, expected) in [
        (None, LANG::EN),
        (Some("en"), LANG::EN),
        (Some("fr"), LANG::FR),
        (Some("sl"), LANG::SL),
    ] {
        let config = lang.map_or(String::new(), |lang| format!("lang = \"{lang}\""));
        let gui = GUI::build(
            conf_parse(&config).unwrap(),
            "/nonexistent".into(),
            false,
            false,
        );
        assert_eq!(gui.lang, expected);
    }
}

#[test]
#[should_panic(expected = "Unsupported lang")]
fn config_unsupported_lang() {
    GUI::build(
        conf_parse("lang = \"de\"").unwrap(),
        "/nonexistent".into(),
        false,
        false,
    );
}

#[test]
fn user_actions_logged() {
    let mut client = Client::new(server());
    let action = |client: &Client, message: Message| client.gui.user_action(&message);
    assert_eq!(
        action(&client, Message::Faq).as_deref(),
        Some("user opens the FAQ")
    );
    assert_eq!(
        action(&client, Message::Tools).as_deref(),
        Some("user opens the tools menu")
    );
    assert_eq!(
        action(&client, Message::Nok).as_deref(),
        Some("user cancels (home)")
    );
    assert_eq!(
        action(&client, Message::FsTypeSelect(FsType::Exfat)).as_deref(),
        Some("user selects the destination file system EXFAT")
    );
    assert_eq!(
        action(&client, Message::Wipe(true)).as_deref(),
        Some("user chooses a quick wipe of the destination")
    );

    client.tick();
    assert_eq!(
        action(&client, Message::SrcSelect(1)).as_deref(),
        Some("user selects the source USB device 'Manufacturer - Key 1 -  (0-0)'")
    );
    assert_eq!(
        action(&client, Message::DstSelect(42)).as_deref(),
        Some("user selects the destination unknown device 42")
    );
    assert_eq!(
        action(&client, Message::Ok).as_deref(),
        Some("user confirms (device selection)")
    );

    client.open_source();
    client.run(Message::ReadDir("/dir".into()));
    for (message, line) in [
        (
            Message::SelectFile("/dir/a".into()),
            "user selects '/dir/a'",
        ),
        (
            Message::UnSelectFile("/dir/a".into()),
            "user deselects '/dir/a'",
        ),
        (
            Message::SelectAll(vec!["/dir/a".into(), "/dir/b".into()]),
            "user selects all 2 item(s) of '/dir'",
        ),
        (
            Message::UnselectAll(vec!["/dir/a".into()]),
            "user deselects all items of '/dir'",
        ),
        (Message::PreviousDir, "user goes back from '/dir'"),
        (Message::Ok, "user confirms (file selection)"),
    ] {
        assert_eq!(action(&client, message).as_deref(), Some(line));
    }

    // Not user actions, or not logged here (PIN digits, sent by the client
    // itself, or logged by the server)
    for message in [
        Message::UserInput(4),
        Message::Resume,
        Message::ReadDir("/dir".into()),
        Message::ListFiles,
        Message::Tick(Instant::now()),
    ] {
        assert_eq!(action(&client, message), None);
    }
    client.reset();
}

/// Result of `check` with the configuration `config` (without its
/// `[health]` section, which enables it) and the system files under `root`.
fn health_result(config: &str, root: &Path, check: HealthCheck) -> health::Check {
    let mut config = conf_parse(config).unwrap();
    config.health = Some(usbsas_config::Health {
        danger: Some(vec![check.clone()]),
        warning: None,
    });
    let mut checks = health::checks(&config, root).unwrap();
    assert_eq!(checks.len(), 1);
    let result = checks.remove(0);
    assert_eq!(result.check, check);
    result
}

/// Whether `check` passes (see `health_result`).
fn health_check(config: &str, root: &Path, check: HealthCheck) -> bool {
    health_result(config, root, check).level == health::Level::Ok
}

/// Details of the failure of `check` on the system files under `root`, `None`
/// if it passes.
fn health_details(root: &Path, check: HealthCheck) -> Option<Vec<String>> {
    let result = health_result("", root, check);
    (result.level != health::Level::Ok).then_some(result.details)
}

/// Write the file `path` (relative) under `root`, creating its directories.
fn write_sys(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Write the mounts (point, options, type, source) under `root`.
fn write_mounts(root: &Path, mounts: &[(&str, &str, &str, &str)]) {
    let mountinfo: String = mounts
        .iter()
        .enumerate()
        .map(|(i, (point, options, fstype, source))| {
            format!(
                "{} 1 0:{i} / {point} {options} shared:{i} - {fstype} {source} rw\n",
                i + 20
            )
        })
        .collect();
    write_sys(root, "proc/self/mountinfo", &mountinfo);
}

/// Write the EFI variable `name` (with its GUID) under `root`, with the
/// attributes before `value`.
fn write_efivar(root: &Path, name: &str, value: &[u8]) {
    let dir = root.join("sys/firmware/efi/efivars");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), [&[7, 0, 0, 0][..], value].concat()).unwrap();
}

const SECURE_BOOT: &str = "SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";
const SETUP_MODE: &str = "SetupMode-8be4df61-93ca-11d2-aa0d-00e098032b8c";
const DB: &str = "db-d719b2cb-3d3a-4596-a3bc-dad00e67656f";
const KEK: &str = "KEK-8be4df61-93ca-11d2-aa0d-00e098032b8c";

#[test]
fn health_efi_flags() {
    for (check, var, expected) in [
        (HealthCheck::SecureBoot, SECURE_BOOT, 1),
        (HealthCheck::SetupMode, SETUP_MODE, 0),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        // no EFI (legacy boot)
        assert!(!health_check("", dir.path(), check.clone()));
        for (value, ok) in [
            (&[expected][..], true),
            (&[1 - expected], false),
            (&[], false),
            (&[expected, 0], false),
        ] {
            write_efivar(dir.path(), var, value);
            assert_eq!(
                health_check("", dir.path(), check.clone()),
                ok,
                "{var} {value:?}"
            );
        }
        // shorter than the attributes
        fs::write(dir.path().join("sys/firmware/efi/efivars").join(var), [7]).unwrap();
        assert!(!health_check("", dir.path(), check));
    }
}

/// EFI signature list of type `sig_type` with `sigs` (owner, data), the data
/// being of the same size.
fn signature_list(sig_type: [u8; 16], sigs: &[([u8; 16], &[u8])]) -> Vec<u8> {
    let sig_size = 16 + sigs.first().map_or(0, |(_, data)| data.len());
    let header = b"hdr";
    let mut list = sig_type.to_vec();
    list.extend(((28 + header.len() + sigs.len() * sig_size) as u32).to_le_bytes());
    list.extend((header.len() as u32).to_le_bytes());
    list.extend((sig_size as u32).to_le_bytes());
    list.extend(header);
    for (owner, data) in sigs {
        list.extend(owner);
        list.extend(*data);
    }
    list
}

#[test]
fn health_custom_keys() {
    // stored GUIDs: EFI_CERT_X509_GUID, EFI_CERT_SHA256_GUID, Microsoft's owner
    const X509: [u8; 16] = *b"\xa1\x59\xc0\xa5\xe4\x94\xa7\x4a\x87\xb5\xab\x15\x5c\x2b\xf0\x72";
    const SHA256: [u8; 16] = *b"\x26\x16\xc4\xc1\x4c\x50\x92\x40\xac\xa9\x41\xf9\x36\x93\x43\x28";
    const MICROSOFT: [u8; 16] =
        *b"\xbd\x9a\xfa\x77\x59\x03\x32\x4d\xbd\x60\x28\xf4\xe7\x8f\x78\x4b";
    const OWN: [u8; 16] = [0x42; 16];
    let own_cert = signature_list(X509, &[(OWN, b"CN=Our CA, O=Org ")]);
    let check = |db: &[u8], kek: &[u8]| {
        let dir = tempfile::TempDir::new().unwrap();
        write_efivar(dir.path(), DB, db);
        write_efivar(dir.path(), KEK, kek);
        health_check("", dir.path(), HealthCheck::CustomKeys)
    };

    // no EFI, or no db / KEK
    let dir = tempfile::TempDir::new().unwrap();
    assert!(!health_check("", dir.path(), HealthCheck::CustomKeys));
    write_efivar(dir.path(), DB, &own_cert);
    assert!(!health_check("", dir.path(), HealthCheck::CustomKeys));

    assert!(check(&own_cert, &own_cert));
    // several lists, hashes (even owned by Microsoft) aren't certificates
    let hashes = signature_list(SHA256, &[(MICROSOFT, &[0; 32]), (OWN, &[1; 32])]);
    assert!(check(
        &[own_cert.clone(), hashes.clone()].concat(),
        &own_cert
    ));
    // empty databases
    assert!(check(&[], &[]));

    // Microsoft certificates, by owner or by subject
    let ms_owner = signature_list(
        X509,
        &[
            (OWN, b"CN=Our CA, O=Org "),
            (MICROSOFT, b"CN=A CA, O=Corp.  "),
        ],
    );
    let ms_subject = signature_list(X509, &[(OWN, b"O=Microsoft Corporation")]);
    for ms in [&ms_owner, &ms_subject] {
        assert!(!check(&[hashes.clone(), ms.clone()].concat(), &own_cert));
        assert!(!check(&own_cert, ms));
    }

    // malformed lists
    for db in [
        own_cert[..own_cert.len() - 1].to_vec(),
        [own_cert.clone(), vec![0; 10]].concat(),
        // list size smaller than the header
        [&own_cert[..16], &[0; 12][..]].concat(),
        // signature size not dividing the signatures
        signature_list(X509, &[(OWN, b"ab"), (OWN, b"cd")])
            .into_iter()
            .enumerate()
            .map(|(i, b)| if i == 24 { b + 1 } else { b })
            .collect(),
    ] {
        assert!(!check(&db, &own_cert), "{db:?}");
    }
}

#[test]
fn health_uki() {
    let dir = tempfile::TempDir::new().unwrap();
    assert!(!health_check("", dir.path(), HealthCheck::Uki));
    write_efivar(
        dir.path(),
        "LoaderInfo-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f",
        b"s\0",
    );
    assert!(!health_check("", dir.path(), HealthCheck::Uki));
    write_efivar(
        dir.path(),
        "StubInfo-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f",
        b"s\0",
    );
    assert!(health_check("", dir.path(), HealthCheck::Uki));
}

#[test]
fn health_lockdown() {
    let dir = tempfile::TempDir::new().unwrap();
    assert!(!health_check("", dir.path(), HealthCheck::Lockdown));
    let path = dir.path().join("sys/kernel/security");
    fs::create_dir_all(&path).unwrap();
    for (modes, enabled) in [
        ("[none] integrity confidentiality\n", false),
        ("none [integrity] confidentiality\n", true),
        ("none integrity [confidentiality]\n", true),
        ("", false),
    ] {
        fs::write(path.join("lockdown"), modes).unwrap();
        assert_eq!(
            health_check("", dir.path(), HealthCheck::Lockdown),
            enabled,
            "{modes}"
        );
    }
}

#[test]
fn health_landlock() {
    let root = tempfile::TempDir::new().unwrap();
    let problems = |supported: Result<(), String>| {
        let mut config = conf_parse("").unwrap();
        config.health = Some(usbsas_config::Health {
            danger: Some(vec![HealthCheck::Landlock]),
            warning: None,
        });
        let supported = std::cell::RefCell::new(Some(supported));
        let landlock = || supported.borrow_mut().take().expect("probed once");
        let probes = health::Probes {
            addresses: &|_| panic!("no address needed"),
            space: &|_| panic!("no space needed"),
            landlock: &landlock,
        };
        let checks = health::checks_with(&config, root.path(), &probes).unwrap();
        assert_eq!(checks.len(), 1);
        let check = &checks[0];
        let failed = check.level != health::Level::Ok;
        assert_eq!(failed, check.level == health::Level::Danger);
        failed.then(|| check.details.clone())
    };
    assert_eq!(problems(Ok(())), None);
    assert_eq!(
        problems(Err("fully incompatible access-rights: ConnectTcp".into())),
        Some(vec![
            "landlock not fully supported: fully incompatible access-rights: ConnectTcp".into()
        ])
    );
}

#[test]
fn health_hid_ports() {
    for (config, restricted) in [
        ("", false),
        ("[usb_port_accesses]\nports_src = [[1, 2]]", false),
        ("[usb_port_accesses]\nports_hid = [[3, 3]]", true),
        // every HID device rejected
        ("[usb_port_accesses]\nports_hid = []", true),
    ] {
        assert_eq!(
            health_check(config, Path::new("/nonexistent"), HealthCheck::HidPorts),
            restricted,
            "{config}"
        );
    }
}

#[test]
fn health_usb_ports() {
    let missing = |config: &str| {
        let result = health_result(config, Path::new("/nonexistent"), HealthCheck::UsbPorts);
        (result.level != health::Level::Ok).then_some(result.details)
    };
    let both = vec![
        "usb_port_accesses.ports_src".to_string(),
        "usb_port_accesses.ports_dst".to_string(),
    ];
    assert_eq!(missing(""), Some(both.clone()));
    // only HID devices restricted
    assert_eq!(
        missing("[usb_port_accesses]\nports_hid = [[3, 3]]"),
        Some(both)
    );
    assert_eq!(
        missing("[usb_port_accesses]\nports_src = [[1, 2]]"),
        Some(vec!["usb_port_accesses.ports_dst".to_string()])
    );
    assert_eq!(
        missing("[usb_port_accesses]\nports_dst = [[4, 3]]"),
        Some(vec!["usb_port_accesses.ports_src".to_string()])
    );
    assert_eq!(
        missing("[usb_port_accesses]\nports_src = [[1, 2]]\nports_dst = [[4, 3]]"),
        None
    );
    // empty lists reject every device: restricted too
    assert_eq!(
        missing("[usb_port_accesses]\nports_src = []\nports_dst = []"),
        None
    );
}

/// Checks done by the client with the configuration `config`.
fn health_checks(config: &str) -> Option<Vec<HealthCheck>> {
    let gui = GUI::build(
        conf_parse(config).unwrap(),
        "/nonexistent".into(),
        false,
        false,
    );
    gui.health
        .as_ref()
        .map(|checks| checks.iter().map(|check| check.check.clone()).collect())
}

#[test]
fn health_config() {
    // disabled without the [health] section
    assert_eq!(health_checks(""), None);
    // every check by default
    let checks = health_checks("[health]").unwrap();
    assert_eq!(checks.len(), HealthCheck::ALL.len());
    assert!(HealthCheck::ALL.iter().all(|check| checks.contains(check)));
    // only the configured checks, the danger ones first, in their order
    assert_eq!(
        health_checks("[health]\nwarning = [\"secure_boot\"]\ndanger = [\"setup_mode\"]"),
        Some(vec![HealthCheck::SetupMode, HealthCheck::SecureBoot])
    );
    assert_eq!(
        health_checks("[health]\ndanger = [\"setup_mode\"]"),
        Some(vec![HealthCheck::SetupMode])
    );
}

#[test]
fn health_levels() {
    let root = tempfile::TempDir::new().unwrap();
    let levels = |health: &str| {
        let checks = health::checks(&conf_parse(health).unwrap(), root.path()).unwrap();
        let levels: Vec<_> = checks.iter().map(|check| check.level).collect();
        (levels, health::overall(&checks))
    };
    let config = "[health]\ndanger = [\"secure_boot\"]\nwarning = [\"uki\"]";
    // both fail
    assert_eq!(
        levels(config),
        (
            vec![health::Level::Danger, health::Level::Warning],
            health::Level::Danger
        )
    );
    // only the warning fails
    write_efivar(root.path(), SECURE_BOOT, &[1]);
    assert_eq!(
        levels(config),
        (
            vec![health::Level::Ok, health::Level::Warning],
            health::Level::Warning
        )
    );
    write_efivar(
        root.path(),
        "StubInfo-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f",
        b"s\0",
    );
    assert_eq!(
        levels(config),
        (
            vec![health::Level::Ok, health::Level::Ok],
            health::Level::Ok
        )
    );
    assert_eq!(health::overall(&[]), health::Level::Ok);
}

#[test]
fn health_disk_encryption() {
    let check = |root: &Path| health_details(root, HealthCheck::DiskEncryption);
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path();
    // mounts can't be read
    assert_eq!(check(root), Some(vec!["/ not found in the mounts".into()]));

    // LVM on LUKS: /dev/mapper/vg-root -> dm-1, on dm-0
    fs::create_dir_all(root.join("dev/mapper")).unwrap();
    fs::write(root.join("dev/dm-1"), "").unwrap();
    std::os::unix::fs::symlink("../dm-1", root.join("dev/mapper/vg-root")).unwrap();
    write_sys(root, "sys/class/block/dm-1/dm/uuid", "LVM-abcdef\n");
    write_sys(root, "sys/class/block/dm-1/slaves/dm-0", "");
    write_sys(
        root,
        "sys/class/block/dm-0/dm/uuid",
        "CRYPT-LUKS2-1234-root\n",
    );
    write_sys(root, "sys/class/block/dm-0/slaves/sda2", "");
    fs::create_dir_all(root.join("sys/class/block/sda2")).unwrap();
    write_mounts(
        root,
        &[
            ("/", "rw,relatime", "ext4", "/dev/mapper/vg-root"),
            ("/boot", "rw", "ext4", "/dev/sda1"),
        ],
    );
    assert_eq!(check(root), None);

    // LVM without encryption
    write_sys(root, "sys/class/block/dm-0/dm/uuid", "LVM-other\n");
    assert_eq!(check(root), Some(vec!["/ on /dev/mapper/vg-root".into()]));

    for source in ["/dev/sda2", "overlay", "/dev/nonexistent"] {
        write_mounts(root, &[("/", "rw", "ext4", source)]);
        assert_eq!(check(root), Some(vec![format!("/ on {source}")]));
    }
}

#[test]
fn health_tmp_mounts() {
    let check = |root: &Path| health_details(root, HealthCheck::TmpMounts);
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path();
    assert_eq!(
        check(root),
        Some(vec![
            "/tmp: not found in the mounts".into(),
            "/var/tmp: not found in the mounts".into(),
            "/dev/shm: not found in the mounts".into(),
        ])
    );
    let good = "rw,nosuid,nodev,noexec,relatime";
    write_mounts(
        root,
        &[
            ("/", "rw,relatime", "ext4", "/dev/sda2"),
            ("/dev", "rw,nosuid", "devtmpfs", "udev"),
            ("/dev/shm", good, "tmpfs", "tmpfs"),
            ("/tmp", good, "tmpfs", "tmpfs"),
            ("/var/tmp", good, "tmpfs", "tmpfs"),
        ],
    );
    assert_eq!(check(root), None);

    write_mounts(
        root,
        &[
            ("/", "rw,relatime", "ext4", "/dev/sda2"),
            ("/dev", "rw,nosuid", "devtmpfs", "udev"),
            ("/dev/shm", "rw,nosuid,nodev", "tmpfs", "tmpfs"),
            ("/tmp", good, "tmpfs", "tmpfs"),
            // mounted over the first /tmp
            ("/tmp", "rw,nodev", "tmpfs", "tmpfs"),
            // /var/tmp is in /var
            ("/var", "rw,nodev,nosuid", "ext4", "/dev/sda3"),
            // not /var/tmp
            ("/var/tmpfoo", good, "tmpfs", "tmpfs"),
        ],
    );
    assert_eq!(
        check(root),
        Some(vec![
            "/tmp: nosuid, noexec missing".into(),
            "/var/tmp (on /var): noexec missing".into(),
            "/dev/shm: noexec missing".into(),
        ])
    );
}

#[test]
fn health_readonly_root() {
    let check = |root: &Path| health_details(root, HealthCheck::ReadonlyRoot);
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path();
    assert_eq!(check(root), Some(vec!["/ not found in the mounts".into()]));
    write_sys(
        root,
        "proc/self/mountinfo",
        "20 1 8:2 / / ro,relatime shared:1 - ext4 /dev/sda2 ro\n\
         21 20 0:21 / /tmp rw shared:2 - tmpfs tmpfs rw\n",
    );
    assert_eq!(check(root), None);
    write_sys(
        root,
        "proc/self/mountinfo",
        "20 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro\n",
    );
    assert_eq!(check(root), Some(vec![]));
    // ProtectSystem=strict: the client's own view of / is a read only bind
    // mount of a writable file system, mounted with errors=remount-ro
    write_sys(
        root,
        "proc/self/mountinfo",
        "20 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro\n\
         300 20 8:2 / / ro,relatime master:1 - ext4 /dev/sda2 rw,errors=remount-ro\n",
    );
    assert_eq!(check(root), Some(vec![]));
    // same, file system read only
    write_sys(
        root,
        "proc/self/mountinfo",
        "20 1 8:2 / / ro,relatime shared:1 - ext4 /dev/sda2 ro,errors=remount-ro\n\
         300 20 8:2 / / ro,relatime master:1 - ext4 /dev/sda2 ro,errors=remount-ro\n",
    );
    assert_eq!(check(root), None);
    // mount point with a space (escaped), not the root
    write_sys(
        root,
        "proc/self/mountinfo",
        "20 1 8:2 / / ro shared:1 - ext4 /dev/sda2 ro\n\
         21 20 8:17 / /my\\040dir rw shared:2 - ext4 /dev/sdb1 rw\n",
    );
    assert_eq!(check(root), None);
}

#[test]
fn health_kernel_sysctl() {
    let check = |root: &Path| health_details(root, HealthCheck::KernelSysctl);
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path();
    for (name, value) in [
        ("kptr_restrict", "2"),
        ("dmesg_restrict", "1"),
        ("unprivileged_bpf_disabled", "2"),
        ("yama/ptrace_scope", "3"),
        ("kexec_load_disabled", "1"),
        ("sysrq", "0"),
    ] {
        write_sys(
            root,
            &format!("proc/sys/kernel/{name}"),
            &format!("{value}\n"),
        );
    }
    assert_eq!(check(root), None);
    // features not built in the kernel: nothing to restrict
    for name in ["unprivileged_bpf_disabled", "kexec_load_disabled", "sysrq"] {
        fs::remove_file(root.join("proc/sys/kernel").join(name)).unwrap();
    }
    assert_eq!(check(root), None);
    write_sys(root, "proc/sys/kernel/kptr_restrict", "0\n");
    write_sys(root, "proc/sys/kernel/sysrq", "16\n");
    // Yama not built in: ptrace isn't restricted
    fs::remove_file(root.join("proc/sys/kernel/yama/ptrace_scope")).unwrap();
    assert_eq!(
        check(root),
        Some(vec![
            "kernel.kptr_restrict = 0 (2 expected)".into(),
            "kernel.yama.ptrace_scope can't be read".into(),
            "kernel.sysrq = 16 (0 expected)".into(),
        ])
    );
}

#[test]
fn health_dma() {
    let check = |root: &Path| health_details(root, HealthCheck::Dma);
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path();
    assert_eq!(check(root), Some(vec!["no IOMMU enabled".into()]));
    fs::create_dir_all(root.join("sys/class/iommu/dmar0")).unwrap();
    assert_eq!(check(root), None);
    write_sys(
        root,
        "sys/bus/thunderbolt/devices/domain0/security",
        "user\n",
    );
    write_sys(root, "sys/bus/thunderbolt/devices/0-0/security", "none\n");
    assert_eq!(check(root), None);
    write_sys(
        root,
        "sys/bus/thunderbolt/devices/domain1/security",
        "none\n",
    );
    assert_eq!(
        check(root),
        Some(vec!["Thunderbolt domain1: security level none".into()])
    );
}

#[test]
fn health_wireless() {
    let check = |root: &Path| health_details(root, HealthCheck::Wireless);
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path();
    assert_eq!(check(root), None);
    fs::create_dir_all(root.join("sys/class/net/lo")).unwrap();
    fs::create_dir_all(root.join("sys/class/net/eth0")).unwrap();
    assert_eq!(check(root), None);
    fs::create_dir_all(root.join("sys/class/net/wlan0/wireless")).unwrap();
    fs::create_dir_all(root.join("sys/class/net/wlp2s0/phy80211")).unwrap();
    fs::create_dir_all(root.join("sys/class/bluetooth/hci0")).unwrap();
    assert_eq!(
        check(root),
        Some(vec![
            "Wi-Fi interface wlan0".into(),
            "Wi-Fi interface wlp2s0".into(),
            "Bluetooth adapter hci0".into(),
        ])
    );
}

#[test]
fn health_net() {
    let root = tempfile::TempDir::new().unwrap();
    let problems = |interface: &str, addresses: &[&str]| {
        let mut config = conf_parse("").unwrap();
        config.health = Some(usbsas_config::Health {
            danger: None,
            warning: Some(vec![HealthCheck::Net(interface.into())]),
        });
        let addresses: Vec<std::net::IpAddr> =
            addresses.iter().map(|addr| addr.parse().unwrap()).collect();
        let addresses = |name: &str| {
            assert_eq!(name, interface);
            addresses.clone()
        };
        let probes = health::Probes {
            addresses: &addresses,
            space: &|_| panic!("no space needed"),
            landlock: &|| panic!("no landlock needed"),
        };
        let checks = health::checks_with(&config, root.path(), &probes).unwrap();
        assert_eq!(checks.len(), 1);
        let check = &checks[0];
        // orange when listed in warning
        let failed = check.level != health::Level::Ok;
        assert_eq!(failed, check.level == health::Level::Warning);
        failed.then(|| check.details.clone())
    };
    assert_eq!(
        problems("eth0", &[]),
        Some(vec!["eth0 not found".to_string()])
    );
    write_sys(root.path(), "sys/class/net/eth0/operstate", "down\n");
    write_sys(root.path(), "sys/class/net/eth0/flags", "0x1002\n");
    assert_eq!(
        problems("eth0", &[]),
        Some(vec![
            "eth0 is down (operstate: down)".to_string(),
            "eth0 has no IP address".to_string()
        ])
    );
    write_sys(root.path(), "sys/class/net/eth0/operstate", "up\n");
    write_sys(root.path(), "sys/class/net/eth0/flags", "0x1003\n");
    // link-local addresses don't count
    assert_eq!(
        problems("eth0", &["fe80::1", "169.254.3.4"]),
        Some(vec!["eth0 has no IP address".to_string()])
    );
    assert_eq!(problems("eth0", &["fe80::1", "192.168.1.10"]), None);
    assert_eq!(problems("eth0", &["2001:db8::10"]), None);
    // without link state, up if IFF_UP is set
    write_sys(root.path(), "sys/class/net/tun0/operstate", "unknown\n");
    write_sys(root.path(), "sys/class/net/tun0/flags", "0x1091\n");
    assert_eq!(problems("tun0", &["10.8.0.2"]), None);
    write_sys(root.path(), "sys/class/net/tun0/flags", "0x1090\n");
    assert_eq!(
        problems("tun0", &["10.8.0.2"]),
        Some(vec!["tun0 is down (operstate: unknown)".to_string()])
    );
}

#[test]
fn health_kernel_modules() {
    let root = tempfile::TempDir::new().unwrap();
    let check = |root: &Path| health_details(root, HealthCheck::KernelModules);
    // /proc/modules can't be read
    assert_eq!(
        check(root.path()),
        Some(vec![
            "/proc/modules can't be read: No such file or directory (os error 2)".to_string()
        ])
    );
    write_sys(
        root.path(),
        "proc/modules",
        "uinput 24576 1 - Live 0x0000000000000000\n\
         usb_storage 86016 1 uas, Live 0x0000000000000000\n\
         uas 32768 0 - Live 0x0000000000000000\n\
         hid_generic 12288 0 - Live 0x0000000000000000\n",
    );
    // its driver is registered too, reported once
    fs::create_dir_all(root.path().join("sys/bus/usb/drivers/usb-storage")).unwrap();
    assert_eq!(
        check(root.path()),
        Some(vec![
            "usb_storage loaded".to_string(),
            "uas loaded".to_string(),
            "hid_generic loaded".to_string()
        ])
    );
    // built in the kernel: the driver is registered without the module
    write_sys(root.path(), "proc/modules", "");
    fs::create_dir_all(root.path().join("sys/bus/usb/drivers/uas")).unwrap();
    fs::create_dir_all(root.path().join("sys/bus/hid/drivers/hid-generic")).unwrap();
    assert_eq!(
        check(root.path()),
        Some(vec![
            "usb_storage built in the kernel".to_string(),
            "uas built in the kernel".to_string(),
            "hid built in the kernel".to_string(),
            "hid_generic built in the kernel".to_string()
        ])
    );
    // hid and mousedev register no driver: their bus and their device
    fs::remove_dir_all(root.path().join("sys")).unwrap();
    fs::create_dir_all(root.path().join("sys/bus/hid")).unwrap();
    fs::create_dir_all(root.path().join("sys/class/input/mice")).unwrap();
    assert_eq!(
        check(root.path()),
        Some(vec![
            "hid built in the kernel".to_string(),
            "mousedev built in the kernel".to_string()
        ])
    );
    // only usbsas' own modules (uinput) and others
    fs::remove_dir_all(root.path().join("sys")).unwrap();
    write_sys(
        root.path(),
        "proc/modules",
        "uinput 24576 1 - Live 0x0000000000000000\n\
         usb_storage_x 1 0 - Live 0x0000000000000000\n",
    );
    assert_eq!(check(root.path()), None);
    // a danger by default
    let config = conf_parse("[health]").unwrap();
    assert!(
        config
            .health
            .unwrap()
            .danger()
            .contains(&HealthCheck::KernelModules)
    );
}

#[test]
fn health_usb_authorization() {
    let root = tempfile::TempDir::new().unwrap();
    let root = root.path();
    let check = |root: &Path| health_details(root, HealthCheck::UsbAuthorization);
    assert_eq!(
        check(root),
        Some(vec!["usbcore.authorized_default can't be read".to_string()])
    );
    // Debian's default: every device but wireless ones
    write_sys(
        root,
        "sys/module/usbcore/parameters/authorized_default",
        "-1\n",
    );
    assert_eq!(
        check(root),
        Some(vec![
            "usbcore.authorized_default = -1 (0 expected)".to_string()
        ])
    );
    write_sys(
        root,
        "sys/module/usbcore/parameters/authorized_default",
        "0\n",
    );
    assert_eq!(check(root), None);
    // every root hub must deny interfaces by default, devices and interfaces
    // are ignored
    write_sys(
        root,
        "sys/bus/usb/devices/usb1/interface_authorized_default",
        "0\n",
    );
    write_sys(
        root,
        "sys/bus/usb/devices/usb2/interface_authorized_default",
        "1\n",
    );
    fs::create_dir_all(root.join("sys/bus/usb/devices/usb3")).unwrap();
    write_sys(root, "sys/bus/usb/devices/1-2/authorized", "1\n");
    write_sys(root, "sys/bus/usb/devices/1-2:1.0/authorized", "1\n");
    assert_eq!(
        check(root),
        Some(vec![
            "usb2: interface_authorized_default = 1 (0 expected)".to_string(),
            "usb3: interface_authorized_default can't be read".to_string()
        ])
    );
    write_sys(
        root,
        "sys/bus/usb/devices/usb2/interface_authorized_default",
        "0\n",
    );
    write_sys(
        root,
        "sys/bus/usb/devices/usb3/interface_authorized_default",
        "0\n",
    );
    assert_eq!(check(root), None);
    // a warning by default
    let config = conf_parse("[health]").unwrap();
    assert!(
        config
            .health
            .unwrap()
            .warning()
            .contains(&HealthCheck::UsbAuthorization)
    );
}

#[test]
fn health_free_space() {
    let root = Path::new("/root");
    let problems = |out_directory: &str, space: std::io::Result<health::Space>| {
        let mut config =
            conf_parse(&format!("out_directory = \"{out_directory}\"\n[health]")).unwrap();
        config.health.as_mut().unwrap().warning = Some(vec![HealthCheck::FreeSpace]);
        let space = |path: &Path| {
            // the out_directory of the configuration, under root
            assert_eq!(path, root.join(out_directory.trim_start_matches('/')));
            match &space {
                Ok(space) => Ok(*space),
                Err(err) => Err(std::io::Error::new(err.kind(), err.to_string())),
            }
        };
        let probes = health::Probes {
            addresses: &|_| panic!("no address needed"),
            space: &space,
            landlock: &|| panic!("no landlock needed"),
        };
        let checks = health::checks_with(&config, root, &probes).unwrap();
        assert_eq!(checks.len(), 1);
        let failed = checks[0].level != health::Level::Ok;
        assert_eq!(failed, checks[0].level == health::Level::Warning);
        failed.then(|| checks[0].details.clone())
    };
    let space = |available, total| Ok(health::Space { available, total });
    const GIB: u64 = 1 << 30;
    // at least 20% available
    assert_eq!(
        problems("/var/lib/usbsas", space(20 * GIB, 100 * GIB)),
        None
    );
    assert_eq!(
        problems("/var/lib/usbsas", space(100 * GIB, 100 * GIB)),
        None
    );
    assert_eq!(
        problems("/var/lib/usbsas", space(19 * GIB, 100 * GIB)),
        Some(vec![
            "/root/var/lib/usbsas: 19.0 GiB available out of 100.0 GiB (19%, 20% expected)"
                .to_string()
        ])
    );
    // no overflow with huge file systems
    assert_eq!(problems("/data", space(u64::MAX / 4, u64::MAX)), None);
    assert!(problems("/data", space(u64::MAX / 6, u64::MAX)).is_some());
    assert_eq!(
        problems(
            "/missing",
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "not found"
            ))
        ),
        Some(vec!["/root/missing: not found".to_string()])
    );
}

#[test]
fn health_free_space_real() {
    // the actual file system of a temporary directory can be measured
    let dir = tempfile::TempDir::new().unwrap();
    let mut config = conf_parse(&format!(
        "out_directory = \"{}\"\n[health]\nwarning = [\"free_space\"]",
        dir.path().display()
    ))
    .unwrap();
    let checks = health::checks(&config, Path::new("/")).unwrap();
    assert_eq!(checks[0].check, HealthCheck::FreeSpace);
    // missing directory
    config.out_directory = dir.path().join("missing").display().to_string();
    let checks = health::checks(&config, Path::new("/")).unwrap();
    assert_eq!(checks[0].level, health::Level::Warning);
}

#[test]
fn health_names() {
    // the configuration names the checks with their translation id
    for check in HealthCheck::ALL {
        assert_eq!(
            HealthCheck::try_from(health::id(check).to_string()).as_ref(),
            Ok(check)
        );
    }
    assert_eq!(
        HealthCheck::try_from("net/eth0".to_string()),
        Ok(HealthCheck::Net("eth0".into()))
    );
}

#[test]
fn health_refresh() {
    let root = tempfile::TempDir::new().unwrap();
    let config = conf_parse(
        "out_directory = \"/data\"\n[health]\n\
         danger = [\"secure_boot\", \"free_space\"]\nwarning = [\"net/eth0\"]",
    )
    .unwrap();
    let available = std::cell::Cell::new(0);
    let space = |_: &Path| {
        Ok(health::Space {
            available: available.get(),
            total: 100,
        })
    };
    let probes = health::Probes {
        addresses: &|_| vec!["192.168.1.10".parse().unwrap()],
        space: &space,
        landlock: &|| panic!("no landlock needed"),
    };
    let levels =
        |checks: &[health::Check]| -> Vec<_> { checks.iter().map(|check| check.level).collect() };
    let mut checks = health::checks_with(&config, root.path(), &probes).unwrap();
    assert_eq!(
        levels(&checks),
        [
            health::Level::Danger,
            health::Level::Danger,
            health::Level::Warning
        ]
    );
    // everything is fixed, only free_space and net/eth0 are done again
    write_efivar(root.path(), SECURE_BOOT, &[1]);
    available.set(50);
    write_sys(root.path(), "sys/class/net/eth0/operstate", "up\n");
    health::refresh_with(&mut checks, &config, root.path(), &probes);
    assert_eq!(
        levels(&checks),
        [health::Level::Danger, health::Level::Ok, health::Level::Ok]
    );
    assert!(checks[1].details.is_empty());
    // they fail again with the level of their list
    available.set(10);
    fs::remove_dir_all(root.path().join("sys/class/net/eth0")).unwrap();
    health::refresh_with(&mut checks, &config, root.path(), &probes);
    assert_eq!(
        levels(&checks),
        [
            health::Level::Danger,
            health::Level::Danger,
            health::Level::Warning
        ]
    );
    assert_eq!(checks[2].details, ["eth0 not found"]);
}

#[test]
fn health_refresh_on_reset() {
    // the working directory doesn't exist yet: free_space fails
    let dir = tempfile::TempDir::new().unwrap();
    let out = dir.path().join("out");
    let mut client = Client::with_config(
        server(),
        &format!(
            "out_directory = \"{}\"\n[health]\nwarning = [\"free_space\"]",
            out.display()
        ),
    );
    let level = |client: &Client| client.gui.health.as_ref().unwrap()[0].level;
    assert_eq!(level(&client), health::Level::Warning);
    client.start_server();
    client.run(Message::Tick(Instant::now()));
    fs::create_dir(&out).unwrap();
    // not done again during the session
    client.run(Message::HealthPopup(true));
    assert_eq!(level(&client), health::Level::Warning);
    client.reset();
    assert_eq!(level(&client), health::Level::Ok);
}

#[test]
fn health_popup() {
    // indicator disabled: the popup can't be shown
    let mut client = Client::new(server());
    assert!(client.gui.health.is_none());
    client.run(Message::HealthPopup(true));
    assert!(!client.gui.health_popup);

    let mut client = Client::with_config(server(), "[health]");
    client.start_server();
    client.run(Message::Tick(Instant::now()));
    assert!(!client.gui.health_popup);
    client.run(Message::HealthPopup(true));
    assert!(client.gui.health_popup);
    // the popup doesn't change the state of the session
    assert!(matches!(client.gui.state, State::Init));
    client.run(Message::HealthPopup(false));
    assert!(!client.gui.health_popup);
}

// Progress steps

#[test]
fn steps_follow_statuses() {
    let mut steps = Vec::new();
    // a step is in progress from its first status until its final one
    update_steps(&mut steps, &status(ProtoStatus::ReadSrc, 0, 10, false));
    update_steps(&mut steps, &status(ProtoStatus::ReadSrc, 10, 10, false));
    assert_eq!(steps, [step(ProtoStatus::ReadSrc, false)]);
    update_steps(&mut steps, &status(ProtoStatus::ReadSrc, 0, 0, true));
    assert_eq!(steps, [step(ProtoStatus::ReadSrc, true)]);
    // the next one is appended, even if it comes first in the enum
    update_steps(&mut steps, &status(ProtoStatus::UploadDst, 0, 20, false));
    update_steps(&mut steps, &status(ProtoStatus::DlSrc, 0, 0, false));
    // a new step ends the previous ones, even without their final status
    assert_eq!(
        steps,
        [
            step(ProtoStatus::ReadSrc, true),
            step(ProtoStatus::UploadDst, true),
            step(ProtoStatus::DlSrc, false)
        ]
    );
    // unknown values are kept as such
    update_steps(
        &mut steps,
        &ResponseStatus {
            status: 1000,
            ..Default::default()
        },
    );
    assert_eq!(steps.last(), Some(&step(ProtoStatus::Unknown, false)));
}
