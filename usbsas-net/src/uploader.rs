//! Uploader process: uploads the session tar (or clean tar) to a destination
//! network.
//!
//! States: `Init` (sandbox, wait for unlock value) -> `Running` (`Upload`) ->
//! `WaitEnd` -> `End`.

use crate::{Error, FileReaderProgress, HttpClient, Result};
use byteorder::{LittleEndian, ReadBytesExt};
use log::{error, trace};
use reqwest::{Url, blocking::Body};
use std::fs::File;
use usbsas_comm::{ComRpUploader, ProtoRespCommon, ProtoRespUploader};
use usbsas_config::{conf_parse, conf_read};
use usbsas_proto as proto;
use usbsas_proto::{common::Status, uploader::request::Msg};

/// States of the process, see the module documentation.
enum State {
    Init(InitState),
    Running(RunningState),
    WaitEnd(WaitEndState),
    End,
}

impl State {
    fn run(self, comm: &mut ComRpUploader) -> Result<Self> {
        match self {
            State::Init(s) => s.run(comm),
            State::Running(s) => s.run(comm),
            State::WaitEnd(s) => s.run(comm),
            State::End => Err(Error::State),
        }
    }
}

struct InitState {
    tarpath: String,
    config_path: String,
}

struct RunningState {
    file: Option<File>,
}

struct WaitEndState {}

impl InitState {
    fn run(mut self, comm: &mut ComRpUploader) -> Result<State> {
        let cleantarpath = format!("{}_clean.tar", self.tarpath.trim_end_matches(".tar"));
        let config_str = conf_read(&self.config_path)?;
        let config = conf_parse(&config_str)?;
        let mut connect_ports = Vec::new();
        #[cfg(feature = "authkrb")]
        connect_ports.push(crate::KRB_AS_PORT);
        if let Some(networks) = &config.networks {
            for network in networks {
                connect_ports.push(
                    Url::parse(&network.url)?
                        .port_or_known_default()
                        .ok_or(url::ParseError::InvalidPort)?,
                );
            }
        }
        usbsas_sandbox::net::sandbox(
            Some(
                &[
                    crate::NET_PATHS_RO,
                    #[cfg(feature = "authkrb")]
                    crate::KRB5_PATHS_RO,
                    &[&self.tarpath, &cleantarpath],
                ]
                .concat(),
            ),
            None,
            None,
            if !connect_ports.is_empty() {
                Some(&connect_ports)
            } else {
                None
            },
        )?;

        match comm.read_u64::<LittleEndian>()? {
            // Nothing to do, exit
            0 => return Ok(State::WaitEnd(WaitEndState {})),
            // Use provided tar path
            1 => (),
            // Files of this transfer were analyzed, use clean tar path
            2 => self.tarpath = cleantarpath,
            _ => {
                error!("bad unlock value");
                return Ok(State::WaitEnd(WaitEndState {}));
            }
        }

        for network in config.networks.iter().flatten() {
            crate::check_url(&network.url)?;
        }

        let file = File::open(self.tarpath)?;

        Ok(State::Running(RunningState { file: Some(file) }))
    }
}

impl RunningState {
    fn run(mut self, comm: &mut ComRpUploader) -> Result<State> {
        match comm.recv_req()? {
            Msg::Upload(req) => {
                if let Err(err) = self.upload(comm, req) {
                    error!("upload error: {err}");
                    comm.error(err)?;
                };
                Ok(State::WaitEnd(WaitEndState {}))
            }
            Msg::End(_) => {
                comm.end()?;
                Ok(State::End)
            }
        }
    }

    /// POST the tar to `<network url>/<user id>`.
    fn upload(
        &mut self,
        comm: &mut ComRpUploader,
        req: proto::uploader::RequestUpload,
    ) -> Result<()> {
        trace!("upload");
        comm.upload(proto::uploader::ResponseUpload {})?;
        let network = req.network.ok_or(Error::BadRequest)?;
        crate::check_url(&network.url)?;
        crate::check_url_segment(&req.id)?;
        let url = format!("{}/{}", network.url.trim_end_matches('/'), req.id);
        let mut http_client = HttpClient::new(
            #[cfg(feature = "authkrb")]
            network.krb_service_name,
        )?;
        let file = self
            .file
            .take()
            .ok_or_else(|| Error::Error("no file to upload".to_string()))?;
        let filesize = file.metadata()?.len();
        comm.status(0, filesize, false, Status::UploadDst)?;

        let comm_progress =
            ComRpUploader::new(comm.input().try_clone()?, comm.output().try_clone()?);

        let filereaderprogress = FileReaderProgress {
            comm: comm_progress,
            file,
            filesize,
            offset: 0,
            status: Status::UploadDst,
        };

        let body = Body::sized(filereaderprogress, filesize);

        let resp = http_client.post(&url, body, filesize)?;
        if !resp.status().is_success() {
            return Err(Error::Upload(format!(
                "Unknown status code {:?}",
                resp.status()
            )));
        }

        comm.done(Status::UploadDst)?;
        Ok(())
    }
}

impl WaitEndState {
    fn run(self, comm: &mut ComRpUploader) -> Result<State> {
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

/// Uploader process.
pub struct Uploader {
    comm: ComRpUploader,
    state: State,
}

impl Uploader {
    /// New uploader of the tar at `tarpath` (or the clean tar next to it).
    pub fn new(comm: ComRpUploader, tarpath: String, config_path: String) -> Result<Self> {
        let state = State::Init(InitState {
            tarpath,
            config_path,
        });
        Ok(Uploader { comm, state })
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
            };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
