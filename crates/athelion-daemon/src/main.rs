use std::error::Error;
use std::io::IsTerminal;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use athelion_core::dht;
use athelion_core::session::{Session, Settings};
use athelion_core::tracker::Policy;
use athelion_daemon::api::{self, AppState};
use athelion_daemon::auth::{self, MIN_PASSWORD_LENGTH};
use athelion_daemon::config::Config;
use athelion_daemon::db::Db;
use athelion_daemon::manager::{Locations, Manager};
use athelion_daemon::tls;
use axum::serve::ListenerExt;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const DEFAULT_CONFIG: &str = "/etc/athelion/config.toml";
/// Resume data is written this often while torrents make progress.
const RESUME_SAVE_INTERVAL: u64 = 30;
/// Seconds between saves of the DHT nodes in use.
const DHT_SAVE_INTERVAL: u64 = 600;

type AnyError = Box<dyn Error + Send + Sync>;

/// Whether what is written to standard error goes to the journal: systemd
/// names that stream by device and inode in `JOURNAL_STREAM`, which a
/// program started from a shell inside a service also inherits, so the
/// name is compared with the stream at hand.
fn stderr_is_the_journal() -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(named) = std::env::var("JOURNAL_STREAM") else { return false };
    let Ok(stream) = std::fs::metadata("/proc/self/fd/2") else { return false };
    named == format!("{}:{}", stream.dev(), stream.ino())
}

/// Log lines as the journal wants them: each begins with its priority
/// (`<4>` for a warning), so that `journalctl -p warning` finds it.
struct JournalFormat<F>(F);

impl<S, N, F> tracing_subscriber::fmt::FormatEvent<S, N> for JournalFormat<F>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
    F: tracing_subscriber::fmt::FormatEvent<S, N>,
{
    fn format_event(
        &self,
        context: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let priority = match *event.metadata().level() {
            tracing::Level::ERROR => 3,
            tracing::Level::WARN => 4,
            tracing::Level::INFO => 6,
            _ => 7,
        };
        write!(writer, "<{priority}>")?;
        self.0.format_event(context, writer, event)
    }
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = PathBuf::from(DEFAULT_CONFIG);
    if let Some(at) = args.iter().position(|a| a == "--config") {
        if at + 1 >= args.len() {
            return usage();
        }
        config_path = PathBuf::from(args.remove(at + 1));
        args.remove(at);
    }
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["run"] => run(&config_path),
        ["set-password"] => set_password(&config_path),
        _ => return usage(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("usage: athelion-daemon [--config <file>] [run | set-password]");
    eprintln!("       the default configuration file is {DEFAULT_CONFIG}");
    ExitCode::from(2)
}

/// Loads the configuration and opens the database in the state directory.
fn open(config_path: &Path) -> Result<(Config, Db), AnyError> {
    let config = Config::load(config_path)?;
    if !config.state_dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&config.state_dir)?;
    }
    std::fs::set_permissions(&config.state_dir, std::fs::Permissions::from_mode(0o700))?;
    let db = Db::open(&config.state_dir.join("athelion.redb"))?;
    Ok((config, db))
}

/// Sets the API password. Reads it twice from the terminal, or once from
/// standard input when that is not a terminal.
fn set_password(config_path: &Path) -> Result<(), AnyError> {
    let config = Config::load(config_path)?;
    let password = if std::io::stdin().is_terminal() {
        let first = rpassword::prompt_password("New password: ")?;
        if first != rpassword::prompt_password("Repeat password: ")? {
            return Err("the passwords do not match".into());
        }
        first
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    };
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(format!("the password must have at least {MIN_PASSWORD_LENGTH} characters").into());
    }
    let hash = auth::hash_password(&password);
    // A running daemon holds the database and takes the hash itself.
    if !athelion_daemon::admin::set_password_hash(&config.state_dir, &hash)? {
        let (_, db) = open(config_path)?;
        db.set_password_hash(&hash)?;
    }
    println!("Password set. All existing sessions were logged out.");
    Ok(())
}

#[tokio::main]
async fn run(config_path: &Path) -> Result<(), AnyError> {
    // Unless `RUST_LOG` says otherwise: what this program has to say, and
    // of the libraries it uses only what went wrong. Some of them, the
    // WebRTC one among them, tell of every connection otherwise.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn,athelion_daemon=info,athelion_core=info"));
    // Under systemd the journal keeps the time, and takes the priority of
    // a line from its first characters; elsewhere the lines are for eyes.
    match stderr_is_the_journal() {
        true => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .event_format(JournalFormat(tracing_subscriber::fmt::format().without_time()))
            .finish()
            .with(athelion_daemon::log::Recorder)
            .init(),
        false => tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).finish().with(athelion_daemon::log::Recorder).init(),
    }

    let (mut config, db) = open(config_path)?;
    let db = Arc::new(db);
    // Network settings chosen through the API go before the file's.
    let file_network = config.network();
    if let Some(chosen) = db.network()? {
        config.set_network(chosen);
    }
    let restart = Arc::new(tokio::sync::Notify::new());
    db.purge_expired_sessions(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    if db.password_hash()?.is_none() {
        warn!("no API password is set; logins are refused until `athelion-daemon set-password` is run");
    }
    let identity = match (&config.api.tls_certificate, &config.api.tls_key) {
        (Some(certificate), Some(key)) => Some(tls::Identity::load(certificate, key)?),
        (None, None) => None,
        _ => return Err("`tls_certificate` and `tls_key` must be set together".into()),
    };
    if identity.is_none() && !config.api.listen.ip().is_loopback() {
        warn!(
            listen = %config.api.listen,
            "the API is reachable beyond this host over plain HTTP; put it behind a TLS-terminating reverse proxy"
        );
    }
    std::fs::create_dir_all(&config.download_dir)?;

    let (limit_down, limit_up) = db.rate_limits()?;
    let (peer_limit_down, peer_limit_up) = db.peer_rate_limits()?;
    let mut settings = Settings::default();
    settings.limit_down = limit_down;
    settings.limit_up = limit_up;
    settings.peer_limit_down = peer_limit_down;
    settings.peer_limit_up = peer_limit_up;
    settings.encryption = config.peers.encryption.into();
    settings.utp = match (config.peers.utp, config.peers.utp_first) {
        (false, _) => athelion_core::session::UtpMode::Off,
        (true, false) => athelion_core::session::UtpMode::Fallback,
        (true, true) => athelion_core::session::UtpMode::First,
    };
    settings.webrtc = config.peers.webrtc;
    settings.max_connections = config.peers.max_connections;
    settings.also_listen = config.peers.also_listen;
    settings.reserve_space = config.reserve_space;
    settings.anonymous = config.peers.anonymous;
    settings.local_discovery = config.peers.local_discovery;
    settings.local_discovery_interfaces = config.peers.local_discovery_interfaces.clone();
    settings.port_mapping = config.peers.port_mapping.then(|| {
        let mut mapping = athelion_core::session::PortMapping::default();
        mapping.gateway = config.peers.port_mapping_gateway;
        mapping
    });
    settings.banned = db.banned()?;
    // A range that no longer parses is left out, not fatal.
    settings.banned_ranges = db.banned_ranges()?.iter().filter_map(|range| range.parse().ok()).collect();
    settings.policy = Policy::default().with_private_addresses(config.trackers.allow_private_addresses);
    settings.failing_trackers = config.trackers.failing();
    settings.dht = match config.dht.enabled {
        true => Some(dht::Config::new(config.dht.bootstrap.clone(), db.dht_nodes()?)),
        false => None,
    };
    let session = match Session::bind(config.peers.listen, settings.clone()).await {
        Ok(session) => session,
        // A port chosen through the API that cannot be had does not keep
        // the daemon down: the file's is used, and the settings say so.
        Err(error) if file_network.port != Some(config.peers.listen.port()) => {
            let port = file_network.port.unwrap_or_default();
            warn!(%error, chosen = config.peers.listen.port(), port, "the port chosen in the settings cannot be used; using the configuration file's");
            config.peers.listen.set_port(port);
            // The choice is given up, so that the settings show what runs.
            if let Some(mut chosen) = db.network()? {
                chosen.port = file_network.port;
                db.set_network(Some(&chosen))?;
            }
            Session::bind(config.peers.listen, settings).await?
        }
        Err(error) => return Err(error.into()),
    };
    info!(
        port = session.port(),
        dht = config.dht.enabled,
        local_discovery = session.local_discovery(),
        port_mapping = config.peers.port_mapping,
        "listening for peers"
    );
    if let Some(dir) = &config.incomplete_dir {
        std::fs::create_dir_all(dir)?;
    }
    let locations = Locations { default: config.download_dir.clone(), allowed: config.allowed_dirs.clone(), incomplete: config.incomplete_dir.clone() };
    let manager = Manager::load(session, db.clone(), locations).await?;
    manager.run_on_complete(config.on_complete.clone());

    // A task of its own: a move to another file system takes as long as the
    // copy, and the figures go on being refreshed meanwhile.
    let admin = match athelion_daemon::admin::listen(&config.state_dir) {
        Ok(listener) => Some(tokio::spawn(athelion_daemon::admin::run(listener, db.clone()))),
        Err(error) => {
            warn!(%error, "no local administration socket; `set-password` will need the daemon stopped");
            None
        }
    };
    let watcher = config.watch_dir.clone().map(|dir| {
        info!(dir = %dir.display(), "watching a directory for torrent files");
        tokio::spawn(athelion_daemon::watch::run(manager.clone(), dir))
    });
    let placer = {
        let manager = manager.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                manager.place_completed().await;
                manager.tell_of_completed();
            }
        })
    };
    let ticker = {
        let manager = manager.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            let mut second = 0u64;
            loop {
                second = second.wrapping_add(1);
                interval.tick().await;
                manager.tick().await;
                if second.is_multiple_of(DHT_SAVE_INTERVAL) {
                    manager.save_dht_nodes().await;
                }
                if second.is_multiple_of(RESUME_SAVE_INTERVAL) {
                    if let Err(error) = manager.save_resume().await {
                        warn!(%error, "could not save resume data");
                    }
                    manager.retry_failed().await;
                }
            }
        })
    };

    let listener = tokio::net::TcpListener::bind(config.api.listen).await?;
    info!(listen = %config.api.listen, https = identity.is_some(), "API ready");
    // Over HTTPS the session cookie is always marked `Secure`.
    let state = AppState::new(manager.clone(), db, config.api.secure_cookies || identity.is_some())
        .with_trusted_proxies(config.api.trusted_proxies.clone())
        .with_network(api::NetworkControl {
            file: file_network,
            running: Arc::new(std::sync::Mutex::new(config.network())),
            listen: config.peers.listen.ip(),
            restart: restart.clone(),
        })
        .with_hsts(config.api.hsts && identity.is_some());
    if config.api.hsts && identity.is_none() {
        warn!("`hsts` has no effect without a certificate; behind a reverse proxy the proxy sends that header");
    }
    // The client's address is needed to throttle logins per address.
    let app = api::router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    // A hang-up asks for the certificate to be read again, after a renewal.
    let mut hangup = signal(SignalKind::hangup())?;
    let reloading = identity.clone();
    tokio::spawn(async move {
        while hangup.recv().await.is_some() {
            match reloading.as_ref().map(|identity| identity.reload()) {
                Some(Ok(())) => info!("read the TLS certificate again"),
                Some(Err(error)) => warn!(%error, "kept the TLS certificate in use; the new one could not be read"),
                None => {}
            }
        }
    });
    // Open connections (such as event streams) end when the runtime shuts
    // down; there is no reason to wait for clients to hang up first.
    let serving = async {
        match identity {
            // `tap_io` only makes the client's address available to the handlers.
            Some(identity) => axum::serve(tls::Listener::new(listener, identity)?.tap_io(|_| {}), app).await,
            None => axum::serve(listener, app).await,
        }
    };
    let mut anew = false;
    tokio::select! {
        result = serving => result?,
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
        _ = restart.notified() => anew = true,
    }

    info!("shutting down");
    ticker.abort();
    placer.abort();
    if let Some(admin) = admin {
        admin.abort();
        let _ = std::fs::remove_file(athelion_daemon::admin::socket_path(&config.state_dir));
    }
    if let Some(watcher) = watcher {
        watcher.abort();
    }
    manager.shutdown().await;
    if anew {
        // The same process starts the program again, with the same
        // arguments: for a service manager nothing has happened. If that
        // fails, the error ends the process and the service manager starts it.
        use std::os::unix::process::CommandExt;
        let mut arguments = std::env::args_os();
        let program = arguments.next().ok_or("no program name to start anew with")?;
        info!("starting anew with the changed settings");
        return Err(std::process::Command::new(program).args(arguments).exec().into());
    }
    Ok(())
}
