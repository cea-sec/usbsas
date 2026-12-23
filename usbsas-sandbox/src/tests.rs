//! Tests of the filters: each one is applied in a forked child, which then
//! makes syscalls. Allowed ones must work, others must kill the child with
//! SIGSYS (seccomp) or fail with EACCES (landlock).

use super::*;
use std::{
    ffi::CString,
    fs, io,
    net::TcpListener,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
};

/// Applies a filter.
type Apply = Box<dyn Fn() -> Result<()>>;

/// How the child ended.
#[derive(Debug, PartialEq)]
enum End {
    /// Everything it did worked
    Ok,
    /// Killed by seccomp
    Killed,
    /// Exited with this code: 2 if the filter couldn't be applied, 101 if it
    /// panicked, else [`check`] failed
    Failed(i32),
}

/// Apply a filter with `apply` in a child process, then run `f`.
fn sandboxed(apply: impl FnOnce() -> Result<()>, f: impl FnOnce()) -> End {
    match unsafe { libc::fork() } {
        -1 => panic!("fork: {}", io::Error::last_os_error()),
        0 => {
            // no core dump when killed (slow, even with RLIMIT_CORE 0 if
            // core_pattern is a pipe)
            unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
            if let Err(err) = apply() {
                eprintln!("sandbox error: {err}");
                unsafe { libc::_exit(2) };
            }
            // a panic must not unwind into the test harness of the child
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            unsafe { libc::_exit(if res.is_ok() { 0 } else { 101 }) };
        }
        pid => {
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
            if libc::WIFSIGNALED(status) {
                assert_eq!(libc::WTERMSIG(status), libc::SIGSYS, "killed by a signal");
                End::Killed
            } else {
                match libc::WEXITSTATUS(status) {
                    0 => End::Ok,
                    code => End::Failed(code),
                }
            }
        }
    }
}

/// In the child: exit with `code` unless `ok`.
fn check(ok: bool, code: i32) {
    if !ok {
        unsafe { libc::_exit(code) };
    }
}

/// In the child: `res` must have failed with `errno`.
fn check_errno(res: libc::c_int, errno: libc::c_int, code: i32) {
    check(
        res == -1 && io::Error::last_os_error().raw_os_error() == Some(errno),
        code,
    );
}

fn pipe() -> (OwnedFd, OwnedFd) {
    let (r, w) = io::pipe().unwrap();
    (OwnedFd::from(r), OwnedFd::from(w))
}

fn write(fd: libc::c_int) -> isize {
    unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) }
}

fn read(fd: libc::c_int) -> isize {
    let mut buf = [0u8; 1];
    unsafe { libc::read(fd, buf.as_mut_ptr().cast(), 1) }
}

fn open(path: &str, flags: libc::c_int) -> libc::c_int {
    let path = CString::new(path).unwrap();
    unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC, 0o600) }
}

fn mmap(addr: usize, prot: libc::c_int) -> *mut libc::c_void {
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let flags = if addr == 0 {
        flags
    } else {
        flags | libc::MAP_FIXED
    };
    unsafe { libc::mmap(addr as *mut _, 4096, prot, flags, -1, 0) }
}

/// Memory allocation, small and large (mmap, mremap).
fn allocate() {
    let mut v: Vec<u8> = Vec::with_capacity(16);
    v.extend_from_slice(&[1; 16]);
    let mut big = vec![0u8; 1 << 20];
    big.resize(8 << 20, 1);
    check(v.len() + big.len() > 0, 3);
}

/// RW memory made executable.
fn mprotect_exec() {
    let mem = mmap(0, libc::PROT_READ | libc::PROT_WRITE);
    check(mem != libc::MAP_FAILED, 3);
    check(
        unsafe { libc::mprotect(mem, 4096, libc::PROT_READ | libc::PROT_EXEC) } == 0,
        4,
    );
}

fn execve() {
    let path = CString::new("/bin/true").unwrap();
    let argv = [path.as_ptr(), std::ptr::null()];
    let envp = [std::ptr::null()];
    unsafe { libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
}

/// Syscalls that every filter refuses.
fn assert_always_refused(apply: impl Fn() -> Result<()>) {
    for (name, f) in [
        ("execve", execve as fn()),
        ("ptrace", || {
            unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) };
        }),
        ("setuid", || {
            unsafe { libc::setuid(0) };
        }),
        ("mount", || {
            unsafe {
                libc::mount(
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                )
            };
        }),
    ] {
        assert_eq!(sandboxed(&apply, f), End::Killed, "{name}");
    }
}

/// Syscalls that the filters without file system access (nor threads)
/// refuse.
fn assert_no_files(apply: impl Fn() -> Result<()>) {
    assert_eq!(
        sandboxed(&apply, || {
            unsafe { libc::fork() };
        }),
        End::Killed,
        "fork"
    );
    assert_eq!(
        sandboxed(&apply, || {
            open("/etc/passwd", libc::O_RDONLY);
        }),
        End::Killed,
        "open"
    );
    assert_eq!(
        sandboxed(&apply, || {
            unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        }),
        End::Killed,
        "socket"
    );
}

/// Executable memory is refused.
fn assert_no_exec_memory(apply: impl Fn() -> Result<()>) {
    for prot in [
        libc::PROT_EXEC,
        libc::PROT_READ | libc::PROT_EXEC,
        libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
    ] {
        assert_eq!(
            sandboxed(&apply, || {
                mmap(0, prot);
            }),
            End::Killed,
            "mmap {prot:#x}"
        );
    }
    assert_eq!(sandboxed(&apply, mprotect_exec), End::Killed, "mprotect");
}

// Common rules

#[test]
fn common_rules() {
    let (r, w) = pipe();
    let (other_r, other_w) = pipe();
    let (r, w, other_r, other_w) = (
        r.as_raw_fd(),
        w.as_raw_fd(),
        other_r.as_raw_fd(),
        other_w.as_raw_fd(),
    );
    let apply = || {
        seccomp::new_context_with_common_rules(vec![r], vec![w])?
            .load()
            .map_err(Error::from)
    };

    // allowed
    assert_eq!(
        sandboxed(apply, || {
            check(write(w) == 1, 3);
            check(read(r) == 1, 4);
            check(write(libc::STDERR_FILENO) == 1, 5);
            allocate();
            let mem = mmap(0, libc::PROT_READ | libc::PROT_WRITE);
            check(mem != libc::MAP_FAILED, 6);
            check(unsafe { libc::munmap(mem, 4096) } == 0, 7);
            let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
            unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TCGETS, termios.as_mut_ptr()) };
            check(unsafe { libc::close(w) } == 0, 8);
        }),
        End::Ok
    );

    // only on the given file descriptors
    for (name, f) in [
        (
            "write other",
            Box::new(|| {
                write(other_w);
            }) as Box<dyn Fn()>,
        ),
        (
            "read other",
            Box::new(|| {
                read(other_r);
            }),
        ),
        (
            "read write fd",
            Box::new(|| {
                read(w);
            }),
        ),
        (
            "write read fd",
            Box::new(|| {
                write(r);
            }),
        ),
        (
            "close other",
            Box::new(|| {
                unsafe { libc::close(other_w) };
            }),
        ),
        (
            "read stdin",
            Box::new(|| {
                read(libc::STDIN_FILENO);
            }),
        ),
        (
            "ioctl",
            Box::new(|| {
                unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCSTI, b"x".as_ptr()) };
            }),
        ),
        (
            "mmap address",
            Box::new(|| {
                let mem = mmap(0, libc::PROT_READ);
                mmap(mem as usize, libc::PROT_READ);
            }),
        ),
        (
            "mprotect",
            Box::new(|| {
                let mem = mmap(0, libc::PROT_READ | libc::PROT_WRITE);
                unsafe { libc::mprotect(mem, 4096, libc::PROT_READ) };
            }),
        ),
    ] {
        assert_eq!(sandboxed(apply, f), End::Killed, "{name}");
    }
    assert_no_exec_memory(apply);
    assert_always_refused(apply);
    assert_no_files(apply);
}

// Filters of the processes

#[test]
fn processes_without_files() {
    let (r, w) = pipe();
    let (r, w) = (r.as_raw_fd(), w.as_raw_fd());
    let filters: [(&str, Apply); 6] = [
        ("identifier", Box::new(move || identifier::seccomp(r, w))),
        ("jsonparser", Box::new(move || jsonparser::seccomp(r, w))),
        ("usbdev", Box::new(move || usbdev::seccomp(r, w))),
        ("dev2scsi", Box::new(move || dev2scsi::seccomp(r, w, None))),
        (
            "scsi2files",
            Box::new(move || scsi2files::seccomp(vec![r], vec![w])),
        ),
        (
            "tar2files",
            Box::new(move || tar2files::seccomp(r, w, None)),
        ),
    ];
    for (name, apply) in filters {
        assert_eq!(
            sandboxed(&apply, || {
                check(write(w) == 1, 3);
                check(read(r) == 1, 4);
                allocate();
            }),
            End::Ok,
            "{name}"
        );
        assert_no_exec_memory(&apply);
        assert_always_refused(&apply);
        assert_no_files(&apply);
    }
}

#[test]
fn processes_with_a_file() {
    let (r, w) = pipe();
    let (r, w) = (r.as_raw_fd(), w.as_raw_fd());
    let dir = tempfile::tempdir().unwrap();
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.path().join("file"))
        .unwrap();
    let other = fs::File::open(dir.path().join("file")).unwrap();
    let (fd, other) = (file.as_raw_fd(), other.as_raw_fd());

    /// Which accesses the process has on its file.
    struct Access {
        read: bool,
        write: bool,
        truncate: bool,
    }
    let filters: [(&str, Apply, Access); 6] = [
        (
            "files2tar",
            Box::new(move || files2tar::seccomp(r, w, fd)),
            Access {
                read: false,
                write: true,
                truncate: true,
            },
        ),
        (
            "files2fs",
            Box::new(move || files2fs::seccomp(r, w, fd)),
            Access {
                read: true,
                write: true,
                truncate: false,
            },
        ),
        (
            "fs2dev",
            Box::new(move || fs2dev::seccomp(r, w, Some(fd), None)),
            Access {
                read: true,
                write: false,
                truncate: false,
            },
        ),
        (
            "tar2files",
            Box::new(move || tar2files::seccomp(r, w, Some(fd))),
            Access {
                read: true,
                write: false,
                truncate: false,
            },
        ),
        (
            "fswriter",
            Box::new(move || fswriter::seccomp(fd, r, w)),
            Access {
                read: true,
                write: false,
                truncate: false,
            },
        ),
        (
            "imager",
            Box::new(move || imager::seccomp(vec![r], vec![w, fd])),
            Access {
                read: false,
                write: true,
                truncate: false,
            },
        ),
    ];
    for (name, apply, access) in filters {
        let lseek = name != "imager";
        assert_eq!(
            sandboxed(&apply, || {
                check(write(w) == 1, 3);
                check(read(r) == 1, 4);
                if lseek {
                    check(unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } == 0, 5);
                }
                if access.read {
                    check(read(fd) >= 0, 6);
                }
                if access.write {
                    check(write(fd) == 1, 7);
                }
                if access.truncate {
                    check(unsafe { libc::ftruncate(fd, 0) } == 0, 8);
                }
            }),
            End::Ok,
            "{name}"
        );
        for (what, allowed, f) in [
            (
                "read",
                access.read,
                Box::new(|| {
                    read(fd);
                }) as Box<dyn Fn()>,
            ),
            (
                "write",
                access.write,
                Box::new(|| {
                    write(fd);
                }),
            ),
            (
                "ftruncate",
                access.truncate,
                Box::new(|| {
                    unsafe { libc::ftruncate(fd, 0) };
                }),
            ),
        ] {
            if !allowed {
                assert_eq!(sandboxed(&apply, f), End::Killed, "{name} {what}");
            }
        }
        // only on its file
        assert_eq!(
            sandboxed(&apply, || {
                unsafe { libc::lseek(other, 0, libc::SEEK_SET) };
            }),
            End::Killed,
            "{name} lseek other"
        );
        assert_eq!(
            sandboxed(&apply, || {
                read(other);
            }),
            End::Killed,
            "{name} read other"
        );
        assert_no_exec_memory(&apply);
        assert_always_refused(&apply);
        assert_no_files(&apply);
    }
}

#[test]
fn libusb_rules() {
    let (r, w) = pipe();
    let (r, w) = (r.as_raw_fd(), w.as_raw_fd());
    // eventfds and timerfds opened by libusb before the filter
    let eventfd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    let timerfd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC) };
    let device = fs::File::open("/dev/null").unwrap();
    let device_fd = device.as_raw_fd();
    let other = fs::File::open("/dev/null").unwrap();
    let other = other.as_raw_fd();
    for apply in [
        Box::new(move || dev2scsi::seccomp(r, w, Some(device_fd))) as Apply,
        Box::new(move || fs2dev::seccomp(r, w, None, Some(device_fd))),
    ] {
        assert_eq!(
            sandboxed(&apply, || {
                let mut caps = 0u32;
                // fails (not a USB device) but is allowed
                unsafe {
                    libc::ioctl(
                        device_fd,
                        usbdevfs_get_capabilities() as _,
                        &mut caps as *mut u32,
                    )
                };
                let value = 1u64;
                check(
                    unsafe { libc::write(eventfd, (&value as *const u64).cast(), 8) } == 8,
                    4,
                );
                check(
                    unsafe { libc::read(eventfd, (&value as *const u64).cast_mut().cast(), 8) }
                        == 8,
                    5,
                );
                let spec: libc::itimerspec = unsafe { std::mem::zeroed() };
                check(
                    unsafe { libc::timerfd_settime(timerfd, 0, &spec, std::ptr::null_mut()) } == 0,
                    6,
                );
                check(unsafe { libc::close(device_fd) } == 0, 7);
            }),
            End::Ok
        );
        // the ioctls of the device only, on the device only
        assert_eq!(
            sandboxed(&apply, || {
                unsafe { libc::ioctl(device_fd, usbdevfs_reset() as _) };
            }),
            End::Killed
        );
        assert_eq!(
            sandboxed(&apply, || {
                let mut caps = 0u32;
                unsafe {
                    libc::ioctl(
                        other,
                        usbdevfs_get_capabilities() as _,
                        &mut caps as *mut u32,
                    )
                };
            }),
            End::Killed
        );
        assert_no_exec_memory(&apply);
        assert_always_refused(&apply);
    }
    unsafe {
        libc::close(eventfd);
        libc::close(timerfd);
    }
}

#[test]
fn usbdev_threads() {
    let (udev, _peer) = UnixStream::pair().unwrap();
    let poll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    let udev_fd = udev.as_raw_fd();
    let thread = move || usbdev::seccomp_thread(udev_fd, poll_fd);
    assert_eq!(
        sandboxed(thread, || {
            let mut event: libc::epoll_event = unsafe { std::mem::zeroed() };
            check(
                unsafe { libc::epoll_wait(poll_fd, &mut event, 1, 0) } == 0,
                3,
            );
            check(
                unsafe {
                    libc::recv(
                        udev_fd,
                        (&mut event as *mut libc::epoll_event).cast(),
                        1,
                        libc::MSG_DONTWAIT,
                    )
                } == -1,
                4,
            );
            // allocator
            let mem = mmap(0, libc::PROT_READ | libc::PROT_WRITE);
            check(
                unsafe { libc::mprotect(mem, 4096, libc::PROT_READ) } == 0,
                5,
            );
            allocate();
        }),
        End::Ok
    );
    assert_no_exec_memory(thread);
    assert_always_refused(thread);
    assert_no_files(thread);

    let scan = usbdev::seccomp_scan;
    assert_eq!(
        sandboxed(scan, || {
            let fd = open("/proc/self/status", libc::O_RDONLY);
            check(fd >= 0, 3);
            check(read(fd) == 1, 4);
            check(unsafe { libc::close(fd) } == 0, 5);
        }),
        End::Ok
    );
    assert_no_exec_memory(scan);
    assert_always_refused(scan);
    // reading only
    assert_eq!(
        sandboxed(scan, || {
            let fd = open("/proc/self/status", libc::O_RDONLY);
            write(fd);
        }),
        End::Killed
    );
}

#[test]
fn net() {
    let apply = || net::sandbox(None, None, None, Some(&[]));
    assert_eq!(
        sandboxed(apply, || {
            // threads and sockets
            let thread = std::thread::spawn(|| 1);
            check(thread.join().is_ok(), 3);
            let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            check(socket >= 0, 4);
            allocate();
        }),
        End::Ok
    );
    assert_no_exec_memory(apply);
    assert_always_refused(apply);
}

#[test]
fn client() {
    let apply = || client::sandbox(None, None);
    assert_eq!(
        sandboxed(apply, || {
            let socket = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            check(socket >= 0, 3);
            // executable memory, for Mesa's software rendering
            mprotect_exec();
            let mem = mmap(0, libc::PROT_READ | libc::PROT_EXEC);
            check(mem != libc::MAP_FAILED, 5);
        }),
        End::Ok
    );
    assert_eq!(
        sandboxed(apply, || {
            unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        }),
        End::Killed
    );
    assert_always_refused(apply);
}

#[test]
fn usbsas() {
    let (r, w) = pipe();
    let (r, w) = (r.as_raw_fd(), w.as_raw_fd());
    let (socket, _peer) = UnixStream::pair().unwrap();
    let socket = socket.as_raw_fd();
    let apply = || {
        usbsas::sandbox(
            vec![r],
            vec![w],
            Some(usbsas::UsbsasSocket {
                read: socket,
                write: socket,
            }),
            None,
        )
    };
    assert_eq!(
        sandboxed(apply, || {
            check(write(w) == 1, 3);
            check(read(r) == 1, 4);
            check(
                unsafe { libc::send(socket, b"x".as_ptr().cast(), 1, 0) } == 1,
                5,
            );
            let mut status = 0;
            // no child
            check_errno(
                unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) },
                libc::ECHILD,
                6,
            );
        }),
        End::Ok
    );
    assert_no_exec_memory(apply);
    assert_always_refused(apply);
    assert_no_files(apply);
}

// landlock

/// landlock ABI supported by the kernel, 0 if none.
fn landlock_abi() -> i64 {
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            1u32, // LANDLOCK_CREATE_RULESET_VERSION
        )
    };
    abi.max(0)
}

macro_rules! require_landlock {
    ($abi:expr) => {
        if landlock_abi() < $abi {
            eprintln!("landlock ABI {} not supported, skipped", $abi);
            return;
        }
    };
}

/// Temporary directory with `ro/`, `rw/`, `rm/` and `other/`, each holding a
/// `file`.
fn landlock_dirs() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for sub in ["ro", "rw", "rm", "other"] {
        fs::create_dir(dir.path().join(sub)).unwrap();
        fs::write(dir.path().join(sub).join("file"), b"data").unwrap();
    }
    dir
}

fn path(dir: &Path, sub: &str) -> String {
    dir.join(sub).display().to_string()
}

#[test]
fn landlock_supported_check() {
    // ABI 4 for the TCP rules
    assert_eq!(landlock_supported().is_ok(), landlock_abi() >= 4);
    // the process isn't restricted
    let dir = landlock_dirs();
    let other = path(dir.path(), "other");
    let apply = || {
        let _ = landlock_supported();
        Ok(())
    };
    assert_eq!(
        sandboxed(apply, || {
            check(fs::read(format!("{other}/file")).is_ok(), 3);
            check(fs::write(format!("{other}/new"), b"data").is_ok(), 4);
        }),
        End::Ok
    );
}

#[test]
fn landlock_paths() {
    // ABI 3 for truncation
    require_landlock!(3);
    let dir = landlock_dirs();
    let d = dir.path();
    let (ro, rw, rm, other) = (
        path(d, "ro"),
        path(d, "rw"),
        path(d, "rm"),
        path(d, "other"),
    );
    let file = |sub: &str| format!("{sub}/file");
    let apply = || {
        landlock(
            Some(&[ro.as_str(), "/nonexistent/path"]),
            Some(&[rw.as_str()]),
            None,
            Some(&[rm.as_str()]),
            None,
        )
    };
    let eacces = libc::EACCES;
    assert_eq!(
        sandboxed(apply, || {
            // read only
            check(open(&file(&ro), libc::O_RDONLY) >= 0, 3);
            check_errno(open(&file(&ro), libc::O_WRONLY), eacces, 4);
            check_errno(
                open(&format!("{ro}/new"), libc::O_WRONLY | libc::O_CREAT),
                eacces,
                5,
            );
            // opened for reading, but truncates the file
            check_errno(open(&file(&ro), libc::O_RDONLY | libc::O_TRUNC), eacces, 18);
            // read write
            check(open(&file(&rw), libc::O_RDWR) >= 0, 6);
            check(open(&file(&rw), libc::O_WRONLY | libc::O_TRUNC) >= 0, 19);
            check(
                open(&format!("{rw}/new"), libc::O_WRONLY | libc::O_CREAT) >= 0,
                7,
            );
            check(fs::remove_file(file(&rw)).is_ok(), 8);
            // create and remove only
            check_errno(open(&file(&rm), libc::O_RDONLY), eacces, 9);
            let new = CString::new(format!("{rm}/new")).unwrap();
            check(
                unsafe { libc::mknod(new.as_ptr(), libc::S_IFREG | 0o600, 0) } == 0,
                10,
            );
            check(fs::remove_file(file(&rm)).is_ok(), 11);
            check(
                fs::rename(format!("{rm}/new"), format!("{rm}/renamed")).is_ok(),
                12,
            );
            // nothing else
            check_errno(open(&file(&other), libc::O_RDONLY), eacces, 13);
            check(fs::remove_file(file(&other)).is_err(), 14);
            check(fs::remove_file(file(&ro)).is_err(), 15);
            check_errno(open("/etc/passwd", libc::O_RDONLY), eacces, 16);
            // execution
            let true_bin = CString::new("/bin/true").unwrap();
            let argv = [true_bin.as_ptr(), std::ptr::null()];
            let envp = [std::ptr::null()];
            check_errno(
                unsafe { libc::execve(true_bin.as_ptr(), argv.as_ptr(), envp.as_ptr()) },
                eacces,
                17,
            );
        }),
        End::Ok
    );
    assert!(d.join("other/file").exists());
    assert_eq!(fs::read(d.join("ro/file")).unwrap(), b"data");
    assert!(!d.join("rm/file").exists());
    assert!(d.join("rm/renamed").exists());
}

#[test]
fn landlock_execute() {
    // only paths_x can be executed, not paths_ro nor paths_rw
    require_landlock!(2);
    let dir = landlock_dirs();
    let d = dir.path();
    for sub in ["ro", "rw", "x"] {
        let _ = fs::create_dir(d.join(sub));
        fs::copy("/bin/true", d.join(sub).join("true")).unwrap();
    }
    let (ro, rw, x) = (path(d, "ro"), path(d, "rw"), path(d, "x"));
    // the dynamic loader and libraries of /bin/true
    let apply = || {
        landlock(
            Some(&["/", ro.as_str()]),
            Some(&[rw.as_str()]),
            Some(&[x.as_str(), "/lib", "/lib64", "/usr/lib", "/usr/lib64"]),
            None,
            None,
        )
    };
    let run = |path: String| {
        for _ in 0..100 {
            match std::process::Command::new(&path).status() {
                // the other tests fork while the copies are open for writing
                Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                res => return res.map(|status| status.success()),
            }
        }
        panic!("{path} busy");
    };
    assert_eq!(
        sandboxed(apply, || {
            check(run(format!("{x}/true")).is_ok_and(|ok| ok), 3);
            for (code, path) in [(4, format!("{ro}/true")), (5, format!("{rw}/true"))] {
                let denied = run(path).is_err_and(|err| err.raw_os_error() == Some(libc::EACCES));
                check(denied, code);
            }
            // read only: "/" doesn't allow execution
            check(run("/bin/true".into()).is_err(), 6);
        }),
        End::Ok
    );
}

#[test]
fn landlock_connect_ports() {
    require_landlock!(4);
    let allowed = TcpListener::bind("127.0.0.1:0").unwrap();
    let denied = TcpListener::bind("127.0.0.1:0").unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let denied_port = denied.local_addr().unwrap().port();
    let apply = || landlock(None, None, None, None, Some(&[allowed_port]));
    assert_eq!(
        sandboxed(apply, || {
            check(
                std::net::TcpStream::connect(("127.0.0.1", allowed_port)).is_ok(),
                3,
            );
            let err = std::net::TcpStream::connect(("127.0.0.1", denied_port)).unwrap_err();
            check(err.raw_os_error() == Some(libc::EACCES), 4);
            // binding isn't allowed either
            let err = TcpListener::bind("127.0.0.1:0").unwrap_err();
            check(err.raw_os_error() == Some(libc::EACCES), 5);
        }),
        End::Ok
    );
}

#[test]
fn landlock_usbsas_out_dir() {
    // the server can only remove and rename files of its directories
    require_landlock!(2);
    let dir = landlock_dirs();
    let d = dir.path();
    let rm = path(d, "rm");
    let other = path(d, "other");
    let (r, w) = pipe();
    let (r, w) = (r.as_raw_fd(), w.as_raw_fd());
    let apply = || usbsas::sandbox(vec![r], vec![w], None, Some(&[rm.as_str()]));
    assert_eq!(
        sandboxed(apply, || {
            check(
                fs::rename(format!("{rm}/file"), format!("{rm}/renamed")).is_ok(),
                3,
            );
            check(fs::remove_file(format!("{rm}/renamed")).is_ok(), 4);
            check(fs::remove_file(format!("{other}/file")).is_err(), 5);
            check(
                fs::rename(format!("{other}/file"), format!("{rm}/stolen")).is_err(),
                6,
            );
        }),
        End::Ok
    );
    assert!(d.join("other/file").exists());
    assert!(!d.join("rm/stolen").exists());
}

// USBDEVFS ioctl numbers

#[test]
#[cfg(target_arch = "x86_64")]
fn usbdevfs_ioctl_numbers() {
    unsafe {
        assert_eq!(usbdevfs_submiturb(), 0x8038_550a);
        assert_eq!(usbdevfs_reapurbndelay(), 0x4008_550d);
        assert_eq!(usbdevfs_releaseinterface(), 0x8004_5510);
        assert_eq!(usbdevfs_ioctl(), 0xc010_5512);
        assert_eq!(usbdevfs_discardurb(), 0x550b);
        assert_eq!(usbdevfs_get_capabilities(), 0x8004_551a);
        assert_eq!(usbdevfs_disconnect_claim(), 0x8108_551b);
        assert_eq!(usbdevfs_reset(), 0x5514);
    }
}
