//! The uploader runs in a thread against a local HTTP server.

use super::*;
use crate::test_utils::{Server, channel, random, response, tmpfile};
use std::{io, thread};
use usbsas_comm::{ComRqUploader, ProtoReqCommon, ProtoReqUploader};
use usbsas_proto::{
    common::{Network, ResponseStatus},
    uploader::RequestUpload,
};

/// The uploader running in a thread, uploading `data`.
struct Running {
    rq: ComRqUploader,
    handle: thread::JoinHandle<Result<()>>,
}

impl Running {
    fn new(data: &[u8]) -> Self {
        let tar = tmpfile(data);
        let (rq, rp) = channel();
        let uploader = Uploader {
            comm: rp,
            state: State::Running(RunningState {
                file: Some(tar.reopen().unwrap()),
            }),
        };
        let handle = thread::spawn(move || uploader.main_loop());
        Running { rq, handle }
    }

    /// Upload to `url` as `id`, statuses until the final one.
    fn upload(&mut self, url: Option<&str>, id: &str) -> io::Result<Vec<ResponseStatus>> {
        self.rq.upload(RequestUpload {
            id: id.into(),
            network: url.map(|url| Network {
                url: url.into(),
                ..Default::default()
            }),
        })?;
        let mut statuses = Vec::new();
        loop {
            let status = self.rq.recv_status()?;
            let done = status.done;
            statuses.push(status);
            if done {
                return Ok(statuses);
            }
        }
    }

    fn end(mut self) {
        self.rq.end().unwrap();
        drop(self.rq);
        self.handle.join().unwrap().unwrap();
    }
}

#[test]
fn upload() {
    let data = random(500_000);
    let server = Server::new(vec![response("200 OK", &[], b"")]);
    let mut up = Running::new(&data);
    let statuses = up
        .upload(Some(&format!("{}/up/", server.url)), "user")
        .unwrap();
    // the step is announced before the upload
    let first = &statuses[0];
    assert_eq!(
        (first.current, first.total, first.done, first.status),
        (0, data.len() as u64, false, Status::UploadDst as i32)
    );
    let last = statuses.last().unwrap();
    assert!(last.done);
    assert_eq!(last.status, Status::UploadDst as i32);
    assert_eq!(statuses[statuses.len() - 2].current, data.len() as u64);
    let req = &server.requests()[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/up/user");
    assert_eq!(req.body, data);
    assert_eq!(req.header("content-length"), Some("500000"));
    up.end();
}

#[test]
fn upload_empty_tar() {
    let server = Server::new(vec![response("200 OK", &[], b"")]);
    let mut up = Running::new(b"");
    let statuses = up.upload(Some(&server.url), "user").unwrap();
    assert!(statuses.last().unwrap().done);
    assert!(server.requests()[0].body.is_empty());
    up.end();
}

#[test]
fn upload_error_status() {
    let server = Server::new(vec![response("403 Forbidden", &[], b"")]);
    let mut up = Running::new(b"data");
    let err = up.upload(Some(&server.url), "user").unwrap_err();
    assert_eq!(err.to_string(), "Unknown status code 403");
    up.end();
}

#[test]
fn upload_bad_requests() {
    let server = Server::new(vec![]);
    let mut up = Running::new(b"data");
    let err = up.upload(Some(&server.url), "../user").unwrap_err();
    assert!(
        err.to_string().starts_with("Invalid URL path segment"),
        "{err}"
    );
    // only one upload, then only End
    let err = up.upload(Some(&server.url), "user").unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    up.end();
    let mut up = Running::new(b"data");
    let err = up.upload(None, "user").unwrap_err();
    assert_eq!(err.to_string(), "Bad Request");
    up.end();
    assert!(server.requests().is_empty());
}

#[test]
fn upload_checks_url() {
    // The requested URL is checked as the configured ones (https only, http
    // being allowed in tests)
    let mut up = Running::new(b"data");
    let err = up.upload(Some("127.0.0.1:8042/up"), "user").unwrap_err();
    assert!(err.to_string().starts_with("url parse error"), "{err}");
    up.end();
}

#[test]
fn end_without_upload() {
    let up = Running::new(b"data");
    up.end();
}
