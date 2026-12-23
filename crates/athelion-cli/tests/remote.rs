//! `athelion remote` against a stand-in for the daemon's API.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const TOKEN: &str = "mock-token-12345";
const FIRST: &str = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
const SECOND: &str = "aaaa2222aaaa2222aaaa2222aaaa2222aaaa2222";

const SETTINGS: &str = r#"{"limit_down":0,"limit_up":51200,"seed_ratio_percent":0,"seed_minutes":0,
    "alternative":{"limit_down":1,"limit_up":2,"enabled":false,"scheduled":false,"from_minute":0,"to_minute":0,"days":127},
    "alternative_active":false,"effective_limit_down":0,"effective_limit_up":51200,"time_zone":"UTC"}"#;
const DETAIL: &str = r#"{"id":"aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111","name":"first","state":"downloading","finished":false,
    "size":3145728,"wanted":2097152,"left":1048576,"downloaded":1048576,"uploaded":0,"peers":1,"label":"mock","error":null,
    "download_dir":"/srv/mock","trackers":[["http://tracker.test/announce","http://backup.test/announce"],["udp://third.test:6969/announce"]],
    "files":[{"index":0,"path":"first/a.bin","size":1048576,"done":1048576,"wanted":true,"high":true},
             {"index":1,"path":"first/b\u001b.bin","size":1048576,"done":0,"wanted":true,"high":false},
             {"index":3,"path":"first/c.bin","size":1048576,"done":0,"wanted":false,"high":false}],
    "options":{"sequential":false,"limit_down":0,"limit_up":0,"seed_ratio_percent":null,"seed_minutes":50}}"#;

/// One request as the stand-in saw it: method, path with query, and body.
type Seen = (String, String, Vec<u8>);

/// Serves canned answers and notes what was asked. Returns its address.
fn daemon(seen: Arc<Mutex<Vec<Seen>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap() == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&request).into_owned();
            let header = |name: &str| {
                head.lines().find_map(|line| line.split_once(": ").filter(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.trim().to_owned()))
            };
            let mut body = vec![0u8; header("content-length").and_then(|length| length.parse().ok()).unwrap_or(0)];
            stream.read_exact(&mut body).unwrap();
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let (method, path) = (first.next().unwrap_or_default().to_owned(), first.next().unwrap_or_default().to_owned());

            let torrents = format!(
                r#"[{{"id":"{SECOND}","name":"second \u001b[31mred","state":"seeding","finished":true,"wanted":100,"left":0,"added_at":2}},
                    {{"id":"{FIRST}","name":"first","state":"downloading","finished":false,"wanted":200,"left":150,"added_at":1}}]"#
            );
            let status = r#"{"version":"9.9.9","peer_port":6881,"mapped_port":40123,"reached_ipv4_secs":185,"reached_ipv6_secs":null,"dht_nodes":42,"local_discovery":false,"torrents":2,"peers":7}"#;
            let (code, answer): (&str, String) = if header("authorization").as_deref() != Some(&format!("Bearer {TOKEN}")) {
                ("401 Unauthorized", r#"{"error":"unauthorized"}"#.into())
            } else {
                match (method.as_str(), path.as_str()) {
                    ("GET", "/api/v1/torrents") => ("200 OK", torrents),
                    ("GET", "/api/v1/status") => ("200 OK", status.into()),
                    ("GET", "/api/v1/settings") => ("200 OK", SETTINGS.into()),
                    ("GET", "/api/v1/bans") => (
                        "200 OK",
                        r#"[{"address":"192.0.2.9","permanent":false,"expires_in":3000},{"address":"198.51.100.0/24","permanent":true,"expires_in":null}]"#
                            .into(),
                    ),
                    ("GET", path) if path.ends_with("/peers") => (
                        "200 OK",
                        r#"[{"address":"192.0.2.7:6881","client":"Mock\u0007 1.0","outgoing":true,"progress":0.5,"downloaded":2048,"uploaded":0}]"#.into(),
                    ),
                    ("GET", path) if path.ends_with("/file") => ("200 OK", "d4:infod4:name4:mockee".into()),
                    ("GET", path) if path.ends_with("/web-seeds") => {
                        ("200 OK", r#"[{"url":"https://mirror.test/data/","state":"fetching","pieces":4,"bytes":3072}]"#.into())
                    }
                    ("GET", "/api/v1/log") => {
                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                        let lines = format!(
                            r#"[{{"at":{},"level":"info","text":"API ready listen=127.0.0.1:8080"}},{{"at":{},"level":"warning","text":"a mock\u001b[31m warning"}}]"#,
                            now - 7300,
                            now - 5
                        );
                        ("200 OK", lines)
                    }
                    ("GET", "/api/v1/locations") => ("200 OK", r#"{"default":"/srv/mock","allowed":["/srv/other"]}"#.into()),
                    ("GET", path) if path.ends_with("/trackers") => {
                        ("200 OK", r#"[{"url":"http://tracker.test/announce","tier":0,"state":"working","error":null,"seeders":3,"leechers":null}]"#.into())
                    }
                    ("GET", path) if path == format!("/api/v1/torrents/{FIRST}") => ("200 OK", DETAIL.into()),
                    ("PUT", _) => ("204 No Content", String::new()),
                    ("POST", path) if path.ends_with("/recheck") => ("409 Conflict", r#"{"error":"the torrent's data is being moved"}"#.into()),
                    ("POST", path) if path.starts_with("/api/v1/torrents/magnet") || path.starts_with("/api/v1/torrents?") || path == "/api/v1/torrents" => {
                        ("201 Created", format!(r#"{{"id":"{FIRST}"}}"#))
                    }
                    ("POST" | "DELETE", _) => ("204 No Content", String::new()),
                    _ => ("404 Not Found", r#"{"error":"not found"}"#.into()),
                }
            };
            seen.lock().unwrap().push((method, path, body));
            let reply = format!("HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len());
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });
    url
}

/// The CLI as a command. Built for another architecture, it is started
/// through the emulator named in `ATHELION_TEST_RUNNER` (program and
/// arguments, separated by spaces), as cargo starts the tests themselves.
fn cli() -> Command {
    let binary = env!("CARGO_BIN_EXE_athelion");
    let runner = std::env::var("ATHELION_TEST_RUNNER").unwrap_or_default();
    let mut words = runner.split_whitespace();
    match words.next() {
        Some(program) => {
            let mut command = Command::new(program);
            command.args(words).arg(binary);
            command
        }
        None => Command::new(binary),
    }
}

fn athelion(url: &str, token: Option<&str>, args: &[&str]) -> Output {
    let mut command = cli();
    command.arg("remote").args(args).env("ATHELION_URL", url);
    command.env_remove("ATHELION_TOKEN").env_remove("ATHELION_TOKEN_FILE").env_remove("ATHELION_CA_FILE");
    if let Some(token) = token {
        command.env("ATHELION_TOKEN", token);
    }
    command.output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn lists_and_reports_status() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = daemon(seen.clone());

    let listed = athelion(&url, Some(TOKEN), &["list"]);
    assert!(listed.status.success(), "{}", text(&listed.stderr));
    let out = text(&listed.stdout);
    let lines: Vec<&str> = out.lines().collect();
    // Oldest first, with the progress of what is wanted; a stopped seed reads as finished.
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].starts_with("aaaa1111aaaa") && lines[0].contains(" 25.0%") && lines[0].contains("downloading") && lines[0].ends_with("first"), "{out}");
    assert!(lines[1].contains("100.0%") && lines[1].contains("finished"), "{out}");
    // A name cannot send control characters to the terminal.
    assert!(!out.contains('\u{1b}') && lines[1].ends_with("second ?[31mred"), "{out}");

    let json = athelion(&url, Some(TOKEN), &["list", "--json"]);
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(parsed.as_array().map(Vec::len), Some(2));
    assert_eq!(parsed[0]["id"], FIRST);

    let status = text(&athelion(&url, Some(TOKEN), &["status"]).stdout);
    for expected in [
        "version          9.9.9",
        "peer port        6881",
        "public port      40123",
        "reached          IPv4 3 min ago, IPv6 not yet",
        "connections      7",
        "DHT              42 nodes",
        "local discovery  off",
    ] {
        assert!(status.contains(expected), "missing {expected:?} in {status}");
    }

    // The log, oldest first, with how long ago each line was written;
    // what a line holds cannot send control characters to the terminal.
    let log = text(&athelion(&url, Some(TOKEN), &["log"]).stdout);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "{log}");
    assert!(lines[0].trim_start().starts_with("2 h ago  info ") && lines[0].ends_with("API ready listen=127.0.0.1:8080"), "{log}");
    assert!(lines[1].contains(" s ago  warning") && lines[1].ends_with("a mock?[31m warning"), "{log}");
    let warnings = text(&athelion(&url, Some(TOKEN), &["log", "--warnings"]).stdout);
    assert!(warnings.lines().count() == 1 && warnings.contains("a mock"), "{warnings}");
    assert!(seen.lock().unwrap().iter().all(|(method, ..)| method == "GET"));
}

#[test]
fn acts_on_torrents_named_by_the_start_of_their_identifier() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = daemon(seen.clone());
    let asked = |method: &str, path: &str| seen.lock().unwrap().iter().any(|(m, p, _)| m == method && p == path);

    let paused = athelion(&url, Some(TOKEN), &["pause", "AAAA1"]);
    assert!(paused.status.success(), "{}", text(&paused.stderr));
    assert_eq!(text(&paused.stdout).trim(), format!("pause: {FIRST}"));
    assert!(asked("POST", &format!("/api/v1/torrents/{FIRST}/pause")));

    assert!(athelion(&url, Some(TOKEN), &["resume", SECOND]).status.success());
    assert!(asked("POST", &format!("/api/v1/torrents/{SECOND}/resume")));

    let removed = athelion(&url, Some(TOKEN), &["remove", "aaaa2", "--delete-data"]);
    assert_eq!(text(&removed.stdout).trim(), format!("removed {SECOND} and its data"));
    assert!(asked("DELETE", &format!("/api/v1/torrents/{SECOND}?delete_data=true")));
    assert!(athelion(&url, Some(TOKEN), &["remove", "aaaa1"]).status.success());
    assert!(asked("DELETE", &format!("/api/v1/torrents/{FIRST}?delete_data=false")));

    // Nothing is done when the name is too short, fits several torrents or fits none.
    let before = seen.lock().unwrap().iter().filter(|(method, ..)| method != "GET").count();
    for (id, expected) in [("aaa", "at least the first four"), ("aaaa", "several torrents"), ("bbbb", "no torrent"), ("zzzz", "at least the first four")] {
        let refused = athelion(&url, Some(TOKEN), &["pause", id]);
        assert!(!refused.status.success() && text(&refused.stderr).contains(expected), "{id}: {}", text(&refused.stderr));
    }
    assert_eq!(seen.lock().unwrap().iter().filter(|(method, ..)| method != "GET").count(), before);

    // The daemon's own words are passed on.
    let refused = athelion(&url, Some(TOKEN), &["recheck", "aaaa1"]);
    assert!(!refused.status.success() && text(&refused.stderr).contains("the torrent's data is being moved"), "{}", text(&refused.stderr));
}

#[test]
fn adds_files_and_links() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = daemon(seen.clone());
    let dir = std::env::temp_dir().join(format!("athelion-cli-remote-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mock.torrent");
    std::fs::write(&file, b"d4:infod4:name4:mockee").unwrap();

    let added = athelion(&url, Some(TOKEN), &["add", file.to_str().unwrap(), "/srv/mock data"]);
    assert!(added.status.success(), "{}", text(&added.stderr));
    assert_eq!(text(&added.stdout).trim(), format!("added {FIRST}"));
    let link = "magnet:?xt=urn:btih:aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
    assert!(athelion(&url, Some(TOKEN), &["add", link]).status.success());

    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests[0], ("POST".to_owned(), "/api/v1/torrents?download_dir=/srv/mock%20data".to_owned(), b"d4:infod4:name4:mockee".to_vec()));
    assert_eq!((requests[1].0.as_str(), requests[1].1.as_str()), ("POST", "/api/v1/torrents/magnet"));
    let body: serde_json::Value = serde_json::from_slice(&requests[1].2).unwrap();
    assert_eq!((body["uri"].as_str(), body["download_dir"].is_null(), body["paused"].as_bool()), (Some(link), true, Some(false)));

    // Added without starting, wherever the flag stands.
    assert!(athelion(&url, Some(TOKEN), &["add", "--paused", file.to_str().unwrap()]).status.success());
    assert!(athelion(&url, Some(TOKEN), &["add", file.to_str().unwrap(), "/srv/mock", "--paused"]).status.success());
    assert!(athelion(&url, Some(TOKEN), &["add", link, "--paused"]).status.success());
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests[2].1, "/api/v1/torrents?paused=true");
    assert_eq!(requests[3].1, "/api/v1/torrents?download_dir=/srv/mock&paused=true");
    let body: serde_json::Value = serde_json::from_slice(&requests[4].2).unwrap();
    assert_eq!(body["paused"].as_bool(), Some(true));
    assert!(!athelion(&url, Some(TOKEN), &["add", "--paused"]).status.success());

    let missing = athelion(&url, Some(TOKEN), &["add", dir.join("absent.torrent").to_str().unwrap()]);
    assert!(!missing.status.success());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guards_the_token() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = daemon(seen.clone());

    let refused = athelion(&url, Some("another-token"), &["list"]);
    assert!(!refused.status.success() && text(&refused.stderr).contains("does not accept the token"), "{}", text(&refused.stderr));
    let none = athelion(&url, None, &["list"]);
    assert!(!none.status.success() && text(&none.stderr).contains("ATHELION_TOKEN_FILE"), "{}", text(&none.stderr));

    // A token in a file, as written by an editor with a line end.
    let path = std::env::temp_dir().join(format!("athelion-cli-token-{}", std::process::id()));
    std::fs::write(&path, format!("{TOKEN}\n")).unwrap();
    let mut command = cli();
    command.args(["remote", "list"]).env("ATHELION_URL", &url).env("ATHELION_TOKEN_FILE", &path).env_remove("ATHELION_TOKEN");
    assert!(command.output().unwrap().status.success());
    std::fs::remove_file(path).unwrap();

    // The token is not sent in the clear to another host: nothing is even tried.
    let before = seen.lock().unwrap().len();
    for elsewhere in ["http://192.0.2.1:9", "http://127.0.0.1.example.test", "http://localhost.example.test:8080", "ftp://127.0.0.1"] {
        let refused = athelion(elsewhere, Some(TOKEN), &["list"]);
        assert!(!refused.status.success() && text(&refused.stderr).contains("https://"), "{elsewhere}: {}", text(&refused.stderr));
    }
    assert_eq!(seen.lock().unwrap().len(), before);

    let unknown = athelion(&url, Some(TOKEN), &["frobnicate"]);
    assert!(!unknown.status.success() && text(&unknown.stderr).contains("unknown remote command"));
}

#[test]
fn shows_and_changes_one_torrent() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = daemon(seen.clone());
    let run = |args: &[&str]| athelion(&url, Some(TOKEN), args);
    let sent = |path: &str| -> serde_json::Value {
        let seen = seen.lock().unwrap();
        let (_, _, body) = seen.iter().rev().find(|(method, asked, _)| method == "PUT" && asked == path).unwrap_or_else(|| panic!("no PUT {path}"));
        serde_json::from_slice(body).unwrap()
    };
    let torrent = |rest: &str| format!("/api/v1/torrents/{FIRST}{rest}");

    let shown = text(&run(&["show", "aaaa1"]).stdout);
    for expected in [
        "name        first",
        "directory   /srv/mock",
        "label       mock",
        "left        1.00 MiB of 2.00 MiB wanted",
        "files       2 of 3 wanted",
        "limits      down unlimited, up unlimited",
    ] {
        assert!(shown.contains(expected), "missing {expected:?} in {shown}");
    }
    let raw: serde_json::Value = serde_json::from_slice(&run(&["show", "aaaa1", "--json"]).stdout).unwrap();
    assert_eq!(raw["download_dir"], "/srv/mock");

    let files = text(&run(&["files", "aaaa1"]).stdout);
    let lines: Vec<&str> = files.lines().collect();
    assert_eq!(lines.len(), 3, "{files}");
    assert!(lines[0].contains("first") && lines[0].contains("100.0%") && lines[0].ends_with("first/a.bin"), "{files}");
    assert!(lines[2].trim_start().starts_with("3  skip") && !files.contains('\u{1b}'), "{files}");

    // Selecting leaves the other files, and the priority of those kept, as they were.
    assert_eq!(text(&run(&["want", "aaaa1", "3"]).stdout).trim(), "3 of 3 files wanted, 1 of them first and 0 last");
    assert_eq!(sent(&torrent("/files")), serde_json::json!({ "unwanted": [], "high": [0], "low": [] }));
    assert_eq!(text(&run(&["skip", "aaaa1", "0-1"]).stdout).trim(), "0 of 3 files wanted, 0 of them first and 0 last");
    assert_eq!(sent(&torrent("/files")), serde_json::json!({ "unwanted": [0, 1, 3], "high": [], "low": [] }));
    // Fetching a file first also selects it; `normal` only takes the priority away.
    run(&["first", "aaaa1", "3"]);
    assert_eq!(sent(&torrent("/files")), serde_json::json!({ "unwanted": [], "high": [0, 3], "low": [] }));
    // Fetching a file last selects it too, and takes it out of the first.
    run(&["last", "aaaa1", "0,3"]);
    assert_eq!(sent(&torrent("/files")), serde_json::json!({ "unwanted": [], "high": [], "low": [0, 3] }));
    run(&["normal", "aaaa1", "all"]);
    assert_eq!(sent(&torrent("/files")), serde_json::json!({ "unwanted": [3], "high": [], "low": [] }));
    run(&["skip", "aaaa1", "all"]);
    assert_eq!(sent(&torrent("/files"))["unwanted"], serde_json::json!([0, 1, 3]));
    let changes = || seen.lock().unwrap().iter().filter(|(method, ..)| method == "PUT").count();
    let before = changes();
    for bad in ["2", "1-0", "x", "0,,1", ""] {
        assert!(!run(&["want", "aaaa1", bad]).status.success(), "{bad:?}");
    }
    assert_eq!(changes(), before);

    let peers = text(&run(&["peers", "aaaa1"]).stdout);
    assert!(peers.contains("50.0%") && peers.contains("out") && peers.contains("2.00 KiB") && peers.contains("Mock? 1.0"), "{peers}");
    let seeds = text(&run(&["web-seeds", "aaaa1"]).stdout);
    assert!(seeds.contains("fetching") && seeds.contains("4 pieces") && seeds.contains("3.00 KiB") && seeds.contains("https://mirror.test/data/"), "{seeds}");
    let places = text(&run(&["locations"]).stdout);
    assert!(places.contains("/srv/mock  (default)") && places.contains("/srv/other"), "{places}");
    // A peer is disconnected by its address, which goes into the path encoded.
    assert!(run(&["disconnect", "aaaa1", "192.0.2.7:6881"]).status.success());
    assert!(seen.lock().unwrap().iter().any(|(method, path, _)| method == "DELETE" && *path == torrent("/peers/192.0.2.7%3A6881")));
    assert!(!run(&["disconnect", "aaaa1", "not an address"]).status.success());
    let trackers = text(&run(&["trackers", "aaaa1"]).stdout);
    assert!(trackers.contains("tier 0  working") && trackers.contains("seeds     3") && trackers.contains("leechers     -"), "{trackers}");

    // A tracker is added as a tier of its own and removed from wherever it is.
    assert!(run(&["tracker-add", "aaaa1", "http://new.test/announce"]).status.success());
    assert_eq!(sent(&torrent("/trackers"))["tiers"][2], serde_json::json!(["http://new.test/announce"]));
    // With a number it joins that tier, which must be there.
    assert!(run(&["tracker-add", "aaaa1", "http://new.test/announce", "2"]).status.success());
    assert_eq!(sent(&torrent("/trackers"))["tiers"][1], serde_json::json!(["udp://third.test:6969/announce", "http://new.test/announce"]));
    assert!(!run(&["tracker-add", "aaaa1", "http://new.test/announce", "3"]).status.success());
    assert!(!run(&["tracker-add", "aaaa1", "http://new.test/announce", "0"]).status.success());
    assert!(run(&["tracker-remove", "aaaa1", "http://tracker.test/announce"]).status.success());
    let tiers = serde_json::json!([["http://backup.test/announce"], ["udp://third.test:6969/announce"]]);
    assert_eq!(sent(&torrent("/trackers"))["tiers"], tiers);
    assert!(run(&["tracker-remove", "aaaa1", "udp://third.test:6969/announce"]).status.success());
    assert_eq!(sent(&torrent("/trackers"))["tiers"].as_array().map(Vec::len), Some(1));
    assert!(!run(&["tracker-add", "aaaa1", "http://backup.test/announce"]).status.success());
    assert!(!run(&["tracker-remove", "aaaa1", "http://absent.test/announce"]).status.success());
    // The whole list at once, in the order and tiers of a file.
    let list = std::env::temp_dir().join(format!("athelion-remote-trackers-{}", std::process::id()));
    std::fs::write(&list, "udp://third.test:6969/announce\n\n\nhttp://tracker.test/announce\n  http://backup.test/announce  \n").unwrap();
    assert!(run(&["trackers-set", "aaaa1", list.to_str().unwrap()]).status.success());
    let tiers = serde_json::json!([["udp://third.test:6969/announce"], ["http://tracker.test/announce", "http://backup.test/announce"]]);
    assert_eq!(sent(&torrent("/trackers"))["tiers"], tiers);
    std::fs::remove_file(&list).unwrap();
    assert!(!run(&["trackers-set", "aaaa1", list.to_str().unwrap()]).status.success());

    assert!(run(&["label", "aaaa1", "new label"]).status.success());
    assert_eq!(sent(&torrent("/label")), serde_json::json!({ "label": "new label" }));
    assert!(run(&["label", "aaaa1"]).status.success());
    assert_eq!(sent(&torrent("/label")), serde_json::json!({ "label": null }));
    assert!(run(&["move", "aaaa1", "/srv/elsewhere"]).status.success());
    assert_eq!(sent(&torrent("/location")), serde_json::json!({ "download_dir": "/srv/elsewhere" }));

    // Limits are given in KiB per second; the other options stay.
    assert_eq!(text(&run(&["limit", "aaaa1", "100", "0"]).stdout).trim(), "down 100.00 KiB/s, up unlimited");
    let options = serde_json::json!({ "sequential": false, "limit_down": 102400, "limit_up": 0, "seed_ratio_percent": null, "seed_minutes": 50 });
    assert_eq!(sent(&torrent("/options")), options);
    // Single options: the order of pieces and the seeding limits.
    assert!(run(&["order", "aaaa1", "sequential"]).status.success());
    assert_eq!((sent(&torrent("/options"))["sequential"].as_bool(), sent(&torrent("/options"))["seed_minutes"].as_u64()), (Some(true), Some(50)));
    assert!(run(&["seed-ratio", "aaaa1", "1.5"]).status.success());
    assert_eq!(sent(&torrent("/options"))["seed_ratio_percent"], 150);
    assert!(run(&["seed-time", "aaaa1", "none"]).status.success());
    assert_eq!(sent(&torrent("/options"))["seed_minutes"], 0);
    assert!(run(&["seed-time", "aaaa1", "default"]).status.success());
    assert!(sent(&torrent("/options"))["seed_minutes"].is_null());
    assert!(!run(&["seed-ratio", "aaaa1", "-1"]).status.success() && !run(&["order", "aaaa1", "random"]).status.success());
    let limits = text(&run(&["limits"]).stdout);
    assert!(limits.contains("down      unlimited") && limits.contains("up        50.00 KiB/s"), "{limits}");
    assert!(run(&["limits", "2048", "512"]).status.success());
    let settings = sent("/api/v1/settings");
    assert_eq!((settings["limit_down"].as_u64(), settings["limit_up"].as_u64()), (Some(2097152), Some(524288)));
    // The rest is sent back as it came, without what the daemon derives.
    assert_eq!(settings["alternative"]["days"], 127);
    assert!(settings.get("time_zone").is_none() && settings.get("alternative_active").is_none(), "{settings}");
    assert!(!run(&["limits", "fast", "0"]).status.success());

    // The general seeding limits and the alternative rates: what is not
    // named stays as it came.
    let shown = text(&run(&["seed-limits"]).stdout);
    assert!(shown.contains("ratio     no limit") && shown.contains("time      no limit"), "{shown}");
    let set = text(&run(&["seed-limits", "2", "none"]).stdout);
    assert!(set.contains("ratio     2.00"), "{set}");
    let settings = sent("/api/v1/settings");
    assert_eq!((settings["seed_ratio_percent"].as_u64(), settings["seed_minutes"].as_u64(), settings["limit_up"].as_u64()), (Some(200), Some(0), Some(51200)));
    assert!(!run(&["seed-limits", "default", "none"]).status.success());
    let alternative = text(&run(&["alt"]).stdout);
    assert!(alternative.contains("switched  off") && alternative.contains("up        2 B/s"), "{alternative}");
    assert!(text(&run(&["alt", "on"]).stdout).contains("switched  on"));
    assert_eq!(
        sent("/api/v1/settings")["alternative"],
        serde_json::json!({"limit_down":1,"limit_up":2,"enabled":true,"scheduled":false,"from_minute":0,"to_minute":0,"days":127})
    );
    assert!(run(&["alt", "100", "0"]).status.success());
    let settings = sent("/api/v1/settings");
    assert_eq!(
        (settings["alternative"]["limit_down"].as_u64(), settings["alternative"]["limit_up"].as_u64(), settings["alternative"]["enabled"].as_bool()),
        (Some(102400), Some(0), Some(false))
    );
    assert!(!run(&["alt", "sometimes"]).status.success() && !run(&["alt", "1", "2", "3"]).status.success());

    // The torrent file is saved where asked, and never over another file.
    let saved = std::env::temp_dir().join(format!("athelion-remote-export-{}.torrent", std::process::id()));
    let _ = std::fs::remove_file(&saved);
    assert!(run(&["export", "aaaa1", saved.to_str().unwrap()]).status.success());
    assert_eq!(std::fs::read(&saved).unwrap(), b"d4:infod4:name4:mockee");
    assert!(!run(&["export", "aaaa1", saved.to_str().unwrap()]).status.success());
    std::fs::remove_file(&saved).unwrap();

    // The schedule of the alternative rates, and the rest left alone.
    let set = text(&run(&["alt", "schedule", "23:30", "06:00", "weekdays,sun"]).stdout);
    assert!(set.contains("schedule  23:30 to 06:00 on mon, tue, wed, thu, fri, sun"), "{set}");
    let alternative = &sent("/api/v1/settings")["alternative"];
    assert_eq!(
        *alternative,
        serde_json::json!({"limit_down":1,"limit_up":2,"enabled":false,"scheduled":true,"from_minute":1410,"to_minute":360,"days":95,"more":[]})
    );
    assert!(text(&run(&["alt", "schedule", "1:05", "2:00"]).stdout).contains("01:05 to 02:00 on every day"));
    assert!(text(&run(&["alt", "schedule", "off"]).stdout).contains("schedule  none"));
    assert_eq!(sent("/api/v1/settings")["alternative"]["scheduled"], false);
    for bad in [&["alt", "schedule", "24:00", "06:00"][..], &["alt", "schedule", "23:30", "06:00", "someday"], &["alt", "schedule", "noon"]] {
        assert!(!run(bad).status.success(), "{bad:?}");
    }

    // Bans: a range is one part of the address it is lifted at.
    let bans = text(&run(&["bans"]).stdout);
    assert!(bans.contains("192.0.2.9") && bans.contains("for another 50 min") && bans.contains("198.51.100.0/24") && bans.contains("until lifted"), "{bans}");
    assert!(run(&["ban", "203.0.113.0/24"]).status.success());
    let posted = seen.lock().unwrap().iter().rev().find(|(method, path, _)| method == "POST" && path == "/api/v1/bans").map(|(_, _, body)| body.clone());
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&posted.expect("no POST /api/v1/bans")).unwrap()["address"], "203.0.113.0/24");
    assert!(run(&["unban", "203.0.113.0/24"]).status.success());
    assert!(seen.lock().unwrap().iter().any(|(method, path, _)| method == "DELETE" && path == "/api/v1/bans/203.0.113.0%2F24"));
}
