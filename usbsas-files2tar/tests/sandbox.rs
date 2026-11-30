//! The real binary, under its seccomp filter: dropping an aborted file seeks
//! and truncates the archive, a syscall missing from the filter would kill the
//! process.

use std::{fs, io::Read, os::unix::process::ExitStatusExt};
use usbsas_comm::{ComRqWriteDst, ProtoReqCommon, ProtoReqWriteDst};
use usbsas_process::UsbsasChildSpawner;
use usbsas_proto::{
    common::FileType,
    writedst::{RequestAbortFile, RequestClose, RequestEndFile, RequestNewFile, RequestWriteFile},
};

fn newfile(comm: &mut ComRqWriteDst, path: &str, size: u64) {
    comm.newfile(RequestNewFile {
        path: path.into(),
        size,
        ftype: FileType::Regular.into(),
        timestamp: 0,
    })
    .unwrap();
}

fn writefile(comm: &mut ComRqWriteDst, path: &str, data: &[u8]) {
    comm.writefile(RequestWriteFile {
        path: path.into(),
        offset: 0,
        data: data.to_vec(),
    })
    .unwrap();
}

#[test]
fn abort_file_sandboxed() {
    let tar_path = std::env::temp_dir().join(format!(
        "usbsas-files2tar-sandbox-{}.tar",
        std::process::id()
    ));
    fs::File::create(&tar_path).unwrap();

    let mut child = UsbsasChildSpawner::new("usbsas-files2tar")
        .arg(tar_path.to_str().unwrap())
        .spawn::<ComRqWriteDst>()
        .unwrap();
    let comm = &mut child.comm;

    // Aborted last file, then a file written in its place
    newfile(comm, "/aborted", 10_000);
    writefile(comm, "/aborted", &[1; 4096]);
    comm.abortfile(RequestAbortFile {
        path: "/aborted".into(),
    })
    .unwrap();
    newfile(comm, "/a", 1);
    writefile(comm, "/a", b"a");
    comm.endfile(RequestEndFile { path: "/a".into() }).unwrap();
    // Aborted last file, larger than the rest: truncated
    newfile(comm, "/big", 100_000);
    writefile(comm, "/big", &[2; 100_000]);
    comm.abortfile(RequestAbortFile {
        path: "/big".into(),
    })
    .unwrap();
    comm.close(RequestClose {}).unwrap();
    comm.end().unwrap();

    let status = child.child.wait().unwrap();
    assert!(
        status.success(),
        "{status:?} (signal {:?})",
        status.signal()
    );

    let mut archive = tar::Archive::new(fs::File::open(&tar_path).unwrap());
    let entries: Vec<(String, Vec<u8>)> = archive
        .entries()
        .unwrap()
        .map(|e| {
            let mut e = e.unwrap();
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            (e.path().unwrap().to_string_lossy().into_owned(), data)
        })
        .collect();
    assert_eq!(
        entries,
        [("data/".into(), vec![]), ("data/a".into(), b"a".to_vec())]
    );
    // data/, a (header and data), end of archive (2 blocks)
    assert_eq!(fs::metadata(&tar_path).unwrap().len(), 5 * 512);
    fs::remove_file(&tar_path).unwrap();
}
