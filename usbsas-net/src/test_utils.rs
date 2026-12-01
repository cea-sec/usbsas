//! Helpers of the unit tests: a local HTTP server answering scripted
//! responses, and pipes to drive the processes.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Write},
    net::TcpListener,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    thread,
};
use usbsas_comm::Comm;

/// A request received by the server.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub method: String,
    pub path: String,
    /// Names in lower case
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// HTTP server answering scripted responses, one connection per response.
pub(crate) struct Server {
    /// `http://127.0.0.1:<port>`
    pub url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    /// Serve `responses` in order. The server stops after the last one (later
    /// requests fail to connect... or hang, so tests script all of them).
    pub fn new(responses: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs = requests.clone();
        thread::spawn(move || {
            for response in responses {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let Some(req) = read_request(&mut reader) else {
                    continue;
                };
                reqs.lock().unwrap().push(req);
                let _ = (&stream).write_all(&response);
            }
        });
        Server { url, requests }
    }

    /// Requests received so far.
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn read_request(reader: &mut impl BufRead) -> Option<Request> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_lowercase(), value.trim().to_string()));
    }
    let len = headers
        .iter()
        .find(|(n, _)| n == "content-length")
        .map_or(0, |(_, v)| v.parse().unwrap());
    let mut body = vec![0; len];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}

/// Response with `status` (e.g. "200 OK"), `headers` and `body`. A
/// `Content-Length` is added unless `headers` set one or a transfer encoding.
pub(crate) fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut resp = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for (name, value) in headers {
        resp.push_str(&format!("{name}: {value}\r\n"));
    }
    if !headers.iter().any(|(n, _)| {
        n.eq_ignore_ascii_case("content-length") || n.eq_ignore_ascii_case("transfer-encoding")
    }) {
        resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    resp.push_str("\r\n");
    let mut resp = resp.into_bytes();
    resp.extend_from_slice(body);
    resp
}

/// 200 response with a JSON body.
pub(crate) fn json(body: &str) -> Vec<u8> {
    response(
        "200 OK",
        &[("Content-Type", "application/json")],
        body.as_bytes(),
    )
}

/// Chunked transfer encoding of `body` (no `Content-Length`).
pub(crate) fn chunked(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut all = headers.to_vec();
    all.push(("Transfer-Encoding", "chunked"));
    let mut resp = response(status, &all, b"");
    for chunk in body.chunks(64 * 1024) {
        resp.extend(format!("{:x}\r\n", chunk.len()).as_bytes());
        resp.extend(chunk);
        resp.extend(b"\r\n");
    }
    resp.extend(b"0\r\n\r\n");
    resp
}

/// Read and write ends of a pipe.
pub(crate) fn pipe_files() -> (File, File) {
    let (r, w) = io::pipe().unwrap();
    (File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w)))
}

/// Requester and responder channels connected to each other.
pub(crate) fn channel<U, V>() -> (Comm<U, File, File>, Comm<V, File, File>) {
    let (rq_in, rp_out) = pipe_files();
    let (rp_in, rq_out) = pipe_files();
    (Comm::new(rq_in, rq_out), Comm::new(rp_in, rp_out))
}

/// Temporary file holding `data`.
pub(crate) fn tmpfile(data: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(data).unwrap();
    file
}

/// Pseudo random (incompressible) data.
pub(crate) fn random(len: usize) -> Vec<u8> {
    let mut state = 0x1234_5678_u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

/// gzip of `data`.
pub(crate) fn gzip(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

/// Analysis report as sent by the remote analyzer.
pub(crate) const REPORT: &str = r#"{
    "id": "b1",
    "status": "scanned",
    "version": 2,
    "antivirus": {"ClamAV": {"version": "1.4", "database_version": "27000"}},
    "files": {
        "dir/clean.txt": {"status": "CLEAN", "sha256": "abcd"},
        "dirty.exe": {"status": "DIRTY"}
    }
}"#;
