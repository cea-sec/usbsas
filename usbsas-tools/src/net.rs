//! Tool to test usbsas's upload / download / analyze features with a remote server.

use clap::{Arg, Command};
use std::io::{self, BufRead};
use thiserror::Error;
use usbsas_comm::{
    ComRqAnalyzer, ComRqDownloader, ComRqUploader, ProtoReqAnalyzer, ProtoReqCommon,
    ProtoReqDownloader, ProtoReqUploader,
};
use usbsas_config::{conf_parse, conf_read};
use usbsas_process::{ChildMngt, UsbsasChildSpawner};
use usbsas_proto as proto;

#[derive(Error, Debug)]
enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("int error: {0}")]
    Tryfromint(#[from] std::num::TryFromIntError),
    #[error("sandbox: {0}")]
    Sandbox(#[from] usbsas_sandbox::Error),
    #[error("process: {0}")]
    Process(#[from] usbsas_process::Error),
    #[error("configuration or argument error: {0}")]
    ArgConf(String),
    #[error("no report returned by the analyzer")]
    NoReport,
}
type Result<T> = std::result::Result<T, Error>;

/// Index of the network to upload to: the only one, or the one chosen on
/// `input`. Asks again on invalid answers, fails at the end of `input`.
fn choose_network(networks: &[usbsas_config::Network], input: &mut impl BufRead) -> Result<usize> {
    match networks.len() {
        0 => return Err(Error::ArgConf("No networks".into())),
        1 => return Ok(0),
        _ => (),
    }
    eprintln!("Multiple networks available, which one to upload to ?");
    for (index, net) in networks.iter().enumerate() {
        eprintln!("{}: {} ({})", index + 1, net.description, net.url);
    }
    loop {
        eprint!("[1-{}]: ", networks.len());
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            eprintln!();
            return Err(Error::ArgConf("No network chosen".into()));
        }
        match answer.trim().parse::<usize>() {
            Ok(n) if (1..=networks.len()).contains(&n) => return Ok(n - 1),
            Ok(_) => log::error!("Index out of range"),
            Err(err) => log::error!("Couldn't parse input: {err}"),
        }
    }
}

/// Upload `bundle_path` to a configured network (asks which one if there are
/// several).
fn upload(config_path: &str, bundle_path: &str, id: &str) -> Result<()> {
    let config = conf_parse(&conf_read(config_path)?)?;

    let networks = &config
        .networks
        .ok_or_else(|| Error::ArgConf("No networks".into()))?;

    let network = &networks[choose_network(networks, &mut io::stdin().lock())?];

    let mut uploader = UsbsasChildSpawner::new("usbsas-uploader")
        .arg(bundle_path)
        .args(&["-c", config_path])
        .wait_on_startup()
        .spawn::<ComRqUploader>()?;

    uploader.unlock_with(1)?;
    log::info!("Uploading bundle");
    uploader.comm.upload(proto::uploader::RequestUpload {
        id: id.to_string(),
        network: Some((&network.clone()).into()),
    })?;

    loop {
        let status = uploader.comm.recv_status()?;
        log::debug!("status: {}/{}", status.current, status.total);
        if status.done {
            break;
        }
    }

    if let Err(err) = uploader.comm.end() {
        log::error!("Couldn't end uploader: {err}");
    };

    log::info!("Bundle successfully uploaded");

    Ok(())
}

/// Send `bundle_path` to the configured analyzer and log the report.
fn analyze(config_path: &str, bundle_path: &str, id: &str) -> Result<()> {
    let mut analyzer = UsbsasChildSpawner::new("usbsas-analyzer")
        .arg(bundle_path)
        .args(&["-c", config_path])
        .spawn::<ComRqAnalyzer>()?;

    analyzer
        .comm
        .analyze(proto::analyzer::RequestAnalyze { id: id.to_string() })?;

    loop {
        let status = analyzer.comm.recv_status()?;
        log::debug!("status: {}/{}", status.current, status.total);
        if status.done {
            break;
        }
    }

    let report = analyzer
        .comm
        .report(proto::analyzer::RequestReport {})?
        .report
        .ok_or(Error::NoReport)?;

    log::info!("{report:?}");

    if let Err(err) = analyzer.comm.end() {
        log::error!("Couldn't end analyzer: {err}");
    };

    Ok(())
}

/// Download `<id>/<pin>` from the source network into `bundle_path`.
fn download(config_path: &str, bundle_path: &str, id: &str, pin: &str) -> Result<()> {
    let config = conf_parse(&conf_read(config_path)?)?;
    let network = config
        .source_network
        .ok_or_else(|| Error::ArgConf("No source network".into()))?;

    let mut downloader = UsbsasChildSpawner::new("usbsas-downloader")
        .arg(bundle_path)
        .args(&["-c", config_path])
        .spawn::<ComRqDownloader>()?;

    let _ = downloader
        .comm
        .archiveinfos(proto::downloader::RequestArchiveInfos {
            url: network.url,
            id: id.to_string(),
            pin: pin.to_string(),
        })?
        .size;

    log::info!("Downloading bundle");
    downloader
        .comm
        .download(proto::downloader::RequestDownload {})?;

    loop {
        let status = downloader.comm.recv_status()?;
        log::debug!("status: {}/{}", status.current, status.total);
        if status.done {
            break;
        }
    }

    if let Err(err) = downloader.comm.end() {
        log::error!("Couldn't end downloader: {err}");
    };

    log::info!("Bundle successfully downloaded");

    Ok(())
}

fn cli() -> Command {
    Command::new("usbsas-net")
        .about("Test uploading, downloading or analyzing a usbsas bundle")
        .version("1.0")
        .arg(
            clap::Arg::new("config")
                .short('c')
                .long("config")
                .help("Path of the configuration file")
                .num_args(1)
                .default_value(usbsas_utils::USBSAS_CONFIG)
                .required(false),
        )
        .arg(
            Arg::new("action")
                .value_name("ACTION")
                .index(1)
                .help("Action to perform")
                .value_parser(["upload", "analyze", "download"])
                .num_args(1)
                .required(true),
        )
        .arg(
            Arg::new("bundle")
                .value_name("FILE")
                .index(2)
                .help("Bundle to upload or test")
                .num_args(1)
                .required(true),
        )
        .arg(
            Arg::new("ID")
                .index(3)
                .help("ID of the user")
                .num_args(1)
                .required(true),
        )
        .arg(
            Arg::new("PIN")
                .index(4)
                .help("PIN of the archive to download (download only)")
                .num_args(1)
                .required_if_eq("action", "download"),
        )
}

fn main() -> Result<()> {
    env_logger::init_from_env(env_logger::Env::default().filter_or("RUST_LOG", "info"));
    let matches = cli().get_matches();
    let config_path = matches.get_one::<String>("config").unwrap();

    match (
        matches.get_one::<String>("action"),
        matches.get_one::<String>("bundle"),
        matches.get_one::<String>("ID"),
    ) {
        (Some(action), Some(path), Some(id)) => match action.as_str() {
            "upload" => upload(config_path, path, id)?,
            "analyze" => analyze(config_path, path, id)?,
            "download" => download(
                config_path,
                path,
                id,
                matches
                    .get_one::<String>("PIN")
                    .ok_or_else(|| Error::ArgConf("PIN required to download".into()))?,
            )?,
            _ => {
                return Err(Error::ArgConf(
                    "Bad action specified, either: upload, analyze or download".to_owned(),
                ));
            }
        },
        _ => return Err(Error::ArgConf("args parse failed".to_owned())),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn networks(count: usize) -> Vec<usbsas_config::Network> {
        (0..count)
            .map(|i| usbsas_config::Network {
                description: format!("net{i}"),
                longdescr: String::new(),
                url: format!("https://127.0.0.1:{}/up", 8000 + i),
                krb_service_name: None,
            })
            .collect()
    }

    fn choose(count: usize, answers: &str) -> Result<usize> {
        choose_network(&networks(count), &mut io::Cursor::new(answers))
    }

    #[test]
    fn cli_valid() {
        cli().debug_assert();
        for args in [
            &["usbsas-net", "upload", "b.tar", "user"][..],
            &["usbsas-net", "analyze", "b.tar", "user"],
            &[
                "usbsas-net",
                "-c",
                "c.toml",
                "download",
                "b.tar",
                "user",
                "1234",
            ],
        ] {
            let matches = cli().try_get_matches_from(args).unwrap();
            assert_eq!(
                matches.get_one::<String>("ID").map(String::as_str),
                Some("user")
            );
        }
    }

    #[test]
    fn cli_invalid() {
        for args in [
            &["usbsas-net", "uplaod", "b.tar", "user"][..],
            &["usbsas-net", "upload", "b.tar"],
            // PIN required to download
            &["usbsas-net", "download", "b.tar", "user"],
        ] {
            assert!(cli().try_get_matches_from(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn choose_network_answers() {
        assert!(matches!(choose(0, "1\n"), Err(Error::ArgConf(_))));
        // Not asked with a single network
        assert_eq!(choose(1, "").unwrap(), 0);
        assert_eq!(choose(3, "1\n").unwrap(), 0);
        assert_eq!(choose(3, " 3 \n").unwrap(), 2);
        assert_eq!(choose(3, "2").unwrap(), 1);
        // Asked again until a valid answer
        assert_eq!(choose(3, "0\n4\nx\n\n-1\n2\n").unwrap(), 1);
    }

    #[test]
    fn choose_network_end_of_input() {
        // Used to loop forever
        for answers in ["", "\n", "0\nx\n"] {
            assert!(
                matches!(choose(2, answers), Err(Error::ArgConf(_))),
                "{answers:?}"
            );
        }
    }
}
