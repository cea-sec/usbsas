//! `usbsas`'s `tar2files` process. It is responsible for reading files in the
//! temp tar archive. It answers to usbsas's `readdir`, `getattr`, `readfile`,
//! etc. requests
//!
//! Only entries under `data/` and the `config.json` report are exposed.
//!
//! States: `Init` (wait for unlock value) -> `LoadMetadata` (read tar headers)
//! -> `MainLoop` -> `End`.

#![forbid(unsafe_code)]

pub mod reader;

use byteorder::{LittleEndian, ReadBytesExt};
use log::{debug, error, trace};
use reader::TarReader;
use std::{fs::File, os::unix::io::AsRawFd};
use thiserror::Error;
use usbsas_comm::{ComRpFiles, ProtoRespCommon, ProtoRespFiles, ToFd};
use usbsas_proto as proto;
use usbsas_proto::{
    common::FileType,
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
    #[error("int error: {0}")]
    Tryfromint(#[from] std::num::TryFromIntError),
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
    LoadMetadata(LoadMetadataState),
    MainLoop(MainLoopState),
    WaitEnd(WaitEndState),
    End,
}

impl State {
    fn run(self, comm: &mut ComRpFiles) -> Result<Self> {
        match self {
            State::Init(s) => s.run(comm),
            State::LoadMetadata(s) => s.run(comm),
            State::MainLoop(s) => s.run(comm),
            State::WaitEnd(s) => s.run(comm),
            State::End => Err(Error::State),
        }
    }
}

struct InitState {
    tarpath: String,
}

struct LoadMetadataState {
    tar: File,
}

struct MainLoopState {
    archive: TarReader<File>,
    /// Listing of the directory being read, sent in pages
    readdir_cache: ReadDirCache,
}

/// Waits for `End`.
/// Optional error if reading header failed.
struct WaitEndState {
    err: Option<String>,
}

impl InitState {
    fn run(self, comm: &mut ComRpFiles) -> Result<State> {
        trace!("waiting unlock");
        Ok(match comm.read_u64::<LittleEndian>()? {
            1 => {
                let tar = File::open(self.tarpath)?;
                usbsas_sandbox::tar2files::seccomp(
                    comm.input_fd(),
                    comm.output_fd(),
                    Some(tar.as_raw_fd()),
                )?;
                State::LoadMetadata(LoadMetadataState { tar })
            }
            _ => {
                usbsas_sandbox::tar2files::seccomp(comm.input_fd(), comm.output_fd(), None)?;
                State::WaitEnd(WaitEndState { err: None })
            }
        })
    }
}

impl LoadMetadataState {
    /// Load the headers. On error, goto WaitEnd state.
    fn run(self, _comm: &mut ComRpFiles) -> Result<State> {
        Ok(match TarReader::new(self.tar) {
            Ok(archive) => State::MainLoop(MainLoopState {
                archive,
                readdir_cache: ReadDirCache::default(),
            }),
            Err(err) => {
                error!("couldn't read archive: {err}");
                State::WaitEnd(WaitEndState {
                    err: Some(format!("couldn't read archive: {err}")),
                })
            }
        })
    }
}

impl MainLoopState {
    fn run(mut self, comm: &mut ComRpFiles) -> Result<State> {
        trace!("main loop");
        loop {
            let res = match comm.recv_req()? {
                Msg::GetAttr(req) => self.getattr(comm, &req.path),
                Msg::ReadFile(req) => self.readfile(comm, &req.path, req.offset, req.size as usize),
                Msg::ReadDir(req) => self.readdir(comm, req),
                Msg::End(_) => {
                    comm.end()?;
                    return Ok(State::End);
                }
                _ => {
                    error!("unexpected req");
                    Err(Error::BadRequest)
                }
            };
            match res {
                Ok(_) => continue,
                Err(err) => {
                    error!("{err}");
                    comm.error(err)?;
                }
            }
        }
    }

    fn getattr(&mut self, comm: &mut ComRpFiles, path: &str) -> Result<()> {
        trace!("req_getattr: {path}");
        // root dir
        if path.trim_matches('/').is_empty() {
            return Ok(comm.getattr(proto::files::ResponseGetAttr {
                ftype: FileType::Directory.into(),
                size: 0,
                timestamp: 0,
            })?);
        }
        let entry = self.archive.get_attr(path)?;
        Ok(comm.getattr(proto::files::ResponseGetAttr {
            ftype: entry.ftype.into(),
            size: entry.size,
            timestamp: entry.timestamp,
        })?)
    }

    fn readfile(
        &mut self,
        comm: &mut ComRpFiles,
        path: &str,
        file_offset: u64,
        size: usize,
    ) -> Result<()> {
        debug!("req_readfile {path}");

        if size as u64 > READ_FILE_MAX_SIZE {
            return Err(Error::Error("max read size exceeded".to_string()));
        }

        let data = self.archive.read_file(path, file_offset, size)?;
        Ok(comm.readfile(proto::files::ResponseReadFile { data })?)
    }

    fn readdir(&mut self, comm: &mut ComRpFiles, req: RequestReadDir) -> Result<()> {
        debug!("req read_dir {} (index {})", req.path, req.index);
        let archive = &self.archive;
        let page = self
            .readdir_cache
            .page(&req, PAGE_MAX_SIZE as usize, |path| {
                Ok::<_, Error>(archive.read_dir(path))
            })?;
        Ok(comm.readdir(page)?)
    }
}

impl WaitEndState {
    fn run(self, comm: &mut ComRpFiles) -> Result<State> {
        trace!("wait end state");
        match comm.recv_req()? {
            Msg::End(_) => {
                comm.end()?;
            }
            _ => {
                error!("unexpected req");
                comm.error(self.err.as_deref().unwrap_or("bad request"))?;
            }
        }
        Ok(State::End)
    }
}

/// Tar archive reader process.
pub struct Tar2Files {
    comm: ComRpFiles,
    state: State,
}

impl Tar2Files {
    /// New reader of the archive at `tarpath`.
    pub fn new(comm: ComRpFiles, tarpath: String) -> Result<Self> {
        let state = State::Init(InitState { tarpath });
        Ok(Tar2Files { comm, state })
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
                    error!("state run error: {err}");
                    comm.error(err)?;
                    State::WaitEnd(WaitEndState { err: None })
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests_process;
