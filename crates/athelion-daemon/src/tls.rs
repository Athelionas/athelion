//! Serving the API over HTTPS with a certificate from the configuration.
//!
//! TLS 1.2 and 1.3 with the default cipher suites of rustls, using the
//! `ring` provider. The certificate is read again on request (the daemon
//! does so on `SIGHUP`), so a renewed certificate needs no restart.

use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tracing::{debug, warn};

/// A client that does not finish the handshake in this time is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Handshakes under way at once; further connections wait in the backlog.
const MAX_HANDSHAKES: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not read {0}: {1}")]
    Read(PathBuf, String),
    #[error("{0} contains no certificate")]
    NoCertificate(PathBuf),
    #[error("the certificate and the key cannot be used: {0}")]
    Rejected(#[from] rustls::Error),
}

/// Where the certificate and key are, and the configuration made of them.
pub struct Identity {
    certificate: PathBuf,
    key: PathBuf,
    current: RwLock<Arc<ServerConfig>>,
}

impl Identity {
    pub fn load(certificate: &Path, key: &Path) -> Result<Arc<Self>, Error> {
        let current = RwLock::new(read(certificate, key)?);
        Ok(Arc::new(Identity { certificate: certificate.to_owned(), key: key.to_owned(), current }))
    }

    /// Reads the files again. New connections use the result; if it cannot
    /// be used, the certificate in use stays.
    pub fn reload(&self) -> Result<(), Error> {
        let fresh = read(&self.certificate, &self.key)?;
        *self.current.write().expect("TLS configuration lock") = fresh;
        Ok(())
    }

    fn acceptor(&self) -> TlsAcceptor {
        TlsAcceptor::from(self.current.read().expect("TLS configuration lock").clone())
    }
}

fn read(certificate: &Path, key: &Path) -> Result<Arc<ServerConfig>, Error> {
    let unreadable = |path: &Path| {
        let path = path.to_owned();
        move |error: rustls::pki_types::pem::Error| Error::Read(path.clone(), error.to_string())
    };
    let chain = CertificateDer::pem_file_iter(certificate).map_err(unreadable(certificate))?.collect::<Result<Vec<_>, _>>().map_err(unreadable(certificate))?;
    if chain.is_empty() {
        return Err(Error::NoCertificate(certificate.to_owned()));
    }
    if let Ok(metadata) = std::fs::metadata(key)
        && metadata.permissions().mode() & 0o007 != 0
    {
        warn!(key = %key.display(), "the private key is readable by every user; restrict it to the daemon's user or group");
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(unreadable(key))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_no_client_auth().with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Accepts TCP connections and hands them on once the TLS handshake is
/// done, so that a slow or silent client holds up nobody else.
pub struct Listener {
    local: SocketAddr,
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
}

impl Listener {
    pub fn new(tcp: TcpListener, identity: Arc<Identity>) -> io::Result<Self> {
        let local = tcp.local_addr()?;
        let (done, ready) = mpsc::channel(64);
        let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
        tokio::spawn(async move {
            loop {
                let Ok(permit) = handshakes.clone().acquire_owned().await else { return };
                let (stream, addr) = match tcp.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        // Typically too many open files; give it a moment.
                        debug!(%error, "could not accept a connection");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if done.is_closed() {
                    return;
                }
                let (acceptor, sending) = (identity.acceptor(), done.clone());
                tokio::spawn(async move {
                    let _permit = permit;
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(stream)) => drop(sending.send((stream, addr)).await),
                        Ok(Err(error)) => debug!(%error, "TLS handshake failed"),
                        Err(_) => debug!("TLS handshake timed out"),
                    }
                });
            }
        });
        Ok(Listener { local, ready })
    }
}

impl axum::serve::Listener for Listener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(connection) => connection,
            // The accepting task never ends while this listener exists.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}
