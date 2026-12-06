#![cfg(feature = "integration-tests")]

use assert_cmd::prelude::*;
use digest_io::IoWrapper;
use hex_literal::hex;
use nix::{
    sys::signal::{self, SIGTERM},
    unistd::Pid,
};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error,
    fs,
    io::{self, Write},
    process::{Child, Command},
    thread::sleep,
    time::Duration,
};
use usbsas_comm::{ComRqUsbsas, ProtoReqCommon, ProtoReqUsbsas};
use usbsas_process::{UsbsasChild, UsbsasChildSpawner};
use usbsas_proto::{
    self as proto,
    common::{FsType, Status, device::Device},
};

const OUT_DEV_SIZE: usize = 10;

struct IntegrationTester {
    wdir: String,
    conf_file: String,
    av_dir: String,
    client: reqwest::blocking::Client,
    usbsas: UsbsasChild<ComRqUsbsas>,
    analyzer_server: Child,
}

impl IntegrationTester {
    fn new() -> Self {
        let test_data_dir =
            env::var("CARGO_MANIFEST_DIR").expect("missing env var") + "/tests/resources";
        let conf_file = format!("{test_data_dir}/config_test.toml");

        // create dirs
        let wdir = String::from("/tmp/usbsas-tests");
        let av_dir = format!("{wdir}/av");
        for dir in &[&wdir, &av_dir] {
            if let Err(err) = fs::create_dir(dir) {
                if err.kind() != io::ErrorKind::AlreadyExists {
                    panic!("couldn't create \"{dir}\": {err}")
                }
            }
        }

        unsafe {
            env::set_var("USBSAS_SESSION_ID", "integration-tests");
        }

        // Start analyzer server
        let analyzer_server = Command::cargo_bin("usbsas-analyzer-server")
            .expect("Couldn't run analyzer server")
            .args(["-d", &av_dir])
            //.stdout(Stdio::null())
            .spawn()
            .expect("Couldn't run analyzer server");

        // uncompress mock input dev in working dir
        let mock_in_dev = format!("{wdir}/mock_in_dev.img");
        let mut mock_file = fs::File::create(&mock_in_dev).expect("couldn't create file");

        let file_reader = io::BufReader::new(
            fs::File::open(format!("{}/{}", test_data_dir, "mock_in_dev.img.gz")).unwrap(),
        );
        let mut decoder = flate2::bufread::GzDecoder::new(file_reader);
        io::copy(&mut decoder, &mut mock_file).expect("decode input file");
        unsafe {
            env::set_var("USBSAS_MOCK_IN_DEV", mock_in_dev);
        }

        // create mock output dev
        let mock_out_dev = format!("{wdir}/mock_out_dev.img");
        let zero_buf = vec![0; 1024 * 1024];
        let mut out_file = fs::File::create(&mock_out_dev).expect("out file");
        for _ in 0..OUT_DEV_SIZE {
            out_file.write_all(&zero_buf).expect("zeroing out file");
        }
        unsafe {
            env::set_var("USBSAS_MOCK_OUT_DEV", mock_out_dev);
        }

        // Copy export bundle in working dir
        let _ = fs::create_dir(format!("{av_dir}/Tartempion"));
        fs::copy(
            format!("{test_data_dir}/bundle_test.tar.gz"),
            format!("{av_dir}/Tartempion/123456.tar.gz"),
        )
        .expect("copy file");

        // Start usbsas
        //env::set_var("RUST_LOG", "error");
        let usbsas = UsbsasChildSpawner::new("usbsas")
            .args(&["-c", &conf_file])
            .spawn::<ComRqUsbsas>()
            .expect("can't spawn usbsas");

        // web client to talk to analyzer-server
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .expect("couldn't build reqwest client");

        // Wait for analyzer server to be ready
        loop {
            match client.get("http://127.0.0.1:8042/").send() {
                Ok(_) => break,
                Err(_) => {
                    sleep(Duration::from_secs(2));
                }
            }
        }

        IntegrationTester {
            wdir,
            conf_file,
            av_dir,
            client,
            usbsas,
            analyzer_server,
        }
    }

    /// Get the report, requesting its chunks one after the other.
    fn report(&mut self) -> std::io::Result<Option<proto::common::TransferReport>> {
        let mut chunks = proto::usbsas::ReportChunks::default();
        loop {
            let chunk = self.comm().report(proto::usbsas::RequestReport {
                offset: chunks.offset(),
            })?;
            if chunks.add(chunk)? {
                break;
            }
        }
        chunks.into_report()
    }

    fn comm(&mut self) -> &mut ComRqUsbsas {
        &mut self.usbsas.comm
    }

    fn reset(&mut self) {
        let conf_file = self.conf_file.clone();
        self.reset_with_conf(&conf_file);
    }

    fn reset_with_conf(&mut self, conf_file: &str) {
        // end usbsas
        self.usbsas.comm.end().expect("end usbsas");

        // reset out file
        let mock_out_dev = format!("{}/mock_out_dev.img", self.wdir);
        let zero_buf = vec![0; 1024 * 1024];
        let mut out_file = fs::File::create(&mock_out_dev).expect("out file");
        for _ in 0..OUT_DEV_SIZE {
            out_file.write_all(&zero_buf).expect("zeroing out file");
        }

        // start new usbsas
        self.usbsas = UsbsasChildSpawner::new("usbsas")
            .args(&["-c", conf_file])
            .spawn::<ComRqUsbsas>()
            .expect("can't spawn usbsas");
    }

    // USB to USB transfer
    // read FAT partition, write NTFS partition
    fn usb_to_usb(&mut self) -> Result<(), Box<dyn Error>> {
        let devices = self
            .comm()
            .devices(proto::usbsas::RequestDevices { include_alt: false })?
            .devices;
        assert_eq!(devices.len(), 2);
        let in_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Usb(_)) && device.is_src()
                } else {
                    false
                }
            })
            .expect("couldn't find input device");
        let out_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Usb(_)) && device.is_dst()
                } else {
                    false
                }
            })
            .expect("couldn't find out device");

        let id = self.comm().userid(proto::usbsas::RequestUserId {})?.userid;
        assert_eq!(id, "Tartempion");

        self.comm()
            .inittransfer(proto::usbsas::RequestInitTransfer {
                source: in_dev.id,
                destination: out_dev.id,
                fstype: Some(FsType::Ntfs.into()),
                pin: None,
            })?;
        let parts = self
            .comm()
            .partitions(proto::usbsas::RequestPartitions {})?
            .partitions;
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1].type_str, "FAT");
        let _ = self
            .comm()
            .openpartition(proto::usbsas::RequestOpenPartition { index: 1 })?;

        let files = self
            .comm()
            .readdir(proto::usbsas::RequestReadDir {
                path: "/".into(),
                index: 0,
            })?
            .filesinfo;
        assert_eq!(files.len(), 7);

        // Selection sent in 2 pages (the duplicate "/" is ignored), the
        // first one is only acknowledged
        let rep = self.comm().selectfiles(proto::usbsas::RequestSelectFiles {
            selected: vec!["/".into()],
            total: 2,
        })?;
        assert_eq!(rep.received, 1);
        let _ = self.comm().selectfiles(proto::usbsas::RequestSelectFiles {
            selected: vec!["/".into()],
            total: 2,
        })?;

        loop {
            let resp = self.usbsas.comm.recv_status()?;
            if resp.status == i32::from(Status::AllDone) {
                break;
            }
        }

        let report = self.report()?.unwrap();

        assert_eq!(
            report.file_names,
            [
                "/chicken.pdf",
                "/quiche/lorem ipsum.txt",
                "/quiche/plop/random.bin",
                "/tree 🌲.txt",
                "/usbsas-logo.svg"
            ]
        );
        assert_eq!(
            report.filtered,
            ["/AUTORUN.INF", "/Micro$oft.lnk", "/quiche/.DS_STORE"]
        );
        assert_eq!(report.rejected, ["infected/eicar.com"]);

        assert_eq!(
            sha256(&env::var("USBSAS_MOCK_OUT_DEV")?)?,
            hex!("2543127c8186f6ab598dcf66854a86c79b196690a72527aeba634bb02b533d2a")
        );
        Ok(())
    }

    // USB to USB transfer with max_depth = 2: "/quiche/plop" can't be browsed
    // and its content isn't transferred
    fn usb_to_usb_max_depth(&mut self) -> Result<(), Box<dyn Error>> {
        let devices = self
            .comm()
            .devices(proto::usbsas::RequestDevices { include_alt: false })?
            .devices;
        let find_dev = |src: bool| {
            devices
                .iter()
                .find(|dev| match &dev.device {
                    Some(device) => {
                        matches!(device, Device::Usb(_))
                            && if src {
                                device.is_src()
                            } else {
                                device.is_dst()
                            }
                    }
                    None => false,
                })
                .expect("couldn't find device")
                .id
        };
        let (in_id, out_id) = (find_dev(true), find_dev(false));

        let _ = self.comm().userid(proto::usbsas::RequestUserId {})?;
        self.comm()
            .inittransfer(proto::usbsas::RequestInitTransfer {
                source: in_id,
                destination: out_id,
                fstype: Some(FsType::Ntfs.into()),
                pin: None,
            })?;
        let _ = self
            .comm()
            .partitions(proto::usbsas::RequestPartitions {})?;
        let _ = self
            .comm()
            .openpartition(proto::usbsas::RequestOpenPartition { index: 1 })?;

        let rep = self.comm().readdir(proto::usbsas::RequestReadDir {
            path: "/quiche".into(),
            index: 0,
        })?;
        assert!(!rep.max_depth_reached);
        assert_eq!(rep.total, rep.filesinfo.len() as u64);
        assert!(rep.filesinfo.iter().any(|f| f.path == "/quiche/plop"));

        let rep = self.comm().readdir(proto::usbsas::RequestReadDir {
            path: "/quiche/plop".into(),
            index: 0,
        })?;
        assert!(rep.max_depth_reached);
        assert!(rep.filesinfo.is_empty());

        let _ = self.comm().selectfiles(proto::usbsas::RequestSelectFiles {
            selected: vec!["/".into()],
            total: 1,
        })?;
        loop {
            let resp = self.usbsas.comm.recv_status()?;
            if resp.status == i32::from(Status::AllDone) {
                break;
            }
        }

        let report = self.report()?.unwrap();
        assert_eq!(report.depth_exceeded, ["/quiche/plop"]);
        assert!(
            report
                .file_names
                .contains(&"/quiche/lorem ipsum.txt".to_string())
        );
        assert!(
            !report
                .file_names
                .contains(&"/quiche/plop/random.bin".to_string())
        );
        Ok(())
    }

    // USB to USB transfer with max_entries = 5: the root directory of the FAT
    // partition alone has 7 entries, so the expansion of the selection reaches
    // the limit and the transfer is aborted before anything is written.
    // With `too_many_selected`, the client announces more selected paths than
    // max_entries and the selection is rejected at its first page instead.
    fn usb_to_usb_max_entries(&mut self, too_many_selected: bool) -> Result<(), Box<dyn Error>> {
        let devices = self
            .comm()
            .devices(proto::usbsas::RequestDevices { include_alt: false })?
            .devices;
        let find_dev = |src: bool| {
            devices
                .iter()
                .find(|dev| match &dev.device {
                    Some(device) => {
                        matches!(device, Device::Usb(_))
                            && if src {
                                device.is_src()
                            } else {
                                device.is_dst()
                            }
                    }
                    None => false,
                })
                .expect("couldn't find device")
                .id
        };
        let (in_id, out_id) = (find_dev(true), find_dev(false));

        let _ = self.comm().userid(proto::usbsas::RequestUserId {})?;
        self.comm()
            .inittransfer(proto::usbsas::RequestInitTransfer {
                source: in_id,
                destination: out_id,
                fstype: Some(FsType::Ntfs.into()),
                pin: None,
            })?;
        let _ = self
            .comm()
            .partitions(proto::usbsas::RequestPartitions {})?;
        let _ = self
            .comm()
            .openpartition(proto::usbsas::RequestOpenPartition { index: 1 })?;

        // Browsing isn't limited
        let files = self
            .comm()
            .readdir(proto::usbsas::RequestReadDir {
                path: "/".into(),
                index: 0,
            })?
            .filesinfo;
        assert_eq!(files.len(), 7);

        let err = self
            .comm()
            .selectfiles(proto::usbsas::RequestSelectFiles {
                selected: vec!["/".into()],
                // More paths announced than max_entries: rejected at the
                // first page. Otherwise rejected while expanding "/".
                total: if too_many_selected { 6 } else { 1 },
            })
            .expect_err("selection should exceed max_entries");
        assert!(
            err.to_string()
                .contains("Too many files selected (more than 5)"),
            "unexpected error: {err}"
        );

        let report = self.report()?.unwrap();
        assert!(
            report
                .status
                .contains("Too many files selected (more than 5)")
        );
        assert!(report.file_names.is_empty());
        assert!(report.files_info.is_empty());

        // Nothing was written on the destination
        assert!(
            fs::read(env::var("USBSAS_MOCK_OUT_DEV")?)?
                .iter()
                .all(|b| *b == 0)
        );
        Ok(())
    }

    // USB to network transfer
    // read NTFS partition
    fn usb_to_net(&mut self) -> Result<(), Box<dyn Error>> {
        let devices = self
            .comm()
            .devices(proto::usbsas::RequestDevices { include_alt: true })?
            .devices;
        let in_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Usb(_)) && device.is_src()
                } else {
                    false
                }
            })
            .expect("couldn't find input device");
        let out_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Network(_)) && device.is_dst()
                } else {
                    false
                }
            })
            .expect("couldn't find out device");

        let id = self.comm().userid(proto::usbsas::RequestUserId {})?.userid;
        assert_eq!(id, "Tartempion");

        self.comm()
            .inittransfer(proto::usbsas::RequestInitTransfer {
                source: in_dev.id,
                destination: out_dev.id,
                fstype: None,
                pin: None,
            })?;
        let parts = self
            .comm()
            .partitions(proto::usbsas::RequestPartitions {})?
            .partitions;
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].type_str, "NTFS");
        let _ = self
            .comm()
            .openpartition(proto::usbsas::RequestOpenPartition { index: 0 })?;

        let _ = self.comm().selectfiles(proto::usbsas::RequestSelectFiles {
            selected: vec!["/".into()],
            total: 1,
        })?;

        loop {
            let resp = self.usbsas.comm.recv_status()?;
            if resp.status == i32::from(Status::AllDone) {
                break;
            }
        }

        assert_eq!(
            sha256(&format!("{}/{}/bundle_test.tar", self.av_dir, id))?,
            hex!("e47b5ae1ce68b002f52c31322b21de629d0a24bc139205208b10e903da6ddb9a")
        );

        Ok(())
    }

    // Network to USB
    // write exfat partition
    fn net_to_usb(&mut self) -> Result<(), Box<dyn Error>> {
        let devices = self
            .comm()
            .devices(proto::usbsas::RequestDevices { include_alt: true })?
            .devices;
        let in_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Network(_)) && device.is_src()
                } else {
                    false
                }
            })
            .expect("couldn't find input device");
        let out_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Usb(_)) && device.is_dst()
                } else {
                    false
                }
            })
            .expect("couldn't find out device");

        let _ = self.comm().userid(proto::usbsas::RequestUserId {})?.userid;

        self.comm()
            .inittransfer(proto::usbsas::RequestInitTransfer {
                source: in_dev.id,
                destination: out_dev.id,
                fstype: Some(FsType::Exfat.into()),
                pin: Some("123456".into()),
            })?;

        loop {
            let resp = self.usbsas.comm.recv_status()?;
            if resp.status == i32::from(Status::AllDone) {
                break;
            }
        }

        assert_eq!(
            sha256(&env::var("USBSAS_MOCK_OUT_DEV")?)?,
            hex!("39fbd70e34b46c50af151a1bc2289a48cc57561bf81d5478ab41f48504b9041d")
        );

        Ok(())
    }

    // USB to cmd transfer
    // read ext4 partition
    fn usb_to_cmd(&mut self) -> Result<(), Box<dyn Error>> {
        let devices = self
            .comm()
            .devices(proto::usbsas::RequestDevices { include_alt: true })?
            .devices;
        let in_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Usb(_)) && device.is_src()
                } else {
                    false
                }
            })
            .expect("couldn't find input device");
        let out_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Command(_)) && device.is_dst()
                } else {
                    false
                }
            })
            .expect("couldn't find out device");

        let _ = self.comm().userid(proto::usbsas::RequestUserId {})?.userid;

        self.comm()
            .inittransfer(proto::usbsas::RequestInitTransfer {
                source: in_dev.id,
                destination: out_dev.id,
                fstype: Some(FsType::Ntfs.into()),
                pin: None,
            })?;
        let parts = self
            .comm()
            .partitions(proto::usbsas::RequestPartitions {})?
            .partitions;
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[2].type_str, "Linux/Ext");
        let _ = self
            .comm()
            .openpartition(proto::usbsas::RequestOpenPartition { index: 2 })?;

        let _ = self.comm().selectfiles(proto::usbsas::RequestSelectFiles {
            selected: vec!["/".into()],
            total: 1,
        })?;

        loop {
            let resp = self.usbsas.comm.recv_status()?;
            if resp.status == i32::from(Status::AllDone) {
                break;
            }
        }

        assert_eq!(
            sha256(&format!("{}/quiche.tar", self.wdir))?,
            hex!("f79d9af346cbb1389e1c7c5cff0e3ee5b3bf821b0b3c99ab7f6ebd2c0273b7bf")
        );

        Ok(())
    }

    fn wipe(&mut self) -> Result<(), Box<dyn Error>> {
        let devices = self
            .usbsas
            .comm
            .devices(proto::usbsas::RequestDevices { include_alt: false })?
            .devices;
        let out_dev = devices
            .iter()
            .find(|dev| {
                if let Some(device) = &(dev).device {
                    matches!(device, Device::Usb(_)) && device.is_dst()
                } else {
                    false
                }
            })
            .expect("couldn't find out device");

        self.usbsas.comm.wipe(proto::usbsas::RequestWipe {
            id: out_dev.id,
            fstype: FsType::Ntfs.into(),
            quick: true,
        })?;

        loop {
            let resp = self.usbsas.comm.recv_status()?;
            if resp.status == i32::from(Status::AllDone) {
                break;
            }
        }

        assert_eq!(
            sha256(&env::var("USBSAS_MOCK_OUT_DEV")?)?,
            hex!("742a1597f5728949453d60a27d43479795c97afa9834e5a9dd5b4dc33c896b3e")
        );

        Ok(())
    }

    /// Id of the USB source (mock input device).
    fn usb_src_id(&mut self) -> Result<u64, Box<dyn Error>> {
        let devices = self
            .comm()
            .devices(proto::usbsas::RequestDevices { include_alt: false })?
            .devices;
        let in_dev = devices
            .iter()
            .find(|dev| {
                dev.device
                    .as_ref()
                    .is_some_and(|device| matches!(device, Device::Usb(_)) && device.is_src())
            })
            .ok_or("couldn't find input device")?;
        Ok(in_dev.id)
    }

    /// Disk image of the source device: the image is kept in `out_directory`
    /// under `usbsas_imgdisk_<id>.img` (FS.5) and is a copy of the device.
    fn imgdisk(&mut self) -> Result<(), Box<dyn Error>> {
        let id = self.usb_src_id()?;
        let img_path = format!("{}/usbsas_imgdisk_integration-tests.img", self.wdir);
        assert!(fs::metadata(&img_path).is_err());

        self.comm().imgdisk(proto::usbsas::RequestImgDisk { id })?;
        let mut last = 0;
        loop {
            let resp = self.usbsas.comm.recv_status()?;
            if resp.status == i32::from(Status::DiskImg) {
                assert!(resp.current >= last && resp.current <= resp.total);
                last = resp.current;
            }
            if resp.status == i32::from(Status::AllDone) {
                break;
            }
        }

        let report = self.report()?.unwrap();
        assert!(report.title.starts_with("diskimg_"), "{}", report.title);
        assert_eq!(report.status, "success");
        // The imaged device is in the report (as its destination for now,
        // see report_diskimg)
        assert!(matches!(
            report
                .source
                .or(report.destination)
                .and_then(|dev| dev.device),
            Some(proto::common::device_report::Device::Usb(_))
        ));

        // Same size and content as the device
        let mock_in_dev = env::var("USBSAS_MOCK_IN_DEV")?;
        assert_eq!(last, fs::metadata(&mock_in_dev)?.len());
        assert_eq!(sha256(&img_path)?, sha256(&mock_in_dev)?);
        // It was renamed from the session's working file
        assert!(fs::metadata(format!("{}/usbsas_integration-tests.img", self.wdir)).is_err());
        Ok(())
    }

    /// With `max_disk_images` (default 3) images already in `out_directory`,
    /// a new disk image is refused and none is written. Images are counted at
    /// server startup, so the extra ones are added before resetting.
    fn imgdisk_max_images(&mut self) -> Result<(), Box<dyn Error>> {
        let extra = ["a", "b"].map(|name| format!("{}/usbsas_imgdisk_{name}.img", self.wdir));
        for path in &extra {
            fs::write(path, b"previous image")?;
        }
        self.reset();

        let id = self.usb_src_id()?;
        let err = self
            .comm()
            .imgdisk(proto::usbsas::RequestImgDisk { id })
            .expect_err("disk image should be refused");
        assert!(err.to_string().contains("Too many disk images"), "{err}");

        // Refused before anything was read: the previous images are kept
        // and the session can go on
        for path in &extra {
            assert_eq!(fs::read(path)?, b"previous image");
        }
        assert_eq!(
            sha256(&format!(
                "{}/usbsas_imgdisk_integration-tests.img",
                self.wdir
            ))?,
            sha256(&env::var("USBSAS_MOCK_IN_DEV")?)?
        );
        assert_eq!(self.usb_src_id()?, id);

        for path in &extra {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

impl Drop for IntegrationTester {
    fn drop(&mut self) {
        let _ = self.usbsas.comm.end();
        sleep(Duration::from_secs(1));
        // Send SIGTERM instead of SIGKILL so the signal is forwarded to sons
        while let Err(err) = signal::kill(Pid::from_raw(self.usbsas.child.id() as i32), SIGTERM) {
            println!("Couldn't sigterm usbsas server: {err}");
            sleep(Duration::from_secs(1));
        }
        let _ = self.client.get("http://localhost:8042/shutdown").send();
        sleep(Duration::from_secs(1));
        if let Err(e) = self.analyzer_server.kill() {
            println!("Couldn't kill analyzer server: {e}");
        }
        // Remove working dir
        let _ = fs::remove_dir_all(&self.wdir).ok();
    }
}

fn sha256(path: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut file = fs::File::open(path)?;
    let mut hasher = IoWrapper(Sha256::new());
    let _ = io::copy(&mut file, &mut hasher)?;
    Ok(hasher.0.finalize().to_vec())
}

#[test]
fn integration_tests() {
    let mut tester = IntegrationTester::new();

    tester.usb_to_usb().expect("usb_to_usb test");

    tester.reset();
    tester.usb_to_net().expect("usb_to_net test");

    tester.reset();
    tester.net_to_usb().expect("net_to_usb test");

    tester.reset();
    tester.usb_to_cmd().expect("usb_to_cmd test");

    tester.reset();
    tester.wipe().expect("wipe test");

    tester.reset();
    tester.imgdisk().expect("imgdisk test");
    tester
        .imgdisk_max_images()
        .expect("imgdisk_max_images test");

    let max_depth_conf = env::var("CARGO_MANIFEST_DIR").expect("missing env var")
        + "/tests/resources/config_test_max_depth.toml";
    tester.reset_with_conf(&max_depth_conf);
    tester
        .usb_to_usb_max_depth()
        .expect("usb_to_usb_max_depth test");

    let max_entries_conf = env::var("CARGO_MANIFEST_DIR").expect("missing env var")
        + "/tests/resources/config_test_max_entries.toml";
    tester.reset_with_conf(&max_entries_conf);
    tester
        .usb_to_usb_max_entries(false)
        .expect("usb_to_usb_max_entries test");
    tester.reset_with_conf(&max_entries_conf);
    tester
        .usb_to_usb_max_entries(true)
        .expect("usb_to_usb_max_entries (selection) test");
}
