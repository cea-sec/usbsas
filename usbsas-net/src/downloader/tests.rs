//! The downloader runs in a thread against a local HTTP server.

use super::*;
use crate::test_utils::{Server, channel, chunked, gzip, random, response, tmpfile};
use flate2::{Compression, write::GzEncoder};
use std::{io::Write, thread};
use usbsas_comm::{ComRqDownloader, ProtoReqCommon, ProtoReqDownloader};
use usbsas_proto::{
    common::ResponseStatus,
    downloader::{RequestArchiveInfos, RequestDownload},
};

fn read_all<R: Read>(mut reader: R) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    Ok(out)
}

#[test]
fn limited_reader() {
    let data = vec![1u8; 1000];
    assert_eq!(
        read_all(LimitedReader::new(&data[..], 1000)).unwrap().len(),
        1000
    );
    assert_eq!(
        read_all(LimitedReader::new(&data[..], 999))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        read_all(LimitedReader::new(&data[..0], 0)).unwrap().len(),
        0
    );
}

#[test]
fn gzip_size_bound() {
    // Incompressible data, in several gzip members
    let mut state = 0x1234_5678_u32;
    let data: Vec<u8> = (0..4 * 1024 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let mut gz = Vec::new();
    for chunk in data.chunks(1024 * 1024) {
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        enc.write_all(chunk).unwrap();
        gz.extend(enc.finish().unwrap());
    }
    let max = max_gzip_size(data.len() as u64);
    assert!(gz.len() as u64 > data.len() as u64);
    assert!(gz.len() as u64 <= max);
    let out = read_all(LimitedReader::new(
        MultiGzDecoder::new(LimitedReader::new(&gz[..], max)),
        data.len() as u64,
    ))
    .unwrap();
    assert_eq!(out, data);
    // Decompresses to more than expected
    assert!(
        read_all(LimitedReader::new(
            MultiGzDecoder::new(&gz[..]),
            data.len() as u64 - 1
        ))
        .is_err()
    );
}

// Running the process

/// The downloader running in a thread, writing to `tar`.
struct Running {
    rq: ComRqDownloader,
    tar: tempfile::NamedTempFile,
    handle: thread::JoinHandle<Result<()>>,
}

impl Running {
    fn new() -> Self {
        let tar = tmpfile(b"");
        let (rq, rp) = channel();
        let downloader = Downloader {
            comm: rp,
            state: State::Running(RunningState {
                file: tar.reopen().unwrap(),
                url: String::new(),
                http_client: HttpClient::new(
                    #[cfg(feature = "authkrb")]
                    None,
                )
                .unwrap(),
            }),
        };
        let handle = thread::spawn(move || downloader.main_loop());
        Running { rq, tar, handle }
    }

    fn archive_infos(&mut self, url: &str, id: &str, pin: &str) -> io::Result<u64> {
        Ok(self
            .rq
            .archiveinfos(RequestArchiveInfos {
                url: url.into(),
                id: id.into(),
                pin: pin.into(),
            })?
            .size)
    }

    /// Download, statuses until the final one.
    fn download(&mut self) -> io::Result<Vec<ResponseStatus>> {
        self.rq.download(RequestDownload {})?;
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

    fn tar(&self) -> Vec<u8> {
        std::fs::read(self.tar.path()).unwrap()
    }

    fn end(mut self) {
        self.rq.end().unwrap();
        drop(self.rq);
        self.handle.join().unwrap().unwrap();
    }
}

/// HEAD response announcing `size` uncompressed bytes.
fn head(size: u64) -> Vec<u8> {
    response(
        "200 OK",
        &[("X-Uncompressed-Content-Length", &size.to_string())],
        b"",
    )
}

/// Download `body` (served by `get`) announced as `size` bytes.
fn download(size: u64, get: Vec<u8>) -> (Running, Server, io::Result<Vec<ResponseStatus>>) {
    let server = Server::new(vec![head(size), get]);
    let mut dl = Running::new();
    let url = format!("{}/dl/", server.url);
    assert_eq!(dl.archive_infos(&url, "user", "1234").unwrap(), size);
    let res = dl.download();
    (dl, server, res)
}

// Archive infos

#[test]
fn archive_infos() {
    let server = Server::new(vec![head(123_456)]);
    let mut dl = Running::new();
    let size = dl
        .archive_infos(&format!("{}/dl", server.url), "user@REALM", "0042")
        .unwrap();
    assert_eq!(size, 123_456);
    let req = &server.requests()[0];
    assert_eq!(req.method, "HEAD");
    assert_eq!(req.path, "/dl/user@REALM/0042");
    dl.end();
}

#[test]
fn archive_infos_bad_responses() {
    let size = |value: &str| response("200 OK", &[("X-Uncompressed-Content-Length", value)], b"");
    let server = Server::new(vec![
        response("200 OK", &[], b""),
        size("12a"),
        size("-1"),
        size("18446744073709551616"),
        response(
            "404 Not Found",
            &[("X-Uncompressed-Content-Length", "10")],
            b"",
        ),
    ]);
    let mut dl = Running::new();
    for _ in 0..5 {
        assert!(dl.archive_infos(&server.url, "user", "1234").is_err());
    }
    // and no download without a size
    let err = dl.download().unwrap_err();
    assert_eq!(err.to_string(), "can't download before knowing the size");
    dl.end();
}

#[test]
fn archive_infos_bad_segments() {
    let server = Server::new(vec![]);
    let mut dl = Running::new();
    for (id, pin) in [
        ("..", "1234"),
        ("user", "../admin"),
        ("a/b", "1"),
        ("user", ""),
    ] {
        let err = dl.archive_infos(&server.url, id, pin).unwrap_err();
        assert!(
            err.to_string().starts_with("Invalid URL path segment"),
            "{err}"
        );
    }
    assert!(dl.archive_infos("not an url", "user", "1234").is_err());
    assert!(server.requests().is_empty());
    dl.end();
}

// Download

#[test]
fn download_plain() {
    let data = random(300_000);
    let (dl, server, res) = download(data.len() as u64, response("200 OK", &[], &data));
    let statuses = res.unwrap();
    assert_eq!(dl.tar(), data);
    // the step is announced before the download
    let first = &statuses[0];
    assert_eq!(
        (first.current, first.total, first.done, first.status),
        (0, data.len() as u64, false, Status::DlSrc as i32)
    );
    let last = statuses.last().unwrap();
    assert!(last.done);
    assert_eq!(last.status, Status::DlSrc as i32);
    // progress
    assert!(statuses.len() > 2);
    assert_eq!(statuses[statuses.len() - 2].current, data.len() as u64);
    let reqs = server.requests();
    assert_eq!(reqs[1].method, "GET");
    assert_eq!(reqs[1].path, "/dl/user/1234");
    assert_eq!(reqs[1].header("accept-encoding"), Some("gzip"));
    dl.end();
}

#[test]
fn download_gzip() {
    let data = random(100_000);
    let mut multi = gzip(&data[..50_000]);
    multi.extend(gzip(&data[50_000..]));
    for (encoding, body) in [
        ("gzip", gzip(&data)),
        ("x-gzip", gzip(&data)),
        (" GZIP ", gzip(&data)),
        ("gzip", multi),
        ("identity", data.clone()),
    ] {
        let get = response("200 OK", &[("Content-Encoding", encoding)], &body);
        let (dl, _server, res) = download(data.len() as u64, get);
        res.unwrap();
        assert_eq!(dl.tar(), data, "{encoding}");
        dl.end();
    }
}

#[test]
fn download_unsupported_encoding() {
    let get = response("200 OK", &[("Content-Encoding", "br")], b"data");
    let (dl, _server, res) = download(4, get);
    assert_eq!(
        res.unwrap_err().to_string(),
        "Unsupported Content-Encoding: 'br'"
    );
    assert!(dl.tar().is_empty());
    dl.end();
}

#[test]
fn download_wrong_size() {
    // announced
    let (dl, _server, res) = download(10, response("200 OK", &[], &[0; 11]));
    assert_eq!(
        res.unwrap_err().to_string(),
        "Downloaded 11 bytes, expected 10"
    );
    assert!(dl.tar().is_empty());
    dl.end();
    // not announced
    let (dl, _server, res) = download(10, chunked("200 OK", &[], &[0; 9]));
    assert_eq!(
        res.unwrap_err().to_string(),
        "Downloaded 9 bytes, expected 10"
    );
    dl.end();
    let (dl, _server, res) = download(10, chunked("200 OK", &[], &[0; 100_000]));
    assert!(
        res.unwrap_err()
            .to_string()
            .contains("received more than 10 bytes")
    );
    dl.end();
}

#[test]
fn download_gzip_bomb() {
    // decompresses to much more than announced
    let bomb = gzip(&vec![0; 50_000_000]);
    let get = response("200 OK", &[("Content-Encoding", "gzip")], &bomb);
    let (dl, _server, res) = download(1000, get);
    assert!(
        res.unwrap_err()
            .to_string()
            .contains("received more than 1000 bytes")
    );
    // stopped early
    assert!(dl.tar().len() <= 1000);
    dl.end();
    // compressed size announced larger than possible
    let get = response(
        "200 OK",
        &[("Content-Encoding", "gzip"), ("Content-Length", "1000000")],
        b"",
    );
    let (dl, _server, res) = download(1000, get);
    assert!(matches!(
        res.unwrap_err().to_string().as_str(),
        s if s.starts_with("HTTP response body larger than")
    ));
    dl.end();
}

#[test]
fn download_error_status() {
    let (dl, _server, res) = download(4, response("500 Internal Server Error", &[], b"data"));
    assert!(
        res.unwrap_err()
            .to_string()
            .starts_with("Unknown status code")
    );
    assert!(dl.tar().is_empty());
    dl.end();
}

/// The server announces the largest size, the download fails cleanly.
#[test]
fn download_size_u64_max() {
    let gzipped = gzip(b"data");
    for get in [
        chunked("200 OK", &[], b"data"),
        chunked("200 OK", &[("Content-Encoding", "gzip")], &gzipped),
    ] {
        let (dl, _server, res) = download(u64::MAX, get);
        assert_eq!(
            res.unwrap_err().to_string(),
            format!("Downloaded 4 bytes, expected {}", u64::MAX)
        );
        dl.end();
    }
}

#[test]
fn download_then_wait_end() {
    let (mut dl, _server, res) = download(4, response("200 OK", &[], b"data"));
    res.unwrap();
    let err = dl.rq.download(RequestDownload {}).unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    dl.end();
}

#[test]
fn limited_reader_large_limit() {
    let data = vec![1u8; 1000];
    assert_eq!(
        read_all(LimitedReader::new(&data[..], u64::MAX)).unwrap(),
        data
    );
    // a read after an error doesn't panic either
    let mut reader = LimitedReader::new(&data[..], 10);
    let mut buf = [0; 100];
    assert!(reader.read(&mut buf).is_err());
    assert!(reader.read(&mut buf).is_err());
}

#[test]
fn gzip_size_bound_large() {
    assert_eq!(max_gzip_size(u64::MAX), u64::MAX);
    assert!(max_gzip_size(0) > 0);
}
