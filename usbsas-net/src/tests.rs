use super::*;
use crate::test_utils::{Server, channel, chunked, response, tmpfile};
use usbsas_comm::{ComRpUploader, ComRqUploader, SendRecv};
use usbsas_proto::{common::ResponseStatus, uploader::Response as UploaderResponse};

// URLs

#[test]
fn url_scheme() {
    for allow_http in [false, true] {
        assert!(check_url_scheme("https://example.org/api", allow_http).is_ok());
        assert!(check_url_scheme("not an url", allow_http).is_err());
    }
    assert!(matches!(
        check_url_scheme("http://example.org/api", false),
        Err(Error::InsecureUrl(_))
    ));
    assert!(check_url_scheme("http://example.org/api", true).is_ok());
    assert!(matches!(
        check_url_scheme("ftp://example.org/", false),
        Err(Error::InsecureUrl(_))
    ));
}

#[test]
fn url_segment() {
    for ok in ["user", "User-01", "a.b_c~d", "...", "user@REALM", "a+b"] {
        assert!(check_url_segment(ok).is_ok(), "{ok}");
    }
    for bad in [
        "", ".", "..", "a/b", "../admin", "a?b=c", "a#b", "a%2fb", "a b", "a\\b", "a\nb", "a\0",
        "é", "a;b", "http://x",
    ] {
        assert!(
            matches!(check_url_segment(bad), Err(Error::InvalidPathSegment(_))),
            "{bad:?}"
        );
    }
}

#[test]
fn timeouts() {
    assert_eq!(transfer_timeout(0), BASE_TIMEOUT);
    assert_eq!(
        transfer_timeout(10 * MIN_THROUGHPUT),
        BASE_TIMEOUT + Duration::from_secs(10)
    );
    // no overflow
    assert!(transfer_timeout(u64::MAX) > BASE_TIMEOUT);
}

// HTTP client

/// Body of `size` bytes of 'a'.
fn body_of(size: usize) -> Vec<u8> {
    vec![b'a'; size]
}

#[test]
fn body_limit() {
    let max = MAX_RESP_BODY_SIZE as usize;
    let get = |server: &Server| Client::new().get(&server.url).send().unwrap();
    // Exactly at the limit
    let server = Server::new(vec![response("200 OK", &[], &body_of(max))]);
    assert_eq!(read_body_limited(get(&server)).unwrap().len(), max);
    // Announced too large
    let server = Server::new(vec![response("200 OK", &[], &body_of(max + 1))]);
    assert!(matches!(
        read_body_limited(get(&server)),
        Err(Error::ResponseTooLarge(_))
    ));
    // Not announced, too large once read
    let server = Server::new(vec![chunked("200 OK", &[], &body_of(max + 1))]);
    assert!(matches!(
        read_body_limited(get(&server)),
        Err(Error::ResponseTooLarge(_))
    ));
}

#[test]
fn https_only() {
    let server = Server::new(vec![response("200 OK", &[], b"")]);
    let mut client = HttpClient::with_http(
        false,
        #[cfg(feature = "authkrb")]
        None,
    )
    .unwrap();
    let url = format!("{}/x", server.url);
    assert!(client.get(&url).is_err());
    assert!(client.head(&url).is_err());
    assert!(client.post(&url, Body::from("data"), 4).is_err());
    assert!(server.requests().is_empty());
}

#[test]
fn get_headers() {
    let server = Server::new(vec![
        response("200 OK", &[], b"one"),
        response("200 OK", &[], b"two"),
        response("200 OK", &[], b"three"),
    ]);
    let mut client = HttpClient::new(
        #[cfg(feature = "authkrb")]
        None,
    )
    .unwrap();
    let url = format!("{}/path/a", server.url);
    assert_eq!(client.get(&url).unwrap().text().unwrap(), "one");
    assert_eq!(client.get_large(&url, 10).unwrap().text().unwrap(), "two");
    assert_eq!(client.get(&url).unwrap().text().unwrap(), "three");
    let reqs = server.requests();
    assert!(
        reqs.iter()
            .all(|r| r.method == "GET" && r.path == "/path/a")
    );
    assert!(
        reqs.iter()
            .all(|r| r.header("referer") == Some(url.as_str()))
    );
    // gzip only accepted for the large download
    let encodings: Vec<_> = reqs.iter().map(|r| r.header("accept-encoding")).collect();
    assert_eq!(encodings, [None, Some("gzip"), None]);
}

#[test]
fn post_body() {
    let server = Server::new(vec![response("201 Created", &[], b"")]);
    let mut client = HttpClient::new(
        #[cfg(feature = "authkrb")]
        None,
    )
    .unwrap();
    let url = format!("{}/up", server.url);
    let resp = client.post(&url, Body::from("some data"), 9).unwrap();
    assert_eq!(resp.status().as_u16(), 201);
    let req = &server.requests()[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.body, b"some data");
    assert_eq!(req.header("content-length"), Some("9"));
}

#[test]
fn redirects_limited() {
    let redirect = |n: usize| response("302 Found", &[("Location", &format!("/r{n}"))], b"");
    let server = Server::new((1..=MAX_REDIRECTS + 1).map(redirect).collect());
    let mut client = HttpClient::new(
        #[cfg(feature = "authkrb")]
        None,
    )
    .unwrap();
    assert!(client.get(&format!("{}/r0", server.url)).is_err());
    assert_eq!(server.requests().len(), MAX_REDIRECTS + 1);
}

// Progress

/// Statuses written on `rp`, read from `rq`.
fn statuses(mut rq: ComRqUploader, rp: ComRpUploader) -> Vec<ResponseStatus> {
    drop(rp);
    std::iter::from_fn(|| rq.recv::<UploaderResponse>().ok())
        .map(|resp| match resp.msg.unwrap() {
            usbsas_proto::uploader::response::Msg::Status(status) => status,
            msg => panic!("unexpected {msg:?}"),
        })
        .collect()
}

#[test]
fn reader_progress() {
    let data = crate::test_utils::random(10_000);
    let file = tmpfile(&data);
    let (rq, rp): (ComRqUploader, ComRpUploader) = channel();
    let mut reader = FileReaderProgress {
        comm: rp,
        file: file.reopen().unwrap(),
        filesize: data.len() as u64,
        offset: 0,
        status: Status::UploadDst,
    };
    let mut out = Vec::new();
    let mut buf = [0; 7];
    loop {
        let n = reader.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    assert_eq!(out, data);
    let statuses = statuses(rq, reader.comm);
    // one per percent
    assert_eq!(statuses.len(), 100);
    assert!(statuses.windows(2).all(|w| w[0].current < w[1].current));
    let last = statuses.last().unwrap();
    assert_eq!(
        (last.current, last.total, last.done),
        (10_000, 10_000, false)
    );
    assert_eq!(last.status, Status::UploadDst as i32);
}

#[test]
fn writer_progress() {
    let data = crate::test_utils::random(10_000);
    let file = tmpfile(b"");
    let (rq, rp): (ComRqUploader, ComRpUploader) = channel();
    let mut writer = FileWriterProgress {
        comm: rp,
        file: file.reopen().unwrap(),
        filesize: data.len() as u64,
        offset: 0,
        status: Status::DlSrc,
    };
    for chunk in data.chunks(3) {
        writer.write_all(chunk).unwrap();
    }
    writer.flush().unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap(), data);
    let statuses = statuses(rq, writer.comm);
    assert_eq!(statuses.len(), 100);
    assert_eq!(statuses.last().unwrap().current, 10_000);
}

#[test]
fn reader_progress_empty_file() {
    let file = tmpfile(b"");
    let (rq, rp): (ComRqUploader, ComRpUploader) = channel();
    let mut reader = FileReaderProgress {
        comm: rp,
        file: file.reopen().unwrap(),
        filesize: 0,
        offset: 0,
        status: Status::UploadDst,
    };
    assert_eq!(reader.read(&mut [0; 16]).unwrap(), 0);
    assert_eq!(reader.read(&mut [0; 16]).unwrap(), 0);
    let statuses = statuses(rq, reader.comm);
    assert!(statuses.len() <= 1);
}

#[test]
fn writer_progress_empty_write() {
    let file = tmpfile(b"");
    let (rq, rp): (ComRqUploader, ComRpUploader) = channel();
    let mut writer = FileWriterProgress {
        comm: rp,
        file: file.reopen().unwrap(),
        filesize: 0,
        offset: 0,
        status: Status::DlSrc,
    };
    assert_eq!(writer.write(&[]).unwrap(), 0);
    let statuses = statuses(rq, writer.comm);
    assert!(statuses.len() <= 1);
}

// Kerberos

#[cfg(feature = "authkrb")]
#[test]
fn negotiate_header() {
    let token = |value: &str| negotiate_token(&HeaderValue::from_str(value).unwrap());
    assert_eq!(token("Negotiate dG9rZW4=").unwrap(), b"token");
    assert_eq!(token("negotiate  dG9rZW4= ").unwrap(), b"token");
    // shorter than "Negotiate " used to panic
    for bad in [
        "",
        "N",
        "Negotiate",
        "Negotiat x",
        "Basic dG9rZW4=",
        "Negotiate ***",
    ] {
        assert!(token(bad).is_err(), "{bad:?}");
    }
}
