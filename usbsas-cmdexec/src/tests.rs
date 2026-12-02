//! Unit tests: the process runs in a thread and is driven over pipes as usbsas
//! does. The configured commands are shell scripts recording their arguments
//! in a temporary directory.

use super::*;
use std::{
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tempfile::TempDir;
use usbsas_comm::{ComRqCmdExec, Comm, ProtoReqCmdExec, ProtoReqCommon};
use usbsas_proto::cmdexec::{RequestExec, RequestPostCopyExec};

const TAR: &str = "/tmp/usbsas/usbsas_42.tar";
const CLEAN_TAR: &str = "/tmp/usbsas/usbsas_42_clean.tar";
const FS: &str = "/tmp/usbsas/usbsas_42.img";

/// Replaced by the temporary directory of the test in configurations.
const DIR: &str = "@DIR@";

/// Shell script recording its arguments, one per line, in `out` of the
/// temporary directory.
fn record_args(out: &str) -> String {
    format!(
        "command_bin = \"/bin/sh\"\ncommand_args = [\"-c\", \"printf '%s\\\\n' \\\"$@\\\" > {DIR}/{out}\", \"sh\", \"%SOURCE_FILE%\", \"--dst\", \"x%SOURCE_FILE%\"]"
    )
}

/// Configuration with commands recording their arguments in `cmd.out` and
/// `post_copy.out` of the temporary directory.
fn config() -> String {
    format!(
        "[command]\ndescription = \"cmd\"\nlongdescr = \"cmd\"\n{}\n\n[post_copy]\ndescription = \"post\"\n{}\n",
        record_args("cmd.out"),
        record_args("post_copy.out")
    )
}

fn args(source: &str) -> Vec<String> {
    vec![source.into(), "--dst".into(), "x%SOURCE_FILE%".into()]
}

fn pipe_files() -> (File, File) {
    let (r, w) = io::pipe().unwrap();
    (
        File::from(std::os::fd::OwnedFd::from(r)),
        File::from(std::os::fd::OwnedFd::from(w)),
    )
}

/// Run `f` in a thread, failing if it takes too long: a blocked process.
fn timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("no response from cmdexec")
}

fn assert_err<T: std::fmt::Debug>(res: io::Result<T>, msg: &str) {
    let err = res.unwrap_err().to_string();
    assert!(err.contains(msg), "'{err}' doesn't contain '{msg}'");
}

/// cmdexec running in a thread.
struct Running {
    rq: Option<ComRqCmdExec>,
    handle: Option<JoinHandle<Result<()>>>,
    dir: TempDir,
}

impl Running {
    /// Start cmdexec with the configuration `config` (written to a file, or a
    /// path that doesn't exist if `None`), locked. `DIR` in it is replaced by
    /// the temporary directory.
    fn spawn_with(config: Option<&str>, tar: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        if let Some(config) = config {
            let config = config.replace(DIR, &dir.path().display().to_string());
            fs::write(&config_path, config).unwrap();
        }
        let (rq_in, rp_out) = pipe_files();
        let (rp_in, rq_out) = pipe_files();
        let (tar, config_path) = (tar.to_string(), config_path.display().to_string());
        let handle = thread::spawn(move || {
            CmdExec::new(Comm::new(rp_in, rp_out), tar, FS.into(), config_path)?.main_loop()
        });
        Running {
            rq: Some(Comm::new(rq_in, rq_out)),
            handle: Some(handle),
            dir,
        }
    }

    /// Start cmdexec with the test configuration, locked.
    fn spawn() -> Self {
        Self::spawn_with(Some(&config()), TAR)
    }

    /// Start cmdexec with the test configuration and unlock it with `value`.
    fn unlocked(value: u64) -> Self {
        let mut running = Self::spawn();
        running.unlock(value);
        running
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn rq(&mut self) -> &mut ComRqCmdExec {
        self.rq.as_mut().unwrap()
    }

    fn unlock(&mut self, value: u64) {
        self.rq().write_all(&value.to_le_bytes()).unwrap();
    }

    fn exec(&mut self) -> io::Result<()> {
        let mut rq = self.rq.take().unwrap();
        let (rq, res) = timeout(move || {
            let res = rq.exec(RequestExec {}).map(|_| ());
            (rq, res)
        });
        self.rq = Some(rq);
        res
    }

    fn post_copy(&mut self, outfiletype: i32) -> io::Result<()> {
        let mut rq = self.rq.take().unwrap();
        let (rq, res) = timeout(move || {
            let res = rq
                .postcopyexec(RequestPostCopyExec { outfiletype })
                .map(|_| ());
            (rq, res)
        });
        self.rq = Some(rq);
        res
    }

    /// Arguments recorded by a command, `None` if it wasn't executed.
    fn recorded(&self, name: &str) -> Option<Vec<String>> {
        let out = fs::read_to_string(self.path(name)).ok()?;
        Some(out.lines().map(String::from).collect())
    }

    /// End cmdexec and return the result of its main loop.
    fn end(mut self) -> Result<()> {
        let mut rq = self.rq.take().unwrap();
        timeout(move || rq.end()).unwrap();
        self.join()
    }

    fn join(&mut self) -> Result<()> {
        let handle = self.handle.take().unwrap();
        timeout(move || handle.join().unwrap())
    }
}

// Unlock

#[test]
fn not_needed() {
    let mut running = Running::unlocked(0);
    assert_err(running.exec(), "waiting end");
    assert_err(running.post_copy(OutFileType::Tar.into()), "waiting end");
    assert_eq!(running.recorded("cmd.out"), None);
    assert_eq!(running.recorded("post_copy.out"), None);
    running.end().unwrap();
}

#[test]
fn end_before_unlock() {
    // usbsas unlocks with 0 then ends
    let mut running = Running::spawn();
    running.unlock(0);
    running.end().unwrap();
}

#[test]
fn bad_unlock_value() {
    for value in [3, u64::MAX] {
        let mut running = Running::unlocked(value);
        assert!(running.exec().is_err());
        assert_eq!(running.recorded("cmd.out"), None);
        running.end().unwrap();
    }
}

#[test]
fn parent_gone() {
    // before and after the unlock
    let mut running = Running::spawn();
    running.rq = None;
    assert!(running.join().is_err());
    let mut running = Running::unlocked(1);
    running.rq = None;
    assert!(running.join().is_err());
}

// Configuration

#[test]
fn config_error() {
    for config in [None, Some("[command]\nfoo = 1\n")] {
        let mut running = Running::spawn_with(config, TAR);
        running.unlock(1);
        assert_err(running.exec(), "config");
        assert!(running.post_copy(OutFileType::Tar.into()).is_err());
        running.end().unwrap();
    }
}

#[test]
fn config_error_not_needed() {
    // not needed this session: the configuration doesn't matter
    let mut running = Running::spawn_with(None, TAR);
    running.unlock(0);
    assert!(running.exec().is_err());
    running.end().unwrap();
}

#[test]
fn no_commands() {
    let mut running = Running::spawn_with(Some(""), TAR);
    running.unlock(1);
    assert_err(running.exec(), "No command");
    assert_err(running.post_copy(OutFileType::Tar.into()), "No command");
    running.end().unwrap();
}

// Commands

#[test]
fn exec() {
    let mut running = Running::unlocked(1);
    running.exec().unwrap();
    // only the arguments that are exactly %SOURCE_FILE% are replaced
    assert_eq!(running.recorded("cmd.out"), Some(args(TAR)));
    assert_eq!(running.recorded("post_copy.out"), None);
    running.end().unwrap();
}

#[test]
fn exec_clean_tar() {
    let mut running = Running::unlocked(2);
    running.exec().unwrap();
    assert_eq!(running.recorded("cmd.out"), Some(args(CLEAN_TAR)));
    running.end().unwrap();
}

#[test]
fn post_copy() {
    for (unlock, outfiletype, source) in [
        (1, OutFileType::Tar, TAR),
        (2, OutFileType::Tar, CLEAN_TAR),
        (1, OutFileType::Fs, FS),
        (2, OutFileType::Fs, FS),
    ] {
        let mut running = Running::unlocked(unlock);
        running.post_copy(outfiletype.into()).unwrap();
        assert_eq!(running.recorded("post_copy.out"), Some(args(source)));
        assert_eq!(running.recorded("cmd.out"), None);
        running.end().unwrap();
    }
}

#[test]
fn exec_then_post_copy() {
    let mut running = Running::unlocked(1);
    running.exec().unwrap();
    running.post_copy(OutFileType::Tar.into()).unwrap();
    assert_eq!(running.recorded("cmd.out"), Some(args(TAR)));
    assert_eq!(running.recorded("post_copy.out"), Some(args(TAR)));
    running.end().unwrap();
}

#[test]
fn commands_executed_once() {
    let mut running = Running::unlocked(1);
    running.exec().unwrap();
    running.post_copy(OutFileType::Tar.into()).unwrap();
    fs::remove_file(running.path("cmd.out")).unwrap();
    fs::remove_file(running.path("post_copy.out")).unwrap();
    assert_err(running.exec(), "No command");
    assert_err(running.post_copy(OutFileType::Tar.into()), "No command");
    assert_eq!(running.recorded("cmd.out"), None);
    assert_eq!(running.recorded("post_copy.out"), None);
    running.end().unwrap();
}

#[test]
fn bad_outfiletype_keeps_post_copy() {
    let mut running = Running::unlocked(1);
    assert_err(running.post_copy(42), "Bad Request");
    assert_eq!(running.recorded("post_copy.out"), None);
    running.post_copy(OutFileType::Tar.into()).unwrap();
    assert_eq!(running.recorded("post_copy.out"), Some(args(TAR)));
    running.end().unwrap();
}

/// Configuration with `bin` and `args` as the destination command.
fn command_config(bin: &str, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|arg| format!("{arg:?}")).collect();
    format!(
        "[command]\ndescription = \"cmd\"\nlongdescr = \"cmd\"\ncommand_bin = {bin:?}\ncommand_args = [{}]\n",
        args.join(", ")
    )
}

#[test]
fn command_fails() {
    for (bin, args, msg) in [
        ("/bin/sh", &["-c", "exit 3"][..], "exit status: 3"),
        ("/bin/sh", &["-c", "kill -9 $$"], "signal: 9"),
        ("/nonexistent/bin", &[], "Failed to start"),
    ] {
        let mut running = Running::spawn_with(Some(&command_config(bin, args)), TAR);
        running.unlock(1);
        assert_err(running.exec(), msg);
        // still running
        assert_err(running.exec(), "No command");
        running.end().unwrap();
    }
}

#[test]
fn command_output() {
    // large or binary outputs don't block the command or cmdexec
    let script = "head -c 1000000 /dev/zero; printf '\\377' >&2; head -c 1000000 /dev/zero >&2";
    for exit in ["0", "1"] {
        let script = format!("{script}; exit {exit}");
        let mut running =
            Running::spawn_with(Some(&command_config("/bin/sh", &["-c", &script])), TAR);
        running.unlock(1);
        assert_eq!(running.exec().is_ok(), exit == "0");
        running.end().unwrap();
    }
}

#[test]
fn command_stdin() {
    // the command doesn't read the stdin of cmdexec
    let script = format!("readlink /proc/self/fd/0 > {DIR}/stdin");
    let mut running = Running::spawn_with(Some(&command_config("/bin/sh", &["-c", &script])), TAR);
    running.unlock(1);
    running.exec().unwrap();
    let stdin = fs::read_to_string(running.path("stdin")).unwrap();
    assert_eq!(stdin.trim(), "/dev/null");
    running.end().unwrap();
}

#[test]
fn clean_tar_path() {
    for (tar, clean) in [
        ("/out/usbsas_1.tar", "/out/usbsas_1_clean.tar"),
        ("/out/usbsas_1", "/out/usbsas_1_clean.tar"),
    ] {
        let mut running = Running::spawn_with(Some(&config()), tar);
        running.unlock(2);
        running.exec().unwrap();
        assert_eq!(running.recorded("cmd.out"), Some(args(clean)));
        running.end().unwrap();
    }
}
