//! usbsas process reading files from a local directory used as a source
//! (`src_local_dirs` in the configuration).
//!
//! States: `Init` (read configuration, sandbox, wait for `OpenLocalDir`) ->
//! `Running` (`GetAttr`, `ReadDir`, `ReadFile`) -> `End`.
//!
//! Request paths are relative to the opened directory and can't leave it: `..`
//! components and symlinks are refused (symlinks aren't listed either), and only
//! regular files are read. Landlock restricts the process to the configured
//! directories on top of that.

#![forbid(unsafe_code)]

use log::{error, trace, warn};
use std::{
    fs::{self, File, Metadata},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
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

    /// Path on the local file system of `path`, relative to the opened
    /// directory `basename`, and its metadata. `..` components and symlinks
    /// are refused.
    ///
    /// Every component is checked with `lstat`, a symlink swapped in after the
    /// check is still followed (landlock confines it to the configured
    /// directories).
    fn local_path(basename: &str, path: &str) -> Result<(PathBuf, Metadata)> {
        let mut local = PathBuf::from(basename);
        let mut metadata = fs::metadata(&local)?;
        for component in path.split('/') {
            match component {
                "" | "." => continue,
                ".." => return Err(Error::Error(format!("invalid path '{path}'"))),
                name => {
                    local.push(name);
                    metadata = fs::symlink_metadata(&local)?;
                    if metadata.file_type().is_symlink() {
                        return Err(Error::Error(format!("'{path}': symlink not supported")));
                    }
                }
            }
        }
        Ok((local, metadata))
    }

    fn getattr(&self, comm: &mut ComRpFiles, path: String) -> Result<()> {
        let (_, metadata) = Self::local_path(&self.basename, &path)?;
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
                let (local, _) = Self::local_path(basename, path)?;
                Self::read_dir(local, path)
            })?;
        comm.readdir(page)?;
        Ok(())
    }

    /// Entries of the directory `local`, whose path in the opened directory is
    /// `path`, sorted by path. Only files and directories are listed (symlinks
    /// aren't followed), and names that aren't valid UTF-8 are skipped.
    fn read_dir(local: PathBuf, path: &str) -> Result<Vec<FileInfo>> {
        let mut filesinfo = vec![];
        for entry in fs::read_dir(local)? {
            let Ok(entry) = entry else { continue };
            let Ok(name) = entry.file_name().into_string() else {
                warn!("'{path}': skipped entry with a non UTF-8 name");
                continue;
            };
            if let Ok(metadata) = entry.metadata()
                && let Ok(time) = metadata.modified()
                && (metadata.is_file() || metadata.is_dir())
            {
                let ts = time
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or(std::time::Duration::new(0, 0));
                filesinfo.push(FileInfo {
                    path: format!("{}/{name}", path.trim_end_matches('/')),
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
            let (local, _) = Self::local_path(&self.basename, &path)?;
            let file = File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(local)?;
            if !file.metadata()?.is_file() {
                return Err(Error::Error(format!("'{path}': not a regular file")));
            }
            file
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
mod tests;
