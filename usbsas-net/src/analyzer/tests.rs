//! The analyzer and its jsonparser run in threads against a local HTTP server.

use super::*;
use crate::{
    JsonParser,
    test_utils::{REPORT, Server, channel, json, random, response, tmpfile},
};
use std::{io, process::Command, thread};
use usbsas_comm::{ComRqAnalyzer, ProtoReqAnalyzer};
use usbsas_proto::{
    analyzer::{RequestAnalyze, RequestReport},
    common::ResponseStatus,
};

/// The analyzer running in a thread, uploading `data` to `url`.
struct Running {
    rq: ComRqAnalyzer,
    handle: thread::JoinHandle<Result<()>>,
    jsonparser: thread::JoinHandle<Result<()>>,
}

impl Running {
    fn new(data: &[u8], url: &str, poll_timeout: u64) -> Self {
        let tar = tmpfile(data);
        let (parser_rq, parser_rp) = channel();
        let parser = JsonParser::running(parser_rp);
        let jsonparser = thread::spawn(move || parser.main_loop());
        let json_parser = UsbsasChild {
            // the jsonparser runs in a thread, the child is a placeholder
            child: Command::new("true").spawn().unwrap(),
            comm: parser_rq,
            locked: false,
        };
        let (rq, rp) = channel();
        let analyzer = Analyzer {
            comm: rp,
            state: State::Running(RunningState {
                file: Some(tar.reopen().unwrap()),
                uploaded: false,
                url: url.into(),
                poll_timeout: Duration::from_secs(poll_timeout),
                http_client: HttpClient::new(
                    #[cfg(feature = "authkrb")]
                    None,
                )
                .unwrap(),
                json_parser,
            }),
        };
        let handle = thread::spawn(move || analyzer.main_loop());
        Running {
            rq,
            handle,
            jsonparser,
        }
    }

    /// Analyze as `id`: upload statuses, then the report.
    fn analyze(&mut self, id: &str) -> (Vec<ResponseStatus>, io::Result<AnalyzeReport>) {
        self.rq.analyze(RequestAnalyze { id: id.into() }).unwrap();
        let mut statuses = Vec::new();
        loop {
            match self.rq.recv_status() {
                Ok(status) => {
                    let done = status.done;
                    statuses.push(status);
                    if done {
                        break;
                    }
                }
                Err(err) => return (statuses, Err(err)),
            }
        }
        (statuses, self.report())
    }

    fn report(&mut self) -> io::Result<AnalyzeReport> {
        Ok(self.rq.report(RequestReport {})?.report.unwrap())
    }

    /// End, the jsonparser too.
    fn end(mut self) {
        self.rq.end().unwrap();
        drop(self.rq);
        self.handle.join().unwrap().unwrap();
        self.jsonparser.join().unwrap().unwrap();
    }
}

fn uploaded(id: &str) -> Vec<u8> {
    json(&format!(r#"{{"id": "{id}", "status": "uploaded"}}"#))
}

#[test]
fn analyze() {
    let data = random(200_000);
    let server = Server::new(vec![uploaded("b1"), json(REPORT)]);
    let mut analyzer = Running::new(&data, &format!("{}/api/scan/", server.url), 10);
    let (statuses, report) = analyzer.analyze("user");
    let report = report.unwrap();
    assert_eq!(report.status, "scanned");
    assert_eq!(report.files["dirty.exe"].status, "DIRTY");
    // the step is announced before the upload
    let first = &statuses[0];
    assert_eq!(
        (first.current, first.total, first.done, first.status),
        (0, data.len() as u64, false, Status::UploadAv as i32)
    );
    let last = statuses.last().unwrap();
    assert!(last.done);
    assert_eq!(last.status, Status::UploadAv as i32);
    let reqs = server.requests();
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/api/scan/user");
    assert_eq!(reqs[0].body, data);
    assert_eq!(reqs[1].method, "GET");
    assert_eq!(reqs[1].path, "/api/scan/user/b1");
    analyzer.end();
}

#[test]
fn analyze_polls() {
    let processing = || json(r#"{"id": "b1", "status": "processing"}"#);
    let server = Server::new(vec![uploaded("b1"), processing(), json(REPORT)]);
    let mut analyzer = Running::new(b"data", &server.url, 60);
    let (_, report) = analyzer.analyze("user");
    assert_eq!(report.unwrap().id, "b1");
    assert_eq!(server.requests().len(), 3);
    analyzer.end();
}

#[test]
fn analyze_timeout() {
    let processing = json(r#"{"id": "b1", "status": "processing"}"#);
    let server = Server::new(vec![uploaded("b1"), processing]);
    let mut analyzer = Running::new(b"data", &server.url, 0);
    let (_, report) = analyzer.analyze("user");
    assert_eq!(
        report.unwrap_err().to_string(),
        "Analysis result not received after 0s"
    );
    analyzer.end();
}

#[test]
fn analyze_remote_errors() {
    for (upload, poll, msg) in [
        (
            response("500 Internal Server Error", &[], b""),
            None,
            "Remote server error",
        ),
        (
            json("not json"),
            None,
            "couldn't parse response from server",
        ),
        (
            json(r#"{"status": "uploaded"}"#),
            None,
            "data uploaded but no analysis ID returned",
        ),
        (
            uploaded("b1"),
            Some(response("404 Not Found", &[], b"")),
            "Remote server error",
        ),
        (
            uploaded("b1"),
            Some(json(r#"{"id": "b1", "status": "error"}"#)),
            "Remote server error",
        ),
        (
            uploaded("b1"),
            Some(json(r#"{"id": "b1", "status": "scanned", "files": 3}"#)),
            "couldn't parse analyze report from server",
        ),
    ] {
        let server = Server::new([Some(upload), poll].into_iter().flatten().collect());
        let mut analyzer = Running::new(b"data", &server.url, 10);
        let (_, report) = analyzer.analyze("user");
        let err = report.unwrap_err().to_string();
        assert!(err.ends_with(msg), "'{err}' doesn't end with '{msg}'");
        analyzer.end();
    }
}

/// The analysis id comes from the server and is put in the next URL.
#[test]
fn analyze_bad_id_from_server() {
    for id in ["../../admin", "b1/x", "..", "b1?x=1", ""] {
        let server = Server::new(vec![uploaded(id)]);
        let mut analyzer = Running::new(b"data", &server.url, 10);
        let (_, report) = analyzer.analyze("user");
        let err = report.unwrap_err().to_string();
        assert!(err.starts_with("Invalid URL path segment"), "{id}: {err}");
        assert_eq!(server.requests().len(), 1);
        analyzer.end();
    }
}

#[test]
fn analyze_bad_user_id() {
    let server = Server::new(vec![]);
    let mut analyzer = Running::new(b"data", &server.url, 10);
    let (statuses, report) = analyzer.analyze("../user");
    assert!(statuses.is_empty());
    assert!(
        report
            .unwrap_err()
            .to_string()
            .starts_with("Invalid URL path segment")
    );
    assert!(server.requests().is_empty());
    analyzer.end();
}

#[test]
fn report_before_analyze() {
    let mut analyzer = Running::new(b"data", "http://127.0.0.1:1", 10);
    assert_eq!(
        analyzer.report().unwrap_err().to_string(),
        "Files not analyzed yet"
    );
    analyzer.end();
}

#[test]
fn report_then_wait_end() {
    let server = Server::new(vec![uploaded("b1"), json(REPORT)]);
    let mut analyzer = Running::new(b"data", &server.url, 10);
    analyzer.analyze("user").1.unwrap();
    let err = analyzer.report().unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    analyzer.end();
}
