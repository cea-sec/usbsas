//! The parser runs in a thread (without sandbox).

use super::*;
use crate::test_utils::{REPORT, channel};
use std::thread;
use usbsas_comm::{ComRqJsonParser, ProtoReqCommon, ProtoReqJsonParser};
use usbsas_proto::jsonparser::{RequestParseReport, RequestParseResp};

struct Running {
    rq: ComRqJsonParser,
    handle: thread::JoinHandle<Result<()>>,
}

impl Running {
    fn new() -> Self {
        let (rq, rp) = channel();
        let parser = JsonParser::running(rp);
        let handle = thread::spawn(move || parser.main_loop());
        Running { rq, handle }
    }

    fn resp(&mut self, data: &[u8]) -> std::io::Result<SrvResp> {
        Ok(self
            .rq
            .parseresp(RequestParseResp {
                data: data.to_vec(),
            })?
            .resp
            .unwrap())
    }

    fn report(&mut self, data: &[u8]) -> std::io::Result<AnalyzeReport> {
        Ok(self
            .rq
            .parsereport(RequestParseReport {
                data: data.to_vec(),
            })?
            .report
            .unwrap())
    }

    fn end(mut self) {
        self.rq.end().unwrap();
        drop(self.rq);
        self.handle.join().unwrap().unwrap();
    }
}

#[test]
fn parse_resp() {
    let mut parser = Running::new();
    let resp = parser
        .resp(br#"{"status": "uploaded", "id": "b1"}"#)
        .unwrap();
    assert_eq!(resp.status, "uploaded");
    assert_eq!(resp.id.as_deref(), Some("b1"));
    // unknown fields are ignored, the id is optional
    let resp = parser
        .resp(br#"{"status": "processing", "other": [1, 2]}"#)
        .unwrap();
    assert_eq!(resp.status, "processing");
    assert_eq!(resp.id, None);
    // a full report is a response too
    assert_eq!(parser.resp(REPORT.as_bytes()).unwrap().status, "scanned");
    parser.end();
}

#[test]
fn parse_resp_invalid() {
    let mut parser = Running::new();
    for data in [
        &b""[..],
        b"not json",
        b"{\"status\": 1}",
        b"{\"id\": \"b1\"}",
        b"[\"status\"]",
        b"{\"status\": \"ok\"",
        b"{\"status\": \"\xff\"}",
    ] {
        let err = parser.resp(data).unwrap_err();
        assert_eq!(err.to_string(), "couldn't parse response from server");
    }
    // still running
    assert_eq!(parser.resp(br#"{"status": "ok"}"#).unwrap().status, "ok");
    parser.end();
}

#[test]
fn parse_deeply_nested() {
    let mut parser = Running::new();
    // no stack overflow: unknown fields are skipped without recursion, and
    // typed fields hit the type or recursion limit of serde_json
    let depth = 100_000;
    let nested = |prefix: &[u8]| {
        let mut data = prefix.to_vec();
        data.extend(std::iter::repeat_n(b'[', depth));
        data.extend(std::iter::repeat_n(b']', depth));
        data.push(b'}');
        data
    };
    let resp = parser.resp(&nested(br#"{"status": "ok", "x": "#)).unwrap();
    assert_eq!(resp.status, "ok");
    assert!(parser.resp(&nested(br#"{"status": "#)).is_err());
    let err = parser
        .report(&nested(br#"{"id": "b1", "files": {"a": "#))
        .unwrap_err();
    assert_eq!(err.to_string(), "couldn't parse analyze report from server");
    parser.end();
}

#[test]
fn parse_report() {
    let mut parser = Running::new();
    let report = parser.report(REPORT.as_bytes()).unwrap();
    assert_eq!(report.id, "b1");
    assert_eq!(report.status, "scanned");
    assert_eq!(report.version, Some(2));
    assert_eq!(report.antivirus["ClamAV"].database_version, "27000");
    assert_eq!(report.files.len(), 2);
    assert_eq!(report.files["dir/clean.txt"].status, "CLEAN");
    assert_eq!(
        report.files["dir/clean.txt"].sha256.as_deref(),
        Some("abcd")
    );
    assert_eq!(report.files["dirty.exe"].sha256, None);
    // only one report, then only End
    let err = parser.resp(br#"{"status": "ok"}"#).unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    parser.end();
}

#[test]
fn parse_report_invalid() {
    let mut parser = Running::new();
    let err = parser.report(br#"{"id": "b1", "files": 3}"#).unwrap_err();
    assert_eq!(err.to_string(), "couldn't parse analyze report from server");
    let err = parser.report(REPORT.as_bytes()).unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    parser.end();
}

#[test]
fn end_while_running() {
    Running::new().end();
}
