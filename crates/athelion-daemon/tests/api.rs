//! Exercises the HTTP API of a daemon running on a loopback port.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use athelion_core::metainfo::Metainfo;
use athelion_core::session::{Session, Settings};
use athelion_core::torrent::Options;
use athelion_core::tracker::Policy;
use athelion_daemon::api::{self, AppState};
use athelion_daemon::auth;
use athelion_daemon::db::{Db, Source};
use athelion_daemon::manager::{Locations, Manager};
use reqwest::{Client, Method, Response, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PASSWORD: &str = "correct horse battery staple";
/// A single-file torrent named `hello`; its piece hash matches no data, so
/// it never completes.
const TORRENT: &[u8] = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee";

struct Daemon {
    addr: SocketAddr,
    /// Woken when the API asks for the daemon to start anew.
    restart: Arc<tokio::sync::Notify>,
    db: Arc<Db>,
    dir: PathBuf,
    http: Client,
}

impl Daemon {
    async fn start(name: &str) -> Self {
        Self::start_with(name, Settings::default()).await
    }

    async fn start_with(name: &str, settings: Settings) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
        db.set_password_hash(&auth::hash_password(PASSWORD)).unwrap();
        let manager = Self::manager_with(&db, &dir, settings).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // The tests reach the API from loopback, which stands in for a reverse proxy.
        let restart = Arc::new(tokio::sync::Notify::new());
        let network = athelion_daemon::config::Config::load_str("state_dir = '/a'\ndownload_dir = '/b'").unwrap().network();
        let control =
            api::NetworkControl { file: network, running: Arc::new(std::sync::Mutex::new(network)), listen: [127, 0, 0, 1].into(), restart: restart.clone() };
        let state = AppState::new(manager, db.clone(), false).with_trusted_proxies(vec![[127, 0, 0, 1].into()]).with_network(control);
        let app = api::router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Daemon { addr, restart, db, dir, http: Client::new() }
    }

    async fn manager(db: &Arc<Db>, dir: &Path) -> Arc<Manager> {
        Self::manager_with(db, dir, Settings::default()).await
    }

    async fn manager_with(db: &Arc<Db>, dir: &Path, settings: Settings) -> Arc<Manager> {
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
        let locations = Locations { default: dir.join("downloads"), allowed: vec![dir.join("elsewhere")], incomplete: None };
        let manager = Manager::load(session, db.clone(), locations).await.unwrap();
        let ticking = manager.clone();
        tokio::spawn(async move {
            loop {
                ticking.tick().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        manager
    }

    async fn send(&self, method: Method, path: &str, cookie: &str, body: Vec<u8>) -> Response {
        let url = format!("http://{}/api/v1{path}", self.addr);
        self.http.request(method, url).header("Cookie", cookie).body(body).send().await.unwrap()
    }

    async fn post_json(&self, path: &str, cookie: &str, body: serde_json::Value) -> Response {
        let url = format!("http://{}/api/v1{path}", self.addr);
        let request = self.http.post(url).header("Cookie", cookie).header("Content-Type", "application/json");
        request.body(body.to_string()).send().await.unwrap()
    }

    /// Logs in and gives the session cookie.
    async fn session(&self) -> String {
        let response = self.login(PASSWORD).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let set_cookie = response.headers().get("set-cookie").unwrap().to_str().unwrap().to_owned();
        set_cookie.split(';').next().unwrap().to_owned()
    }

    async fn login(&self, password: &str) -> Response {
        let body = format!(r#"{{"password":"{password}"}}"#);
        let url = format!("http://{}/api/v1/login", self.addr);
        self.http.post(url).header("Content-Type", "application/json").body(body).send().await.unwrap()
    }

    async fn json(&self, path: &str, cookie: &str) -> serde_json::Value {
        let response = self.send(Method::GET, path, cookie, Vec::new()).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {path}");
        serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
    }

    /// Polls the torrent list until the first torrent reaches `state`.
    async fn wait_for_state(&self, cookie: &str, state: &str) {
        for _ in 0..300 {
            if self.json("/torrents", cookie).await[0]["state"] == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("torrent never reached state {state}");
    }
}

/// A move of data that a crash or a shutdown cut short is finished when
/// the daemon starts, before the torrent runs.
#[tokio::test(flavor = "multi_thread")]
async fn finishes_a_move_that_was_cut_short() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("finishes_a_move_that_was_cut_short-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (from, to) = (dir.join("elsewhere/sub"), dir.join("downloads/moved"));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::create_dir_all(&to).unwrap();
    // The five bytes "hello", with their true hash.
    let mut torrent = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    torrent.extend_from_slice(b"ee");
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    // As a kill left it: the copy is whole, the original not yet deleted,
    // and the record says where the data was going.
    std::fs::write(from.join("hello"), b"hello").unwrap();
    std::fs::write(to.join("hello"), b"hello").unwrap();
    let record = serde_json::json!({ "paused": false, "added_at": 1, "download_dir": from, "moving_to": to });
    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    db.put_torrent(&meta.info_hash, &torrent, &serde_json::from_value(record).unwrap()).unwrap();

    let manager = Daemon::manager(&db, &dir).await;
    let mut settled = false;
    for _ in 0..300 {
        let detail = manager.detail(&meta.info_hash).unwrap();
        if detail.download_dir == to && detail.summary.state == "seeding" {
            settled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(settled, "{:?}", manager.detail(&meta.info_hash).map(|detail| (detail.download_dir, detail.summary.state, detail.summary.error)));
    assert_eq!(std::fs::read(to.join("hello")).unwrap(), b"hello");
    assert!(!from.join("hello").exists() && !from.exists(), "the place it left is cleared");
    // (The record follows what is shown by a moment.)
    let mut stored = db.torrents().unwrap();
    for _ in 0..600 {
        if stored[0].record.moving_to.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        stored = db.torrents().unwrap();
    }
    assert_eq!((stored[0].record.download_dir.clone(), stored[0].record.moving_to.clone()), (to, None));
}

/// Files and directories of a torrent are given other paths: the data
/// goes along on disk, nothing is replaced, and the torrent goes on
/// without a check.
#[tokio::test(flavor = "multi_thread")]
async fn renames_files_and_directories_through_the_api() {
    let daemon = Daemon::start("renames_files_and_directories_through_the_api").await;
    let cookie = &daemon.session().await;
    let downloads = daemon.dir.join("downloads");
    let contents: [(&str, Vec<u8>); 3] = [("a.bin", vec![1u8; 40_000]), ("sub/b.bin", vec![2u8; 20_000]), ("sub/c.bin", vec![3u8; 100])];
    for (path, data) in &contents {
        let path = downloads.join("pack").join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    let torrent = athelion_core::create::create(&downloads.join("pack"), &Default::default(), |_| std::ops::ControlFlow::Continue(())).unwrap().bytes;
    let id = auth::hex(&Metainfo::from_bytes(&torrent).unwrap().info_hash);
    assert_eq!(daemon.send(Method::POST, "/torrents", cookie, torrent).await.status(), StatusCode::CREATED);
    daemon.wait_for_state(cookie, "seeding").await;

    let route = format!("/torrents/{id}/rename");
    let rename = |from: &'static str, to: &'static str| daemon.post_json(&route, cookie, serde_json::json!({ "from": from, "to": to }));
    let paths = || async {
        let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
        detail["files"].as_array().unwrap().iter().map(|file| file["path"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let holds = |path: &str, data: &[u8]| std::fs::read(downloads.join(path)).is_ok_and(|found| found == data);

    // What a check would notice and nothing else does: other content of
    // the same size, written at the same time.
    let small = downloads.join("pack/sub/c.bin");
    let written = std::fs::metadata(&small).unwrap().modified().unwrap();
    std::fs::write(&small, vec![9u8; 100]).unwrap();
    std::fs::File::options().write(true).open(&small).unwrap().set_modified(written).unwrap();
    let contents = [contents[0].clone(), contents[1].clone(), ("sub/c.bin", vec![9u8; 100])];

    // Where another torrent keeps a file nothing is put, though that
    // torrent is paused and has made nothing yet.
    let mut waiting = b"d4:infod6:lengthi5e4:name9:other.bin12:piece lengthi16384e6:pieces20:".to_vec();
    waiting.extend_from_slice(&[0xab; 20]);
    waiting.extend_from_slice(b"ee");
    let other = auth::hex(&Metainfo::from_bytes(&waiting).unwrap().info_hash);
    assert_eq!(daemon.send(Method::POST, "/torrents?paused=true", cookie, waiting).await.status(), StatusCode::CREATED);
    assert!(!downloads.join("other.bin").exists());
    assert_eq!(rename("pack/a.bin", "other.bin").await.status(), StatusCode::CONFLICT);
    assert_eq!(paths().await, ["pack/a.bin", "pack/sub/b.bin", "pack/sub/c.bin"]);
    assert_eq!(daemon.send(Method::DELETE, &format!("/torrents/{other}"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);

    // One file.
    assert_eq!(rename("pack/sub/b.bin", "pack/sub/renamed.bin").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(paths().await, ["pack/a.bin", "pack/sub/renamed.bin", "pack/sub/c.bin"]);
    assert!(holds("pack/sub/renamed.bin", &contents[1].1) && !downloads.join("pack/sub/b.bin").exists());
    // A directory, with everything below it; the one it leaves is removed.
    assert_eq!(rename("pack/sub", "pack/other/deep").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(paths().await, ["pack/a.bin", "pack/other/deep/renamed.bin", "pack/other/deep/c.bin"]);
    assert!(holds("pack/other/deep/c.bin", &contents[2].1) && !downloads.join("pack/sub").exists());
    // The torrent's own directory.
    assert_eq!(rename("pack", "set").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(paths().await, ["set/a.bin", "set/other/deep/renamed.bin", "set/other/deep/c.bin"]);
    assert!(holds("set/a.bin", &contents[0].1) && !downloads.join("pack").exists());
    // It went on where it was each time, without a check, which would
    // have found the changed file; and it is still called what it was.
    daemon.wait_for_state(cookie, "seeding").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!((&detail["state"], detail["bytes_done"].as_u64(), &detail["name"]), (&serde_json::json!("seeding"), Some(60_100), &serde_json::json!("pack")));

    // Refused: what is not a path of the torrent, a path that is not safe
    // to make, the place of another of its files.
    for (from, to) in [
        ("nope", "x"),
        ("", "x"),
        ("set/a.bin", "../x"),
        ("set/a.bin", "/tmp/x"),
        ("set/a.bin", "set/.athelion-skipped/x"),
        ("set/a.bin", "set/other/deep/c.bin"),
        ("set/a.bin", "set/other"),
    ] {
        assert_eq!(rename(from, to).await.status(), StatusCode::BAD_REQUEST, "{from} to {to}");
    }
    // Something else on disk where the file would go: nothing is replaced,
    // and nothing changes.
    std::fs::write(downloads.join("in-the-way"), b"another's").unwrap();
    assert_eq!(rename("set/a.bin", "in-the-way").await.status(), StatusCode::CONFLICT);
    assert_eq!(std::fs::read(downloads.join("in-the-way")).unwrap(), b"another's");
    assert_eq!(paths().await[0], "set/a.bin");
    assert!(holds("set/a.bin", &contents[0].1));
    daemon.wait_for_state(cookie, "seeding").await;

    // A file renamed by hand is taken where it is.
    std::fs::rename(downloads.join("set/a.bin"), downloads.join("set/by-hand.bin")).unwrap();
    assert_eq!(rename("set/a.bin", "set/by-hand.bin").await.status(), StatusCode::NO_CONTENT);
    daemon.wait_for_state(cookie, "seeding").await;
    assert_eq!(paths().await[0], "set/by-hand.bin");

    // The record says where the files are, for the next start.
    let stored = daemon.db.torrents().unwrap();
    let places: Vec<(usize, PathBuf)> = vec![(0, "set/by-hand.bin".into()), (1, "set/other/deep/renamed.bin".into()), (2, "set/other/deep/c.bin".into())];
    assert_eq!(stored[0].record.places, places);
    // Given its own path back, a file is no longer recorded.
    assert_eq!(rename("set/other/deep/c.bin", "pack/sub/c.bin").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.db.torrents().unwrap()[0].record.places.len(), 2);
    assert!(holds("pack/sub/c.bin", &contents[2].1));

    // Deleted with its data, the files go from where they are now.
    assert_eq!(daemon.send(Method::DELETE, &format!("/torrents/{id}?delete_data=true"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    for _ in 0..1000 {
        if !downloads.join("set").exists() && !downloads.join("pack").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!downloads.join("set").exists() && !downloads.join("pack").exists());
    assert!(downloads.join("in-the-way").exists());
}

/// Files recorded under other paths are found there when the daemon starts.
#[tokio::test(flavor = "multi_thread")]
async fn makes_torrents_of_data_in_the_locations() {
    let daemon = Daemon::start("makes_torrents_of_data_in_the_locations").await;
    let cookie = &daemon.session().await;
    let downloads = daemon.dir.join("downloads");
    for (path, data) in
        [("made/a.bin", vec![5u8; 300_000]), ("made/sub/b.bin", vec![6u8; 70_000]), ("made/empty", Vec::new()), ("single.bin", vec![7u8; 50_000])]
    {
        let path = downloads.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    std::os::unix::fs::symlink("/etc", downloads.join("link")).unwrap();
    let path = |below: &str| downloads.join(below).to_str().unwrap().to_owned();

    // The browser lists files where they are asked for, and no links.
    let listed = daemon.json(&format!("/directories?path={}", path("")), cookie).await;
    assert_eq!(listed["files"], serde_json::json!([]), "{listed}");
    let listed = daemon.json(&format!("/directories?files=true&path={}", path("")), cookie).await;
    assert_eq!(listed["directories"], serde_json::json!(["made"]), "{listed}");
    assert_eq!(listed["files"], serde_json::json!([{ "name": "single.bin", "size": 50_000 }]), "{listed}");

    // What is refused: outside the locations, through a link, a location
    // itself, nothing there, and options that cannot be.
    let create = |body: serde_json::Value| daemon.post_json("/creations", cookie, body);
    for (body, status) in [
        (serde_json::json!({ "path": "/etc" }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("link") }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("link/hostname") }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("made/../../x") }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("") }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("absent") }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("made"), "piece_length": 50_000 }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("made"), "trackers": [["ftp://tracker.example.invalid/"]] }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("made"), "web_seeds": ["udp://mirror.example.invalid/"] }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("made"), "comment": "x".repeat(1001) }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "path": path("made"), "format": "v3" }), StatusCode::UNPROCESSABLE_ENTITY),
        (serde_json::json!({ "path": path("made"), "name": "other" }), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let response = create(body.clone()).await;
        assert_eq!(response.status(), status, "{body}: {}", response.text().await.unwrap());
    }
    assert_eq!(daemon.json("/creations", cookie).await, serde_json::json!([]));
    assert_eq!(daemon.send(Method::POST, "/creations", "", b"{}".to_vec()).await.status(), StatusCode::UNAUTHORIZED);

    // Made, and fetched: a torrent of the directory with what was asked for.
    let asked = serde_json::json!({
        "path": path("made"), "format": "hybrid", "piece_length": 32768, "private": true, "comment": " mock data ", "source": "TEST",
        "trackers": [["http://tracker.example.invalid/announce"], []], "web_seeds": ["https://mirror.example.invalid/made/"],
    });
    let response = create(asked).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let first = serde_json::from_slice::<serde_json::Value>(&response.bytes().await.unwrap()).unwrap()["id"].as_u64().unwrap();
    let daemon = &daemon;
    let made = |id: u64| async move {
        for _ in 0..1000 {
            let all = daemon.json("/creations", cookie).await;
            let one = all.as_array().unwrap().iter().find(|one| one["id"] == id).expect("the creation is listed").clone();
            if one["stage"] != "waiting" && one["stage"] != "hashing" {
                return one;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the torrent was not made in time");
    };
    let one = made(first).await;
    assert_eq!((one["stage"].as_str(), one["done"].as_u64(), one["total"].as_u64()), (Some("done"), Some(370_000), Some(370_000)), "{one}");
    assert_eq!((one["added"].as_bool(), &one["error"]), (Some(false), &serde_json::Value::Null), "{one}");
    let fetched = daemon.send(Method::GET, &format!("/creations/{first}/file"), cookie, Vec::new()).await;
    assert_eq!(fetched.headers()["content-type"], "application/x-bittorrent");
    let meta = Metainfo::from_bytes(&fetched.bytes().await.unwrap()).unwrap();
    assert_eq!((meta.name.as_str(), meta.piece_length, meta.private, meta.comment.as_deref()), ("made", 32768, true, Some("mock data")));
    assert_eq!(auth::hex(&meta.info_hash), one["torrent"].as_str().unwrap());
    assert!(meta.hashes.is_hybrid(), "both kinds of hashes");
    assert_eq!(meta.trackers, [["http://tracker.example.invalid/announce"]]);
    let named: Vec<&str> = meta.files.iter().filter(|file| !file.padding).map(|file| file.path.to_str().unwrap()).collect();
    assert_eq!(named, ["made/a.bin", "made/empty", "made/sub/b.bin"]);
    assert_eq!(daemon.json("/torrents", cookie).await.as_array().map(Vec::len), Some(0), "nothing was added");

    // Made and added: the torrent seeds the data where it is.
    let response = create(serde_json::json!({ "path": path("single.bin"), "add": true, "label": "made here" })).await;
    let second = serde_json::from_slice::<serde_json::Value>(&response.bytes().await.unwrap()).unwrap()["id"].as_u64().unwrap();
    let one = made(second).await;
    assert_eq!(one["stage"], "done", "{one}");
    daemon.wait_for_state(cookie, "seeding").await;
    let torrents = daemon.json("/torrents", cookie).await;
    let torrent = &torrents[0];
    assert_eq!(
        (torrent["id"].as_str(), torrent["label"].as_str(), torrent["name"].as_str()),
        (one["torrent"].as_str(), Some("made here"), Some("single.bin")),
        "{torrent}"
    );
    assert_eq!(daemon.json("/creations", cookie).await[1]["added"], true);
    // The same again is made, and says why it was not added.
    let response = create(serde_json::json!({ "path": path("single.bin"), "add": true })).await;
    let third = serde_json::from_slice::<serde_json::Value>(&response.bytes().await.unwrap()).unwrap()["id"].as_u64().unwrap();
    let one = made(third).await;
    assert_eq!((one["stage"].as_str(), one["added"].as_bool()), (Some("done"), Some(false)), "{one}");
    assert!(one["error"].as_str().unwrap().contains("already been added"), "{one}");

    // Dropped: forgotten, and its file with it.
    let route = format!("/creations/{first}");
    assert_eq!(daemon.send(Method::DELETE, &route, cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(Method::DELETE, &route, cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(daemon.send(Method::GET, &format!("{route}/file"), cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(daemon.json("/creations", cookie).await.as_array().map(Vec::len), Some(2));
    // The data is as it was.
    assert_eq!(std::fs::read(downloads.join("made/a.bin")).unwrap(), vec![5u8; 300_000]);
}

#[tokio::test(flavor = "multi_thread")]
async fn finds_renamed_files_again_at_the_start() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("finds_renamed_files_again_at_the_start-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(downloads.join("kept")).unwrap();
    let mut torrent = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    torrent.extend_from_slice(b"ee");
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    std::fs::write(downloads.join("kept/greeting.txt"), b"hello").unwrap();
    let record = serde_json::json!({ "paused": false, "added_at": 1, "download_dir": downloads, "places": [[0, "kept/greeting.txt"]] });
    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    db.put_torrent(&meta.info_hash, &torrent, &serde_json::from_value(record).unwrap()).unwrap();

    let manager = Daemon::manager(&db, &dir).await;
    let mut detail = manager.detail(&meta.info_hash).unwrap();
    for _ in 0..300 {
        if detail.summary.state == "seeding" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        detail = manager.detail(&meta.info_hash).unwrap();
    }
    assert_eq!(detail.summary.state, "seeding", "{:?}", detail.summary.error);
    assert_eq!(detail.files[0].path, PathBuf::from("kept/greeting.txt"));
    assert!(!downloads.join("hello").exists(), "nothing was made under the torrent's own name");
}

/// A renaming that the end of the daemon cut short is settled at the
/// next start: each file is taken where it is, and nothing is fetched or
/// made anew.
#[tokio::test(flavor = "multi_thread")]
async fn settles_a_renaming_that_was_cut_short() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("settles_a_renaming-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let downloads = dir.join("downloads");
    let contents: [(&str, Vec<u8>); 3] = [("a", vec![1u8; 20_000]), ("b", vec![2u8; 20_000]), ("c", vec![3u8; 100])];
    for (path, data) in &contents {
        std::fs::create_dir_all(downloads.join("pack")).unwrap();
        std::fs::write(downloads.join("pack").join(path), data).unwrap();
    }
    let torrent = athelion_core::create::create(&downloads.join("pack"), &Default::default(), |_| std::ops::ControlFlow::Continue(())).unwrap().bytes;
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    // As the end left it: the first file has its new name, the second has
    // both (linked, not yet unlinked), the third still its old one; the
    // record says what was being done.
    std::fs::create_dir_all(downloads.join("new")).unwrap();
    std::fs::rename(downloads.join("pack/a"), downloads.join("new/a")).unwrap();
    std::fs::hard_link(downloads.join("pack/b"), downloads.join("new/b")).unwrap();
    let record = serde_json::json!({
        "paused": false, "added_at": 1, "download_dir": downloads,
        "renaming_to": [[0, "new/a"], [1, "new/b"], [2, "new/c"]],
    });
    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    db.put_torrent(&meta.info_hash, &torrent, &serde_json::from_value(record).unwrap()).unwrap();

    let manager = Daemon::manager(&db, &dir).await;
    let mut detail = manager.detail(&meta.info_hash).unwrap();
    for _ in 0..300 {
        if detail.summary.state == "seeding" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        detail = manager.detail(&meta.info_hash).unwrap();
    }
    assert_eq!(detail.summary.state, "seeding", "{:?}", detail.summary.error);
    let paths: Vec<&str> = detail.files.iter().map(|file| file.path.to_str().unwrap()).collect();
    assert_eq!(paths, ["new/a", "new/b", "pack/c"]);
    assert!(!downloads.join("pack/b").exists(), "the second name of one file is gone");
    assert!(!downloads.join("pack/a").exists() && !downloads.join("new/c").exists(), "nothing was made anew");
    // (The record follows what is shown by a moment.)
    let mut stored = db.torrents().unwrap();
    for _ in 0..600 {
        if stored[0].record.renaming_to.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        stored = db.torrents().unwrap();
    }
    let places: Vec<(usize, PathBuf)> = vec![(0, "new/a".into()), (1, "new/b".into())];
    assert_eq!((stored[0].record.places.clone(), stored[0].record.renaming_to.clone()), (places, None));
}

/// With the time set for it, a download that receives nothing gives up
/// its place to the next in line, keeps running, and takes the place back
/// when data comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_receives_nothing_gives_up_its_place() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("a_download_that_receives_nothing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (place, seed_dir) = (dir.join("downloads"), dir.join("seed"));
    std::fs::create_dir_all(&place).unwrap();
    std::fs::create_dir_all(&seed_dir).unwrap();
    let settings = {
        let mut it = Settings::default();
        it.dht = None;
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    // Two megabytes that a separate session seeds, and five bytes nobody has.
    std::fs::write(seed_dir.join("large.bin"), (0..2_000_000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
    let large = athelion_core::create::create(&seed_dir.join("large.bin"), &Default::default(), |_| std::ops::ControlFlow::Continue(())).unwrap().bytes;
    let seed_session = Session::bind("127.0.0.1:0".parse().unwrap(), settings.clone()).await.unwrap();
    let seed = seed_session.add(Metainfo::from_bytes(&large).unwrap(), Options::new(seed_dir)).unwrap();
    seed.wait_complete().await.unwrap();
    let mut small = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    small.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    small.extend_from_slice(b"ee");

    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let manager = Manager::load(session, db.clone(), Locations { default: place, allowed: Vec::new(), incomplete: None }).await.unwrap();
    // The states of the two, after so many of the manager's seconds.
    async fn states(manager: &Manager, ids: &[String], seconds: usize, want: &[&str]) {
        let mut seen = Vec::new();
        for round in 0..seconds + 100 {
            manager.tick().await;
            let list = manager.list();
            seen = ids.iter().map(|id| list.iter().find(|t| &t.id == id).unwrap().state.to_owned()).collect::<Vec<_>>();
            if round >= seconds && seen == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(if round < seconds { 1 } else { 50 })).await;
        }
        panic!("the states are {seen:?}, not {want:?}");
    }
    let mut limits = manager.limits().limits;
    assert_eq!(limits.queue_stalled_minutes, 0);
    (limits.max_downloads, limits.limit_down) = (1, 60_000);
    manager.set_limits(limits.clone()).await.unwrap();
    let first = manager.add(large, athelion_daemon::manager::NewTorrent::default()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let second = manager.add(small, athelion_daemon::manager::NewTorrent::default()).await.unwrap();
    let ids = [auth::hex(&first), auth::hex(&second)];

    // Without the setting, a download without peers keeps its place for good.
    states(&manager, &ids, 150, &["downloading", "queued"]).await;
    // With it, the next starts after that time, and the first keeps running.
    limits.queue_stalled_minutes = 1;
    manager.set_limits(limits.clone()).await.unwrap();
    assert_eq!(db.queue_stalled_minutes().unwrap(), 1);
    states(&manager, &ids, 0, &["downloading", "downloading"]).await;
    // Switched off again, the later one waits again.
    limits.queue_stalled_minutes = 0;
    manager.set_limits(limits.clone()).await.unwrap();
    states(&manager, &ids, 0, &["downloading", "queued"]).await;
    limits.queue_stalled_minutes = 1;
    manager.set_limits(limits.clone()).await.unwrap();
    states(&manager, &ids, 0, &["downloading", "downloading"]).await;

    // Data comes for the first: it has its place again, and the other waits.
    manager.add_peers(&first, vec![([127, 0, 0, 1], seed_session.port()).into()]).unwrap();
    states(&manager, &ids, 0, &["downloading", "queued"]).await;
    let list = manager.list();
    assert!(list.iter().find(|t| t.id == ids[0]).unwrap().bytes_done > 0, "the first is receiving");
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A peer named for a torrent that is not running is called on when it
/// starts: the answer said it would be, and nothing else knows of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_named_for_a_paused_torrent_is_called_on_when_it_starts() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("a_peer_named_for_a_paused_torrent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (place, seed_dir) = (dir.join("downloads"), dir.join("seed"));
    std::fs::create_dir_all(&place).unwrap();
    std::fs::create_dir_all(&seed_dir).unwrap();
    let settings = {
        let mut it = Settings::default();
        it.dht = None;
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    std::fs::write(seed_dir.join("named.bin"), (0..200_000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
    let torrent = athelion_core::create::create(&seed_dir.join("named.bin"), &Default::default(), |_| std::ops::ControlFlow::Continue(())).unwrap().bytes;
    let seed_session = Session::bind("127.0.0.1:0".parse().unwrap(), settings.clone()).await.unwrap();
    let seed = seed_session.add(Metainfo::from_bytes(&torrent).unwrap(), Options::new(seed_dir)).unwrap();
    seed.wait_complete().await.unwrap();

    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let manager = Manager::load(session, db, Locations { default: place.clone(), allowed: Vec::new(), incomplete: None }).await.unwrap();
    let id = manager.add(torrent, athelion_daemon::manager::NewTorrent::default()).await.unwrap();
    manager.pause(&id).await.unwrap();
    manager.add_peers(&id, vec![([127, 0, 0, 1], seed_session.port()).into()]).unwrap();
    manager.resume(&id).await.unwrap();
    let mut state = String::new();
    for _ in 0..600 {
        manager.tick().await;
        state = manager.list()[0].state.to_owned();
        if state == "seeding" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state, "seeding", "the peer named while it was paused was not called on");
    assert_eq!(std::fs::read(place.join("named.bin")).unwrap().len(), 200_000);
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A torrent moved to another file system is not checked again: its files
/// keep their times, which the resume data goes by. Shown by what a check
/// would find: a file changed behind the daemon's back, size and time
/// kept, which only a full check notices.
#[tokio::test(flavor = "multi_thread")]
async fn moves_to_another_file_system_without_a_check() {
    use std::os::unix::fs::MetadataExt;
    let name = format!("moves_to_another_file_system_without_a_check-{}", std::process::id());
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(&name);
    let there = PathBuf::from("/dev/shm").join(&name);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&there);
    let from = dir.join("downloads");
    std::fs::create_dir_all(&from).unwrap();
    if std::fs::create_dir_all(&there).is_err() || std::fs::metadata(&there).unwrap().dev() == std::fs::metadata(&from).unwrap().dev() {
        return; // no second file system to try it on
    }
    // The five bytes "hello", with their true hash.
    let mut torrent = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    torrent.extend_from_slice(b"ee");
    std::fs::write(from.join("hello"), b"hello").unwrap();

    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), Settings::default()).await.unwrap();
    let locations = Locations { default: from.clone(), allowed: vec![there.clone()], incomplete: None };
    let manager = Manager::load(session, db.clone(), locations).await.unwrap();
    let ticking = manager.clone();
    tokio::spawn(async move {
        loop {
            ticking.tick().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let id = manager.add(torrent, serde_json::from_str("{}").unwrap()).await.unwrap();
    let settles = async |state: &str, place: &Path| {
        for _ in 0..500 {
            let detail = manager.detail(&id).unwrap();
            if detail.summary.state == state && detail.download_dir == place {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("not {state} in {place:?}: {:?}", manager.detail(&id).map(|detail| (detail.download_dir, detail.summary.state, detail.summary.error)));
    };
    settles("seeding", &from).await;

    // Paused, its resume data names the file's size and time.
    manager.pause(&id).await.unwrap();
    settles("paused", &from).await;
    let written = std::fs::metadata(from.join("hello")).unwrap().modified().unwrap();
    std::fs::write(from.join("hello"), b"jello").unwrap();
    std::fs::File::options().write(true).open(from.join("hello")).unwrap().set_modified(written).unwrap();
    manager.resume(&id).await.unwrap();
    settles("seeding", &from).await;

    // A check after the move would find the piece wrong and the torrent
    // incomplete; it goes on seeding.
    manager.relocate(&id, there.clone()).await.unwrap();
    settles("seeding", &there).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let detail = manager.detail(&id).unwrap();
    assert_eq!(detail.summary.state, "seeding");
    assert_eq!(std::fs::read(there.join("hello")).unwrap(), b"jello");
    assert_eq!(std::fs::metadata(there.join("hello")).unwrap().modified().unwrap(), written);
    // And a check that is asked for does find it.
    manager.recheck(&id).await.unwrap();
    settles("downloading", &there).await;

    manager.shutdown().await;
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&there).unwrap();
}

/// With a limit on downloads at once, the torrents added first download
/// and the others wait; complete ones are not held up.
#[tokio::test(flavor = "multi_thread")]
async fn lets_only_so_many_torrents_download_at_once() {
    let dir = std::env::temp_dir().join(format!("athelion-queue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let place = dir.join("downloads");
    std::fs::create_dir_all(&place).unwrap();
    let torrent = |name: &str| {
        // The five bytes "hello", with their true hash.
        let mut torrent = format!("d4:infod6:lengthi5e4:name{}:{name}12:piece lengthi16384e6:pieces20:", name.len()).into_bytes();
        torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
        torrent.extend_from_slice(b"ee");
        torrent
    };
    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    let load = || async {
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), {
            let mut it = Settings::default();
            it.dht = None;
            it
        })
        .await
        .unwrap();
        let locations = Locations { default: place.clone(), allowed: Vec::new(), incomplete: None };
        Manager::load(session, db.clone(), locations).await.unwrap()
    };
    let manager = load().await;
    // The states of the torrents in the order they were added, once they are these.
    async fn states(manager: &Manager, ids: &[String], want: &[&str]) {
        let mut seen = Vec::new();
        for _ in 0..600 {
            manager.tick().await;
            let list = manager.list();
            seen = ids.iter().map(|id| list.iter().find(|t| &t.id == id).unwrap().state.to_owned()).collect::<Vec<_>>();
            if seen == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the states are {seen:?}, not {want:?}");
    }
    let mut limits = manager.limits().limits;
    assert_eq!(limits.max_downloads, 0);
    limits.max_downloads = 1;
    manager.set_limits(limits.clone()).await.unwrap();

    let (mut ids, mut hashes) = (Vec::new(), Vec::new());
    for name in ["one", "two", "three"] {
        let id = manager.add(torrent(name), athelion_daemon::manager::NewTorrent::default()).await.unwrap();
        ids.push(id.iter().map(|b| format!("{b:02x}")).collect::<String>());
        hashes.push(id);
        // The order is that of the time of adding, in seconds.
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    states(&manager, &ids, &["downloading", "queued", "queued"]).await;

    // Data that is there already is checked and seeded without waiting.
    std::fs::write(place.join("four"), b"hello").unwrap();
    let id = manager.add(torrent("four"), athelion_daemon::manager::NewTorrent::default()).await.unwrap();
    ids.push(id.iter().map(|b| format!("{b:02x}")).collect::<String>());
    states(&manager, &ids, &["downloading", "queued", "queued", "seeding"]).await;

    // A place that is given up goes to the next; taken back, the later one waits again.
    let first = hashes[0];
    manager.pause(&first).await.unwrap();
    states(&manager, &ids, &["paused", "downloading", "queued", "seeding"]).await;
    manager.resume(&first).await.unwrap();
    states(&manager, &ids, &["downloading", "queued", "queued", "seeding"]).await;

    // The limit and the order hold across a restart.
    manager.shutdown().await;
    drop(manager);
    let manager = load().await;
    assert_eq!(manager.limits().limits.max_downloads, 1);
    states(&manager, &ids, &["downloading", "queued", "queued", "seeding"]).await;
    // The order is changed by hand: the last goes first, and back by one.
    use athelion_daemon::manager::QueueMove;
    let places = |manager: &Manager| -> Vec<Option<u32>> {
        let list = manager.list();
        ids.iter().map(|id| list.iter().find(|torrent| torrent.id == *id).unwrap().queue_place).collect()
    };
    assert_eq!(places(&manager), [Some(1), Some(2), Some(3), None]);
    manager.move_in_queue(&hashes[2], QueueMove::Top).await.unwrap();
    states(&manager, &ids, &["queued", "queued", "downloading", "seeding"]).await;
    assert_eq!(places(&manager), [Some(2), Some(3), Some(1), None]);
    manager.move_in_queue(&hashes[2], QueueMove::Down).await.unwrap();
    states(&manager, &ids, &["downloading", "queued", "queued", "seeding"]).await;
    assert_eq!(places(&manager), [Some(1), Some(3), Some(2), None]);
    manager.move_in_queue(&hashes[1], QueueMove::Up).await.unwrap();
    manager.move_in_queue(&hashes[0], QueueMove::Bottom).await.unwrap();
    states(&manager, &ids, &["queued", "downloading", "queued", "seeding"]).await;
    assert_eq!(places(&manager), [Some(3), Some(1), Some(2), None]);
    // It holds across a restart too; then it is put back.
    manager.shutdown().await;
    drop(manager);
    let manager = load().await;
    states(&manager, &ids, &["queued", "downloading", "queued", "seeding"]).await;
    manager.move_in_queue(&hashes[0], QueueMove::Top).await.unwrap();
    states(&manager, &ids, &["downloading", "queued", "queued", "seeding"]).await;
    assert!(matches!(manager.move_in_queue(&[9; 20], QueueMove::Top).await, Err(athelion_daemon::manager::Error::NotFound)));
    limits.max_downloads = 2;
    manager.set_limits(limits.clone()).await.unwrap();
    states(&manager, &ids, &["downloading", "downloading", "queued", "seeding"]).await;
    limits.max_downloads = 0;
    manager.set_limits(limits.clone()).await.unwrap();
    states(&manager, &ids, &["downloading", "downloading", "downloading", "seeding"]).await;

    manager.shutdown().await;
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Torrent files put in the watched directory are added once they have
/// settled, and renamed by what became of them.
#[tokio::test(flavor = "multi_thread")]
async fn adds_the_torrent_files_put_in_a_watched_directory() {
    let dir = std::env::temp_dir().join(format!("athelion-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (place, watched) = (dir.join("downloads"), dir.join("watch"));
    std::fs::create_dir_all(&place).unwrap();
    std::fs::create_dir_all(watched.join("below")).unwrap();
    let mut torrent = b"d4:infod6:lengthi5e4:name4:mock12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa; 20]);
    torrent.extend_from_slice(b"ee");
    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), Settings::default()).await.unwrap();
    let locations = Locations { default: place.clone(), allowed: Vec::new(), incomplete: None };
    let manager = Manager::load(session, db.clone(), locations).await.unwrap();
    let mut watch = athelion_daemon::watch::Watch::default();

    std::fs::write(watched.join("mock.torrent"), &torrent).unwrap();
    std::fs::write(watched.join("broken.torrent"), b"not a torrent").unwrap();
    std::fs::write(watched.join("notes.txt"), b"left alone").unwrap();
    std::fs::write(watched.join("below/deeper.torrent"), &torrent).unwrap();
    std::os::unix::fs::symlink(watched.join("mock.torrent"), watched.join("link.torrent")).unwrap();

    // The first look only notes the files: they may still be growing.
    watch.look(&manager, &watched).await;
    assert!(manager.list().is_empty());
    assert!(watched.join("mock.torrent").exists());
    watch.look(&manager, &watched).await;
    assert_eq!(manager.list().len(), 1);
    assert!(!watched.join("mock.torrent").exists());
    assert_eq!(std::fs::read(watched.join("mock.torrent.added")).unwrap(), torrent);
    assert!(watched.join("broken.torrent.refused").exists() && !watched.join("broken.torrent").exists());
    assert!(watched.join("notes.txt").exists() && watched.join("below/deeper.torrent").exists());
    assert!(watched.join("link.torrent").symlink_metadata().is_ok(), "a link is passed over");

    // The same torrent once more is taken away without a second entry.
    std::fs::write(watched.join("again.torrent"), &torrent).unwrap();
    watch.look(&manager, &watched).await;
    watch.look(&manager, &watched).await;
    assert_eq!(manager.list().len(), 1);
    assert!(watched.join("again.torrent.added").exists());

    // A file that changes between two looks waits for the next.
    let other = String::from_utf8_lossy(&torrent).replace("4:mock", "4:slow").into_bytes();
    let other = [&other[..44], &torrent[44..]].concat();
    std::fs::write(watched.join("slow.torrent"), &other[..30]).unwrap();
    watch.look(&manager, &watched).await;
    std::fs::write(watched.join("slow.torrent"), &other).unwrap();
    watch.look(&manager, &watched).await;
    assert_eq!(manager.list().len(), 1);
    watch.look(&manager, &watched).await;
    assert_eq!(manager.list().len(), 2);

    // A magnet link in a file named for it is added too; what is no link is refused.
    std::fs::write(watched.join("mock.magnet"), "\n  magnet:?xt=urn:btih:cccccccccccccccccccccccccccccccccccccccc&dn=mock-link  \nnot read\n").unwrap();
    std::fs::write(watched.join("empty.magnet"), "\n").unwrap();
    watch.look(&manager, &watched).await;
    watch.look(&manager, &watched).await;
    assert_eq!(manager.list().len(), 3);
    assert!(manager.list().iter().any(|torrent| torrent.id == "c".repeat(40)));
    assert!(watched.join("mock.magnet.added").exists() && watched.join("empty.magnet.refused").exists());

    manager.shutdown().await;
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With a directory for incomplete downloads, a download is kept there and
/// moved to its place when complete; data that is in its place already is
/// checked where it is.
#[tokio::test(flavor = "multi_thread")]
async fn keeps_a_download_elsewhere_until_it_is_complete() {
    let dir = std::env::temp_dir().join(format!("athelion-incomplete-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (place, incomplete) = (dir.join("downloads"), dir.join("incomplete"));
    std::fs::create_dir_all(&place).unwrap();
    std::fs::create_dir_all(&incomplete).unwrap();
    let torrent = |name: &str| {
        // The five bytes "hello", with their true hash.
        let mut torrent = format!("d4:infod6:lengthi5e4:name{}:{name}12:piece lengthi16384e6:pieces20:", name.len()).into_bytes();
        torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
        torrent.extend_from_slice(b"ee");
        torrent
    };
    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), Settings::default()).await.unwrap();
    let locations = Locations { default: place.clone(), allowed: Vec::new(), incomplete: Some(incomplete.clone()) };
    let manager = Manager::load(session, db.clone(), locations).await.unwrap();
    // A program is run for every download that completes, once it is in
    // its place; it learns of the torrent from its environment.
    let told = dir.join("told");
    let script = format!("printf '%s|%s|%s\\n' \"$ATHELION_ID\" \"$ATHELION_NAME\" \"$ATHELION_DIR\" >> '{}'", told.display());
    manager.run_on_complete(vec!["/bin/sh".into(), "-c".into(), script]);
    let ticking = manager.clone();
    tokio::spawn(async move {
        loop {
            ticking.tick().await;
            ticking.place_completed().await;
            ticking.tell_of_completed();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let settles = async |id, state: &str, at: &Path| {
        for _ in 0..500 {
            let detail = manager.detail(&id).unwrap();
            if detail.summary.state == state && detail.download_dir == at {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("not {state} in {at:?}: {:?}", manager.detail(&id).map(|detail| (detail.download_dir, detail.summary.state)));
    };

    // Nothing of it is there: it is downloaded where incomplete data goes.
    let fresh = manager.add(torrent("fresh"), serde_json::from_str("{}").unwrap()).await.unwrap();
    settles(fresh, "downloading", &incomplete).await;
    assert!(!place.join("fresh").exists());
    // The data arrives (here: is put there, and found by a check).
    manager.pause(&fresh).await.unwrap();
    std::fs::write(incomplete.join("fresh"), b"hello").unwrap();
    manager.resume(&fresh).await.unwrap();
    // Where the start has found the data by itself, the move is under way already.
    match manager.recheck(&fresh).await {
        Ok(()) | Err(athelion_daemon::manager::Error::Moving) => {}
        Err(error) => panic!("the check was refused: {error}"),
    }
    settles(fresh, "seeding", &place).await;
    assert_eq!(std::fs::read(place.join("fresh")).unwrap(), b"hello");
    assert!(!incomplete.join("fresh").exists());
    assert!(incomplete.is_dir(), "the directory itself stays");
    for _ in 0..1000 {
        if told.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let fresh_hex: String = fresh.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(std::fs::read_to_string(&told).unwrap(), format!("{fresh_hex}|fresh|{}\n", place.display()));

    // Data that is in its place already stays there from the start.
    std::fs::write(place.join("there"), b"hello").unwrap();
    let there = manager.add(torrent("there"), serde_json::from_str("{}").unwrap()).await.unwrap();
    settles(there, "seeding", &place).await;
    assert!(!incomplete.join("there").exists());

    // Something in the way: the download stays where it is, and says so once.
    let blocked = manager.add(torrent("blocked"), serde_json::from_str("{}").unwrap()).await.unwrap();
    settles(blocked, "downloading", &incomplete).await;
    manager.pause(&blocked).await.unwrap();
    std::fs::write(incomplete.join("blocked"), b"hello").unwrap();
    std::fs::write(place.join("blocked"), b"other").unwrap();
    manager.resume(&blocked).await.unwrap();
    manager.recheck(&blocked).await.unwrap();
    settles(blocked, "seeding", &incomplete).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(std::fs::read(place.join("blocked")).unwrap(), b"other");
    assert_eq!(manager.detail(&blocked).unwrap().download_dir, incomplete);

    manager.shutdown().await;
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The network settings are shown, stored and reset through the API, and
/// the daemon is asked to start anew only when they differ from what it
/// runs with.
#[tokio::test(flavor = "multi_thread")]
async fn changes_network_settings_through_the_api() {
    let daemon = Daemon::start("changes_network_settings_through_the_api").await;
    let cookie = &daemon.session().await;
    let put = async |body: serde_json::Value| {
        let url = format!("http://{}/api/v1/settings/network", daemon.addr);
        let request = daemon.http.put(url).header("Cookie", cookie.as_str()).header("Content-Type", "application/json");
        request.body(body.to_string()).send().await.unwrap()
    };
    let asked = async || tokio::time::timeout(Duration::from_secs(2), daemon.restart.notified()).await.is_ok();
    assert_eq!(daemon.send(Method::GET, "/settings/network", "", vec![]).await.status(), StatusCode::UNAUTHORIZED);

    // As the configuration file has them, until something is chosen.
    let file = serde_json::json!({
        "encryption": "prefer", "utp": true, "utp_first": false, "max_connections": 500,
        "local_discovery": false, "port_mapping": false, "dht": true, "webrtc": false, "port": 6881,
        "failing": "promote", "probe_first_minutes": 5, "probe_longest_minutes": 60, "probe_private": false,
    });
    let shown = daemon.json("/settings/network", cookie).await;
    assert_eq!(shown, serde_json::json!({ "settings": file, "file": file, "chosen": false, "restarting": false }));

    // What cannot be used is refused, and nothing is stored.
    let mut wanted = file.clone();
    wanted["max_connections"] = 3.into();
    assert_eq!(put(wanted.clone()).await.status(), StatusCode::BAD_REQUEST);
    wanted["max_connections"] = 500.into();
    wanted["encryption"] = "sometimes".into();
    assert!(put(wanted.clone()).await.status().is_client_error());
    // Another port is tried first: one below 1024 or one that is taken is refused.
    wanted["encryption"] = "prefer".into();
    wanted["port"] = 80.into();
    assert_eq!(put(wanted.clone()).await.status(), StatusCode::BAD_REQUEST);
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    wanted["port"] = taken.local_addr().unwrap().port().into();
    assert_eq!(put(wanted.clone()).await.status(), StatusCode::CONFLICT);
    wanted["port"] = 6881.into();
    // So are waits for failing trackers that are none, or the wrong way round.
    for (first, longest) in [(0, 60), (5, 1441), (30, 10)] {
        (wanted["probe_first_minutes"], wanted["probe_longest_minutes"]) = (first.into(), longest.into());
        assert_eq!(put(wanted.clone()).await.status(), StatusCode::BAD_REQUEST, "{first} {longest}");
    }
    (wanted["probe_first_minutes"], wanted["probe_longest_minutes"]) = (5.into(), 60.into());
    wanted["failing"] = "sometimes".into();
    assert!(put(wanted.clone()).await.status().is_client_error());
    wanted["failing"] = "promote".into();
    assert_eq!(daemon.db.network().unwrap(), None);

    // What an earlier version sent, without a port and without what
    // came later, keeps the port and leaves the rest off.
    let mut older = file.clone();
    for later in ["port", "webrtc", "failing", "probe_first_minutes", "probe_longest_minutes", "probe_private"] {
        older.as_object_mut().unwrap().remove(later);
    }
    let same: serde_json::Value = serde_json::from_slice(&put(older).await.bytes().await.unwrap()).unwrap();
    assert_eq!(same, serde_json::json!({ "restarting": false }));

    // The same as it runs with: stored, and no reason to start anew.
    let same: serde_json::Value = serde_json::from_slice(&put(file.clone()).await.bytes().await.unwrap()).unwrap();
    assert_eq!(same, serde_json::json!({ "restarting": false }));
    assert!(daemon.json("/settings/network", cookie).await["chosen"].as_bool().unwrap());

    // What only shapes the connections made from now on is taken while
    // the daemon runs: it is not asked to start anew, and a peer that
    // does not obfuscate is answered before and no longer after.
    assert_eq!(daemon.send(Method::POST, "/torrents", cookie, TORRENT.to_vec()).await.status(), StatusCode::CREATED);
    let peer_port = daemon.json("/status", cookie).await["peer_port"].as_u64().unwrap() as u16;
    let info_hash = Metainfo::from_bytes(TORRENT).unwrap().info_hash;
    let greeted = async || {
        let mut plain = tokio::net::TcpStream::connect(("127.0.0.1", peer_port)).await.unwrap();
        let mut hello = b"\x13BitTorrent protocol".to_vec();
        hello.extend([0u8; 8]);
        hello.extend(info_hash);
        hello.extend(b"-XX0000-plainpeer000");
        plain.write_all(&hello).await.unwrap();
        let mut answer = [0u8; 68];
        matches!(tokio::time::timeout(Duration::from_secs(5), plain.read_exact(&mut answer)).await, Ok(Ok(_)))
    };
    daemon.wait_for_state(cookie, "downloading").await;
    assert!(greeted().await, "a plain connection is answered while that is allowed");
    wanted["encryption"] = "require".into();
    wanted["max_connections"] = 600.into();
    wanted["utp_first"] = true.into();
    let taken: serde_json::Value = serde_json::from_slice(&put(wanted.clone()).await.bytes().await.unwrap()).unwrap();
    assert_eq!(taken, serde_json::json!({ "restarting": false }));
    assert!(!asked().await, "the daemon was asked to start anew for what it can take as it runs");
    let shown = daemon.json("/settings/network", cookie).await;
    assert_eq!(shown, serde_json::json!({ "settings": wanted, "file": file, "chosen": true, "restarting": false }));
    assert!(!greeted().await, "a plain connection is no longer answered");

    // A change of the rest is stored, and the daemon asked to start anew with it.
    wanted["encryption"] = "allow".into();
    wanted["dht"] = false.into();
    (wanted["failing"], wanted["probe_first_minutes"], wanted["probe_private"]) = ("demote".into(), 10.into(), true.into());
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    wanted["port"] = free.into();
    let changed: serde_json::Value = serde_json::from_slice(&put(wanted.clone()).await.bytes().await.unwrap()).unwrap();
    assert_eq!(changed, serde_json::json!({ "restarting": true }));
    // (With more time than the wait for nothing above: the machine may be busy.)
    assert!(asked().await || asked().await || asked().await || asked().await, "the daemon was not asked to start anew");
    let shown = daemon.json("/settings/network", cookie).await;
    assert_eq!(shown, serde_json::json!({ "settings": wanted, "file": file, "chosen": true, "restarting": true }));

    // Back to the file.
    assert_eq!(daemon.send(Method::DELETE, "/settings/network", cookie, vec![]).await.status(), StatusCode::OK);
    assert_eq!(daemon.db.network().unwrap(), None);
    assert!(!daemon.json("/settings/network", cookie).await["chosen"].as_bool().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn manages_torrents_through_the_api() {
    let daemon = Daemon::start("manages_torrents_through_the_api").await;
    let (get, post, delete) = (Method::GET, Method::POST, Method::DELETE);

    // Nothing is reachable without a session.
    for path in ["/torrents", "/session", "/events"] {
        assert_eq!(daemon.send(get.clone(), path, "", vec![]).await.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    assert_eq!(daemon.send(post.clone(), "/torrents", "", TORRENT.to_vec()).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(daemon.send(get.clone(), "/session", "athelion_session=forged", vec![]).await.status(), StatusCode::UNAUTHORIZED);

    assert_eq!(daemon.login("wrong password").await.status(), StatusCode::UNAUTHORIZED);
    let response = daemon.login(PASSWORD).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let set_cookie = response.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    let cookie = set_cookie.split(';').next().unwrap();

    let response = daemon.send(get.clone(), "/session", cookie, vec![]).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");

    // Adding torrents.
    assert_eq!(daemon.send(post.clone(), "/torrents", cookie, b"junk".to_vec()).await.status(), StatusCode::BAD_REQUEST);
    let response = daemon.send(post.clone(), "/torrents", cookie, TORRENT.to_vec()).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created: serde_json::Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 40);
    assert_eq!(daemon.send(post.clone(), "/torrents", cookie, TORRENT.to_vec()).await.status(), StatusCode::CONFLICT);

    daemon.wait_for_state(cookie, "downloading").await;
    let list = daemon.json("/torrents", cookie).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], id.as_str());
    assert_eq!(list[0]["name"], "hello");
    assert_eq!(list[0]["size"], 5);

    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!(detail["name"], "hello");
    assert_eq!(detail["files"][0]["path"], "hello");
    assert_eq!(detail["files"][0]["size"], 5);
    assert_eq!(daemon.send(get.clone(), "/torrents/nonsense", cookie, vec![]).await.status(), StatusCode::BAD_REQUEST);
    let unknown = format!("/torrents/{}", "0".repeat(40));
    assert_eq!(daemon.send(get.clone(), &unknown, cookie, vec![]).await.status(), StatusCode::NOT_FOUND);

    // A request from another origin is refused even with a valid cookie.
    let cross_origin = daemon
        .http
        .post(format!("http://{}/api/v1/torrents/{id}/pause", daemon.addr))
        .header("Cookie", cookie)
        .header("Origin", "http://evil.test")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["state"], "downloading");

    // The event stream pushes the torrent list over a WebSocket.
    let mut socket = tokio::net::TcpStream::connect(daemon.addr).await.unwrap();
    let upgrade = format!(
        "GET /api/v1/events HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nCookie: {cookie}\r\n\r\n",
        daemon.addr
    );
    socket.write_all(upgrade.as_bytes()).await.unwrap();
    let mut received = Vec::new();
    // Reads the stream until `needle` has come, and returns all of it so far.
    let mut pushed = async |needle: &str| {
        let reading = async {
            while !String::from_utf8_lossy(&received).contains(needle) {
                let mut chunk = [0u8; 1024];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "event stream closed early");
                received.extend_from_slice(&chunk[..n]);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reading).await.unwrap_or_else(|_| panic!("no event with {needle}"));
        String::from_utf8_lossy(&received).into_owned()
    };
    let text = pushed(r#""name":"hello""#).await;
    assert!(text.starts_with("HTTP/1.1 101"), "{text}");
    assert!(text.contains(r#""type":"torrents""#) && !text.contains(r#""type":"changes""#), "{text}");

    // Pausing persists: a manager loading the same database sees it paused.
    let pause = format!("/torrents/{id}/pause");
    assert_eq!(daemon.send(post.clone(), &pause, cookie, vec![]).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["state"], "paused");
    let status = daemon.json("/status", cookie).await;
    assert_eq!((status["torrents"].as_u64(), status["peers"].as_u64(), status["local_discovery"].as_bool()), (Some(1), Some(0), Some(false)), "{status}");
    assert!(
        status["version"].is_string()
            && status["peer_port"].as_u64().unwrap() > 0
            && status["dht_nodes"].is_null()
            && status["mapped_port"].is_null()
            && status["reached_ipv4_secs"].is_null()
            && status["reached_ipv6_secs"].is_null(),
        "{status}"
    );
    // From then on the stream carries what changed.
    let text = pushed(r#""state":"paused""#).await;
    assert!(text.contains(r#"{"changed":[{"#) && text.contains(r#""removed":[]"#), "{text}");
    // A stream opened later shares the list with the first and starts
    // with the whole of it as it is now.
    let mut second = tokio::net::TcpStream::connect(daemon.addr).await.unwrap();
    second.write_all(upgrade.as_bytes()).await.unwrap();
    let mut later = Vec::new();
    let reading = async {
        while !String::from_utf8_lossy(&later).contains(r#""type":"torrents""#) {
            let mut chunk = [0u8; 1024];
            let n = second.read(&mut chunk).await.unwrap();
            assert!(n > 0, "event stream closed early");
            later.extend_from_slice(&chunk[..n]);
        }
    };
    tokio::time::timeout(Duration::from_secs(5), reading).await.expect("the second stream got its list");
    let later = String::from_utf8_lossy(&later).into_owned();
    assert!(later.contains(r#""state":"paused""#) && !later.contains(r#""type":"changes""#), "{later}");
    let reloaded = Daemon::manager(&daemon.db, &daemon.dir).await.list();
    assert_eq!(reloaded.len(), 1);
    assert_eq!((reloaded[0].name.as_str(), reloaded[0].state), ("hello", "paused"));

    let resume = format!("/torrents/{id}/resume");
    assert_eq!(daemon.send(post.clone(), &resume, cookie, vec![]).await.status(), StatusCode::NO_CONTENT);
    daemon.wait_for_state(cookie, "downloading").await;

    // Removal with data deletion.
    let file = daemon.dir.join("downloads/hello");
    assert!(file.exists());
    let remove = format!("/torrents/{id}?delete_data=true");
    assert_eq!(daemon.send(delete.clone(), &remove, cookie, vec![]).await.status(), StatusCode::NO_CONTENT);
    assert!(!file.exists());
    assert_eq!(daemon.json("/torrents", cookie).await, serde_json::json!([]));
    assert_eq!(daemon.send(delete.clone(), &remove, cookie, vec![]).await.status(), StatusCode::NOT_FOUND);
    pushed(&format!(r#"{{"changed":[],"removed":["{id}"],"type":"changes"}}"#)).await;

    // One request for several torrents: nothing happens unless all of it is acceptable.
    assert_eq!(daemon.send(post.clone(), "/torrents", cookie, TORRENT.to_vec()).await.status(), StatusCode::CREATED);
    daemon.wait_for_state(cookie, "downloading").await;
    let batch = |body: serde_json::Value| daemon.post_json("/torrents/batch", cookie, body);
    let unknown = "0".repeat(40);
    let refused = [
        (serde_json::json!({ "ids": [id, unknown], "action": "pause" }), StatusCode::NOT_FOUND),
        (serde_json::json!({ "ids": [id, "nonsense"], "action": "pause" }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "ids": [id], "action": "label", "label": "x".repeat(33) }), StatusCode::BAD_REQUEST),
        (serde_json::json!({ "ids": [id], "action": "explode" }), StatusCode::UNPROCESSABLE_ENTITY),
    ];
    for (body, expected) in refused {
        assert_eq!(batch(body.clone()).await.status(), expected, "{body}");
    }
    let now = daemon.json("/torrents", cookie).await;
    assert_eq!((now[0]["state"].as_str(), now[0]["label"].is_null()), (Some("downloading"), true), "{now}");
    let result = |response: reqwest::Response| async move { serde_json::from_slice::<serde_json::Value>(&response.bytes().await.unwrap()).unwrap() };
    let paused = result(batch(serde_json::json!({ "ids": [id], "action": "pause" })).await).await;
    assert_eq!(paused, serde_json::json!({ "done": 1, "failed": [] }));
    assert_eq!(result(batch(serde_json::json!({ "ids": [id], "action": "label", "label": " both " })).await).await["done"], 1);
    let now = daemon.json("/torrents", cookie).await;
    assert_eq!((now[0]["state"].as_str(), now[0]["label"].as_str()), (Some("paused"), Some("both")), "{now}");
    assert_eq!(result(batch(serde_json::json!({ "ids": [id], "action": "resume" })).await).await["done"], 1);
    daemon.wait_for_state(cookie, "downloading").await;
    assert_eq!(result(batch(serde_json::json!({ "ids": [], "action": "remove" })).await).await["done"], 0);
    let removed = result(batch(serde_json::json!({ "ids": [id], "action": "remove", "delete_data": true })).await).await;
    assert_eq!(removed["done"], 1);
    assert_eq!(daemon.json("/torrents", cookie).await, serde_json::json!([]));
    assert!(!file.exists());

    // A label that cannot be stored refuses the whole request.
    let long = format!("/torrents?label={}", "x".repeat(33));
    assert_eq!(daemon.send(post.clone(), &long, cookie, TORRENT.to_vec()).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(daemon.json("/torrents", cookie).await, serde_json::json!([]));
    // Added paused and labelled: nothing starts and nothing is put on disk,
    // also after a restart, until it is resumed.
    let quiet = "/torrents?paused=true&label=%20mock%20label";
    assert_eq!(daemon.send(post.clone(), quiet, cookie, TORRENT.to_vec()).await.status(), StatusCode::CREATED);
    let list = daemon.json("/torrents", cookie).await;
    assert_eq!((list[0]["state"].as_str(), list[0]["label"].as_str()), (Some("paused"), Some("mock label")), "{list}");
    assert_eq!(daemon.json(&format!("/torrents/{id}"), cookie).await["files"][0]["path"], "hello");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!file.exists());
    let reloaded = Daemon::manager(&daemon.db, &daemon.dir).await.list();
    assert_eq!((reloaded[0].state, reloaded[0].label.as_deref()), ("paused", Some("mock label")));
    assert!(!file.exists());
    assert_eq!(daemon.send(post.clone(), &resume, cookie, vec![]).await.status(), StatusCode::NO_CONTENT);
    daemon.wait_for_state(cookie, "downloading").await;
    assert_eq!(daemon.send(delete, &remove, cookie, vec![]).await.status(), StatusCode::NO_CONTENT);

    // Logging out invalidates the session on the server.
    assert_eq!(daemon.send(post, "/logout", cookie, vec![]).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(get, "/session", cookie, vec![]).await.status(), StatusCode::UNAUTHORIZED);

    std::fs::remove_dir_all(&daemon.dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn throttles_repeated_login_failures() {
    let daemon = Daemon::start("throttles_repeated_login_failures").await;
    let login_from = |address: &'static str, password: &'static str, proto: &'static str| {
        let url = format!("http://{}/api/v1/login", daemon.addr);
        let request = daemon.http.post(url).header("Content-Type", "application/json");
        let request = request.header("X-Forwarded-For", address).header("X-Forwarded-Proto", proto);
        async move { request.body(format!(r#"{{"password":"{password}"}}"#)).send().await.unwrap() }
    };
    for _ in 0..10 {
        assert_eq!(login_from("198.51.100.7", "wrong password", "http").await.status(), StatusCode::UNAUTHORIZED);
    }
    // Further attempts from that address are refused, including with the
    // right password; other addresses are not affected.
    assert_eq!(login_from("198.51.100.7", PASSWORD, "http").await.status(), StatusCode::TOO_MANY_REQUESTS);
    let elsewhere = login_from("198.51.100.8", PASSWORD, "http").await;
    assert_eq!(elsewhere.status(), StatusCode::NO_CONTENT);
    assert!(!elsewhere.headers()["set-cookie"].to_str().unwrap().contains("Secure"));
    // Behind a proxy that reports HTTPS, the cookie is limited to HTTPS.
    let secure = login_from("198.51.100.8", PASSWORD, "https").await;
    assert!(secure.headers()["set-cookie"].to_str().unwrap().ends_with("; Secure"));
    std::fs::remove_dir_all(&daemon.dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn adds_magnet_links_through_the_api() {
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let daemon = Daemon::start_with("adds_magnet_links_through_the_api", settings.clone()).await;
    let set_cookie = daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().to_owned();
    let cookie = set_cookie.split(';').next().unwrap();

    // A real one-piece torrent of the five bytes "hello", seeded by a
    // separate session.
    let mut torrent = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    torrent.extend_from_slice(b"ee");
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    let seed_dir = daemon.dir.join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::write(seed_dir.join("hello"), b"hello").unwrap();
    let seed_session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let seed = seed_session
        .add(meta.clone(), {
            let mut it = Options::new(seed_dir);
            it.peers = vec![];
            it.resume = None;
            it
        })
        .unwrap();
    seed.wait_complete().await.unwrap();

    let id = auth::hex(&meta.info_hash);
    let link = |extra: &str| serde_json::json!({ "uri": format!("magnet:?xt=urn:btih:{id}&dn=pending+name{extra}") });
    let magnet = "/torrents/magnet";
    let bad = serde_json::json!({ "uri": "https://example.org/file.torrent" });
    assert_eq!(daemon.post_json(magnet, cookie, bad).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(daemon.post_json(magnet, "", link("")).await.status(), StatusCode::UNAUTHORIZED);

    // Without any peer the link waits for its metadata, and survives a restart.
    assert_eq!(daemon.post_json(magnet, cookie, link("")).await.status(), StatusCode::CREATED);
    assert_eq!(daemon.post_json(magnet, cookie, link("")).await.status(), StatusCode::CONFLICT);
    daemon.wait_for_state(cookie, "metadata").await;
    let list = daemon.json("/torrents", cookie).await;
    assert_eq!((list[0]["id"].as_str(), list[0]["name"].as_str(), list[0]["size"].as_u64()), (Some(id.as_str()), Some("pending name"), Some(0)));
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!(detail["files"], serde_json::json!([]));
    // Its trackers can be changed while it waits; it then looks again.
    let trackers = serde_json::json!({ "tiers": [["http://127.0.0.1:1/announce"], ["udp://127.0.0.1:1/announce"]] });
    let changed = daemon.http.put(format!("http://{}/api/v1/torrents/{id}/trackers", daemon.addr)).header("Cookie", cookie);
    let changed = changed.header("Content-Type", "application/json").body(trackers.to_string()).send().await.unwrap();
    assert_eq!(changed.status(), StatusCode::NO_CONTENT);
    daemon.wait_for_state(cookie, "metadata").await;
    assert_eq!(daemon.json(&format!("/torrents/{id}"), cookie).await["trackers"], trackers["tiers"]);
    let reloaded = Daemon::manager(&daemon.db, &daemon.dir).await.list();
    assert_eq!((reloaded[0].name.as_str(), reloaded[0].state), ("pending name", "metadata"));
    let remove = format!("/torrents/{id}?delete_data=true");
    assert_eq!(daemon.send(Method::DELETE, &remove, cookie, vec![]).await.status(), StatusCode::NO_CONTENT);

    // With a peer, the metadata arrives, is stored and the download completes.
    let with_peer = link(&format!("&x.pe=127.0.0.1:{}", seed_session.port()));
    assert_eq!(daemon.post_json(magnet, cookie, with_peer).await.status(), StatusCode::CREATED);
    daemon.wait_for_state(cookie, "seeding").await;
    let list = daemon.json("/torrents", cookie).await;
    assert_eq!((list[0]["name"].as_str(), list[0]["size"].as_u64()), (Some("hello"), Some(5)));
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!(detail["files"][0]["path"], "hello");
    assert_eq!(std::fs::read(daemon.dir.join("downloads/hello")).unwrap(), b"hello");
    // The metadata is written to the database shortly after it shows in the list.
    let mut stored = daemon.db.torrents().unwrap();
    for _ in 0..600 {
        if matches!(stored[0].source, Source::File(_)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        stored = daemon.db.torrents().unwrap();
    }
    assert!(matches!(&stored[0].source, Source::File(file) if Metainfo::from_bytes(file).unwrap().info_hash == meta.info_hash));

    std::fs::remove_dir_all(&daemon.dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn selects_files_limits_rates_and_lists_peers() {
    use sha1::{Digest, Sha1};

    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let daemon = Daemon::start_with("selects_files_limits_rates_and_lists_peers", settings.clone()).await;
    let set_cookie = daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().to_owned();
    let cookie = set_cookie.split(';').next().unwrap();
    let put = |path: String, body: serde_json::Value| {
        let url = format!("http://{}/api/v1{path}", daemon.addr);
        let request = daemon.http.put(url).header("Cookie", cookie).header("Content-Type", "application/json");
        async move { request.body(body.to_string()).send().await.unwrap().status() }
    };

    // Two files of 40 000 bytes in five 16 KiB pieces, seeded by a separate session.
    let data: Vec<u8> = (0..80_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
    let pieces: Vec<u8> = data.chunks(16384).flat_map(Sha1::digest).collect();
    let mut torrent = b"d4:infod5:filesld6:lengthi40000e4:pathl1:aeed6:lengthi40000e4:pathl1:beee4:name3:two12:piece lengthi16384e6:pieces100:".to_vec();
    torrent.extend_from_slice(&pieces);
    torrent.extend_from_slice(b"ee");
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    let seed_dir = daemon.dir.join("seed");
    std::fs::create_dir_all(seed_dir.join("two")).unwrap();
    std::fs::write(seed_dir.join("two/a"), &data[..40_000]).unwrap();
    std::fs::write(seed_dir.join("two/b"), &data[40_000..]).unwrap();
    let seed_session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let options = {
        let mut it = Options::new(seed_dir);
        it.peers = vec![];
        it.resume = None;
        it
    };
    let seed = seed_session.add(meta.clone(), options).unwrap();
    seed.wait_complete().await.unwrap();

    // A torrent file tells what it holds without being added.
    let inspected = daemon.send(Method::POST, "/torrents/inspect", cookie, torrent.clone()).await;
    assert_eq!(inspected.status(), StatusCode::OK);
    let inspected: serde_json::Value = serde_json::from_slice(&inspected.bytes().await.unwrap()).unwrap();
    let expected = serde_json::json!({
        "id": auth::hex(&meta.info_hash), "name": "two", "size": 80_000, "private": false, "present": false,
        "files": [{ "index": 0, "path": "two/a", "size": 40_000 }, { "index": 1, "path": "two/b", "size": 40_000 }],
    });
    assert_eq!(inspected, expected);
    assert_eq!(daemon.json("/torrents", cookie).await, serde_json::json!([]));
    assert_eq!(daemon.send(Method::POST, "/torrents/inspect", cookie, b"not a torrent".to_vec()).await.status(), StatusCode::BAD_REQUEST);

    // Limits are validated, applied and stored.
    let zone = daemon.json("/settings", cookie).await["time_zone"].as_str().expect("a time zone is named").to_owned();
    let no_alternative = serde_json::json!({
        "limit_down": 0, "limit_up": 0, "enabled": false, "scheduled": false, "from_minute": 0, "to_minute": 0, "days": 0, "more": [],
    });
    let settings = |down: u64| {
        serde_json::json!({
            "limit_down": down, "limit_up": 0, "seed_ratio_percent": 0, "seed_minutes": 0, "seed_idle_minutes": 0, "seed_action": "stop",
            "peer_limit_down": 0, "peer_limit_up": 0, "alternative": no_alternative, "max_downloads": 0, "queue_stalled_minutes": 0, "alternative_active": false,
            "effective_limit_down": down, "effective_limit_up": 0, "time_zone": zone,
        })
    };
    assert_eq!(daemon.json("/settings", cookie).await, settings(0));
    let slow = serde_json::json!({ "limit_down": 10_000, "limit_up": 0 });
    assert_eq!(put("/settings".into(), serde_json::json!({ "limit_down": -1, "limit_up": 0 })).await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(put("/settings".into(), slow.clone()).await, StatusCode::NO_CONTENT);
    // The seeding limits may be left out, which means none.
    assert_eq!(daemon.json("/settings", cookie).await, settings(10_000));
    assert_eq!(daemon.db.rate_limits().unwrap(), (10_000, 0));
    // Alternative limits take over when switched on, and while a schedule
    // covers the moment; the usual ones stay stored.
    let with = |alternative: serde_json::Value| serde_json::json!({ "limit_down": 10_000, "limit_up": 0, "alternative": alternative });
    let effective = async || {
        let now = daemon.json("/settings", cookie).await;
        (now["alternative_active"].as_bool().unwrap(), now["effective_limit_down"].as_u64().unwrap(), now["effective_limit_up"].as_u64().unwrap())
    };
    let switched_on = serde_json::json!({ "limit_down": 2_000, "limit_up": 3_000, "enabled": true });
    assert_eq!(put("/settings".into(), with(switched_on)).await, StatusCode::NO_CONTENT);
    assert_eq!(effective().await, (true, 2_000, 3_000));
    assert_eq!((daemon.json("/settings", cookie).await["limit_down"].as_u64(), daemon.db.rate_limits().unwrap()), (Some(10_000), (10_000, 0)));
    assert!(daemon.db.alternative_limits().unwrap().enabled);
    // A period from midnight to midnight on every day is always.
    let every_day = serde_json::json!({ "limit_down": 4_000, "scheduled": true, "days": 127 });
    assert_eq!(put("/settings".into(), with(every_day)).await, StatusCode::NO_CONTENT);
    assert_eq!(effective().await, (true, 4_000, 0));
    let no_day = serde_json::json!({ "limit_down": 4_000, "scheduled": true, "days": 0, "from_minute": 5000 });
    assert_eq!(put("/settings".into(), with(no_day)).await, StatusCode::NO_CONTENT);
    assert_eq!(effective().await, (false, 10_000, 0));
    assert_eq!(daemon.db.alternative_limits().unwrap().from_minute, 1439, "times are kept within a day");
    // A second period beside one that never holds: the limits are in
    // force while any period covers the moment. No more than seven more.
    let two = serde_json::json!({ "limit_down": 4_000, "scheduled": true, "days": 0, "more": [{ "days": 0, "to_minute": 60 }, { "days": 127 }] });
    assert_eq!(put("/settings".into(), with(two)).await, StatusCode::NO_CONTENT);
    assert_eq!(effective().await, (true, 4_000, 0));
    assert_eq!(daemon.json("/settings", cookie).await["alternative"]["more"][1], serde_json::json!({ "from_minute": 0, "to_minute": 0, "days": 127 }));
    let many: Vec<_> = (0..9).map(|_| serde_json::json!({ "days": 0, "from_minute": 9000 })).collect();
    assert_eq!(put("/settings".into(), with(serde_json::json!({ "scheduled": true, "more": many }))).await, StatusCode::NO_CONTENT);
    let kept = daemon.db.alternative_limits().unwrap().more;
    assert_eq!((kept.len(), kept[0].from_minute), (7, 1439));
    assert_eq!(effective().await, (false, 10_000, 0));
    // Each peer can have a limit of its own, which is kept.
    let per_peer = serde_json::json!({ "limit_down": 10_000, "limit_up": 0, "peer_limit_down": 7_000, "peer_limit_up": 8_000 });
    assert_eq!(put("/settings".into(), per_peer).await, StatusCode::NO_CONTENT);
    let now = daemon.json("/settings", cookie).await;
    assert_eq!(
        (now["peer_limit_down"].as_u64(), now["peer_limit_up"].as_u64(), daemon.db.peer_rate_limits().unwrap()),
        (Some(7_000), Some(8_000), (7_000, 8_000))
    );
    assert_eq!(put("/settings".into(), with(serde_json::json!({ "days": 300 }))).await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(put("/settings".into(), slow.clone()).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/settings", cookie).await, settings(10_000));

    // A magnet link has no files to select until its metadata arrives.
    let id = auth::hex(&meta.info_hash);
    let link = serde_json::json!({ "uri": format!("magnet:?xt=urn:btih:{id}&x.pe=127.0.0.1:{}", seed_session.port()) });
    let files = format!("/torrents/{id}/files");
    let only_first = serde_json::json!({ "unwanted": [1] });
    assert_eq!(put(files.clone(), only_first.clone()).await, StatusCode::NOT_FOUND);
    assert_eq!(daemon.post_json("/torrents/magnet", cookie, link).await.status(), StatusCode::CREATED);
    for _ in 0..1000 {
        if put(files.clone(), only_first.clone()).await != StatusCode::CONFLICT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(put(files.clone(), only_first.clone()).await, StatusCode::NO_CONTENT);
    assert_eq!(put(files.clone(), serde_json::json!({ "unwanted": [2] })).await, StatusCode::BAD_REQUEST);

    // While the limit holds the download back, the seed shows as a peer.
    let peers_path = format!("/torrents/{id}/peers");
    let mut peers = daemon.json(&peers_path, cookie).await;
    for _ in 0..600 {
        // The peer's bitfield arrives a moment after the connection.
        if peers[0]["progress"] == 1.0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        peers = daemon.json(&peers_path, cookie).await;
    }
    assert_eq!(peers.as_array().unwrap().len(), 1, "{peers}");
    assert_eq!(peers[0]["address"], format!("127.0.0.1:{}", seed_session.port()));
    assert!(peers[0]["client"].as_str().unwrap().starts_with("Athelion "), "{peers}");
    assert_eq!((peers[0]["progress"].as_f64(), peers[0]["outgoing"].as_bool()), (Some(1.0), Some(true)));
    // A peer can be disconnected by its address and port; one that is not
    // connected makes no difference.
    let delete = async |path: String| daemon.send(Method::DELETE, &path, cookie, Vec::new()).await.status();
    assert_eq!(delete(format!("{peers_path}/127.0.0.1")).await, StatusCode::BAD_REQUEST);
    assert_eq!(delete(format!("{peers_path}/127.0.0.1:1")).await, StatusCode::NO_CONTENT);
    assert_eq!(delete(format!("/torrents/{}/peers/127.0.0.1:1", "0".repeat(40))).await, StatusCode::NOT_FOUND);
    assert_eq!(daemon.json(&peers_path, cookie).await.as_array().unwrap().len(), 1);
    // Peers can be named by hand, a few at a time.
    let name = async |path: &str, peers: serde_json::Value| daemon.post_json(path, cookie, peers).await.status();
    assert_eq!(name(&peers_path, serde_json::json!({ "peers": ["127.0.0.1:1", "[::1]:2"] })).await, StatusCode::NO_CONTENT);
    assert_eq!(name(&peers_path, serde_json::json!({ "peers": ["nowhere"] })).await, StatusCode::BAD_REQUEST);
    assert_eq!(name(&peers_path, serde_json::json!({ "peers": [] })).await, StatusCode::BAD_REQUEST);
    assert_eq!(name(&peers_path, serde_json::json!({ "peers": vec!["127.0.0.1:1"; 17] })).await, StatusCode::BAD_REQUEST);
    assert_eq!(name(&format!("/torrents/{}/peers", "0".repeat(40)), serde_json::json!({ "peers": ["127.0.0.1:1"] })).await, StatusCode::NOT_FOUND);
    assert_eq!(put("/settings".into(), serde_json::json!({ "limit_down": 0, "limit_up": 0 })).await, StatusCode::NO_CONTENT);

    // Only the first file's three pieces are fetched; the last of them
    // also holds the start of the second file.
    daemon.wait_for_state(cookie, "seeding").await;
    let list = daemon.json("/torrents", cookie).await;
    assert_eq!((list[0]["size"].as_u64(), list[0]["wanted"].as_u64(), list[0]["left"].as_u64()), (Some(80_000), Some(49_152), Some(0)));
    assert_eq!(list[0]["pieces_done"], 3);
    let mut detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    for _ in 0..600 {
        if detail["files"][0]["done"] == 40_000 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    }
    assert_eq!(
        detail["files"][0],
        serde_json::json!({ "index": 0, "path": "two/a", "size": 40_000, "done": 40_000, "wanted": true, "high": false, "low": false })
    );
    assert_eq!(
        detail["files"][1],
        serde_json::json!({ "index": 1, "path": "two/b", "size": 40_000, "done": 9_152, "wanted": false, "high": false, "low": false })
    );
    assert_eq!(std::fs::read(daemon.dir.join("downloads/two/a")).unwrap(), data[..40_000]);
    assert_eq!(daemon.db.torrents().unwrap()[0].record.unwanted, [1]);

    // Selecting the second file as well finishes the torrent.
    assert_eq!(put(files, serde_json::json!({ "unwanted": [] })).await, StatusCode::NO_CONTENT);
    for _ in 0..300 {
        if daemon.json("/torrents", cookie).await[0]["pieces_done"] == 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(std::fs::read(daemon.dir.join("downloads/two/b")).unwrap(), data[40_000..]);

    // Priorities are validated, stored and shown.
    let files = format!("/torrents/{id}/files");
    assert_eq!(put(files.clone(), serde_json::json!({ "unwanted": [], "high": [5] })).await, StatusCode::BAD_REQUEST);
    assert_eq!(put(files.clone(), serde_json::json!({ "unwanted": [0], "high": [1, 0, 1] })).await, StatusCode::NO_CONTENT);
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!((&detail["files"][0]["high"], &detail["files"][1]["high"]), (&serde_json::json!(false), &serde_json::json!(true)));
    // Last, for a file that is wanted and not first; first wins over last.
    assert_eq!(put(files.clone(), serde_json::json!({ "unwanted": [], "low": [7] })).await, StatusCode::BAD_REQUEST);
    assert_eq!(put(files.clone(), serde_json::json!({ "unwanted": [], "high": [1], "low": [0, 1] })).await, StatusCode::NO_CONTENT);
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    let marks = |file: usize| (detail["files"][file]["high"].as_bool().unwrap(), detail["files"][file]["low"].as_bool().unwrap());
    assert_eq!((marks(0), marks(1)), ((false, true), (true, false)));
    assert_eq!(daemon.db.torrents().unwrap()[0].record.low, [0]);
    assert_eq!(put(files.clone(), serde_json::json!({ "unwanted": [0], "high": [1] })).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.db.torrents().unwrap()[0].record.high, [1]);
    assert_eq!(put(files, serde_json::json!({ "unwanted": [] })).await, StatusCode::NO_CONTENT);

    // Trackers can be replaced; bad addresses and excessive lists are refused.
    let trackers = format!("/torrents/{id}/trackers");
    let dead = "http://127.0.0.1:1/announce";
    assert_eq!(daemon.json(&trackers, cookie).await, serde_json::json!([]));
    for bad in ["ftp://tracker.test/announce", "not a url", "http://user:secret@tracker.test/announce"] {
        assert_eq!(put(trackers.clone(), serde_json::json!({ "tiers": [[dead], [bad]] })).await, StatusCode::BAD_REQUEST, "{bad}");
    }
    let many: Vec<Vec<String>> = (0..17).map(|n| vec![format!("udp://tracker{n}.test:6969")]).collect();
    assert_eq!(put(trackers.clone(), serde_json::json!({ "tiers": many })).await, StatusCode::BAD_REQUEST);
    assert_eq!(daemon.json(&trackers, cookie).await, serde_json::json!([]), "a refused list changes nothing");
    assert_eq!(put(trackers.clone(), serde_json::json!({ "tiers": [[dead, dead], []] })).await, StatusCode::NO_CONTENT);
    let mut listed = daemon.json(&trackers, cookie).await;
    for _ in 0..300 {
        if listed[0]["state"] == "failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        listed = daemon.json(&trackers, cookie).await;
    }
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!((&listed[0]["url"], &listed[0]["tier"], &listed[0]["state"]), (&serde_json::json!(dead), &serde_json::json!(0), &serde_json::json!("failed")));
    assert!(listed[0]["error"].is_string() && listed[0]["last_announce"].is_u64() && listed[0]["peers"].is_null(), "{listed}");
    assert_eq!(daemon.json(&format!("/torrents/{id}"), cookie).await["trackers"], serde_json::json!([[dead]]));
    assert_eq!(daemon.db.torrents().unwrap()[0].record.trackers, Some(vec![vec![dead.to_owned()]]));
    // Paused, the tracker is still listed with when it was last asked.
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/pause"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    let paused = daemon.json(&trackers, cookie).await;
    assert_eq!((&paused[0]["url"], &paused[0]["state"]), (&serde_json::json!(dead), &serde_json::json!("inactive")));
    assert!(paused[0]["last_announce"].is_u64() && paused[0]["next_announce"].is_null(), "{paused}");
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/resume"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    // The torrent file handed out names the trackers as they are now and
    // is otherwise the same torrent.
    let exported = daemon.send(Method::GET, &format!("/torrents/{id}/file"), cookie, Vec::new()).await;
    assert_eq!(exported.status(), StatusCode::OK);
    assert_eq!(exported.headers()["content-type"], "application/x-bittorrent");
    let saved_as = exported.headers()["content-disposition"].to_str().unwrap().to_owned();
    assert!(saved_as.starts_with(&format!("attachment; filename=\"{id}.torrent\"; filename*=UTF-8''")) && saved_as.ends_with(".torrent"), "{saved_as}");
    let exported = Metainfo::from_bytes(&exported.bytes().await.unwrap()).unwrap();
    assert_eq!((auth::hex(&exported.info_hash), exported.trackers), (id.clone(), vec![vec![dead.to_owned()]]));
    let absent = format!("/torrents/{}/file", "0".repeat(40));
    assert_eq!(daemon.send(Method::GET, &absent, cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/announce"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(put(trackers.clone(), serde_json::json!({ "tiers": [] })).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json(&trackers, cookie).await, serde_json::json!([]));

    // A re-check finds damage that fast resume would have trusted.
    let damaged = daemon.dir.join("downloads/two/b");
    let mut bytes = std::fs::read(&damaged).unwrap();
    *bytes.last_mut().unwrap() ^= 0xff;
    std::fs::write(&damaged, bytes).unwrap();
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{}/recheck", "0".repeat(40)), cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);
    // Stopping the torrent first can take seconds, here because of a
    // tracker that never answers. All that time it is shown as being
    // checked, never as failed.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung = serde_json::json!({ "tiers": [[format!("http://{}/announce", silent.local_addr().unwrap())]] });
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            held.push(stream);
        }
    });
    assert_eq!(put(format!("/torrents/{id}/trackers"), hung).await, StatusCode::NO_CONTENT);
    // The seed is still there and would bring the damaged piece back
    // within a moment of the check: a limit holds it off long enough for
    // what the check found to be looked at.
    assert_eq!(put("/settings".into(), serde_json::json!({ "limit_down": 500, "limit_up": 0 })).await, StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let path = format!("/torrents/{id}/recheck");
    let rechecking = daemon.send(Method::POST, &path, cookie, Vec::new());
    tokio::pin!(rechecking);
    let mut seen = Vec::new();
    let answer = loop {
        tokio::select! {
            response = &mut rechecking => break response,
            _ = tokio::time::sleep(Duration::from_millis(20)) => {
                let entry = daemon.json("/torrents", cookie).await[0].clone();
                seen.push((entry["state"].as_str().unwrap().to_owned(), entry["error"].clone()));
            }
        }
    };
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    assert!(seen.len() > 10, "the stop was too quick to observe: {seen:?}");
    // The check itself is quick, so the download may be on again at the end.
    let fine = |(state, error): &(String, serde_json::Value)| (state == "checking" || state == "downloading") && error.is_null();
    assert!(seen.iter().all(fine), "{seen:?}");
    assert!(seen.iter().filter(|(state, _)| state == "checking").count() > 10, "{seen:?}");
    assert_eq!(put(format!("/torrents/{id}/trackers"), serde_json::json!({ "tiers": [] })).await, StatusCode::NO_CONTENT);
    let mut list = daemon.json("/torrents", cookie).await;
    for _ in 0..300 {
        if list[0]["state"] == "downloading" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        list = daemon.json("/torrents", cookie).await;
    }
    assert_eq!(
        (&list[0]["state"], list[0]["pieces_done"].as_u64(), list[0]["left"].as_u64()),
        (&serde_json::json!("downloading"), Some(4), Some(14_464)),
        "{list}"
    );
    // The piece map shows which one is missing: the last.
    let map = daemon.json(&format!("/torrents/{id}/pieces"), cookie).await;
    assert_eq!((&map["total"], &map["have"]), (&serde_json::json!(5), &serde_json::json!("f0")));
    // Whether it is on its way depends on a peer being connected just now.
    assert!(map["fetching"] == "00" || map["fetching"] == "08", "{map}");
    // No web seeds: an empty list, and no torrent: no list.
    assert_eq!(daemon.json(&format!("/torrents/{id}/web-seeds"), cookie).await, serde_json::json!([]));
    assert_eq!(daemon.send(Method::GET, &format!("/torrents/{}/web-seeds", "0".repeat(40)), cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);
    // The seed has it, so nobody is known to lack it.
    assert_eq!(map["absent"], "00", "{map}");
    assert_eq!(put("/settings".into(), serde_json::json!({ "limit_down": 0, "limit_up": 0 })).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(Method::GET, &format!("/torrents/{}/pieces", "0".repeat(40)), cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);

    // Paused, the check waits for the torrent to be resumed.
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/pause"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/recheck"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    let list = daemon.json("/torrents", cookie).await;
    assert_eq!((&list[0]["state"], list[0]["pieces_done"].as_u64()), (&serde_json::json!("paused"), Some(0)));
    assert!(daemon.db.torrents().unwrap()[0].resume.as_ref().is_some_and(|resume| resume.is_empty()));

    // Web seeds can be set by hand in place of the torrent's own, and the
    // torrent given back its own; only http and https addresses count.
    let seeds = |seeds: serde_json::Value| {
        let request = daemon.http.put(format!("http://{}/api/v1/torrents/{id}/web-seeds", daemon.addr)).header("Cookie", cookie);
        let request = request.header("Content-Type", "application/json").body(serde_json::json!({ "web_seeds": seeds }).to_string());
        async move { request.send().await.unwrap().status() }
    };
    let mirror = "http://mirror.example.invalid/pub/";
    assert_eq!(seeds(serde_json::json!([mirror, format!(" {mirror} ")])).await, StatusCode::NO_CONTENT);
    let listed = daemon.json(&format!("/torrents/{id}/web-seeds"), cookie).await;
    assert_eq!((listed.as_array().unwrap().len(), &listed[0]["url"]), (1, &serde_json::json!(mirror)), "{listed}");
    assert_eq!(daemon.db.torrents().unwrap()[0].record.web_seeds, Some(vec![mirror.to_owned()]));
    for bad in [serde_json::json!(["udp://tracker.example.invalid:6969"]), serde_json::json!(["ftp://mirror.example.invalid/"]), serde_json::json!(["mirror"])]
    {
        assert_eq!(seeds(bad).await, StatusCode::BAD_REQUEST);
    }
    let many: Vec<String> = (0..9).map(|n| format!("http://mirror{n}.example.invalid/")).collect();
    assert_eq!(seeds(serde_json::json!(many)).await, StatusCode::BAD_REQUEST);
    assert_eq!(seeds(serde_json::Value::Null).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json(&format!("/torrents/{id}/web-seeds"), cookie).await, serde_json::json!([]));
    assert_eq!(daemon.db.torrents().unwrap()[0].record.web_seeds, None);
    std::fs::remove_dir_all(&daemon.dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn manages_api_tokens_and_the_password() {
    let daemon = Daemon::start("manages_api_tokens_and_the_password").await;
    let set_cookie = daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().to_owned();
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    let url = |path: &str| format!("http://{}/api/v1{path}", daemon.addr);
    let with_token = |method: Method, path: &str, token: &str| {
        let request = daemon.http.request(method, url(path)).header("Authorization", format!("Bearer {token}"));
        async move { request.header("Content-Type", "application/json").body("{}").send().await.unwrap().status() }
    };

    // A token is shown once, listed without its value and stored as a digest.
    for name in ["", "   ", &"x".repeat(65), "two\nlines"] {
        let refused = daemon.post_json("/tokens", &cookie, serde_json::json!({ "name": name })).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{name:?}");
    }
    let created = daemon.post_json("/tokens", &cookie, serde_json::json!({ "name": " backup script " })).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created: serde_json::Value = serde_json::from_slice(&created.bytes().await.unwrap()).unwrap();
    let token = created["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("ath_") && token.len() == 68, "{token}");
    let listed = daemon.json("/tokens", &cookie).await;
    let entry =
        serde_json::json!({ "id": created["id"], "name": "backup script", "created_at": created["created_at"], "read_only": false, "expires_at": null });
    assert_eq!(listed, serde_json::json!([entry]));

    // A read-only token can look at everything it could otherwise change,
    // and an expiry is bounded and kept.
    for days in [0, 3661] {
        let refused = daemon.post_json("/tokens", &cookie, serde_json::json!({ "name": "x", "expires_in_days": days })).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{days}");
    }
    let limited = serde_json::json!({ "name": "dashboard", "read_only": true, "expires_in_days": 30 });
    let limited = daemon.post_json("/tokens", &cookie, limited).await;
    assert_eq!(limited.status(), StatusCode::CREATED);
    let limited: serde_json::Value = serde_json::from_slice(&limited.bytes().await.unwrap()).unwrap();
    assert_eq!(limited["read_only"], true);
    assert_eq!(limited["expires_at"].as_u64().unwrap(), limited["created_at"].as_u64().unwrap() + 30 * 86_400);
    let reader = limited["token"].as_str().unwrap().to_owned();
    assert_eq!(with_token(Method::GET, "/torrents", &reader).await, StatusCode::OK);
    assert_eq!(with_token(Method::GET, "/settings", &reader).await, StatusCode::OK);
    assert_eq!(with_token(Method::PUT, "/settings", &reader).await, StatusCode::FORBIDDEN);
    assert_eq!(with_token(Method::POST, "/torrents/magnet", &reader).await, StatusCode::FORBIDDEN);
    assert_eq!(with_token(Method::DELETE, &format!("/torrents/{}", "0".repeat(40)), &reader).await, StatusCode::FORBIDDEN);
    // Past its expiry a token is unknown.
    let digest = auth::token_digest(&reader);
    let expiry = limited["expires_at"].as_u64().unwrap();
    assert!(daemon.db.api_token(&digest, expiry - 1).unwrap().is_some());
    assert!(daemon.db.api_token(&digest, expiry).unwrap().is_none());
    let id = limited["id"].as_str().unwrap();
    assert_eq!(daemon.send(Method::DELETE, &format!("/tokens/{id}"), &cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    let database = std::fs::read(daemon.dir.join("state.redb")).unwrap();
    assert!(!database.windows(token.len()).any(|window| window == token.as_bytes()), "the token itself is not stored");

    // The token opens the API, but not what belongs to the password holder.
    assert_eq!(with_token(Method::GET, "/torrents", &token).await, StatusCode::OK);
    assert_eq!(with_token(Method::GET, "/torrents", "ath_0000").await, StatusCode::UNAUTHORIZED);
    assert_eq!(with_token(Method::GET, "/tokens", &token).await, StatusCode::FORBIDDEN);
    assert_eq!(with_token(Method::POST, "/tokens", &token).await, StatusCode::FORBIDDEN);
    assert_eq!(with_token(Method::PUT, "/password", &token).await, StatusCode::FORBIDDEN);
    assert_eq!(with_token(Method::POST, "/logout", &token).await, StatusCode::FORBIDDEN);

    // Sessions are listed with their times only, and can be ended one by
    // one or all but the current one. A token cannot do either.
    let cookie_of = |response: Response| response.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let second = cookie_of(daemon.login(PASSWORD).await);
    let third = cookie_of(daemon.login(PASSWORD).await);
    let open = daemon.json("/sessions", &cookie).await;
    let open = open.as_array().unwrap();
    assert_eq!(open.len(), 3);
    assert_eq!(open.iter().filter(|session| session["current"] == true).count(), 1);
    // A sign-in lasts an hour unused and a day at most, and its cookie
    // goes with the browser; one that is kept lasts thirty days unused,
    // ninety at most, and its cookie stays.
    for session in open {
        let (created, expires, ends) = (session["created_at"].as_u64().unwrap(), session["expires_at"].as_u64().unwrap(), session["ends_at"].as_u64().unwrap());
        assert_eq!((expires - created, ends - created, &session["remembered"]), (3600, 86_400, &serde_json::json!(false)));
    }
    assert!(!daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().contains("Max-Age"));
    let body = format!(r#"{{"password":"{PASSWORD}","remember":true}}"#);
    let kept = daemon.http.post(url("/login")).header("Content-Type", "application/json").body(body).send().await.unwrap();
    let set_cookie = kept.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set_cookie.contains("; Max-Age=7776000"), "{set_cookie}");
    let kept = set_cookie.split(';').next().unwrap().to_owned();
    let mine = daemon.json("/sessions", &kept).await;
    let mine = mine.as_array().unwrap().iter().find(|session| session["current"] == true).unwrap().clone();
    assert_eq!(mine["expires_at"].as_u64().unwrap() - mine["created_at"].as_u64().unwrap(), 30 * 86_400);
    assert_eq!(mine["remembered"], true);
    assert_eq!(daemon.send(Method::DELETE, &format!("/sessions/{}", mine["id"].as_str().unwrap()), &cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert!(open.iter().all(|session| session.as_object().unwrap().len() == 6), "{open:?}");
    assert_eq!(with_token(Method::GET, "/sessions", &token).await, StatusCode::FORBIDDEN);
    let current_of_second = daemon.json("/sessions", &second).await;
    let id = current_of_second.as_array().unwrap().iter().find(|session| session["current"] == true).unwrap()["id"].as_str().unwrap().to_owned();
    assert_eq!(daemon.send(Method::DELETE, &format!("/sessions/{id}"), &cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(Method::DELETE, &format!("/sessions/{id}"), &cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(daemon.send(Method::GET, "/session", &second, Vec::new()).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(daemon.send(Method::GET, "/session", &third, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(Method::DELETE, "/sessions", &cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(Method::GET, "/session", &third, Vec::new()).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(daemon.json("/sessions", &cookie).await.as_array().unwrap().len(), 1);

    // Changing the password needs the current one and ends other sessions.
    let other = daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().to_owned();
    let other = other.split(';').next().unwrap().to_owned();
    let change = |current: &str, new: &str| {
        let body = serde_json::json!({ "current": current, "new": new }).to_string();
        let request = daemon.http.put(url("/password")).header("Cookie", &cookie).header("Content-Type", "application/json");
        async move { request.body(body).send().await.unwrap() }
    };
    let new_password = "another long password 2";
    assert_eq!(change("not the password", new_password).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(change(PASSWORD, "too short").await.status(), StatusCode::BAD_REQUEST);
    let changed = change(PASSWORD, new_password).await;
    assert_eq!(changed.status(), StatusCode::NO_CONTENT);
    let renewed = changed.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let session = |cookie: &str| {
        let request = daemon.http.get(url("/session")).header("Cookie", cookie);
        async move { request.send().await.unwrap().status() }
    };
    assert_eq!(session(&renewed).await, StatusCode::NO_CONTENT);
    assert_eq!(session(&cookie).await, StatusCode::UNAUTHORIZED, "the old session of the caller");
    assert_eq!(session(&other).await, StatusCode::UNAUTHORIZED, "sessions elsewhere");
    assert_eq!(daemon.login(PASSWORD).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(daemon.login(new_password).await.status(), StatusCode::NO_CONTENT);

    // Tokens outlive a password change and end when revoked.
    assert_eq!(with_token(Method::GET, "/torrents", &token).await, StatusCode::OK);
    let revoke = format!("/tokens/{}", created["id"].as_str().unwrap());
    assert_eq!(daemon.send(Method::DELETE, &revoke, &renewed, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.send(Method::DELETE, &revoke, &renewed, Vec::new()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(with_token(Method::GET, "/torrents", &token).await, StatusCode::UNAUTHORIZED);
    assert_eq!(daemon.json("/tokens", &renewed).await, serde_json::json!([]));

    // All tokens can be revoked at once, by the password holder only.
    let mut made = Vec::new();
    for name in ["one", "two"] {
        let created = daemon.post_json("/tokens", &renewed, serde_json::json!({ "name": name })).await;
        let created: serde_json::Value = serde_json::from_slice(&created.bytes().await.unwrap()).unwrap();
        made.push(created["token"].as_str().unwrap().to_owned());
    }
    assert_eq!(with_token(Method::DELETE, "/tokens", &made[0]).await, StatusCode::FORBIDDEN);
    assert_eq!(daemon.send(Method::DELETE, "/tokens", &renewed, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/tokens", &renewed).await, serde_json::json!([]));
    for token in &made {
        assert_eq!(with_token(Method::GET, "/torrents", token).await, StatusCode::UNAUTHORIZED);
    }

    std::fs::remove_dir_all(&daemon.dir).unwrap();
}

/// A magnet link added paused fetches its metadata and nothing else, so
/// that its files can be chosen before anything is downloaded.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_magnet_link_learns_its_files_and_downloads_nothing() {
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let daemon = Daemon::start_with("a_paused_magnet_link_learns_its_files", settings.clone()).await;
    let set_cookie = daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().to_owned();
    let cookie = set_cookie.split(';').next().unwrap();

    let mut torrent = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    torrent.extend_from_slice(b"ee");
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    let seed_dir = daemon.dir.join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::write(seed_dir.join("hello"), b"hello").unwrap();
    let seed_session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let seed = seed_session.add(meta.clone(), Options::new(seed_dir)).unwrap();
    seed.wait_complete().await.unwrap();
    let id = auth::hex(&meta.info_hash);
    let uri = format!("magnet:?xt=urn:btih:{id}&x.pe=127.0.0.1:{}", seed_session.port());

    let add = serde_json::json!({ "uri": uri, "paused": true });
    assert_eq!(daemon.post_json("/torrents/magnet", cookie, add).await.status(), StatusCode::CREATED);
    // Fetching, though paused; then paused, with its files known.
    let mut seen = Vec::new();
    for _ in 0..300 {
        let state = daemon.json("/torrents", cookie).await[0]["state"].as_str().unwrap().to_owned();
        if seen.last() != Some(&state) {
            seen.push(state);
        }
        if seen.last().unwrap() == "paused" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(seen.last().unwrap(), "paused", "{seen:?}");
    assert!(seen.iter().all(|state| state == "metadata" || state == "paused"), "{seen:?}");
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!(
        (&detail["name"], detail["files"].as_array().unwrap().len(), &detail["size"]),
        (&serde_json::json!("hello"), 1, &serde_json::json!(5)),
        "{detail}"
    );
    assert_eq!(detail["bytes_done"], 0);
    assert!(!daemon.dir.join("downloads/hello").exists(), "no file was made");
    assert!(daemon.db.torrents().unwrap()[0].record.paused);

    // Resumed, it downloads.
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/resume"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    daemon.wait_for_state(cookie, "seeding").await;
    assert_eq!(std::fs::read(daemon.dir.join("downloads/hello")).unwrap(), b"hello");

    // What was transferred is in the history of rates and in the totals.
    let mut history = daemon.json("/history", cookie).await;
    for _ in 0..600 {
        if history["total_downloaded"] == 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        history = daemon.json("/history", cookie).await;
    }
    assert_eq!((&history["total_downloaded"], &history["total_uploaded"]), (&serde_json::json!(5), &serde_json::json!(0)), "{history}");
    assert_eq!((&history["recent"]["step_secs"], &history["day"]["step_secs"]), (&serde_json::json!(1), &serde_json::json!(60)));
    let recent: u64 = history["recent"]["down"].as_array().unwrap().iter().map(|rate| rate.as_u64().unwrap()).sum();
    assert_eq!(recent, 5);
    assert!(history["totals_since"].as_u64().unwrap() > 1_600_000_000);
    let own = daemon.json(&format!("/torrents/{id}/history"), cookie).await;
    assert_eq!((&own["step_secs"], own["down"].is_array()), (&serde_json::json!(15), true), "{own}");
    assert_eq!(daemon.send(Method::GET, &format!("/torrents/{}/history", "0".repeat(40)), cookie, Vec::new()).await.status(), StatusCode::NOT_FOUND);

    seed.stop().await;
    std::fs::remove_dir_all(&daemon.dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn saves_elsewhere_moves_data_and_bans_addresses() {
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let daemon = Daemon::start_with("saves_elsewhere_moves_data_and_bans_addresses", settings.clone()).await;
    let set_cookie = daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().to_owned();
    let cookie = set_cookie.split(';').next().unwrap();
    let path = |below: &str| daemon.dir.join(below).to_str().unwrap().to_owned();

    // The five bytes "hello" again, seeded by a separate session.
    let mut torrent = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    torrent.extend_from_slice(b"ee");
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    let seed_dir = daemon.dir.join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::write(seed_dir.join("hello"), b"hello").unwrap();
    let seed_session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let seed = seed_session.add(meta.clone(), Options::new(seed_dir)).unwrap();
    seed.wait_complete().await.unwrap();
    let id = auth::hex(&meta.info_hash);
    let uri = format!("magnet:?xt=urn:btih:{id}&x.pe=127.0.0.1:{}", seed_session.port());

    let locations = daemon.json("/locations", cookie).await;
    assert_eq!(locations, serde_json::json!({ "default": path("downloads"), "allowed": [path("elsewhere")], "incomplete": null }));

    // Only the configured locations are accepted, without links on the way.
    std::fs::create_dir_all(daemon.dir.join("downloads")).unwrap();
    std::os::unix::fs::symlink(std::env::temp_dir(), daemon.dir.join("downloads/link")).unwrap();
    let outside = ["relative".to_owned(), "/etc".to_owned(), path("downloads/../seed"), path("downloads/link/x"), path("elsewhere-not")];
    for dir in outside {
        let refused = daemon.post_json("/torrents/magnet", cookie, serde_json::json!({ "uri": uri, "download_dir": dir })).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{dir}");
    }
    // The directory browser shows the directories of those locations:
    // names only, no files, not what a link points to, nothing outside.
    std::fs::create_dir_all(daemon.dir.join("downloads/Films/2026")).unwrap();
    std::fs::create_dir_all(daemon.dir.join("downloads/albums")).unwrap();
    std::fs::write(daemon.dir.join("downloads/a-file"), b"x").unwrap();
    let listed = daemon.json("/directories", cookie).await;
    let expected =
        serde_json::json!({ "path": path("downloads"), "parent": null, "exists": true, "directories": ["albums", "Films"], "files": [], "truncated": false });
    assert_eq!(listed, expected);
    let below = daemon.json(&format!("/directories?path={}", path("downloads/Films")), cookie).await;
    assert_eq!((&below["parent"], &below["directories"]), (&serde_json::json!(path("downloads")), &serde_json::json!(["2026"])));
    let new = daemon.json(&format!("/directories?path={}", path("elsewhere/not-yet")), cookie).await;
    assert_eq!((&new["exists"], &new["parent"]), (&serde_json::json!(false), &serde_json::json!(path("elsewhere"))));
    for dir in ["/etc".to_owned(), path("downloads/link"), path("downloads/../seed"), path("")] {
        let refused = daemon.send(Method::GET, &format!("/directories?path={dir}"), cookie, Vec::new()).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{dir}");
    }

    let add = serde_json::json!({ "uri": uri, "download_dir": path("elsewhere/sub/") });
    assert_eq!(daemon.post_json("/torrents/magnet", cookie, add).await.status(), StatusCode::CREATED);
    daemon.wait_for_state(cookie, "seeding").await;
    assert_eq!(std::fs::read(daemon.dir.join("elsewhere/sub/hello")).unwrap(), b"hello");
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!(detail["download_dir"], path("elsewhere/sub").as_str());
    assert_eq!((detail["downloaded"].as_u64(), detail["uploaded"].as_u64()), (Some(5), Some(0)));

    // Moving: refused if a file is in the way, and nothing is lost then.
    let daemon = &daemon;
    let location = format!("/torrents/{id}/location");
    let relocate = |dir: String| {
        let url = format!("http://{}/api/v1{location}", daemon.addr);
        let request = daemon.http.put(url).header("Cookie", cookie).header("Content-Type", "application/json");
        async move { request.body(serde_json::json!({ "download_dir": dir }).to_string()).send().await.unwrap().status() }
    };
    std::fs::write(daemon.dir.join("downloads/hello"), b"mine").unwrap();
    assert_eq!(relocate(path("downloads")).await, StatusCode::CONFLICT);
    assert_eq!(std::fs::read(daemon.dir.join("downloads/hello")).unwrap(), b"mine");
    assert_eq!(std::fs::read(daemon.dir.join("elsewhere/sub/hello")).unwrap(), b"hello");
    assert_eq!(relocate("/etc".to_owned()).await, StatusCode::BAD_REQUEST);
    daemon.wait_for_state(cookie, "seeding").await;

    assert_eq!(relocate(path("downloads/moved")).await, StatusCode::NO_CONTENT);
    assert_eq!(std::fs::read(daemon.dir.join("downloads/moved/hello")).unwrap(), b"hello");
    assert!(!daemon.dir.join("elsewhere/sub/hello").exists());
    // The directory it left is removed, the configured place above it is not.
    assert!(!daemon.dir.join("elsewhere/sub").exists() && daemon.dir.join("elsewhere").is_dir());
    daemon.wait_for_state(cookie, "seeding").await;
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!(detail["download_dir"], path("downloads/moved").as_str());
    assert_eq!(detail["downloaded"], 5, "nothing was fetched again, and the total survived the restart");
    assert_eq!(relocate(path("downloads/moved")).await, StatusCode::NO_CONTENT, "already there");
    let reloaded = Daemon::manager(&daemon.db, &daemon.dir).await.list();
    assert_eq!((reloaded[0].downloaded, reloaded[0].uploaded), (5, 0));

    // Labels group torrents; they are trimmed, bounded and kept.
    let label = |value: serde_json::Value| {
        let url = format!("http://{}/api/v1/torrents/{id}/label", daemon.addr);
        let request = daemon.http.put(url).header("Cookie", cookie).header("Content-Type", "application/json");
        async move { request.body(serde_json::json!({ "label": value }).to_string()).send().await.unwrap().status() }
    };
    assert_eq!(label(serde_json::json!("x".repeat(33))).await, StatusCode::BAD_REQUEST);
    assert_eq!(label(serde_json::json!("two\nlines")).await, StatusCode::BAD_REQUEST);
    assert_eq!(label(serde_json::json!("  Linux images ")).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["label"], "Linux images");
    assert_eq!(Daemon::manager(&daemon.db, &daemon.dir).await.list()[0].label.as_deref(), Some("Linux images"));
    assert_eq!(label(serde_json::json!("  ")).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["label"], serde_json::Value::Null);

    // The log's last lines are there for whoever is signed in, and for nobody else.
    assert!(daemon.json("/log", cookie).await.is_array());
    assert_eq!(daemon.http.get(format!("http://{}/api/v1/log", daemon.addr)).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

    // Tags mark a torrent besides its label: several, without doubles,
    // in order, checked as labels are, and kept.
    let tags = |value: serde_json::Value| {
        let url = format!("http://{}/api/v1/torrents/{id}/tags", daemon.addr);
        let request = daemon.http.put(url).header("Cookie", cookie).header("Content-Type", "application/json");
        async move { request.body(serde_json::json!({ "tags": value }).to_string()).send().await.unwrap().status() }
    };
    assert_eq!(daemon.json("/torrents", cookie).await[0]["tags"], serde_json::json!([]));
    assert_eq!(tags(serde_json::json!([" mock b ", "mock a", "mock b", ""])).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["tags"], serde_json::json!(["mock a", "mock b"]));
    assert_eq!(Daemon::manager(&daemon.db, &daemon.dir).await.list()[0].tags, ["mock a", "mock b"]);
    for refused in [serde_json::json!(["a,b"]), serde_json::json!(["x".repeat(33)]), serde_json::json!((0..9).map(|n| n.to_string()).collect::<Vec<_>>())] {
        assert_eq!(tags(refused).await, StatusCode::BAD_REQUEST);
    }
    // One tag is added to several torrents at once, or taken away.
    let batch = |action: &str, tag: &str| daemon.post_json("/torrents/batch", cookie, serde_json::json!({ "ids": [id], "action": action, "tag": tag }));
    assert_eq!(batch("tag", " mock c ").await.status(), StatusCode::OK);
    assert_eq!(batch("tag", "mock c").await.status(), StatusCode::OK);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["tags"], serde_json::json!(["mock a", "mock b", "mock c"]));
    assert_eq!(batch("untag", "mock a").await.status(), StatusCode::OK);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["tags"], serde_json::json!(["mock b", "mock c"]));
    assert_eq!(batch("tag", " ").await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(tags(serde_json::json!([])).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/torrents", cookie).await[0]["tags"], serde_json::json!([]));

    // A label can have limits that its torrents share, a colour, and a
    // directory for what is added under it; they are checked and kept.
    assert_eq!(daemon.json("/labels", cookie).await, serde_json::json!([]));
    assert_eq!(label(serde_json::json!("films")).await, StatusCode::NO_CONTENT);
    let set = |name: &str, settings: serde_json::Value| {
        let url = format!("http://{}/api/v1/labels/{name}", daemon.addr);
        let request = daemon.http.put(url).header("Cookie", cookie).header("Content-Type", "application/json");
        async move { request.body(settings.to_string()).send().await.unwrap().status() }
    };
    let unset = serde_json::json!({ "name": "films", "limit_down": 0, "limit_up": 0, "color": null, "download_dir": null, "torrents": 1 });
    assert_eq!(daemon.json("/labels", cookie).await, serde_json::json!([unset]));
    assert_eq!(set("films", serde_json::json!({ "color": "red" })).await, StatusCode::BAD_REQUEST);
    assert_eq!(set("films", serde_json::json!({ "download_dir": "/etc" })).await, StatusCode::BAD_REQUEST);
    assert_eq!(set("films", serde_json::json!({ "limit": 1 })).await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(set(&"x".repeat(33), serde_json::json!({ "limit_up": 1 })).await, StatusCode::BAD_REQUEST);
    let films = serde_json::json!({ "limit_down": 50_000, "limit_up": 60_000, "color": "#A1B2C3", "download_dir": path("elsewhere/films") });
    assert_eq!(set("films", films).await, StatusCode::NO_CONTENT);
    assert_eq!(set("later", serde_json::json!({ "limit_up": 1_000 })).await, StatusCode::NO_CONTENT);
    let listed = daemon.json("/labels", cookie).await;
    let expected = serde_json::json!({
        "name": "films", "limit_down": 50_000, "limit_up": 60_000, "color": "#a1b2c3", "download_dir": path("elsewhere/films"), "torrents": 1,
    });
    assert_eq!((&listed[0], &listed[1]["name"], &listed[1]["torrents"]), (&expected, &serde_json::json!("later"), &serde_json::json!(0)), "{listed}");
    assert_eq!(daemon.db.labels().unwrap()["films"].limit_up, 60_000);
    // A torrent added under the label goes to the label's directory,
    // unless one is named for it; and the settings outlive a restart.
    let other = "d4:infod6:lengthi5e4:name5:other12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee";
    let added = daemon.send(Method::POST, "/torrents?label=films&paused=true", cookie, other.as_bytes().to_vec()).await;
    assert_eq!(added.status(), StatusCode::CREATED);
    let added: serde_json::Value = serde_json::from_slice(&added.bytes().await.unwrap()).unwrap();
    let other_id = added["id"].as_str().unwrap();
    assert_eq!(daemon.json(&format!("/torrents/{other_id}"), cookie).await["download_dir"], path("elsewhere/films").as_str());
    assert_eq!(daemon.send(Method::DELETE, &format!("/torrents/{other_id}"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    let reloaded = Daemon::manager(&daemon.db, &daemon.dir).await.labels();
    assert_eq!((reloaded.len(), reloaded[0].settings.limit_down, reloaded[0].torrents), (2, 50_000, 1));
    // Without its settings a label is still a label, while it is in use.
    for name in ["films", "later"] {
        assert_eq!(daemon.send(Method::DELETE, &format!("/labels/{name}"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    }
    assert_eq!(daemon.json("/labels", cookie).await, serde_json::json!([unset]));
    assert_eq!(label(serde_json::json!(null)).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json("/labels", cookie).await, serde_json::json!([]));

    // Banning an address by hand lasts until it is lifted, across restarts.
    let ban = |address: &str| daemon.post_json("/bans", cookie, serde_json::json!({ "address": address }));
    assert_eq!(ban("not an address").await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(ban("192.0.2.7:51413").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(ban("2001:db8::7").await.status(), StatusCode::NO_CONTENT);
    let listed = daemon.json("/bans", cookie).await;
    assert_eq!(
        listed,
        serde_json::json!([
            { "address": "192.0.2.7", "permanent": true, "expires_in": null },
            { "address": "2001:db8::7", "permanent": true, "expires_in": null },
        ])
    );
    assert_eq!(daemon.db.banned().unwrap().len(), 2);
    let lift = |address: &'static str| {
        let request = daemon.send(Method::DELETE, address, cookie, Vec::new());
        async move { request.await.status() }
    };
    assert_eq!(lift("/bans/192.0.2.7").await, StatusCode::NO_CONTENT);
    assert_eq!(lift("/bans/192.0.2.7").await, StatusCode::NOT_FOUND);
    assert_eq!(lift("/bans/nonsense").await, StatusCode::BAD_REQUEST);
    assert_eq!(daemon.db.banned().unwrap(), ["2001:db8::7".parse::<std::net::IpAddr>().unwrap()]);

    // A range is banned the same way; one that covers too much is a slip.
    for range in ["198.51.100.0/33", "0.0.0.0/0", "10.0.0.0/7", "::/0"] {
        assert_eq!(ban(range).await.status(), StatusCode::BAD_REQUEST, "{range}");
    }
    assert_eq!(ban("198.51.100.77/24").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(ban("2001:db8:5::/48").await.status(), StatusCode::NO_CONTENT);
    let listed = daemon.json("/bans", cookie).await;
    assert_eq!(listed[1], serde_json::json!({ "address": "198.51.100.0/24", "permanent": true, "expires_in": null }));
    assert_eq!(daemon.db.banned_ranges().unwrap(), ["198.51.100.0/24", "2001:db8:5::/48"]);
    assert_eq!(lift("/bans/198.51.100.0%2F24").await, StatusCode::NO_CONTENT);
    assert_eq!(lift("/bans/198.51.100.0%2F24").await, StatusCode::NOT_FOUND);
    assert_eq!(daemon.db.banned_ranges().unwrap(), ["2001:db8:5::/48"]);

    std::fs::remove_dir_all(&daemon.dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn applies_torrent_options_and_stops_seeding_at_its_limits() {
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let daemon = Daemon::start_with("applies_torrent_options_and_stops_seeding_at_its_limits", settings.clone()).await;
    let set_cookie = daemon.login(PASSWORD).await.headers()["set-cookie"].to_str().unwrap().to_owned();
    let cookie = set_cookie.split(';').next().unwrap();

    // The five bytes "hello", seeded by a separate session.
    let mut torrent = b"d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:".to_vec();
    torrent.extend_from_slice(&[0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe, 0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    torrent.extend_from_slice(b"ee");
    let meta = Metainfo::from_bytes(&torrent).unwrap();
    let seed_dir = daemon.dir.join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::write(seed_dir.join("hello"), b"hello").unwrap();
    let seed_session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let seed = seed_session.add(meta.clone(), Options::new(seed_dir)).unwrap();
    seed.wait_complete().await.unwrap();
    let id = auth::hex(&meta.info_hash);
    let uri = format!("magnet:?xt=urn:btih:{id}&x.pe=127.0.0.1:{}", seed_session.port());
    assert_eq!(daemon.post_json("/torrents/magnet", cookie, serde_json::json!({ "uri": uri })).await.status(), StatusCode::CREATED);
    daemon.wait_for_state(cookie, "seeding").await;

    let put = |path: String, body: serde_json::Value| {
        let url = format!("http://{}/api/v1{path}", daemon.addr);
        let request = daemon.http.put(url).header("Cookie", cookie).header("Content-Type", "application/json");
        async move { request.body(body.to_string()).send().await.unwrap().status() }
    };
    let options = |ratio: Option<u32>, minutes: Option<u32>| serde_json::json!({ "sequential": true, "edges_first": true, "limit_down": 4096, "limit_up": 8192, "seed_ratio_percent": ratio, "seed_minutes": minutes });
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    let unset =
        serde_json::json!({ "sequential": false, "edges_first": false, "limit_down": 0, "limit_up": 0, "seed_ratio_percent": null, "seed_minutes": null });
    assert_eq!(detail["options"], unset);
    assert_eq!(detail["finished"], false);

    // A torrent's own options are checked, applied and kept.
    let unknown = serde_json::json!({ "sequential": true, "limit_down": 0, "limit_up": 0, "seed_ratio_percent": null, "seed_minutes": null, "x": 1 });
    assert_eq!(put(format!("/torrents/{id}/options"), unknown).await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(put(format!("/torrents/{}/options", "0".repeat(40)), options(None, None)).await, StatusCode::NOT_FOUND);
    assert_eq!(put(format!("/torrents/{id}/options"), options(None, None)).await, StatusCode::NO_CONTENT);
    assert_eq!(daemon.json(&format!("/torrents/{id}"), cookie).await["options"], options(None, None));
    let record = daemon.db.torrents().unwrap().remove(0).record;
    assert_eq!((record.sequential, record.edges_first, record.limit_down, record.limit_up), (true, true, 4096, 8192));

    // The general limit of one minute of seeding stops it. The harness
    // refreshes fifty times as often as the daemon, so that is soon.
    let general = serde_json::json!({ "limit_down": 0, "limit_up": 0, "seed_ratio_percent": 0, "seed_minutes": 1 });
    assert_eq!(put("/settings".into(), general.clone()).await, StatusCode::NO_CONTENT);
    let stored = daemon.json("/settings", cookie).await;
    assert_eq!((stored["seed_ratio_percent"].as_u64(), stored["seed_minutes"].as_u64()), (Some(0), Some(1)), "{stored}");
    daemon.wait_for_state(cookie, "paused").await;
    let detail = daemon.json(&format!("/torrents/{id}"), cookie).await;
    assert_eq!(detail["finished"], true);
    assert!(detail["seeded_secs"].as_u64().unwrap() >= 60, "{detail}");
    // The record is written just after the list shows the stop.
    for _ in 0..600 {
        if daemon.db.torrents().unwrap()[0].record.seed_done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(daemon.db.torrents().unwrap()[0].record.seed_done);

    // Started again by hand, it seeds on regardless.
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/resume"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    daemon.wait_for_state(cookie, "seeding").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let list = daemon.json("/torrents", cookie).await;
    assert_eq!((&list[0]["state"], &list[0]["finished"]), (&serde_json::json!("seeding"), &serde_json::json!(false)));

    // Its own limits take the place of the general ones: zero lifts the
    // limit, and a new limit counts even after the earlier stop.
    assert_eq!(put(format!("/torrents/{id}/options"), options(None, Some(0))).await, StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(daemon.json("/torrents", cookie).await[0]["state"], "seeding");
    assert_eq!(put(format!("/torrents/{id}/options"), options(Some(0), Some(1))).await, StatusCode::NO_CONTENT);
    daemon.wait_for_state(cookie, "paused").await;
    assert_eq!(daemon.json("/torrents", cookie).await[0]["finished"], true);

    // A minute of seeding without sending anything is a limit as well,
    // and at a limit a torrent can be taken from the list instead of
    // stopped; its data stays.
    let general = serde_json::json!({ "limit_down": 0, "limit_up": 0, "seed_idle_minutes": 1, "seed_action": "remove" });
    assert_eq!(put("/settings".into(), general).await, StatusCode::NO_CONTENT);
    let stored = daemon.json("/settings", cookie).await;
    assert_eq!((&stored["seed_idle_minutes"], &stored["seed_action"]), (&serde_json::json!(1), &serde_json::json!("remove")));
    assert_eq!(put("/settings".into(), serde_json::json!({ "limit_down": 0, "limit_up": 0, "seed_action": "burn" })).await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(put(format!("/torrents/{id}/options"), options(None, None)).await, StatusCode::NO_CONTENT);
    let files: Vec<_> = std::fs::read_dir(daemon.dir.join("downloads")).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert!(!files.is_empty());
    assert_eq!(daemon.send(Method::POST, &format!("/torrents/{id}/resume"), cookie, Vec::new()).await.status(), StatusCode::NO_CONTENT);
    for _ in 0..500 {
        if daemon.json("/torrents", cookie).await.as_array().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(daemon.json("/torrents", cookie).await.as_array().unwrap().is_empty(), "removed at the limit");
    // The record goes just after the list shows the removal.
    for _ in 0..600 {
        if daemon.db.torrents().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(daemon.db.torrents().unwrap().is_empty());
    let left: Vec<_> = std::fs::read_dir(daemon.dir.join("downloads")).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(left, files, "the data stays");

    seed.stop().await;
    std::fs::remove_dir_all(&daemon.dir).unwrap();
}
