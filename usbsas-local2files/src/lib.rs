//! usbsas process reading files from a local directory used as a source
//! (`src_local_dirs` in the configuration).
//!
//! States: `Init` (read configuration, sandbox, wait for `OpenLocalDir`) ->
//! `Running` (`GetAttr`, `ReadDir`, `ReadFile`) -> `End`.

use log::{error, trace};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
};
use thiserror::Error;
use usbsas_comm::{ComRpFiles, ProtoRespCommon, ProtoRespFiles, ToFd};
use usbsas_config::{conf_parse, conf_read};
use usbsas_proto::{
    self as proto,
    common::{FileInfo, FileType},
    files::{ReadDirCache, RequestReadDir, request::Msg},
};
use usbsas_utils::{PAGE_MAX_SIZE, READ_FILE_MAX_SIZE};

/// Errors of this process.
#[derive(Error, Debug)]
pub enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("{0}")]
    Error(String),
    #[error("sandbox: {0}")]
    Sandbox(#[from] usbsas_sandbox::Error),
    #[error("Bad Request")]
    BadRequest,
    #[error("State error")]
    State,
}
/// Result type of this process.
pub type Result<T> = std::result::Result<T, Error>;

/// States of the process, see the module documentation.
enum State {
    Init(InitState),
    Running(RunningState),
    WaitEnd(WaitEndState),
    End,
}

impl State {
    fn run(self, comm: &mut ComRpFiles) -> Result<Self> {
        match self {
            State::Init(s) => s.run(comm),
            State::Running(s) => s.run(comm),
            State::WaitEnd(s) => s.run(comm),
            State::End => Err(Error::State),
        }
    }
}

struct InitState {
    config_path: String,
}

impl InitState {
    fn run(self, comm: &mut ComRpFiles) -> Result<State> {
        let conf_data = conf_read(&self.config_path)?;

        usbsas_sandbox::local2files::seccomp(comm.input_fd(), comm.output_fd())?;

        let config = conf_parse(&conf_data)?;
        let src_local_dirs = if let Some(conf) = config.src_local_dirs {
            conf
        } else {
            usbsas_sandbox::landlock(None, None, None, None, None)?;
            log::debug!("No configuration for local dirs, parking");
            return Ok(State::WaitEnd(WaitEndState {}));
        };

        let local_dirs: Vec<&str> = src_local_dirs.iter().map(|dir| dir.path.as_str()).collect();
        usbsas_sandbox::landlock(Some(&local_dirs), None, None, None, None)?;

        match comm.recv_req()? {
            Msg::OpenLocalDir(req) => {
                if local_dirs.contains(&req.path.as_str()) {
                    comm.openlocaldir(proto::files::ResponseOpenLocalDir {})?;
                    Ok(State::Running(RunningState {
                        basename: req.path,
                        opened_file: None,
                        readdir_cache: ReadDirCache::default(),
                    }))
                } else {
                    Err(Error::BadRequest)
                }
            }
            Msg::End(_) => {
                comm.end()?;
                Ok(State::End)
            }
            _ => Err(Error::BadRequest),
        }
    }
}

struct RunningState {
    /// Opened directory, request paths are relative to it
    basename: String,
    /// Last read file, kept open for the next `ReadFile` on the same path
    opened_file: Option<(String, File)>,
    /// Listing of the directory being read, sent in pages
    readdir_cache: ReadDirCache,
}

impl RunningState {
    fn run(mut self, comm: &mut ComRpFiles) -> Result<State> {
        loop {
            let res = match comm.recv_req()? {
                Msg::GetAttr(req) => self.getattr(comm, req.path),
                Msg::ReadDir(req) => self.readdir(comm, req),
                Msg::ReadFile(req) => self.readfile(comm, req.path, req.offset, req.size),
                Msg::End(_) => break,
                _ => Err(Error::BadRequest),
            };
            if let Err(err) = res {
                comm.error(err)?;
            };
        }
        comm.end()?;
        Ok(State::End)
    }

    fn getattr(&self, comm: &mut ComRpFiles, path: String) -> Result<()> {
        let metadata = fs::metadata(format!("{}/{}", self.basename.trim_end_matches('/'), path))?;
        if let Ok(time) = metadata.modified()
            && (metadata.is_file() || metadata.is_dir())
        {
            let ts = time
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or(std::time::Duration::new(0, 0));
            comm.getattr(proto::files::ResponseGetAttr {
                ftype: FileType::from(metadata.file_type()).into(),
                size: metadata.len(),
                timestamp: ts.as_secs() as i64,
            })?;
            return Ok(());
        }
        Err(Error::Error("getattr".to_string()))
    }

    fn readdir(&mut self, comm: &mut ComRpFiles, req: RequestReadDir) -> Result<()> {
        let basename = &self.basename;
        let page = self
            .readdir_cache
            .page(&req, PAGE_MAX_SIZE as usize, |path| {
                Self::read_dir(basename, path)
            })?;
        comm.readdir(page)?;
        Ok(())
    }

    /// Entries of `path` (relative to `basename`), sorted by path.
    fn read_dir(basename: &str, path: &str) -> Result<Vec<FileInfo>> {
        let mut filesinfo = vec![];
        for entry in fs::read_dir(format!("{}/{}", basename.trim_end_matches('/'), path))? {
            if let Ok(entry) = entry
                && let Ok(metadata) = entry.metadata()
                && let Ok(time) = metadata.modified()
                && (metadata.is_file() || metadata.is_dir())
            {
                let ts = time
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or(std::time::Duration::new(0, 0));
                filesinfo.push(FileInfo {
                    path: format!(
                        "{}/{}",
                        path.trim_end_matches('/'),
                        entry.file_name().into_string().unwrap()
                    ),
                    ftype: FileType::from(metadata.file_type()).into(),
                    size: metadata.len(),
                    timestamp: ts.as_secs() as i64,
                });
            }
        }
        filesinfo.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(filesinfo)
    }

    fn readfile(
        &mut self,
        comm: &mut ComRpFiles,
        path: String,
        offset: u64,
        size: u64,
    ) -> Result<()> {
        // Checked before allocating the buffer, the response must also fit
        // in a protobuf message
        if size > READ_FILE_MAX_SIZE {
            return Err(Error::Error("max read size exceeded".to_string()));
        }
        let mut file = if let Some((opened_path, file)) = self.opened_file.take()
            && path == opened_path
        {
            file
        } else {
            File::open(format!("{}/{}", self.basename.trim_end_matches('/'), path))?
        };

        file.seek(SeekFrom::Start(offset))?;
        let mut data: Vec<u8> = vec![0; size as usize];
        file.read_exact(&mut data)?;
        comm.readfile(proto::files::ResponseReadFile { data })?;
        self.opened_file = Some((path, file));
        Ok(())
    }
}

struct WaitEndState {}

impl WaitEndState {
    fn run(self, comm: &mut ComRpFiles) -> Result<State> {
        trace!("wait end state");
        loop {
            match comm.recv_req()? {
                Msg::End(_) => {
                    comm.end()?;
                    break;
                }
                _ => {
                    error!("bad request");
                    comm.error("bad request")?;
                }
            }
        }
        Ok(State::End)
    }
}

/// Local directory reader process.
pub struct Local2Files {
    comm: ComRpFiles,
    state: State,
}

impl Local2Files {
    /// New reader, `config_path` is the configuration file listing the
    /// allowed directories.
    pub fn new(comm: ComRpFiles, config_path: String) -> Result<Self> {
        let state = State::Init(InitState { config_path });
        Ok(Local2Files { comm, state })
    }

    /// Run the process until it receives `End`. On error, the error is sent to
    /// the parent and the process waits for `End`.
    pub fn main_loop(self) -> Result<()> {
        let (mut comm, mut state) = (self.comm, self.state);
        loop {
            state = match state.run(&mut comm) {
                Ok(State::End) => break,
                Ok(state) => state,
                Err(err) => {
                    error!("state run error: {err}, waiting end");
                    comm.error(err)?;
                    State::WaitEnd(WaitEndState {})
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use usbsas_comm::{Comm, SendRecv};

    /// Running state on a temp dir holding `file` (1 KiB), and a comm whose
    /// output is a temp file.
    fn running() -> (tempfile::TempDir, RunningState, ComRpFiles) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("file"), vec![0x42; 1024]).unwrap();
        let state = RunningState {
            basename: dir.path().to_string_lossy().into(),
            opened_file: None,
            readdir_cache: ReadDirCache::default(),
        };
        let comm = Comm::new(tempfile::tempfile().unwrap(), tempfile::tempfile().unwrap());
        (dir, state, comm)
    }

    /// Responses written by the state.
    fn responses(comm: &ComRpFiles) -> Vec<proto::files::Response> {
        let mut output = comm.output().try_clone().unwrap();
        output.seek(SeekFrom::Start(0)).unwrap();
        let mut rx: Comm<(), File, File> = Comm::new(output, tempfile::tempfile().unwrap());
        std::iter::from_fn(|| rx.recv().ok()).collect()
    }

    #[test]
    fn readfile_max_size() {
        let (_dir, mut state, mut comm) = running();
        let err = state
            .readfile(&mut comm, "file".into(), 0, READ_FILE_MAX_SIZE + 1)
            .unwrap_err();
        assert_eq!(err.to_string(), "max read size exceeded");
        assert!(responses(&comm).is_empty());
        // A read within the limit still works
        state.readfile(&mut comm, "file".into(), 0, 1024).unwrap();
        let resps = responses(&comm);
        let [
            proto::files::Response {
                msg: Some(proto::files::response::Msg::ReadFile(rep)),
            },
        ] = resps.as_slice()
        else {
            panic!("unexpected responses: {resps:?}");
        };
        assert_eq!(rep.data, vec![0x42; 1024]);
    }
}
