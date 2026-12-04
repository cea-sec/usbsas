//! `usbsas`'s `tar2files` process. It is responsible for reading files in the
//! temp tar archive. It answers to usbsas's `readdir`, `getattr`, `readfile`,
//! etc. requests
//!
//! Only entries under `data/` and the `config.json` report are exposed.
//!
//! States: `Init` (wait for unlock value) -> `LoadMetadata` (read tar headers)
//! -> `MainLoop` -> `End`.

#![forbid(unsafe_code)]

use byteorder::{LittleEndian, ReadBytesExt};
use log::{debug, error, trace};
use std::{
    collections::HashMap,
    convert::TryFrom,
    fs::File,
    io::{SeekFrom, prelude::*},
    os::unix::io::AsRawFd,
};
use tar::Archive;
use thiserror::Error;
use usbsas_comm::{ComRpFiles, ProtoRespCommon, ProtoRespFiles, ToFd};
use usbsas_proto as proto;
use usbsas_proto::{
    common::{FileInfo, FileType},
    files::{ReadDirCache, RequestReadDir, request::Msg},
};
use usbsas_utils::{PAGE_MAX_SIZE, READ_FILE_MAX_SIZE, TAR_DATA_DIR};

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

/// Attributes of a file of the archive.
#[derive(Debug)]
struct Attrs {
    ftype: FileType,
    size: u64,
    timestamp: i64,
    /// Offset of the file data in the archive
    offset: u64,
}

struct InitState {
    tarpath: String,
}

struct LoadMetadataState {
    tar: File,
}

struct MainLoopState {
    /// Files of the archive, by path (without `data/` and leading '/')
    metadata: HashMap<String, Attrs>,
    archive: File,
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
        Ok(match load_metadata(self.tar) {
            Ok((metadata, archive)) => State::MainLoop(MainLoopState {
                metadata,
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

/// Read the tar headers once: files under `data/` (by their path in it) and the
/// `config.json` report.
fn load_metadata(tar: File) -> Result<(HashMap<String, Attrs>, File)> {
    let mut metadata = HashMap::new();
    let mut archive = Archive::new(tar);
    let data_dir = TAR_DATA_DIR.trim_end_matches('/').to_owned() + "/";

    for entry in archive.entries()? {
        let entry = entry?;
        let path_name = entry.path()?.to_string_lossy().to_string();
        let ftype = match entry.header().entry_type() {
            tar::EntryType::Directory => FileType::Directory,
            tar::EntryType::Regular => FileType::Regular,
            _ => {
                debug!("ignoring '{path_name}': not a file nor a directory");
                continue;
            }
        };
        let name = if let Some(name) = path_name.strip_prefix(&data_dir) {
            name.trim_end_matches('/')
        } else if path_name == "config.json" {
            &path_name
        } else {
            debug!("ignoring '{path_name}': not in '{data_dir}'");
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if !is_valid_path(name) {
            debug!("ignoring '{path_name}': bad path");
            continue;
        }
        let header = entry.header();
        metadata.insert(
            name.to_owned(),
            Attrs {
                ftype,
                size: header.size()?,
                // Above i64::MAX (binary encoding): clamped
                timestamp: i64::try_from(header.mtime()?).unwrap_or(i64::MAX),
                offset: entry.raw_file_position(),
            },
        );
    }
    Ok((metadata, archive.into_inner()))
}

/// Path of an entry (relative to TAR_DATA_DIR, without trailing '/'): only
/// names, no empty, `.` or `..` component.
fn is_valid_path(path: &str) -> bool {
    path.split('/')
        .all(|name| !name.is_empty() && name != "." && name != "..")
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

    fn get_entry(&self, path: &str) -> Result<&Attrs> {
        let path = path.trim_start_matches('/').trim_end_matches('/');
        self.metadata
            .get(path)
            .ok_or_else(|| Error::Error(format!("didn't find {path} in metadata")))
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
        let entry = self.get_entry(path)?;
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

        let entry = self.get_entry(path)?;
        if entry.ftype != FileType::Regular {
            return Err(Error::Error(format!("{path} isn't a regular file")));
        }
        if file_offset
            .checked_add(size as u64)
            .is_none_or(|end| end > entry.size)
        {
            return Err(Error::Error(format!(
                "read of {path} out of the file ({size}B at {file_offset}, size {}B)",
                entry.size
            )));
        }
        let entry_offset = entry.offset;
        let mut data = vec![0u8; size];

        self.archive
            .seek(SeekFrom::Start(entry_offset + file_offset))?;
        self.archive.read_exact(&mut data)?;
        Ok(comm.readfile(proto::files::ResponseReadFile { data })?)
    }

    fn readdir(&mut self, comm: &mut ComRpFiles, req: RequestReadDir) -> Result<()> {
        debug!("req read_dir {} (index {})", req.path, req.index);
        let metadata = &self.metadata;
        let page = self
            .readdir_cache
            .page(&req, PAGE_MAX_SIZE as usize, |path| {
                Ok::<_, Error>(Self::read_dir(metadata, path))
            })?;
        Ok(comm.readdir(page)?)
    }

    /// Entries of the directory `path`, sorted by path (the metadata map
    /// isn't ordered and the pages of a listing must be consistent).
    fn read_dir(metadata: &HashMap<String, Attrs>, path: &str) -> Vec<FileInfo> {
        let path = path.trim_matches('/');
        let mut filesinfo = metadata
            .iter()
            .filter(|(entry, _)| parent_dir(entry) == path)
            .map(|(entry, attrs)| FileInfo {
                path: entry.clone(),
                ftype: attrs.ftype.into(),
                size: attrs.size,
                timestamp: attrs.timestamp,
            })
            .collect::<Vec<FileInfo>>();
        filesinfo.sort_by(|a, b| a.path.cmp(&b.path));
        filesinfo
    }
}

/// Parent directory of an archive path (without leading or trailing '/'),
/// `""` for the root.
fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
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
mod tests {
    use super::{is_valid_path, parent_dir};

    #[test]
    fn test_parent_dir() {
        assert_eq!(parent_dir("a"), "");
        assert_eq!(parent_dir("a/b"), "a");
        assert_eq!(parent_dir("ab"), "");
        assert_eq!(parent_dir("a/b/c"), "a/b");
    }

    #[test]
    fn valid_paths() {
        for path in ["a", "a/b", "a.txt", "..a", "a..", "...", ".a/b."] {
            assert!(is_valid_path(path), "{path}");
        }
        for path in [
            "", "/", "/a", "a/", "a//b", ".", "..", "./a", "a/.", "a/./b", "../a", "a/..", "a/../b",
        ] {
            assert!(!is_valid_path(path), "{path}");
        }
    }
}

#[cfg(test)]
mod tests_process;
