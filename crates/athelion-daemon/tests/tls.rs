//! Serves the API over HTTPS with the self-signed certificate for
//! `localhost` in `tests/fixtures`, which exists for this test only.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use athelion_core::session::{Session, Settings};
use athelion_daemon::api::{self, AppState};
use athelion_daemon::auth;
use athelion_daemon::db::Db;
use athelion_daemon::manager::{Locations, Manager};
use athelion_daemon::tls;
use axum::serve::ListenerExt;
use reqwest::{Certificate, Client, StatusCode};

const PASSWORD: &str = "correct horse battery staple";

#[tokio::test(flavor = "multi_thread")]
async fn serves_the_api_over_https_and_reloads_the_certificate() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("serves_the_api_over_https-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let (certificate, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::copy(fixtures.join("test-cert.pem"), &certificate).unwrap();
    std::fs::copy(fixtures.join("test-key.pem"), &key).unwrap();

    // A file without a certificate and a missing key are refused at the start.
    assert!(matches!(tls::Identity::load(&key, &key), Err(tls::Error::NoCertificate(_))));
    assert!(matches!(tls::Identity::load(&certificate, &dir.join("missing.pem")), Err(tls::Error::Read(..))));
    let identity = tls::Identity::load(&certificate, &key).unwrap();

    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    db.set_password_hash(&auth::hash_password(PASSWORD)).unwrap();
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), Settings::default()).await.unwrap();
    let locations = Locations { default: dir.join("downloads"), allowed: Vec::new(), incomplete: None };
    let manager = Manager::load(session, db.clone(), locations).await.unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let listener = tls::Listener::new(tcp, identity.clone()).unwrap().tap_io(|_| {});
    let app = api::router(AppState::new(manager, db, true).with_hsts(true)).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let trusted = Certificate::from_pem(&std::fs::read(&certificate).unwrap()).unwrap();
    let client = Client::builder().add_root_certificate(trusted).build().unwrap();
    let url = |path: &str| format!("https://localhost:{port}/api/v1{path}");
    let refused = client.get(url("/session")).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(refused.headers()["strict-transport-security"], "max-age=31536000");

    // Logging in works, which needs the client's address, and the cookie
    // is for HTTPS only.
    let body = format!(r#"{{"password":"{PASSWORD}"}}"#);
    let login = client.post(url("/login")).header("Content-Type", "application/json").body(body).send().await.unwrap();
    assert_eq!(login.status(), StatusCode::NO_CONTENT);
    let set_cookie = login.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set_cookie.contains("; Secure"), "{set_cookie}");
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    assert_eq!(client.get(url("/session")).header("Cookie", &cookie).send().await.unwrap().status(), StatusCode::NO_CONTENT);

    // Plain HTTP gets no answer on this port, and a client that does not
    // know the certificate refuses the connection.
    assert!(Client::new().get(format!("http://localhost:{port}/api/v1/session")).send().await.is_err());
    assert!(Client::new().get(url("/session")).send().await.is_err());
    // A connection that never starts the handshake holds up nobody.
    let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    assert_eq!(client.get(url("/session")).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

    // Reading the certificate again keeps the old one if the new is unusable.
    identity.reload().unwrap();
    std::fs::write(&certificate, "not a certificate").unwrap();
    assert!(identity.reload().is_err());
    let fresh = Client::builder().add_root_certificate(Certificate::from_pem(&std::fs::read(fixtures.join("test-cert.pem")).unwrap()).unwrap());
    assert_eq!(fresh.build().unwrap().get(url("/session")).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A tracker reached over HTTPS whose certificate no authority vouches
/// for is not announced to: it is shown as failed and learns nothing.
#[tokio::test(flavor = "multi_thread")]
async fn refuses_a_tracker_with_a_certificate_it_cannot_check() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("refuses_a_tracker_certificate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let identity = tls::Identity::load(&fixtures.join("test-cert.pem"), &fixtures.join("test-key.pem")).unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let listener = tls::Listener::new(tcp, identity).unwrap().tap_io(|_| {});
    // Whatever is asked of it over a finished handshake is counted.
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    let app = axum::Router::new().fallback(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        async { "d8:intervali1800e5:peers0:e" }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let tracker = format!("https://localhost:{port}/announce");
    let mut torrent = format!("d8:announce{}:{tracker}4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:", tracker.len()).into_bytes();
    torrent.extend_from_slice(b"xxxxxxxxxxxxxxxxxxxxee");
    let db = Arc::new(Db::open(&dir.join("state.redb")).unwrap());
    let settings = {
        let mut it = Settings::default();
        it.policy = athelion_core::tracker::Policy::default().with_private_addresses(true);
        it
    };
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let locations = Locations { default: dir.join("downloads"), allowed: Vec::new(), incomplete: None };
    let manager = Manager::load(session, db.clone(), locations).await.unwrap();
    let id = manager.add(torrent, serde_json::from_str("{}").unwrap()).await.unwrap();
    let mut listed = Vec::new();
    for _ in 0..500 {
        manager.tick().await;
        listed = manager.trackers(&id).await.unwrap();
        if listed.first().is_some_and(|first| first.state == "failed") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].url.as_str(), listed[0].state, listed[0].peers), (tracker.as_str(), "failed", None));
    // The reason is given, and not buried under the address asked for.
    let error = listed[0].error.clone().unwrap();
    assert!(error.contains("certificate") && !error.contains("info_hash"), "{error}");
    assert_eq!(asked.load(Ordering::SeqCst), 0, "nothing is sent to a server that is not who it says");

    // The same server, its certificate known, does answer: the refusal
    // above was about the certificate and nothing else.
    let trusted = Certificate::from_pem(&std::fs::read(fixtures.join("test-cert.pem")).unwrap()).unwrap();
    let client = Client::builder().add_root_certificate(trusted).build().unwrap();
    assert_eq!(client.get(&tracker).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    manager.shutdown().await;
    std::fs::remove_dir_all(&dir).unwrap();
}
