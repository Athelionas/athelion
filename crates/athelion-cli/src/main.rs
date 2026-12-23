use std::error::Error;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use athelion_core::dht;
use athelion_core::magnet::Magnet;
use athelion_core::metainfo::Metainfo;
use athelion_core::session::{Session, Settings, UtpMode};
use athelion_core::torrent::{Options, State};
use athelion_core::tracker::Policy;
use tracing_subscriber::EnvFilter;

mod remote;

/// Largest `.torrent` file the CLI will read into memory.
const MAX_TORRENT_FILE: u64 = 32 * 1024 * 1024;
/// Where peers can connect to us, unless `--listen` says otherwise.
const DEFAULT_LISTEN: &str = "0.0.0.0:6881";
/// Chooses the listening address, for example `[::]:6881` for IPv6.
const LISTEN_FLAG: &str = "--listen";
/// Permits trackers on loopback and private networks, which are refused by default.
const PRIVATE_FLAG: &str = "--allow-private-trackers";
/// Keeps the client out of the DHT; peers then come from trackers only.
const NO_DHT_FLAG: &str = "--no-dht";
/// Also looks for peers on the local network, which shows every host
/// there what is being downloaded.
const LOCAL_FLAG: &str = "--local-discovery";
const WEBRTC_FLAG: &str = "--webrtc";
/// Asks the router of the local network to pass the port on (NAT-PMP, else UPnP).
const MAP_FLAG: &str = "--port-mapping";
/// Leaves uTP out, or tries it before TCP.
const NO_UTP_FLAG: &str = "--no-utp";
const UTP_FIRST_FLAG: &str = "--utp-first";
/// Reads a torrent file that carries both kinds of hashes as BitTorrent
/// v2, which is another swarm.
const V2_FLAG: &str = "--v2";
/// Neither reads nor keeps what an earlier run found of the data.
const NO_RESUME_FLAG: &str = "--no-resume";
/// Seconds between two saves of what is verified, while that changes.
const RESUME_SAVE_INTERVAL: Duration = Duration::from_secs(30);

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let allow_private = args.iter().any(|a| a == PRIVATE_FLAG);
    let use_dht = !args.iter().any(|a| a == NO_DHT_FLAG);
    let local_discovery = args.iter().any(|a| a == LOCAL_FLAG);
    let port_mapping = args.iter().any(|a| a == MAP_FLAG);
    let webrtc = args.iter().any(|a| a == WEBRTC_FLAG);
    let utp = match (args.iter().any(|a| a == NO_UTP_FLAG), args.iter().any(|a| a == UTP_FIRST_FLAG)) {
        (true, _) => UtpMode::Off,
        (false, true) => UtpMode::First,
        (false, false) => UtpMode::Fallback,
    };
    let as_v2 = args.iter().any(|a| a == V2_FLAG);
    let keep_resume = !args.iter().any(|a| a == NO_RESUME_FLAG);
    args.retain(|a| {
        ![PRIVATE_FLAG, NO_DHT_FLAG, LOCAL_FLAG, MAP_FLAG, WEBRTC_FLAG, NO_UTP_FLAG, UTP_FIRST_FLAG, V2_FLAG, NO_RESUME_FLAG].contains(&a.as_str())
    });
    let mut listen = Some(DEFAULT_LISTEN.parse().expect("the default address is valid"));
    if let Some(at) = args.iter().position(|a| a == LISTEN_FLAG) {
        listen = args.get(at + 1).and_then(|address| address.parse::<SocketAddr>().ok());
        args.drain(at..(at + 2).min(args.len()));
    }
    let Some(listen) = listen else {
        eprintln!("error: {LISTEN_FLAG} needs an address such as 0.0.0.0:6881 or [::]:6881");
        return ExitCode::from(2);
    };
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["info", path] => info(path, as_v2),
        ["download", path, dir, ref peers @ ..] => {
            let settings = {
                let mut it = Settings::default();
                it.policy = Policy::default().with_private_addresses(allow_private);
                it.dht = use_dht.then(dht::Config::public_bootstrap);
                it.local_discovery = local_discovery;
                it.port_mapping = port_mapping.then(athelion_core::session::PortMapping::default);
                it.utp = utp;
                it.webrtc = webrtc;
                it
            };
            download(path, dir, peers, settings, listen, as_v2, keep_resume)
        }
        ["create", ref rest @ ..] if rest.len() >= 2 => create(rest),
        ["remote", ref command @ ..] if !command.is_empty() => remote::run(command),
        _ => {
            eprintln!("usage: athelion info [{V2_FLAG}] <file.torrent>");
            eprintln!(
                "       athelion download [{PRIVATE_FLAG}] [{NO_DHT_FLAG}] [{LOCAL_FLAG}] [{MAP_FLAG}] [{WEBRTC_FLAG}] [{NO_RESUME_FLAG}] [{LISTEN_FLAG} <address:port>] <file.torrent | magnet-link> <directory> [peer-address...]"
            );
            eprintln!(
                "       athelion create [--private] [--format <v1 | v2 | hybrid>] [--piece-length <KiB>] [--tracker <address>]... [--web-seed <address>]..."
            );
            eprintln!("                       [--comment <text>] [--source <text>] [--name <name>] <file | directory> <new.torrent>");
            eprintln!("       athelion remote status | list [--json] | add [--paused] <file.torrent | magnet-link> [directory] | pause <id> | resume <id>");
            eprintln!("                       | recheck <id> | announce <id> | remove <id> [--delete-data]");
            eprintln!("                       | show <id> [--json] | files <id> | want <id> <numbers | all> | skip <id> <numbers | all>");
            eprintln!("                       | peers <id> | trackers <id> | tracker-add <id> <address> [<tier>] | tracker-remove <id> <address>");
            eprintln!("                       | trackers-set <id> <file>   (one address a line, a blank line between tiers)");
            eprintln!("                       | web-seeds <id> | web-seed-add <id> <address> | web-seed-remove <id> <address> | web-seeds-reset <id>");
            eprintln!("                       | disconnect <id> <address:port> | locations");
            eprintln!("                       | peer-add <id> <address:port>... | tags <id> [tag...]");
            eprintln!("                       | queue-move <id> <top | up | down | bottom>");
            eprintln!("                       | rename <id> <path of a file or directory> <new path>");
            eprintln!("                       | label <id> [text] | move <id> <directory> | limit <id> <down> <up> | limits [<down> <up>]");
            eprintln!("                       | first <id> <numbers | all> | normal <id> <numbers | all> | last <id> <numbers | all>");
            eprintln!("                       | order <id> <sequential | rarest> | edges <id> <first | as-they-come>");
            eprintln!("                       | peer-limits [<down> <up>] | labels | label-limits <label> <down> <up>");
            eprintln!("                       | label-color <label> <#rrggbb | none> | label-dir <label> <directory | none> | label-reset <label>");
            eprintln!("                       | seed-ratio <id> <ratio | none | default> | seed-time <id> <minutes | none | default>");
            eprintln!("                       | seed-limits [<ratio | none> <minutes | none>] | alt [on | off | <down> <up>]");
            eprintln!("                       | seed-idle <minutes without sending | none> | seed-action <stop | remove | remove-with-data>");
            eprintln!("                       | queue [<downloads at once> | none] | queue-stalled <minutes without data | none>");
            eprintln!("                       | alt schedule [add] <HH:MM> <HH:MM> [<days>] | alt schedule off");
            eprintln!("                       | export <id> [<file>]");
            eprintln!("                       | bans | ban <address | range> | unban <address | range>");
            eprintln!("                       | log [--warnings]");
            eprintln!("         limits are in KiB per second, 0 for none; file numbers are given like 0,3-5");
            eprintln!("         with ATHELION_URL (default http://127.0.0.1:8080), ATHELION_TOKEN_FILE or ATHELION_TOKEN,");
            eprintln!("         and ATHELION_CA_FILE for a certificate that is not publicly trusted");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Makes a torrent file of a file or directory. Every `--tracker` is a
/// tier of its own, in the order given. An existing file is not replaced.
fn create(args: &[&str]) -> Result<(), Box<dyn Error>> {
    use athelion_core::create;
    use std::io::Write;

    let mut options = create::Options::default();
    let mut rest = Vec::new();
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg {
            "--private" => options.private = true,
            "--format" => {
                options.format = match value()? {
                    "v1" => create::Format::V1,
                    "v2" => create::Format::V2,
                    "hybrid" => create::Format::Hybrid,
                    _ => return Err("the format is v1, v2 or hybrid".into()),
                }
            }
            "--piece-length" => {
                let kib: u32 = value()?.parse().map_err(|_| "the piece length is a number of KiB, such as 256")?;
                options.piece_length = Some(kib.checked_mul(1024).ok_or("the piece length is too large")?);
            }
            "--tracker" => options.trackers.push(vec![value()?.to_owned()]),
            "--web-seed" => options.web_seeds.push(value()?.to_owned()),
            "--comment" => options.comment = Some(value()?.to_owned()),
            "--source" => options.source = Some(value()?.to_owned()),
            "--name" => options.name = Some(value()?.to_owned()),
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}").into()),
            other => rest.push(other),
        }
    }
    let [path, out] = rest[..] else { return Err("give the file or directory, then the torrent file to write".into()) };
    for tier in &options.trackers {
        athelion_core::tracker::check_url(&tier[0]).map_err(|e| format!("{}: {e}", tier[0]))?;
    }

    // Refused before the data is read, which can take long.
    if std::fs::symlink_metadata(out).is_ok() {
        return Err(format!("{out} exists already and is not replaced").into());
    }
    let watched = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let mut shown = u64::MAX;
    let made = create::create(std::path::Path::new(path), &options, |at| {
        let percent = at.bytes_done * 100 / at.bytes_total;
        if watched && percent != shown {
            shown = percent;
            eprint!("\rhashing: {percent:3}%");
        }
        std::ops::ControlFlow::Continue(())
    })?;
    if watched {
        eprintln!();
    }
    let bytes = made.bytes;
    let meta = Metainfo::from_bytes(&bytes)?;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(out).map_err(|e| format!("{out}: {e}"))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    let hash: String = meta.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    println!("{out}: {} bytes in {} pieces of {} bytes, info hash {hash}", meta.total_length, meta.pieces.len(), meta.piece_length);
    Ok(())
}

fn load(path: &str, as_v2: bool) -> Result<Metainfo, Box<dyn Error>> {
    if std::fs::metadata(path)?.len() > MAX_TORRENT_FILE {
        return Err("torrent file is larger than 32 MiB".into());
    }
    let bytes = std::fs::read(path)?;
    Ok(if as_v2 { Metainfo::from_bytes_v2(&bytes) } else { Metainfo::from_bytes(&bytes) }?)
}

/// Downloads a torrent and then seeds it, printing progress until Ctrl-C.
#[tokio::main]
async fn download(path: &str, dir: &str, peers: &[&str], settings: Settings, listen: SocketAddr, as_v2: bool, keep_resume: bool) -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt().with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"))).with_writer(std::io::stderr).init();

    let peers = peers.iter().map(|p| p.parse()).collect::<Result<Vec<_>, _>>()?;
    let magnet = path.starts_with("magnet:").then(|| Magnet::parse(path)).transpose()?;
    let meta = if magnet.is_none() { Some(load(path, as_v2)?) } else { None };
    let info_hash = magnet.as_ref().map(|magnet| magnet.info_hash).or(meta.as_ref().map(|meta| meta.info_hash)).expect("one of the two");
    // What an earlier run verified in this directory, so that the data
    // is not hashed again from the start.
    let kept = if keep_resume { Kept::place(&info_hash, Path::new(dir)) } else { None };
    let resume = kept.as_ref().and_then(Kept::read);
    let options = {
        let mut it = Options::new(dir);
        it.peers = peers;
        it.resume = resume;
        it
    };
    let session = Session::bind(listen, settings).await?;
    let torrent = match (magnet, meta) {
        (Some(magnet), _) => {
            println!("fetching the metadata of {}", magnet.name.as_deref().unwrap_or("the magnet link"));
            session.add_magnet(magnet, options)?
        }
        (None, Some(meta)) => {
            println!("downloading {} ({} bytes)", meta.name, meta.total_length);
            session.add(meta, options)?
        }
        (None, None) => unreachable!("either a magnet link or a torrent file was given"),
    };
    let progress = torrent.progress();
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    let mut previous = (0, 0);
    let mut saved: Option<Vec<u8>> = None;
    let mut save = tokio::time::interval(RESUME_SAVE_INTERVAL);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("stopping");
                // What the stop leaves says how the files look now.
                if let (Some(kept), Some(resume)) = (&kept, torrent.stop().await) {
                    kept.write(&resume);
                }
                return Ok(());
            }
            _ = save.tick() => {
                let resume = torrent.resume_data();
                if let (Some(kept), Some(resume)) = (&kept, &resume)
                    && saved.as_ref() != Some(resume)
                {
                    kept.write(resume);
                    saved = Some(resume.clone());
                }
            }
            _ = ticker.tick() => {
                let p = progress.borrow().clone();
                let rate = |now: u64, before: u64| now.saturating_sub(before) as f64 / 2.0 / 1048576.0;
                match p.state {
                    State::Metadata => println!("fetching metadata  {} peers", p.peers),
                    State::Checking => println!("checking existing data"),
                    State::Error => return Err(p.error.unwrap_or_default().into()),
                    State::Downloading => println!(
                        "{:5.1}%  {}/{} pieces  down {:6.2} MiB/s  up {:6.2} MiB/s  {} peers, {}",
                        p.bytes_done as f64 * 100.0 / p.bytes_total as f64,
                        p.pieces_done,
                        p.pieces_total,
                        rate(p.bytes_done, previous.0),
                        rate(p.uploaded, previous.1),
                        p.peers,
                        {
                            let peers = torrent.peers().await;
                            let over = |webrtc: bool| peers.iter().filter(|peer| if webrtc { peer.webrtc } else { peer.utp }).count();
                            format!("{} over uTP, {} over WebRTC", over(false), over(true))
                        },
                    ),
                    State::Seeding => println!(
                        "seeding  up {:6.2} MiB/s  {} bytes uploaded  {} peers",
                        rate(p.uploaded, previous.1),
                        p.uploaded,
                        p.peers,
                    ),
                    // A state of a later version of the library.
                    other => println!("{other:?}"),
                }
                previous = (p.bytes_done, p.uploaded);
            }
        }
    }
}

/// Where the CLI keeps what it verified of one torrent in one directory:
/// a file named after the info-hash in `athelion/resume` below
/// `$XDG_STATE_HOME` (`~/.local/state` without it), which begins with the
/// directory it is about.
struct Kept {
    file: PathBuf,
    dir: Vec<u8>,
}

impl Kept {
    fn place(info_hash: &[u8; 20], dir: &Path) -> Option<Kept> {
        use std::os::unix::ffi::OsStrExt;
        let state = match std::env::var_os("XDG_STATE_HOME").filter(|dir| Path::new(dir).is_absolute()) {
            Some(state) => PathBuf::from(state),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
        };
        let name: String = info_hash.iter().map(|b| format!("{b:02x}")).collect();
        // The directory as it is found, so that two ways of naming it are one.
        let dir = std::fs::canonicalize(dir).or_else(|_| std::path::absolute(dir)).ok()?;
        Some(Kept { file: state.join("athelion/resume").join(name), dir: dir.as_os_str().as_bytes().to_vec() })
    }

    /// The resume data kept for this directory, if any.
    fn read(&self) -> Option<Vec<u8>> {
        let kept = std::fs::read(&self.file).ok()?;
        let length = u32::from_be_bytes(kept.get(..4)?.try_into().ok()?) as usize;
        (kept.get(4..4 + length)? == self.dir).then(|| kept[4 + length..].to_vec())
    }

    /// Keeps `resume`, by a file written beside and renamed. A failure
    /// costs a check of the data next time and is not reported.
    fn write(&self, resume: &[u8]) {
        use std::os::unix::fs::DirBuilderExt;
        let Some(parent) = self.file.parent() else { return };
        if std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).is_err() {
            return;
        }
        let mut kept = (self.dir.len() as u32).to_be_bytes().to_vec();
        kept.extend_from_slice(&self.dir);
        kept.extend_from_slice(resume);
        let part = self.file.with_extension("part");
        if std::fs::write(&part, kept).is_ok() {
            let _ = std::fs::rename(&part, &self.file);
        }
    }
}

fn info(path: &str, as_v2: bool) -> Result<(), Box<dyn Error>> {
    let meta = load(path, as_v2)?;

    let hash: String = meta.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    println!("name:         {}", meta.name);
    println!("info hash:    {hash}");
    match (meta.hashes.sha256(), meta.hashes.is_hybrid()) {
        (Some(whole), false) => println!("BitTorrent v2, whole hash {}", whole.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        (Some(whole), true) => println!("also v2:      {} (both swarms are joined)", whole.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        (None, _) => {}
    }
    println!("total size:   {} bytes", meta.total_length);
    println!("pieces:       {} x {} bytes", meta.pieces.len(), meta.piece_length);
    println!("private:      {}", meta.private);
    for (tier, urls) in meta.trackers.iter().enumerate() {
        for url in urls {
            println!("tracker:      [tier {tier}] {url}");
        }
    }
    let files: Vec<_> = meta.files.iter().filter(|file| !file.padding).collect();
    println!("files:        {}", files.len());
    for file in files {
        println!("  {:>14}  {}", file.length, file.path.display());
    }
    Ok(())
}
