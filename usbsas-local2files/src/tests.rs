//! Unit tests: the process runs in a thread on a temporary directory and is
//! driven over pipes as usbsas does. The `Init` state isn't run past reading the
//! configuration, as it would sandbox the test thread.

use super::*;
use std::{
    ffi::OsStr,
    io,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};
use tempfile::TempDir;
use usbsas_comm::{ComRqFiles, Comm, ProtoReqCommon, ProtoReqFiles, SendRecv};
use usbsas_proto::files::{
    ReadDirPages, Request, RequestGetAttr, RequestOpenDevice, RequestOpenLocalDir, RequestReadFile,
    ResponseGetAttr, request,
};

// Directory tree

/// Temporary directory holding `root/`, the opened directory, and `secret`
/// next to it (outside of the opened directory).
///
/// ```text
/// root/
///   a          "hello world"
///   b          1 KiB of 0x42
///   dir/
///     c        "c"
///     sub/
/// secret       "secret"
/// ```
struct Tree {
    tmp: TempDir,
}

impl Tree {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("dir/sub")).unwrap();
        fs::write(root.join("a"), "hello world").unwrap();
        fs::write(root.join("b"), vec![0x42; 1024]).unwrap();
        fs::write(root.join("dir/c"), "c").unwrap();
        fs::write(tmp.path().join("secret"), "secret").unwrap();
        Tree { tmp }
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("root")
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root().join(path)
    }

    fn symlink(&self, target: impl AsRef<Path>, path: &str) {
        std::os::unix::fs::symlink(target, self.path(path)).unwrap();
    }

    fn mkfifo(&self, path: &str) {
        let cpath = std::ffi::CString::new(self.path(path).as_os_str().as_bytes()).unwrap();
        // SAFETY: valid C string
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
    }
}

/// Run `f` in a thread and fail if it doesn't return in time (instead of
/// blocking the test suite forever).
fn timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("no response from local2files")
}

// Running the process

fn pipe_files() -> (File, File) {
    let (r, w) = io::pipe().unwrap();
    (File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w)))
}

/// The process running in a thread, and its parent's end of the channel.
struct Running {
    rq: ComRqFiles,
    handle: JoinHandle<Result<()>>,
}

impl Running {
    fn spawn(state: State) -> Self {
        let (rq_in, rp_out) = pipe_files();
        let (rp_in, rq_out) = pipe_files();
        let local2files = Local2Files {
            comm: Comm::new(rp_in, rp_out),
            state,
        };
        Running {
            rq: Comm::new(rq_in, rq_out),
            handle: thread::spawn(move || local2files.main_loop()),
        }
    }

    /// Process with `dir` opened.
    fn opened(dir: &Path) -> Self {
        Self::spawn(State::Running(RunningState {
            basename: dir.to_str().unwrap().into(),
            opened_file: None,
            readdir_cache: ReadDirCache::default(),
        }))
    }

    fn getattr(&mut self, path: &str) -> io::Result<ResponseGetAttr> {
        self.rq.getattr(RequestGetAttr { path: path.into() })
    }

    /// Whole listing of `path`, requested page by page.
    fn readdir(&mut self, path: &str) -> io::Result<Vec<FileInfo>> {
        let mut pages = ReadDirPages::default();
        while !pages.add(self.rq.readdir(RequestReadDir {
            path: path.into(),
            index: pages.index(),
        })?)? {}
        Ok(pages.into_entries())
    }

    fn readfile(&mut self, path: &str, offset: u64, size: u64) -> io::Result<Vec<u8>> {
        Ok(self
            .rq
            .readfile(RequestReadFile {
                path: path.into(),
                offset,
                size,
            })?
            .data)
    }

    /// Send `End`, wait for the response and for the process to exit.
    fn end(mut self) {
        self.rq.end().unwrap();
        self.join().unwrap();
    }

    fn join(self) -> Result<()> {
        drop(self.rq);
        self.handle.join().unwrap()
    }
}

fn names(entries: &[FileInfo]) -> Vec<&str> {
    entries.iter().map(|e| e.path.as_str()).collect()
}

fn assert_err<T: std::fmt::Debug>(res: io::Result<T>, msg: &str) {
    let err = res.unwrap_err().to_string();
    assert!(err.contains(msg), "'{err}' doesn't contain '{msg}'");
}

// Init and WaitEnd states

#[test]
fn init_missing_config_waits_end() {
    let mut local2files = Running::spawn(State::Init(InitState {
        config_path: "/nonexistent/config.toml".into(),
    }));
    // the error is sent before any request
    let rep: proto::files::Response = local2files.rq.recv().unwrap();
    match rep.msg.unwrap() {
        proto::files::response::Msg::Error(err) => {
            assert!(err.err.starts_with("io error"), "{}", err.err)
        }
        rep => panic!("unexpected response {rep:?}"),
    }
    // then every request but End is refused
    assert_err(local2files.getattr("/a"), "bad request");
    assert_err(
        local2files.rq.openlocaldir(RequestOpenLocalDir {
            path: "/tmp".into(),
        }),
        "bad request",
    );
    local2files.end();
}

#[test]
fn parent_gone() {
    let tree = Tree::new();
    let local2files = Running::opened(&tree.root());
    assert!(local2files.join().is_err());
}

// Running state

#[test]
fn bad_request_keeps_running() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    local2files
        .rq
        .send(Request {
            msg: Some(request::Msg::OpenDevice(RequestOpenDevice {
                busnum: 1,
                devnum: 2,
            })),
        })
        .unwrap();
    let rep: proto::files::Response = local2files.rq.recv().unwrap();
    match rep.msg.unwrap() {
        proto::files::response::Msg::Error(err) => assert_eq!(err.err, "Bad Request"),
        rep => panic!("unexpected response {rep:?}"),
    }
    // errors don't stop the process either
    assert!(local2files.getattr("/missing").is_err());
    assert_eq!(local2files.getattr("/a").unwrap().size, 11);
    local2files.end();
}

// GetAttr

#[test]
fn getattr_file() {
    let tree = Tree::new();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::options()
        .write(true)
        .open(tree.path("a"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let mut local2files = Running::opened(&tree.root());
    let attrs = local2files.getattr("/a").unwrap();
    assert_eq!(attrs.ftype, FileType::Regular as i32);
    assert_eq!(attrs.size, 11);
    assert_eq!(attrs.timestamp, 1_700_000_000);
    // without the leading slash, and in a sub directory
    assert_eq!(local2files.getattr("a").unwrap().size, 11);
    assert_eq!(local2files.getattr("/dir/c").unwrap().size, 1);
    local2files.end();
}

#[test]
fn getattr_dir() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    for path in ["/dir", "/dir/", "/dir/sub", "/", ""] {
        let attrs = local2files.getattr(path).unwrap();
        assert_eq!(attrs.ftype, FileType::Directory as i32, "{path}");
    }
    local2files.end();
}

#[test]
fn getattr_basename_with_trailing_slash() {
    let tree = Tree::new();
    let root = format!("{}/", tree.root().to_str().unwrap());
    let mut local2files = Running::opened(Path::new(&root));
    assert_eq!(local2files.getattr("/a").unwrap().size, 11);
    local2files.end();
}

#[test]
fn getattr_errors() {
    let tree = Tree::new();
    tree.mkfifo("fifo");
    let mut local2files = Running::opened(&tree.root());
    assert!(local2files.getattr("/missing").is_err());
    assert!(local2files.getattr("/a/notadir").is_err());
    // only files and directories
    assert_err(local2files.getattr("/fifo"), "getattr");
    local2files.end();
}

// ReadDir

#[test]
fn readdir_root() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    let entries = local2files.readdir("/").unwrap();
    assert_eq!(names(&entries), ["/a", "/b", "/dir"]);
    assert_eq!(entries[0].ftype, FileType::Regular as i32);
    assert_eq!(entries[0].size, 11);
    assert_eq!(entries[1].size, 1024);
    assert_eq!(entries[2].ftype, FileType::Directory as i32);
    // the empty path is the root too
    assert_eq!(local2files.readdir("").unwrap(), entries);
    local2files.end();
}

#[test]
fn readdir_subdir() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    for path in ["/dir", "/dir/"] {
        let entries = local2files.readdir(path).unwrap();
        assert_eq!(names(&entries), ["/dir/c", "/dir/sub"], "{path}");
    }
    assert!(local2files.readdir("/dir/sub").unwrap().is_empty());
    local2files.end();
}

#[test]
fn readdir_skips_other_files() {
    let tree = Tree::new();
    tree.mkfifo("fifo");
    tree.symlink(tree.path("a"), "link_a");
    tree.symlink(tree.path("dir"), "link_dir");
    let mut local2files = Running::opened(&tree.root());
    assert_eq!(
        names(&local2files.readdir("/").unwrap()),
        ["/a", "/b", "/dir"]
    );
    local2files.end();
}

#[test]
fn readdir_sorted() {
    let tree = Tree::new();
    for name in ["z", "B", "_", "aa", "0"] {
        fs::write(tree.path("dir/sub").join(name), "").unwrap();
    }
    let mut local2files = Running::opened(&tree.root());
    assert_eq!(
        names(&local2files.readdir("/dir/sub").unwrap()),
        [
            "/dir/sub/0",
            "/dir/sub/B",
            "/dir/sub/_",
            "/dir/sub/aa",
            "/dir/sub/z"
        ]
    );
    local2files.end();
}

#[test]
fn readdir_pages() {
    let tree = Tree::new();
    // more than a page of entries
    let name_len = 200;
    let count = PAGE_MAX_SIZE as usize / name_len + 100;
    for i in 0..count {
        fs::write(
            tree.path("dir/sub")
                .join(format!("{i:0>width$}", width = name_len)),
            "",
        )
        .unwrap();
    }
    let mut local2files = Running::opened(&tree.root());
    let first = local2files
        .rq
        .readdir(RequestReadDir {
            path: "/dir/sub".into(),
            index: 0,
        })
        .unwrap();
    assert_eq!(first.total, count as u64);
    assert!(first.filesinfo.len() < count);

    let entries = local2files.readdir("/dir/sub").unwrap();
    assert_eq!(entries.len(), count);
    assert!(entries.windows(2).all(|w| w[0].path < w[1].path));
    local2files.end();
}

#[test]
fn readdir_errors() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    assert!(local2files.readdir("/missing").is_err());
    assert!(local2files.readdir("/a").is_err());
    assert_err(
        local2files.rq.readdir(RequestReadDir {
            path: "/".into(),
            index: 10,
        }),
        "readdir index out of range",
    );
    local2files.end();
}

#[test]
fn readdir_non_utf8_name() {
    let tree = Tree::new();
    fs::write(tree.path("dir/sub").join(OsStr::from_bytes(b"bad\xff")), "").unwrap();
    fs::write(tree.path("dir/sub/good"), "").unwrap();
    let mut local2files = Running::opened(&tree.root());
    // the name can't be sent, it is skipped
    assert_eq!(
        names(&local2files.readdir("/dir/sub").unwrap()),
        ["/dir/sub/good"]
    );
    local2files.end();
}

// ReadFile

#[test]
fn readfile() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    assert_eq!(local2files.readfile("/a", 0, 11).unwrap(), b"hello world");
    assert_eq!(local2files.readfile("/a", 6, 5).unwrap(), b"world");
    assert_eq!(local2files.readfile("/a", 0, 5).unwrap(), b"hello");
    assert!(local2files.readfile("/a", 11, 0).unwrap().is_empty());
    assert_eq!(local2files.readfile("/dir/c", 0, 1).unwrap(), b"c");
    assert_eq!(local2files.readfile("/b", 0, 1024).unwrap(), [0x42; 1024]);
    local2files.end();
}

#[test]
fn readfile_keeps_file_open() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    assert_eq!(local2files.readfile("/a", 0, 5).unwrap(), b"hello");
    // still read from the opened file
    fs::remove_file(tree.path("a")).unwrap();
    assert_eq!(local2files.readfile("/a", 6, 5).unwrap(), b"world");
    // another file closes it
    assert_eq!(local2files.readfile("/dir/c", 0, 1).unwrap(), b"c");
    assert!(local2files.readfile("/a", 0, 5).is_err());
    local2files.end();
}

#[test]
fn readfile_errors() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    assert!(local2files.readfile("/missing", 0, 1).is_err());
    // past the end of the file
    assert!(local2files.readfile("/a", 0, 12).is_err());
    assert!(local2files.readfile("/a", 10, 2).is_err());
    assert!(local2files.readfile("/a", u64::MAX, 1).is_err());
    assert!(local2files.readfile("/dir", 0, 1).is_err());
    // still usable
    assert_eq!(local2files.readfile("/a", 0, 5).unwrap(), b"hello");
    local2files.end();
}

#[test]
fn readfile_max_size() {
    let tree = Tree::new();
    let size = READ_FILE_MAX_SIZE as usize;
    fs::write(tree.path("big"), vec![0x42; size + 1]).unwrap();
    let mut local2files = Running::opened(&tree.root());
    assert_err(
        local2files.readfile("/big", 0, READ_FILE_MAX_SIZE + 1),
        "max read size exceeded",
    );
    assert_eq!(
        local2files.readfile("/big", 1, READ_FILE_MAX_SIZE).unwrap(),
        vec![0x42; size]
    );
    local2files.end();
}

#[test]
fn readfile_fifo() {
    let tree = Tree::new();
    tree.mkfifo("fifo");
    let root = tree.root();
    // opening a FIFO without a writer would block forever
    timeout(move || {
        let mut local2files = Running::opened(&root);
        assert_err(local2files.readfile("/fifo", 0, 1), "not a regular file");
        local2files.end();
    });
}

// Paths outside of the opened directory

#[test]
fn parent_dir_refused() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    for path in [
        "/../secret",
        "../secret",
        "/dir/../../secret",
        "/dir/sub/../../../secret",
    ] {
        assert_err(local2files.getattr(path), "invalid path");
        assert_err(local2files.readfile(path, 0, 6), "invalid path");
    }
    for path in ["/..", "..", "/dir/../..", "/dir/.."] {
        assert_err(local2files.readdir(path), "invalid path");
    }
    local2files.end();
}

#[test]
fn symlinks_refused() {
    let tree = Tree::new();
    tree.symlink(tree.tmp.path().join("secret"), "link_secret");
    tree.symlink(tree.tmp.path(), "link_parent");
    tree.symlink("a", "link_a");
    tree.symlink("dir", "link_dir");
    let mut local2files = Running::opened(&tree.root());
    for path in [
        "/link_secret",
        "/link_parent/secret",
        "/link_a",
        "/link_dir/c",
    ] {
        assert_err(local2files.getattr(path), "symlink");
        assert_err(local2files.readfile(path, 0, 1), "symlink");
    }
    for path in ["/link_parent", "/link_dir"] {
        assert_err(local2files.getattr(path), "symlink");
        assert_err(local2files.readdir(path), "symlink");
    }
    local2files.end();
}

#[test]
fn symlink_swapped_after_open() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    assert_eq!(local2files.readfile("/a", 0, 5).unwrap(), b"hello");
    // the file is replaced by a symlink after being opened: the next read
    // on another path re-checks
    fs::remove_file(tree.path("dir/c")).unwrap();
    tree.symlink(tree.tmp.path().join("secret"), "dir/c");
    assert_err(local2files.readfile("/dir/c", 0, 1), "symlink");
    local2files.end();
}

#[test]
fn dot_components() {
    let tree = Tree::new();
    let mut local2files = Running::opened(&tree.root());
    assert_eq!(local2files.getattr("/./a").unwrap().size, 11);
    assert_eq!(local2files.readfile("/dir/./c", 0, 1).unwrap(), b"c");
    assert_eq!(local2files.readfile("//dir//c", 0, 1).unwrap(), b"c");
    local2files.end();
}
