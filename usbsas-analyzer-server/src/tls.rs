//! HTTPS: TLS 1.3 with OpenSSL.
//!
//! The certificate and key files are checked at each handshake and reloaded
//! when they change, so short-lived certificates can be renewed without
//! restarting the server.

use openssl::ssl::{SniError, SslAcceptor, SslAcceptorBuilder, SslContext, SslFiletype, SslMethod};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

/// Modification time and size of the certificate and key files.
type Stamps = [Option<(SystemTime, u64)>; 2];

struct Files {
    cert: PathBuf,
    key: PathBuf,
}

impl Files {
    fn stamps(&self) -> Stamps {
        [&self.cert, &self.key].map(|path| {
            fs::metadata(path)
                .and_then(|m| Ok((m.modified()?, m.len())))
                .ok()
        })
    }

    /// TLS 1.3 only (Mozilla "modern" configuration), with the certificate
    /// chain and its key.
    fn builder(&self) -> io::Result<SslAcceptorBuilder> {
        let err = |path: &Path, err| io::Error::other(format!("{}: {err}", path.display()));
        let mut builder =
            SslAcceptor::mozilla_modern_v5(SslMethod::tls_server()).map_err(io::Error::other)?;
        builder
            .set_certificate_chain_file(&self.cert)
            .map_err(|e| err(&self.cert, e))?;
        builder
            .set_private_key_file(&self.key, SslFiletype::PEM)
            .map_err(|e| err(&self.key, e))?;
        builder.check_private_key().map_err(|e| {
            io::Error::other(format!(
                "{} doesn't match {}: {e}",
                self.key.display(),
                self.cert.display()
            ))
        })?;
        Ok(builder)
    }
}

/// Context used by the next handshakes, and the files it was loaded from.
struct Current {
    stamps: Stamps,
    context: SslContext,
}

/// Builds the acceptor to give to `bind_openssl`.
pub fn acceptor(cert: &Path, key: &Path) -> io::Result<SslAcceptorBuilder> {
    let files = Files {
        cert: cert.to_path_buf(),
        key: key.to_path_buf(),
    };
    let current = Mutex::new(Current {
        stamps: files.stamps(),
        context: files.builder()?.build().into_context(),
    });
    let mut builder = files.builder()?;
    // Called for every ClientHello, with or without SNI (OpenSSL >= 1.1.1).
    builder.set_servername_callback(move |ssl, _| {
        let mut current = current.lock().unwrap_or_else(|e| e.into_inner());
        let stamps = files.stamps();
        if stamps != current.stamps {
            // Remember the new stamps even on failure, to log the error once
            // per change instead of at every handshake.
            current.stamps = stamps;
            match files.builder() {
                Ok(builder) => {
                    current.context = builder.build().into_context();
                    log::info!("reloaded TLS certificate {}", files.cert.display());
                }
                Err(err) => {
                    log::warn!("couldn't reload TLS certificate, keeping the previous one: {err}")
                }
            }
        }
        ssl.set_ssl_context(&current.context)
            .map_err(|_| SniError::ALERT_FATAL)
    });
    Ok(builder)
}
