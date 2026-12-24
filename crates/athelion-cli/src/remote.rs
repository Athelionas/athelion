//! Controls a running daemon through its HTTP API with an API token.
//!
//! The token is read from the file named by `ATHELION_TOKEN_FILE`, or from
//! `ATHELION_TOKEN`; it is never taken from the command line, where other
//! users of the host could see it.

use std::error::Error;
use std::time::Duration;

use reqwest::{Client, Method, StatusCode};
use serde_json::Value;

const DEFAULT_URL: &str = "http://127.0.0.1:8080";
/// Largest `.torrent` file that is sent to the daemon.
const MAX_TORRENT_FILE: u64 = 32 * 1024 * 1024;

struct Daemon {
    http: Client,
    base: String,
    token: String,
}

type Outcome<T> = Result<T, Box<dyn Error>>;

#[tokio::main(flavor = "current_thread")]
pub async fn run(command: &[&str]) -> Outcome<()> {
    let daemon = Daemon::from_environment()?;
    match *command {
        ["list"] => daemon.list(false).await,
        ["list", "--json"] => daemon.list(true).await,
        ["status"] => daemon.status().await,
        ["add", ref rest @ ..] => {
            let paused = rest.contains(&"--paused");
            match rest.iter().copied().filter(|argument| *argument != "--paused").collect::<Vec<_>>()[..] {
                [source] => daemon.add(source, None, paused).await,
                [source, dir] => daemon.add(source, Some(dir), paused).await,
                _ => Err("add takes a torrent file or a magnet link, and optionally a directory".into()),
            }
        }
        ["pause", id] => daemon.act(id, "pause").await,
        ["resume", id] => daemon.act(id, "resume").await,
        ["recheck", id] => daemon.act(id, "recheck").await,
        ["announce", id] => daemon.act(id, "announce").await,
        ["show", id] => daemon.show(id, false).await,
        ["show", id, "--json"] | ["show", "--json", id] => daemon.show(id, true).await,
        ["files", id] => daemon.files(id).await,
        ["want", id, which] => daemon.select(id, which, Choice::Want).await,
        ["skip", id, which] => daemon.select(id, which, Choice::Skip).await,
        ["first", id, which] => daemon.select(id, which, Choice::First).await,
        ["normal", id, which] => daemon.select(id, which, Choice::Normal).await,
        ["last", id, which] => daemon.select(id, which, Choice::Last).await,
        ["edges", id, "first"] => daemon.option(id, "edges_first", true.into()).await,
        ["edges", id, "as-they-come"] => daemon.option(id, "edges_first", false.into()).await,
        ["order", id, "sequential"] => daemon.option(id, "sequential", true.into()).await,
        ["order", id, "rarest"] => daemon.option(id, "sequential", false.into()).await,
        ["seed-ratio", id, limit] => daemon.option(id, "seed_ratio_percent", seed_limit(limit, 100.0)?).await,
        ["seed-time", id, limit] => daemon.option(id, "seed_minutes", seed_limit(limit, 1.0)?).await,
        ["peers", id] => daemon.peers(id).await,
        ["trackers", id] => daemon.trackers(id).await,
        ["web-seeds", id] => daemon.web_seeds(id).await,
        ["web-seed-add", id, url] => daemon.edit_web_seeds(id, Some((url, true))).await,
        ["web-seed-remove", id, url] => daemon.edit_web_seeds(id, Some((url, false))).await,
        ["web-seeds-reset", id] => daemon.edit_web_seeds(id, None).await,
        ["disconnect", id, address] => daemon.disconnect(id, address).await,
        ["peer-add", id, ref addresses @ ..] if !addresses.is_empty() => daemon.peer_add(id, addresses).await,
        ["locations"] => daemon.locations().await,
        ["export", id] => daemon.export(id, None).await,
        ["export", id, path] => daemon.export(id, Some(path)).await,
        ["tracker-add", id, url] => daemon.edit_trackers(id, url, Some(None)).await,
        ["tracker-add", id, url, tier] => {
            let tier = tier.parse::<usize>().ok().filter(|tier| *tier >= 1).ok_or("a tier is a whole number, counted from 1")?;
            daemon.edit_trackers(id, url, Some(Some(tier))).await
        }
        ["tracker-remove", id, url] => daemon.edit_trackers(id, url, None).await,
        ["trackers-set", id, file] => daemon.set_trackers(id, file).await,
        ["tags", id, ref tags @ ..] => daemon.tags(id, tags).await,
        ["queue-move", id, to @ ("top" | "up" | "down" | "bottom")] => daemon.queue_move(id, to).await,
        ["rename", id, from, to] => daemon.rename(id, from, to).await,
        ["label", id] => daemon.label(id, None).await,
        ["label", id, text] => daemon.label(id, Some(text)).await,
        ["move", id, dir] => daemon.relocate(id, dir).await,
        ["limit", id, down, up] => daemon.limit(Some(id), down, up).await,
        ["limits"] => daemon.limits().await,
        ["limits", down, up] => daemon.limit(None, down, up).await,
        ["peer-limits"] => daemon.peer_limits(None).await,
        ["peer-limits", down, up] => daemon.peer_limits(Some((down, up))).await,
        ["labels"] => daemon.labels().await,
        ["label-limits", name, down, up] => daemon.label_settings(name, LabelChange::Limits(down, up)).await,
        ["label-color", name, color] => daemon.label_settings(name, LabelChange::Color(color)).await,
        ["label-dir", name, dir] => daemon.label_settings(name, LabelChange::Dir(dir)).await,
        ["label-reset", name] => daemon.label_settings(name, LabelChange::Reset).await,
        ["queue"] => daemon.queue(None).await,
        ["queue", torrents] => daemon.queue(Some(torrents)).await,
        ["queue-stalled", minutes] => daemon.queue_stalled(minutes).await,
        ["seed-limits"] => daemon.seed_limits(None).await,
        ["seed-limits", ratio, minutes] => daemon.seed_limits(Some((ratio, minutes))).await,
        ["seed-idle", minutes] => daemon.seed_idle(minutes).await,
        ["seed-action", action @ ("stop" | "remove" | "remove-with-data")] => daemon.seed_action(action).await,
        ["alt"] => daemon.alternative(&[]).await,
        ["alt", "schedule", "add", ref period @ ..] if (2..=3).contains(&period.len()) => daemon.schedule(period, true).await,
        ["alt", "schedule", ref period @ ..] if (1..=3).contains(&period.len()) => daemon.schedule(period, false).await,
        ["alt", ref change @ ..] if change.len() <= 2 => daemon.alternative(change).await,
        ["bans"] => daemon.bans().await,
        ["log"] => daemon.log(false).await,
        ["log", "--warnings"] => daemon.log(true).await,
        ["ban", address] => daemon.ban(address, true).await,
        ["unban", address] => daemon.ban(address, false).await,
        ["remove", id] => daemon.remove(id, false).await,
        ["remove", id, "--delete-data"] | ["remove", "--delete-data", id] => daemon.remove(id, true).await,
        _ => Err("unknown remote command; run `athelion` without arguments for the usage".into()),
    }
}

impl Daemon {
    fn from_environment() -> Outcome<Self> {
        let variable = |name: &str| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
        let base = variable("ATHELION_URL").unwrap_or_else(|| DEFAULT_URL.to_owned());
        let base = base.trim().trim_end_matches('/').to_owned();
        let token = match (variable("ATHELION_TOKEN_FILE"), variable("ATHELION_TOKEN")) {
            (Some(path), _) => std::fs::read_to_string(&path).map_err(|e| format!("cannot read the token file {path}: {e}"))?,
            (None, Some(token)) => token,
            (None, None) => return Err("set ATHELION_TOKEN_FILE or ATHELION_TOKEN to an API token made in the web UI".into()),
        };
        let token = token.trim().to_owned();
        // A token must not travel in the clear beyond this host.
        let local = ["http://127.0.0.1", "http://localhost", "http://[::1]"]
            .iter()
            .any(|prefix| base.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/')));
        if !base.starts_with("https://") && !local {
            return Err("ATHELION_URL must use https:// unless it names this host".into());
        }
        let mut builder = Client::builder().timeout(Duration::from_secs(60)).redirect(reqwest::redirect::Policy::none());
        if let Some(path) = variable("ATHELION_CA_FILE") {
            let pem = std::fs::read(&path).map_err(|e| format!("cannot read the certificate file {path}: {e}"))?;
            builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        Ok(Daemon { http: builder.build()?, base, token })
    }

    /// Sends a request and returns the answer's body, or the daemon's
    /// error message.
    async fn send(&self, method: Method, path: &str, body: Option<(Vec<u8>, &str)>) -> Outcome<Vec<u8>> {
        let mut request = self.http.request(method, format!("{}/api/v1{path}", self.base)).bearer_auth(&self.token);
        if let Some((body, kind)) = body {
            request = request.header("Content-Type", kind).body(body);
        }
        // The innermost cause says why: a refused connection, a certificate
        // that is not trusted. The address is in the message already.
        let response = request.send().await.map_err(|error| {
            let mut cause: &dyn std::error::Error = &error;
            while let Some(next) = cause.source() {
                cause = next;
            }
            format!("the daemon at {} cannot be reached: {cause}", self.base)
        })?;
        let status = response.status();
        let body = response.bytes().await?.to_vec();
        if status.is_success() {
            return Ok(body);
        }
        let told = serde_json::from_slice::<Value>(&body).ok().and_then(|value| value["error"].as_str().map(str::to_owned));
        Err(match (status, told) {
            (StatusCode::UNAUTHORIZED, _) => "the daemon does not accept the token".into(),
            (_, Some(message)) => message.into(),
            (status, None) => format!("the daemon answered {status}").into(),
        })
    }

    async fn torrents(&self) -> Outcome<Vec<Value>> {
        let body = self.send(Method::GET, "/torrents", None).await?;
        Ok(serde_json::from_slice::<Value>(&body)?.as_array().cloned().unwrap_or_default())
    }

    /// How the daemon is connected, one fact a line.
    async fn status(&self) -> Outcome<()> {
        let status: Value = serde_json::from_slice(&self.send(Method::GET, "/status", None).await?)?;
        println!("version          {}", printable(status["version"].as_str().unwrap_or("?")));
        println!("peer port        {}", status["peer_port"]);
        if let Some(port) = status["mapped_port"].as_u64() {
            println!("public port      {port}");
        }
        // A peer on the Internet that got through shows that the port is open.
        let reached = |family: &str, key: &str| match status[key].as_u64() {
            Some(secs) if secs < 120 => format!("{family} {secs} s ago"),
            Some(secs) if secs < 7200 => format!("{family} {} min ago", secs / 60),
            Some(secs) => format!("{family} {} h ago", secs / 3600),
            None => format!("{family} not yet"),
        };
        println!("reached          {}, {}", reached("IPv4", "reached_ipv4_secs"), reached("IPv6", "reached_ipv6_secs"));
        println!("torrents         {}", status["torrents"]);
        println!("connections      {}", status["peers"]);
        match status["dht_nodes"].as_u64() {
            Some(nodes) => println!("DHT              {nodes} nodes"),
            None => println!("DHT              off"),
        }
        println!("local discovery  {}", if status["local_discovery"] == true { "on" } else { "off" });
        Ok(())
    }

    /// The torrents, one a line, or as the API gives them for a script.
    async fn list(&self, json: bool) -> Outcome<()> {
        let mut torrents = self.torrents().await?;
        torrents.sort_by_key(|torrent| torrent["added_at"].as_u64());
        if json {
            println!("{}", Value::Array(torrents));
            return Ok(());
        }
        for torrent in &torrents {
            let (wanted, left) = (torrent["wanted"].as_u64().unwrap_or(0), torrent["left"].as_u64().unwrap_or(0));
            let done = if wanted == 0 { 0.0 } else { 100.0 * (wanted - left.min(wanted)) as f64 / wanted as f64 };
            let state = if torrent["finished"] == true { "finished" } else { torrent["state"].as_str().unwrap_or("?") };
            println!(
                "{}  {:>5.1}%  {:<11}  {}",
                torrent["id"].as_str().unwrap_or_default().get(..12).unwrap_or_default(),
                done,
                state,
                printable(torrent["name"].as_str().unwrap_or_default()),
            );
        }
        if torrents.is_empty() {
            println!("no torrents");
        }
        Ok(())
    }

    /// The full identifier for one given in full or by its beginning.
    async fn resolve(&self, id: &str) -> Outcome<String> {
        let id = id.to_ascii_lowercase();
        if id.len() < 4 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("a torrent is named by at least the first four characters of its identifier".into());
        }
        let torrents = self.torrents().await?;
        let mut matches = torrents.iter().filter_map(|torrent| torrent["id"].as_str()).filter(|full| full.starts_with(&id));
        match (matches.next(), matches.next()) {
            (Some(full), None) => Ok(full.to_owned()),
            (None, _) => Err("no torrent has that identifier".into()),
            (Some(_), Some(_)) => Err("several torrents begin with that identifier; give more of it".into()),
        }
    }

    /// Adds a torrent; `paused` leaves it stopped until it is resumed.
    async fn add(&self, source: &str, dir: Option<&str>, paused: bool) -> Outcome<()> {
        let body = if source.get(..8).is_some_and(|start| start.eq_ignore_ascii_case("magnet:?")) {
            let request = serde_json::json!({ "uri": source, "download_dir": dir, "paused": paused });
            self.send(Method::POST, "/torrents/magnet", Some((request.to_string().into_bytes(), "application/json"))).await?
        } else {
            if std::fs::metadata(source)?.len() > MAX_TORRENT_FILE {
                return Err("torrent file is larger than 32 MiB".into());
            }
            let mut query: Vec<String> = dir.iter().map(|dir| format!("download_dir={}", percent_encode(dir))).collect();
            if paused {
                query.push("paused=true".to_owned());
            }
            let query = if query.is_empty() { String::new() } else { format!("?{}", query.join("&")) };
            let file = (std::fs::read(source)?, "application/x-bittorrent");
            self.send(Method::POST, &format!("/torrents{query}"), Some(file)).await?
        };
        let id = serde_json::from_slice::<Value>(&body)?["id"].as_str().unwrap_or_default().to_owned();
        println!("added {id}");
        Ok(())
    }

    async fn json(&self, method: Method, path: &str, body: Option<&Value>) -> Outcome<Value> {
        let body = body.map(|value| (value.to_string().into_bytes(), "application/json"));
        let answer = self.send(method, path, body).await?;
        Ok(if answer.is_empty() { Value::Null } else { serde_json::from_slice(&answer)? })
    }

    /// One torrent: what it is, where it is kept, and how far it is.
    async fn show(&self, id: &str, json: bool) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let detail = self.json(Method::GET, &format!("/torrents/{id}"), None).await?;
        if json {
            println!("{detail}");
            return Ok(());
        }
        let text = |key: &str| printable(detail[key].as_str().unwrap_or_default());
        let number = |key: &str| detail[key].as_u64().unwrap_or(0);
        let state = if detail["finished"] == true { "finished".to_owned() } else { text("state") };
        println!("id          {id}");
        println!("name        {}", text("name"));
        println!("state       {state}");
        if let Some(error) = detail["error"].as_str() {
            println!("error       {}", printable(error));
        }
        println!("directory   {}", text("download_dir"));
        println!("label       {}", detail["label"].as_str().map_or("-".to_owned(), printable));
        let tags: Vec<String> = detail["tags"].as_array().into_iter().flatten().filter_map(|tag| tag.as_str()).map(printable).collect();
        if !tags.is_empty() {
            println!("tags        {}", tags.join(", "));
        }
        println!("size        {}", bytes(number("size")));
        println!("left        {} of {} wanted", bytes(number("left")), bytes(number("wanted")));
        println!("downloaded  {}", bytes(number("downloaded")));
        println!("uploaded    {}", bytes(number("uploaded")));
        println!("peers       {}", number("peers"));
        let files = detail["files"].as_array().map_or(0, Vec::len);
        let wanted = detail["files"].as_array().into_iter().flatten().filter(|file| file["wanted"] == true).count();
        println!("files       {wanted} of {files} wanted");
        let options = &detail["options"];
        println!("limits      down {}, up {}", rate(options["limit_down"].as_u64().unwrap_or(0)), rate(options["limit_up"].as_u64().unwrap_or(0)));
        println!("order       {}", if options["sequential"] == true { "sequential" } else { "rarest first" });
        println!("edges       {}", if options["edges_first"] == true { "first and last piece of every file first" } else { "as they come" });
        Ok(())
    }

    /// The files of a torrent with the numbers they are selected by.
    async fn files(&self, id: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let detail = self.json(Method::GET, &format!("/torrents/{id}"), None).await?;
        for file in detail["files"].as_array().into_iter().flatten() {
            let (size, done) = (file["size"].as_u64().unwrap_or(0), file["done"].as_u64().unwrap_or(0));
            let mark = match (file["wanted"] == true, file["high"] == true, file["low"] == true) {
                (false, _, _) => "skip ",
                (true, true, _) => "first",
                (true, false, true) => "last ",
                (true, false, false) => "want ",
            };
            let share = if size == 0 { 100.0 } else { 100.0 * done.min(size) as f64 / size as f64 };
            println!("{:>5}  {mark}  {share:>5.1}%  {:>10}  {}", file["index"], bytes(size), printable(file["path"].as_str().unwrap_or_default()));
        }
        Ok(())
    }

    /// Changes one option of a torrent; the others stay as they are.
    async fn option(&self, id: &str, name: &str, value: Value) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let mut options = self.json(Method::GET, &format!("/torrents/{id}"), None).await?["options"].take();
        options[name] = value;
        self.json(Method::PUT, &format!("/torrents/{id}/options"), Some(&options)).await?;
        println!("{name} of {id}: {}", options[name]);
        Ok(())
    }

    /// Selects or skips the files numbered in `which` ("all", or numbers
    /// and ranges such as `0,3-5`), or changes whether they are fetched
    /// before the others; the other files stay as they are.
    async fn select(&self, id: &str, which: &str, choice: Choice) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let detail = self.json(Method::GET, &format!("/torrents/{id}"), None).await?;
        let files: Vec<&Value> = detail["files"].as_array().into_iter().flatten().collect();
        let known: Vec<u64> = files.iter().filter_map(|file| file["index"].as_u64()).collect();
        let named = if which == "all" { known.clone() } else { numbers(which)? };
        if let Some(unknown) = named.iter().find(|index| !known.contains(index)) {
            return Err(format!("the torrent has no file number {unknown}; see `athelion remote files`").into());
        }
        let is_named = |file: &Value| named.contains(&file["index"].as_u64().unwrap_or(u64::MAX));
        // A file fetched first is also a file that is wanted.
        let wanted = |file: &Value| match (is_named(file), choice) {
            (true, Choice::Want | Choice::First | Choice::Last) => true,
            (true, Choice::Skip) => false,
            _ => file["wanted"] == true,
        };
        let first = |file: &Value| match (is_named(file), choice) {
            (true, Choice::First) => true,
            (true, Choice::Normal | Choice::Last) => false,
            _ => file["high"] == true,
        };
        let last = |file: &Value| match (is_named(file), choice) {
            (true, Choice::Last) => true,
            (true, Choice::Normal | Choice::First) => false,
            _ => file["low"] == true,
        };
        let low: Vec<u64> = files.iter().filter(|file| wanted(file) && last(file)).filter_map(|file| file["index"].as_u64()).collect();
        let unwanted: Vec<u64> = files.iter().filter(|file| !wanted(file)).filter_map(|file| file["index"].as_u64()).collect();
        let high: Vec<u64> = files.iter().filter(|file| wanted(file) && first(file)).filter_map(|file| file["index"].as_u64()).collect();
        let left = files.len() - unwanted.len();
        self.json(Method::PUT, &format!("/torrents/{id}/files"), Some(&serde_json::json!({ "unwanted": unwanted, "high": high, "low": low }))).await?;
        println!("{left} of {} files wanted, {} of them first and {} last", files.len(), high.len(), low.len());
        Ok(())
    }

    /// The connections of a torrent. Addresses of peers are personal data:
    /// they are shown here and kept nowhere.
    async fn peers(&self, id: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let peers = self.json(Method::GET, &format!("/torrents/{id}/peers"), None).await?;
        for peer in peers.as_array().into_iter().flatten() {
            println!(
                "{:<45}  {:>5.1}%  {}  down {:>10}  up {:>10}  {}{}",
                printable(peer["address"].as_str().unwrap_or_default()),
                100.0 * peer["progress"].as_f64().unwrap_or(0.0),
                if peer["outgoing"] == true { "out" } else { "in " },
                bytes(peer["downloaded"].as_u64().unwrap_or(0)),
                bytes(peer["uploaded"].as_u64().unwrap_or(0)),
                printable(peer["client"].as_str().unwrap_or_default()),
                if peer["other_swarm"] == true { "  (other swarm)" } else { "" },
            );
        }
        if peers.as_array().is_none_or(Vec::is_empty) {
            println!("no peers");
        }
        Ok(())
    }

    /// The web seeds of a torrent and what each is doing.
    /// Adds or removes a web seed, or gives the torrent back its own.
    async fn edit_web_seeds(&self, id: &str, change: Option<(&str, bool)>) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let seeds = match change {
            Some((url, add)) => {
                let listed = self.json(Method::GET, &format!("/torrents/{id}/web-seeds"), None).await?;
                let mut seeds: Vec<String> = listed.as_array().into_iter().flatten().filter_map(|seed| Some(seed["url"].as_str()?.to_owned())).collect();
                match (add, seeds.iter().position(|seed| seed == url)) {
                    (true, None) => seeds.push(url.to_owned()),
                    (false, Some(at)) => drop(seeds.remove(at)),
                    (true, Some(_)) => return Err("the torrent has that web seed already".into()),
                    (false, None) => return Err("the torrent has no such web seed".into()),
                }
                Value::from(seeds)
            }
            None => Value::Null,
        };
        self.json(Method::PUT, &format!("/torrents/{id}/web-seeds"), Some(&serde_json::json!({ "web_seeds": seeds }))).await?;
        self.web_seeds(&id).await
    }

    async fn web_seeds(&self, id: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let seeds = self.json(Method::GET, &format!("/torrents/{id}/web-seeds"), None).await?;
        for seed in seeds.as_array().into_iter().flatten() {
            println!(
                "{:<9}  {:>5} pieces  {:>10}  {}",
                seed["state"].as_str().unwrap_or("?"),
                seed["pieces"].as_u64().unwrap_or(0),
                bytes(seed["bytes"].as_u64().unwrap_or(0)),
                printable(seed["url"].as_str().unwrap_or_default()),
            );
            if let Some(error) = seed["error"].as_str() {
                println!("           {}", printable(error));
            }
        }
        if seeds.as_array().is_none_or(Vec::is_empty) {
            println!("no web seeds");
        }
        Ok(())
    }

    /// Has a running torrent call on peers named by address and port.
    async fn peer_add(&self, id: &str, addresses: &[&str]) -> Outcome<()> {
        let id = self.resolve(id).await?;
        for address in addresses {
            address.parse::<std::net::SocketAddr>().map_err(|_| "a peer is named by its address and port, such as 192.0.2.7:6881")?;
        }
        self.json(Method::POST, &format!("/torrents/{id}/peers"), Some(&serde_json::json!({ "peers": addresses }))).await?;
        println!("named {} {}", addresses.len(), if addresses.len() == 1 { "peer" } else { "peers" });
        Ok(())
    }

    /// Closes the connection to a peer, named as `peers` lists it; it is
    /// kept away from that torrent for a while, not banned.
    async fn disconnect(&self, id: &str, address: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let address: std::net::SocketAddr = address.parse().map_err(|_| "a peer is named by its address and port, as `peers` lists it")?;
        let encoded = address.to_string().replace(':', "%3A").replace('[', "%5B").replace(']', "%5D");
        self.json(Method::DELETE, &format!("/torrents/{id}/peers/{encoded}"), None).await?;
        println!("disconnected {address}");
        Ok(())
    }

    /// The directories torrents may be saved to.
    async fn locations(&self) -> Outcome<()> {
        let locations = self.json(Method::GET, "/locations", None).await?;
        println!("{}  (default)", printable(locations["default"].as_str().unwrap_or_default()));
        for allowed in locations["allowed"].as_array().into_iter().flatten() {
            println!("{}", printable(allowed.as_str().unwrap_or_default()));
        }
        Ok(())
    }

    async fn trackers(&self, id: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let trackers = self.json(Method::GET, &format!("/torrents/{id}/trackers"), None).await?;
        for tracker in trackers.as_array().into_iter().flatten() {
            let count = |key: &str| tracker[key].as_u64().map_or("-".to_owned(), |n| n.to_string());
            println!(
                "tier {}  {:<10}  seeds {:>5}  leechers {:>5}  {}{}{}",
                tracker["tier"],
                tracker["state"].as_str().unwrap_or("?"),
                count("seeders"),
                count("leechers"),
                printable(tracker["url"].as_str().unwrap_or_default()),
                if tracker["moved"].as_bool() == Some(true) { "  [moved a tier later for failing]" } else { "" },
                tracker["error"].as_str().map(|error| format!("  ({})", printable(error))).unwrap_or_default(),
            );
        }
        if trackers.as_array().is_none_or(Vec::is_empty) {
            println!("no trackers");
        }
        Ok(())
    }

    /// Adds a tracker as a tier of its own, or removes it wherever it is.
    /// Saves the torrent as a `.torrent` file with its trackers as they
    /// are now. An existing file is left alone.
    async fn export(&self, id: &str, path: Option<&str>) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let file = self.send(Method::GET, &format!("/torrents/{id}/file"), None).await?;
        let path = path.map_or_else(|| format!("{id}.torrent"), str::to_owned);
        let mut created = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| format!("cannot create {path}: {e}"))?;
        std::io::Write::write_all(&mut created, &file)?;
        println!("saved {} to {}", bytes(file.len() as u64), printable(&path));
        Ok(())
    }

    /// Adds a tracker, as a tier of its own or to the tier of that number
    /// (`Some`), or removes one (`None`).
    async fn edit_trackers(&self, id: &str, url: &str, add: Option<Option<usize>>) -> Outcome<()> {
        let id = self.resolve(id).await?;
        let detail = self.json(Method::GET, &format!("/torrents/{id}"), None).await?;
        let mut tiers: Vec<Vec<String>> = serde_json::from_value(detail["trackers"].clone()).unwrap_or_default();
        let known = tiers.iter().flatten().any(|known| known == url);
        match (add, known) {
            (Some(_), true) => return Err("the torrent already has that tracker".into()),
            (None, false) => return Err("the torrent has no such tracker; see `athelion remote trackers`".into()),
            (Some(None), false) => tiers.push(vec![url.to_owned()]),
            (Some(Some(tier)), false) => match tiers.get_mut(tier - 1) {
                Some(tier) => tier.push(url.to_owned()),
                None => return Err(format!("the torrent has {} tiers; leave the number out to add one", tiers.len()).into()),
            },
            (None, true) => {
                tiers.iter_mut().for_each(|tier| tier.retain(|known| known != url));
                tiers.retain(|tier| !tier.is_empty());
            }
        }
        self.json(Method::PUT, &format!("/torrents/{id}/trackers"), Some(&serde_json::json!({ "tiers": tiers }))).await?;
        println!("{} trackers", tiers.iter().map(Vec::len).sum::<usize>());
        Ok(())
    }

    /// Replaces the trackers of a torrent by those in a file: one address
    /// a line, a blank line between tiers, as the web UI shows them.
    async fn set_trackers(&self, id: &str, file: &str) -> Outcome<()> {
        let text = std::fs::read_to_string(file).map_err(|error| format!("cannot read {file}: {error}"))?;
        let mut tiers: Vec<Vec<String>> = vec![Vec::new()];
        for line in text.lines().map(str::trim) {
            match line.is_empty() {
                true => tiers.push(Vec::new()),
                false => tiers.last_mut().expect("never empty").push(line.to_owned()),
            }
        }
        tiers.retain(|tier| !tier.is_empty());
        let id = self.resolve(id).await?;
        self.json(Method::PUT, &format!("/torrents/{id}/trackers"), Some(&serde_json::json!({ "tiers": tiers }))).await?;
        println!("{} trackers in {} tiers", tiers.iter().map(Vec::len).sum::<usize>(), tiers.len());
        Ok(())
    }

    /// Gives a file or a directory of a torrent another path below its
    /// download directory.
    async fn rename(&self, id: &str, from: &str, to: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        self.json(Method::POST, &format!("/torrents/{id}/rename"), Some(&serde_json::json!({ "from": from, "to": to }))).await?;
        println!("renamed {from} to {to} in {id}");
        Ok(())
    }

    /// Moves a torrent in the order in which downloads take their turn.
    async fn queue_move(&self, id: &str, to: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        self.json(Method::POST, &format!("/torrents/{id}/queue"), Some(&serde_json::json!({ "to": to }))).await?;
        println!("moved {id} in the queue: {to}");
        Ok(())
    }

    /// Gives a torrent the tags named in place of those it has; none removes them.
    async fn tags(&self, id: &str, tags: &[&str]) -> Outcome<()> {
        let id = self.resolve(id).await?;
        self.json(Method::PUT, &format!("/torrents/{id}/tags"), Some(&serde_json::json!({ "tags": tags }))).await?;
        println!("tags of {id}: {}", if tags.is_empty() { "-".to_owned() } else { tags.iter().map(|tag| printable(tag)).collect::<Vec<_>>().join(", ") });
        Ok(())
    }

    async fn label(&self, id: &str, label: Option<&str>) -> Outcome<()> {
        let id = self.resolve(id).await?;
        self.json(Method::PUT, &format!("/torrents/{id}/label"), Some(&serde_json::json!({ "label": label }))).await?;
        println!("label of {id}: {}", label.map_or("-".to_owned(), printable));
        Ok(())
    }

    async fn relocate(&self, id: &str, dir: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        self.json(Method::PUT, &format!("/torrents/{id}/location"), Some(&serde_json::json!({ "download_dir": dir }))).await?;
        println!("moving {id}");
        Ok(())
    }

    /// The general rate limits and what is in force.
    async fn limits(&self) -> Outcome<()> {
        let settings = self.json(Method::GET, "/settings", None).await?;
        let limit = |key: &str| rate(settings[key].as_u64().unwrap_or(0));
        println!("down      {}", limit("limit_down"));
        println!("up        {}", limit("limit_up"));
        if settings["alternative_active"] == true {
            println!("in force  down {}, up {} (alternative rates)", limit("effective_limit_down"), limit("effective_limit_up"));
        }
        Ok(())
    }

    /// Sets the rate limits, in KiB per second with zero for none, of one
    /// torrent or of all together. Everything else stays as it is.
    async fn limit(&self, id: Option<&str>, down: &str, up: &str) -> Outcome<()> {
        let parse = |text: &str| -> Outcome<u64> {
            let kib: u64 = text.parse().map_err(|_| "a limit is a whole number of KiB per second; 0 means none")?;
            Ok(kib.saturating_mul(1024))
        };
        let (down, up) = (parse(down)?, parse(up)?);
        match id {
            Some(id) => {
                let id = self.resolve(id).await?;
                let mut options = self.json(Method::GET, &format!("/torrents/{id}"), None).await?["options"].take();
                (options["limit_down"], options["limit_up"]) = (down.into(), up.into());
                self.json(Method::PUT, &format!("/torrents/{id}/options"), Some(&options)).await?;
            }
            None => {
                self.change_settings(|settings| (settings["limit_down"], settings["limit_up"]) = (down.into(), up.into())).await?;
            }
        }
        println!("down {}, up {}", rate(down), rate(up));
        Ok(())
    }

    /// Shows or sets the rate limits each single peer has, in KiB per
    /// second with zero for none.
    async fn peer_limits(&self, change: Option<(&str, &str)>) -> Outcome<()> {
        let parse = |text: &str| -> Outcome<u64> {
            let kib: u64 = text.parse().map_err(|_| "a limit is a whole number of KiB per second; 0 means none")?;
            Ok(kib.saturating_mul(1024))
        };
        let settings = match change {
            Some((down, up)) => {
                let (down, up) = (parse(down)?, parse(up)?);
                self.change_settings(|settings| (settings["peer_limit_down"], settings["peer_limit_up"]) = (down.into(), up.into())).await?
            }
            None => self.json(Method::GET, "/settings", None).await?,
        };
        let limit = |key: &str| rate(settings[key].as_u64().unwrap_or(0));
        println!("each peer  down {}, up {}", limit("peer_limit_down"), limit("peer_limit_up"));
        Ok(())
    }

    /// The labels in use or with settings.
    async fn labels(&self) -> Outcome<()> {
        let labels = self.json(Method::GET, "/labels", None).await?;
        let labels = labels.as_array().map(Vec::as_slice).unwrap_or_default();
        if labels.is_empty() {
            println!("no labels");
        }
        for label in labels {
            let limit = |key: &str| rate(label[key].as_u64().unwrap_or(0));
            println!(
                "{:<32}  {:>4} torrents  down {}, up {}  {}  {}",
                printable(label["name"].as_str().unwrap_or("?")),
                label["torrents"].as_u64().unwrap_or(0),
                limit("limit_down"),
                limit("limit_up"),
                printable(label["color"].as_str().unwrap_or("no colour")),
                printable(label["download_dir"].as_str().unwrap_or("default directory")),
            );
        }
        Ok(())
    }

    /// Changes one thing that is set for a label and leaves the rest.
    async fn label_settings(&self, name: &str, change: LabelChange<'_>) -> Outcome<()> {
        let path = format!("/labels/{}", encode_segment(name));
        if matches!(change, LabelChange::Reset) {
            self.json(Method::DELETE, &path, None).await?;
            println!("{} has no settings of its own any more", printable(name));
            return Ok(());
        }
        let labels = self.json(Method::GET, "/labels", None).await?;
        let known = labels.as_array().into_iter().flatten().find(|label| label["name"] == name);
        let mut settings = serde_json::json!({
            "limit_down": known.map_or(0, |label| label["limit_down"].as_u64().unwrap_or(0)),
            "limit_up": known.map_or(0, |label| label["limit_up"].as_u64().unwrap_or(0)),
            "color": known.map_or(Value::Null, |label| label["color"].clone()),
            "download_dir": known.map_or(Value::Null, |label| label["download_dir"].clone()),
        });
        let or_none = |text: &str| if text == "none" { Value::Null } else { text.into() };
        match change {
            LabelChange::Limits(down, up) => {
                let parse = |text: &str| -> Outcome<u64> {
                    let kib: u64 = text.parse().map_err(|_| "a limit is a whole number of KiB per second; 0 means none")?;
                    Ok(kib.saturating_mul(1024))
                };
                (settings["limit_down"], settings["limit_up"]) = (parse(down)?.into(), parse(up)?.into());
            }
            LabelChange::Color(color) => settings["color"] = or_none(color),
            LabelChange::Dir(dir) => settings["download_dir"] = or_none(dir),
            LabelChange::Reset => {}
        }
        self.json(Method::PUT, &path, Some(&settings)).await?;
        self.labels().await
    }

    /// Changes the general settings. They are sent whole, so what is not
    /// changed goes back as it came. Returns them as they are afterwards.
    async fn change_settings(&self, change: impl FnOnce(&mut Value)) -> Outcome<Value> {
        let mut settings = self.json(Method::GET, "/settings", None).await?;
        // What the daemon works out is not sent back to it.
        if let Some(fields) = settings.as_object_mut() {
            for derived in ["alternative_active", "effective_limit_down", "effective_limit_up", "time_zone"] {
                fields.remove(derived);
            }
        }
        change(&mut settings);
        self.json(Method::PUT, "/settings", Some(&settings)).await?;
        Ok(settings)
    }

    /// Shows or sets how many torrents may download at once (`none` for
    /// any number); the others wait in the order they were added.
    async fn queue(&self, change: Option<&str>) -> Outcome<()> {
        let settings = match change {
            Some(text) => {
                let torrents: u64 = match text {
                    "none" => 0,
                    _ => text.parse().map_err(|_| "the number of downloads at once is a whole number, or `none`")?,
                };
                self.change_settings(|settings| settings["max_downloads"] = torrents.into()).await?
            }
            None => self.json(Method::GET, "/settings", None).await?,
        };
        Self::print_queue(&settings);
        Ok(())
    }

    fn print_queue(settings: &Value) {
        match settings["max_downloads"].as_u64().unwrap_or(0) {
            0 => println!("any number of torrents download at once"),
            torrents => println!("at most {torrents} torrents download at once"),
        }
        match settings["queue_stalled_minutes"].as_u64().unwrap_or(0) {
            0 => println!("a download that receives nothing keeps its place"),
            minutes => println!("a download that receives nothing for {minutes} minutes gives up its place until data comes"),
        }
    }

    /// Sets after how many minutes without data a download gives up its
    /// place among those allowed at once, or never (`none`).
    async fn queue_stalled(&self, minutes: &str) -> Outcome<()> {
        let minutes = match minutes {
            "none" => 0,
            text => text.parse::<u32>().map_err(|_| "give whole minutes, or `none`")?,
        };
        let settings = self.change_settings(|settings| settings["queue_stalled_minutes"] = minutes.into()).await?;
        Self::print_queue(&settings);
        Ok(())
    }

    /// Shows or sets when torrents stop seeding unless they say otherwise:
    /// at a ratio, after a time, or never (`none`).
    async fn seed_limits(&self, change: Option<(&str, &str)>) -> Outcome<()> {
        let settings = match change {
            Some((ratio, minutes)) => {
                let general = |text: &str, scale: f64| match text {
                    "default" => Err("the general limits have no default to fall back to; use `none`".into()),
                    _ => seed_limit(text, scale),
                };
                let (ratio, minutes) = (general(ratio, 100.0)?, general(minutes, 1.0)?);
                self.change_settings(|settings| (settings["seed_ratio_percent"], settings["seed_minutes"]) = (ratio, minutes)).await?
            }
            None => self.json(Method::GET, "/settings", None).await?,
        };
        Self::print_seed_limits(&settings);
        Ok(())
    }

    fn print_seed_limits(settings: &serde_json::Value) {
        let (ratio, minutes) = (settings["seed_ratio_percent"].as_u64().unwrap_or(0), settings["seed_minutes"].as_u64().unwrap_or(0));
        let idle = settings["seed_idle_minutes"].as_u64().unwrap_or(0);
        println!("ratio     {}", if ratio == 0 { "no limit".to_owned() } else { format!("{:.2}", ratio as f64 / 100.0) });
        println!("time      {}", if minutes == 0 { "no limit".to_owned() } else { format!("{minutes} min") });
        println!("unused    {}", if idle == 0 { "no limit".to_owned() } else { format!("{idle} min without sending") });
        println!("then      {}", settings["seed_action"].as_str().unwrap_or("stop").replace('_', " "));
    }

    /// Sets after how many minutes of seeding without sending a torrent stops.
    async fn seed_idle(&self, minutes: &str) -> Outcome<()> {
        let minutes = match minutes {
            "none" => 0,
            text => text.parse::<u32>().map_err(|_| "give whole minutes, or `none`")?,
        };
        let settings = self.change_settings(|settings| settings["seed_idle_minutes"] = minutes.into()).await?;
        Self::print_seed_limits(&settings);
        Ok(())
    }

    /// Sets what is done with a torrent that reaches a seeding limit.
    async fn seed_action(&self, action: &str) -> Outcome<()> {
        let action = action.replace('-', "_");
        let settings = self.change_settings(|settings| settings["seed_action"] = action.into()).await?;
        Self::print_seed_limits(&settings);
        Ok(())
    }

    /// Shows the alternative rates, switches them on or off, or sets them
    /// (in KiB per second, zero for none). Their schedule is left alone.
    async fn alternative(&self, change: &[&str]) -> Outcome<()> {
        let parse = |text: &str| -> Outcome<u64> {
            let kib: u64 = text.parse().map_err(|_| "the alternative rates are switched `on` or `off`, or set as two whole numbers of KiB per second")?;
            Ok(kib.saturating_mul(1024))
        };
        let settings = match *change {
            [] => self.json(Method::GET, "/settings", None).await?,
            ["on"] => self.change_settings(|settings| settings["alternative"]["enabled"] = true.into()).await?,
            ["off"] => self.change_settings(|settings| settings["alternative"]["enabled"] = false.into()).await?,
            [down, up] => {
                let (down, up) = (parse(down)?, parse(up)?);
                self.change_settings(|settings| (settings["alternative"]["limit_down"], settings["alternative"]["limit_up"]) = (down.into(), up.into())).await?
            }
            _ => return Err(parse("").unwrap_err()),
        };
        let alternative = &settings["alternative"];
        let limit = |key: &str| rate(alternative[key].as_u64().unwrap_or(0));
        println!("down      {}", limit("limit_down"));
        println!("up        {}", limit("limit_up"));
        println!("switched  {}", if alternative["enabled"] == true { "on" } else { "off" });
        println!("schedule  {}", if alternative["scheduled"] == true { "set (see `alt schedule`)" } else { "none" });
        Ok(())
    }

    /// Sets when the alternative rates apply by themselves: from a time
    /// of day to another (`HH:MM`, in the daemon's time zone), on the
    /// days named, every day if none are; or never (`off`).
    async fn schedule(&self, period: &[&str], add: bool) -> Outcome<()> {
        let time = |text: &str| -> Outcome<u64> {
            let parsed = text.split_once(':').and_then(|(hours, minutes)| Some((hours.parse::<u64>().ok()?, minutes.parse::<u64>().ok()?)));
            match parsed {
                Some((hours, minutes)) if hours < 24 && minutes < 60 => Ok(hours * 60 + minutes),
                _ => Err("a time of day is given as HH:MM, such as 23:30".into()),
            }
        };
        let names = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
        let days = |text: &str| -> Outcome<u64> {
            let mut days = 0;
            for part in text.split(',') {
                days |= match part.to_ascii_lowercase().as_str() {
                    "daily" => 127,
                    "weekdays" => 31,
                    "weekends" => 96,
                    name => {
                        1 << names
                            .iter()
                            .position(|known| *known == name)
                            .ok_or("days are mon, tue, wed, thu, fri, sat, sun, weekdays, weekends or daily, with commas between")?
                    }
                };
            }
            Ok(days)
        };
        let settings = match *period {
            ["off"] => self.change_settings(|settings| settings["alternative"]["scheduled"] = false.into()).await?,
            [from, to] | [from, to, _] => {
                let (from, to, days) = (time(from)?, time(to)?, days(period.get(2).copied().unwrap_or("daily"))?);
                self.change_settings(|settings| {
                    let alternative = &mut settings["alternative"];
                    // A period is added beside those there are, or takes their place.
                    if add && alternative["scheduled"] == true {
                        let mut more = alternative["more"].as_array().cloned().unwrap_or_default();
                        more.push(serde_json::json!({ "from_minute": from, "to_minute": to, "days": days }));
                        alternative["more"] = more.into();
                    } else {
                        (alternative["scheduled"], alternative["from_minute"], alternative["to_minute"], alternative["days"]) =
                            (true.into(), from.into(), to.into(), days.into());
                        alternative["more"] = serde_json::json!([]);
                    }
                })
                .await?
            }
            _ => return Err("the schedule is `off`, or two times of day and optionally the days".into()),
        };
        let alternative = &settings["alternative"];
        if alternative["scheduled"] != true {
            println!("schedule  none");
            return Ok(());
        }
        for period in std::iter::once(alternative).chain(alternative["more"].as_array().into_iter().flatten()) {
            let clock = |key: &str| period[key].as_u64().map_or("?".to_owned(), |minute| format!("{:02}:{:02}", minute / 60, minute % 60));
            let on: Vec<&str> =
                names.iter().enumerate().filter(|(day, _)| period["days"].as_u64().unwrap_or(0) & (1 << day) != 0).map(|(_, name)| *name).collect();
            println!("schedule  {} to {} on {}", clock("from_minute"), clock("to_minute"), if on.len() == 7 { "every day".to_owned() } else { on.join(", ") });
        }
        Ok(())
    }

    /// The addresses and ranges no peer connection is made with.
    /// What the daemon logged since it started, oldest first; with
    /// `warnings`, its warnings and errors alone.
    async fn log(&self, warnings: bool) -> Outcome<()> {
        let lines = self.json(Method::GET, "/log", None).await?;
        let lines = lines.as_array().map(Vec::as_slice).unwrap_or_default();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs());
        let mut shown = 0;
        for line in lines.iter().filter(|line| !warnings || line["level"] != "info") {
            let age = match now.saturating_sub(line["at"].as_u64().unwrap_or(now)) {
                seconds @ ..120 => format!("{seconds} s ago"),
                seconds @ ..7200 => format!("{} min ago", seconds / 60),
                seconds @ ..172_800 => format!("{} h ago", seconds / 3600),
                seconds => format!("{} d ago", seconds / 86_400),
            };
            println!("{age:>11}  {:<7}  {}", line["level"].as_str().unwrap_or("?"), printable(line["text"].as_str().unwrap_or("")));
            shown += 1;
        }
        if shown == 0 {
            println!("{}", if warnings { "no warnings and no errors since the daemon started" } else { "nothing was logged" });
        }
        Ok(())
    }

    async fn bans(&self) -> Outcome<()> {
        let bans = self.json(Method::GET, "/bans", None).await?;
        let bans = bans.as_array().map(Vec::as_slice).unwrap_or_default();
        if bans.is_empty() {
            println!("nothing is banned");
        }
        for ban in bans {
            let lasts = match ban["expires_in"].as_u64() {
                Some(seconds) => format!("for another {} min", seconds.div_ceil(60)),
                None => "until lifted".to_owned(),
            };
            println!("{:<43} {lasts}", printable(ban["address"].as_str().unwrap_or("?")));
        }
        Ok(())
    }

    /// Bans an address or a range such as 192.0.2.0/24, or lifts the ban.
    async fn ban(&self, address: &str, ban: bool) -> Outcome<()> {
        match ban {
            true => self.json(Method::POST, "/bans", Some(&serde_json::json!({ "address": address }))).await?,
            false => {
                // The address is one part of the path, also when it is a range.
                let part: String =
                    address.bytes().map(|b| if b.is_ascii_alphanumeric() || b == b'.' { char::from(b).to_string() } else { format!("%{b:02X}") }).collect();
                self.json(Method::DELETE, &format!("/bans/{part}"), None).await?
            }
        };
        println!("{} {}", if ban { "banned" } else { "no longer banned:" }, printable(address));
        Ok(())
    }

    async fn act(&self, id: &str, action: &str) -> Outcome<()> {
        let id = self.resolve(id).await?;
        self.send(Method::POST, &format!("/torrents/{id}/{action}"), None).await?;
        println!("{action}: {id}");
        Ok(())
    }

    async fn remove(&self, id: &str, delete_data: bool) -> Outcome<()> {
        let id = self.resolve(id).await?;
        self.send(Method::DELETE, &format!("/torrents/{id}?delete_data={delete_data}"), None).await?;
        println!("removed {id}{}", if delete_data { " and its data" } else { "" });
        Ok(())
    }
}

/// Names come from torrents: control characters must not reach the terminal.
fn printable(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// What to change about a label's settings.
enum LabelChange<'a> {
    /// KiB per second, down and up.
    Limits(&'a str, &'a str),
    /// `#rrggbb`, or `none`.
    Color(&'a str),
    /// A directory, or `none`.
    Dir(&'a str),
    /// No settings at all.
    Reset,
}

/// A text as one segment of a URL path.
fn encode_segment(text: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
    text.bytes().map(|byte| if plain(byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
}

/// What is done to the files named.
#[derive(Clone, Copy)]
enum Choice {
    Want,
    Skip,
    /// Fetched before the others.
    First,
    /// Fetched in the usual order again.
    Normal,
    /// Fetched after the others.
    Last,
}

/// A seeding limit as typed: a number (a ratio such as `1.5`, or minutes),
/// `none` to seed without that limit, or `default` to follow the general
/// one. `scale` turns the number into what the daemon stores.
fn seed_limit(text: &str, scale: f64) -> Outcome<Value> {
    match text {
        "default" => Ok(Value::Null),
        "none" => Ok(0.into()),
        _ => match text.parse::<f64>() {
            Ok(number) if number > 0.0 && number * scale <= f64::from(u32::MAX) => Ok(((number * scale).round() as u64).max(1).into()),
            _ => Err("a seeding limit is a number above zero, `none` or `default`".into()),
        },
    }
}

/// A size in the largest binary unit that keeps it above one.
fn bytes(count: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{count} B") } else { format!("{value:.2} {}", units[unit]) }
}

fn rate(per_second: u64) -> String {
    if per_second == 0 { "unlimited".to_owned() } else { format!("{}/s", bytes(per_second)) }
}

/// Numbers and ranges as typed: `0,3-5` is 0, 3, 4 and 5.
fn numbers(text: &str) -> Outcome<Vec<u64>> {
    let bad = || format!("file numbers are given like 0,3-5 or as `all`, not as {text:?}");
    let mut found = Vec::new();
    for part in text.split(',') {
        let (from, to) = part.split_once('-').unwrap_or((part, part));
        let (from, to): (u64, u64) = (from.trim().parse().map_err(|_| bad())?, to.trim().parse().map_err(|_| bad())?);
        if from > to || to - from > 100_000 {
            return Err(bad().into());
        }
        found.extend(from..=to);
    }
    Ok(found)
}

fn percent_encode(text: &str) -> String {
    let keep = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte);
    text.bytes().map(|byte| if keep(byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
}
