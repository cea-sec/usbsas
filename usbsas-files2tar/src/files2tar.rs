use crate::{ArchiveWriter, tarwriter::TarWriter};
use crate::{Error, Result};
use log::{debug, error, trace};
use std::{fs, os::unix::io::AsRawFd};
use usbsas_comm::{ComRpWriteDst, ProtoRespCommon, ProtoRespWriteDst, ToFd};
use usbsas_proto as proto;
use usbsas_proto::{common::FileType, writedst::request::Msg};

/// States of the process, see the crate documentation.
enum State {
    Init(InitState),
    WaitNewFile(WaitNewFileState),
    WritingFile(WritingFileState),
    WaitEnd(WaitEndState),
    End,
}

impl State {
    fn run(self, comm: &mut ComRpWriteDst) -> Result<Self> {
        match self {
            State::Init(s) => s.run(comm),
            State::WaitNewFile(s) => s.run(comm),
            State::WritingFile(s) => s.run(comm),
            State::WaitEnd(s) => s.run(comm),
            State::End => Err(Error::State),
        }
    }
}

struct InitState {
    archive_path: String,
}

impl InitState {
    fn run(self, comm: &mut ComRpWriteDst) -> Result<State> {
        let archive_file = fs::OpenOptions::new()
            .read(false)
            .write(true)
            .open(self.archive_path)?;
        let outfd = archive_file.as_raw_fd();

        let mut archive: Box<dyn ArchiveWriter> = Box::new(TarWriter::new(archive_file));

        usbsas_sandbox::files2tar::seccomp(comm.input_fd(), comm.output_fd(), outfd)?;

        archive.init()?;
        Ok(State::WaitNewFile(WaitNewFileState { archive }))
    }
}

struct WaitNewFileState {
    archive: Box<dyn ArchiveWriter>,
}

impl WaitNewFileState {
    fn run(mut self, comm: &mut ComRpWriteDst) -> Result<State> {
        match comm.recv_req()? {
            Msg::NewFile(req) => {
                let fstype =
                    FileType::try_from(req.ftype).map_err(|err| Error::Error(format!("{err}")))?;
                match self
                    .archive
                    .newfile(&req.path, fstype, req.size, req.timestamp)
                {
                    Ok(_) => {
                        comm.newfile(proto::writedst::ResponseNewFile {})?;
                        // The header of a directory has a size of 0
                        let total_size = if fstype == FileType::Directory {
                            0
                        } else {
                            usize::try_from(req.size)
                                .map_err(|err| Error::Error(format!("{err}")))?
                        };
                        Ok(State::WritingFile(WritingFileState {
                            archive: self.archive,
                            total_size,
                            len_written: 0,
                        }))
                    }
                    Err(err) => {
                        error!("Couldn't add file \"{}\": {}", req.path, err);
                        comm.error(err)?;
                        Ok(State::WaitNewFile(self))
                    }
                }
            }
            Msg::Close(_) => {
                self.archive.finish()?;
                comm.close(proto::writedst::ResponseClose {})?;
                Ok(State::WaitEnd(WaitEndState {}))
            }
            Msg::End(_) => {
                comm.end()?;
                Ok(State::End)
            }
            _ => {
                error!("unexpected req");
                Err(Error::BadRequest)
            }
        }
    }
}

struct WritingFileState {
    archive: Box<dyn ArchiveWriter>,
    len_written: usize,
    /// Announced size of the file, writing more is an error
    total_size: usize,
}

impl WritingFileState {
    fn run(mut self, comm: &mut ComRpWriteDst) -> Result<State> {
        loop {
            match comm.recv_req()? {
                Msg::WriteFile(req) => {
                    self.len_written += req.data.len();
                    if self.len_written > self.total_size {
                        return Err(Error::Error(
                            "Data oversize while writing file in archive".to_string(),
                        ));
                    }
                    if let Err(err) = self.archive.writefile(&req.data) {
                        return Err(Error::Error(format!("{err}")));
                    } else {
                        comm.writefile(proto::writedst::ResponseWriteFile {})?;
                    }
                }
                Msg::EndFile(_) => {
                    // Check the whole file was written, otherwise the next file
                    // could sneak files into the archive
                    if self.len_written != self.total_size {
                        return Err(Error::Error(format!(
                            "Data undersize while writing file in archive ({}B of {}B)",
                            self.len_written, self.total_size
                        )));
                    }
                    if let Err(err) = self.archive.endfile(self.len_written) {
                        return Err(Error::Error(format!("{err}")));
                    };
                    comm.endfile(proto::writedst::ResponseEndFile {})?;
                    return Ok(State::WaitNewFile(WaitNewFileState {
                        archive: self.archive,
                    }));
                }
                Msg::AbortFile(req) => {
                    debug!("abort file \"{}\"", req.path);
                    self.archive.abortfile()?;
                    comm.abortfile(proto::writedst::ResponseAbortFile {})?;
                    return Ok(State::WaitNewFile(WaitNewFileState {
                        archive: self.archive,
                    }));
                }
                _ => {
                    error!("unexpected req");
                    return Err(Error::BadRequest);
                }
            }
        }
    }
}

struct WaitEndState {}

impl WaitEndState {
    fn run(self, comm: &mut ComRpWriteDst) -> Result<State> {
        trace!("wait end state");
        match comm.recv_req()? {
            Msg::End(_) => {
                comm.end()?;
            }
            _ => {
                error!("unexpected req");
                comm.error("bad request")?;
            }
        }
        Ok(State::End)
    }
}

/// Tar archive writer process.
pub struct Files2Tar {
    comm: ComRpWriteDst,
    state: State,
}

impl Files2Tar {
    /// New writer of the archive at `archive_path` (it must exist).
    pub fn new(comm: ComRpWriteDst, archive_path: String) -> Result<Self> {
        let state = State::Init(InitState { archive_path });
        Ok(Files2Tar { comm, state })
    }
    /// New writer that only waits for `End`.
    pub fn new_end(comm: ComRpWriteDst) -> Result<Self> {
        let state = State::WaitEnd(WaitEndState {});
        Ok(Files2Tar { comm, state })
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
                    State::WaitEnd(WaitEndState {})
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
