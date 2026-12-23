//! A local channel for what must be possible without the API password:
//! setting that password while the daemon runs. It is a Unix socket in
//! the state directory, which only the daemon's user (and root) can
//! enter, so whoever reaches it could as well write the database.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tracing::{info, warn};

use crate::auth;
use crate::db::Db;

/// The socket's name in the state directory.
pub const SOCKET_NAME: &str = "admin.sock";
/// A request is one line; a password hash has about a hundred characters.
const MAX_LINE: u64 = 1024;
/// A client that says nothing is not waited for longer than this.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the socket of the daemon with this state directory is.
pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SOCKET_NAME)
}

/// Opens the socket, replacing what an earlier run left behind.
pub fn listen(state_dir: &Path) -> std::io::Result<UnixListener> {
    let path = socket_path(state_dir);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves the socket until the task is dropped.
pub async fn run(listener: UnixListener, db: Arc<Db>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let db = db.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut line = String::new();
            let mut reader = tokio::io::BufReader::new(tokio::io::AsyncReadExt::take(reader, MAX_LINE));
            let read = tokio::time::timeout(CLIENT_TIMEOUT, reader.read_line(&mut line)).await;
            let answer = match read {
                Ok(Ok(_)) => answer(&db, line.trim_end()).await,
                _ => "error: no request\n".to_owned(),
            };
            let _ = writer.write_all(answer.as_bytes()).await;
        });
    }
}

async fn answer(db: &Arc<Db>, request: &str) -> String {
    match request.split_once(' ') {
        Some(("set-password-hash", hash)) if auth::is_password_hash(hash) => {
            let (db, hash) = (db.clone(), hash.to_owned());
            match tokio::task::spawn_blocking(move || db.set_password_hash(&hash)).await {
                Ok(Ok(())) => {
                    info!("the API password was set over the local administration socket; all sessions were logged out");
                    "ok\n".to_owned()
                }
                Ok(Err(error)) => {
                    warn!(%error, "could not store the password");
                    "error: could not store the password\n".to_owned()
                }
                Err(_) => "error: could not store the password\n".to_owned(),
            }
        }
        Some(("set-password-hash", _)) => "error: not a password hash this daemon accepts\n".to_owned(),
        _ => "error: unknown request\n".to_owned(),
    }
}

/// Asks the running daemon to take `hash` as the hash of its password.
/// `Ok(false)` if no daemon listens there, in which case the database
/// is free to be opened.
pub fn set_password_hash(state_dir: &Path, hash: &str) -> Result<bool, String> {
    let mut stream = match UnixStream::connect(socket_path(state_dir)) {
        Ok(stream) => stream,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => return Ok(false),
        Err(error) => return Err(format!("could not reach the running daemon: {error}")),
    };
    let io = |error: std::io::Error| format!("the running daemon did not answer: {error}");
    stream.set_read_timeout(Some(CLIENT_TIMEOUT)).map_err(io)?;
    stream.write_all(format!("set-password-hash {hash}\n").as_bytes()).map_err(io)?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).map_err(io)?;
    match answer.trim_end() {
        "ok" => Ok(true),
        other => Err(format!("the running daemon refused: {}", other.strip_prefix("error: ").unwrap_or(other))),
    }
}
