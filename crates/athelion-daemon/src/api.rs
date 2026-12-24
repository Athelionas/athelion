//! The HTTP API under `/api/v1`.
//!
//! Every route except `/login` requires a session cookie or an API token
//! (`Authorization: Bearer …`). The cookie is `HttpOnly` and
//! `SameSite=Strict`, and requests carrying an `Origin` that does not match
//! the `Host` are refused, which together prevent cross-site request
//! forgery and cross-site WebSocket hijacking. Tokens cannot manage tokens
//! or the password.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, COOKIE, HOST, ORIGIN, SET_COOKIE, X_CONTENT_TYPE_OPTIONS};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::task::spawn_blocking;
use tracing::{error, info, warn};

use crate::auth::{self, SessionLife};
use crate::config::Network;
use crate::db::{self, Db};
use crate::manager::{self, BanTarget, InfoHash, Manager};

const COOKIE_NAME: &str = "athelion_session";
/// Largest accepted request body; bounds `.torrent` uploads.
const MAX_BODY: usize = 32 * 1024 * 1024;
/// How long the answer to a change of the network settings has to arrive
/// before the daemon starts anew.
const RESTART_DELAY: Duration = Duration::from_millis(300);
/// Failed password checks tolerated per client address and window before
/// further attempts from that address are refused.
const MAX_LOGIN_FAILURES: usize = 10;
/// The same for all addresses together, which bounds guessing from many
/// addresses at once.
const MAX_TOTAL_LOGIN_FAILURES: usize = 200;
const LOGIN_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// Addresses whose failures are remembered at a time.
const MAX_THROTTLED_ADDRESSES: usize = 10_000;
const MAX_API_TOKENS: usize = 32;
const MAX_TOKEN_NAME: usize = 64;
/// How often an open event stream checks that its credential still holds.
const STREAM_RECHECK: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<Manager>,
    pub db: Arc<Db>,
    pub secure_cookies: bool,
    hsts: bool,
    trusted_proxies: Arc<Vec<IpAddr>>,
    throttle: Arc<Mutex<Throttle>>,
    feed: Arc<Feed>,
    network: Option<Arc<NetworkControl>>,
}

/// What the API needs to show and change the network settings: they are
/// read once at the start, so a change is stored and the daemon asked to
/// start anew.
pub struct NetworkControl {
    /// As the configuration file has them.
    pub file: Network,
    /// As this process runs with them. Some are taken while it runs and
    /// change here; the others change only when it starts anew.
    pub running: Arc<std::sync::Mutex<Network>>,
    /// The address peers connect to, whose port the settings can change.
    pub listen: std::net::IpAddr,
    /// Woken when the daemon is to start anew with what is stored.
    pub restart: Arc<tokio::sync::Notify>,
}

/// The list of torrents as the event streams see it: built and compared
/// once a second for all of them together, and only while one is open.
#[derive(Default)]
struct Feed {
    list: Mutex<Option<tokio::sync::watch::Sender<Arc<Vec<manager::TorrentView>>>>>,
}

impl Feed {
    fn subscribe(self: &Arc<Self>, manager: &Arc<Manager>) -> tokio::sync::watch::Receiver<Arc<Vec<manager::TorrentView>>> {
        let mut slot = self.list.lock().expect("feed lock");
        if let Some(list) = &*slot {
            return list.subscribe();
        }
        let (list, first) = tokio::sync::watch::channel(Arc::new(manager.list()));
        *slot = Some(list.clone());
        let (feed, manager) = (self.clone(), manager.clone());
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            loop {
                ticker.tick().await;
                // Under the lock, so that no stream joins a feed that ends.
                {
                    let mut slot = feed.list.lock().expect("feed lock");
                    if list.receiver_count() == 0 {
                        *slot = None;
                        return;
                    }
                }
                let now = manager.list();
                list.send_if_modified(|current| {
                    let changed = **current != now;
                    if changed {
                        *current = Arc::new(now);
                    }
                    changed
                });
            }
        });
        first
    }
}

impl AppState {
    pub fn new(manager: Arc<Manager>, db: Arc<Db>, secure_cookies: bool) -> Self {
        AppState { manager, db, secure_cookies, hsts: false, trusted_proxies: Arc::default(), throttle: Arc::default(), feed: Arc::default(), network: None }
    }

    /// Lets the API show and change the network settings.
    pub fn with_network(mut self, control: NetworkControl) -> Self {
        self.network = Some(Arc::new(control));
        self
    }

    /// Tell browsers to use HTTPS alone for this host name from now on.
    /// Only for an API that is itself served over HTTPS.
    pub fn with_hsts(mut self, hsts: bool) -> Self {
        self.hsts = hsts;
        self
    }

    /// Reverse proxies whose forwarding headers are believed.
    pub fn with_trusted_proxies(mut self, proxies: Vec<IpAddr>) -> Self {
        self.trusted_proxies = Arc::new(proxies);
        self
    }
}

/// Recent failed password checks.
#[derive(Default)]
struct Throttle {
    by_address: HashMap<IpAddr, VecDeque<Instant>>,
    total: VecDeque<Instant>,
}

impl Throttle {
    fn expire(&mut self) {
        let fresh = |at: &Instant| at.elapsed() <= LOGIN_FAILURE_WINDOW;
        while self.total.front().is_some_and(|at| !fresh(at)) {
            self.total.pop_front();
        }
        self.by_address.retain(|_, failures| {
            while failures.front().is_some_and(|at| !fresh(at)) {
                failures.pop_front();
            }
            !failures.is_empty()
        });
    }

    fn blocked(&mut self, address: IpAddr) -> bool {
        self.expire();
        self.total.len() >= MAX_TOTAL_LOGIN_FAILURES || self.by_address.get(&address).is_some_and(|failures| failures.len() >= MAX_LOGIN_FAILURES)
    }

    fn record(&mut self, address: IpAddr) {
        self.total.push_back(Instant::now());
        if self.by_address.len() < MAX_THROTTLED_ADDRESSES || self.by_address.contains_key(&address) {
            self.by_address.entry(address).or_default().push_back(Instant::now());
        }
    }
}

/// How a request proved its right to use the API.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Credential {
    Session([u8; 32]),
    Token([u8; 32]),
}

/// What a credential allows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Full,
    /// Requests that change nothing.
    Read,
}

impl Credential {
    /// What the credential allows now; `None` if it is unknown or expired.
    fn access(&self, db: &Db) -> Result<Option<Access>, redb::Error> {
        Ok(match self {
            Credential::Session(digest) => db.session_valid(digest, unix_now())?.then_some(Access::Full),
            Credential::Token(digest) => {
                let token = db.api_token(digest, unix_now())?;
                token.map(|token| if token.read_only { Access::Read } else { Access::Full })
            }
        })
    }
}

/// Where a request came from and how, as far as that can be trusted.
struct Client {
    /// The address failed logins are counted against. IPv6 addresses are
    /// reduced to their /64, which one client typically controls.
    address: IpAddr,
    https: bool,
}

fn client(trusted_proxies: &[IpAddr], parts: &Parts) -> Client {
    let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|info| info.0.ip().to_canonical());
    // A proxy may add its own header line after one the client sent, or
    // add to the list in the client's line: either way what the proxy says
    // is the last entry of the last line, and nothing before it counts.
    let header = |name: &str| {
        let last = parts.headers.get_all(name).iter().next_back()?.to_str().ok()?;
        last.rsplit(',').next().map(str::trim)
    };
    // Forwarding headers count only when a configured proxy sent them.
    let proxied = peer.is_some_and(|peer| trusted_proxies.contains(&peer));
    let forwarded = header("x-forwarded-for").filter(|_| proxied).and_then(|last| last.parse::<IpAddr>().ok());
    let address = match forwarded.or(peer).unwrap_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED)).to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        v4 => v4,
    };
    Client { address, https: proxied && header("x-forwarded-proto").is_some_and(|proto| proto.eq_ignore_ascii_case("https")) }
}

pub fn router(state: AppState) -> Router {
    // Managing credentials needs the password holder, not a token.
    let personal = Router::new()
        .route("/logout", post(logout))
        .route("/password", put(change_password))
        .route("/tokens", get(tokens).post(create_token).delete(revoke_tokens))
        .route("/tokens/{id}", axum::routing::delete(revoke_token))
        .route("/sessions", get(sessions).delete(end_other_sessions))
        .route("/sessions/{id}", axum::routing::delete(end_session))
        .layer(middleware::from_fn(require_session));
    let protected = Router::new()
        .route("/session", get(|| async { StatusCode::NO_CONTENT }))
        .merge(personal)
        .route("/torrents", get(list).post(add))
        .route("/torrents/inspect", post(inspect))
        .route("/torrents/magnet", post(add_magnet))
        .route("/torrents/batch", post(batch))
        .route("/torrents/{id}", get(detail).delete(remove))
        .route("/torrents/{id}/pause", post(pause))
        .route("/torrents/{id}/resume", post(resume))
        .route("/torrents/{id}/files", put(select_files))
        .route("/torrents/{id}/peers", get(peers).post(add_peers))
        .route("/torrents/{id}/peers/{address}", axum::routing::delete(disconnect))
        .route("/torrents/{id}/pieces", get(pieces))
        .route("/torrents/{id}/trackers", get(trackers).put(set_trackers))
        .route("/torrents/{id}/web-seeds", get(web_seeds).put(set_web_seeds))
        .route("/torrents/{id}/file", get(torrent_file))
        .route("/torrents/{id}/announce", post(announce))
        .route("/torrents/{id}/recheck", post(recheck))
        .route("/torrents/{id}/location", put(relocate))
        .route("/torrents/{id}/label", put(set_label))
        .route("/torrents/{id}/tags", put(set_tags))
        .route("/torrents/{id}/queue", post(move_in_queue))
        .route("/torrents/{id}/rename", post(rename))
        .route("/torrents/{id}/options", put(set_options))
        .route("/locations", get(locations))
        .route("/history", get(history))
        .route("/log", get(log))
        .route("/torrents/{id}/history", get(torrent_history))
        .route("/labels", get(labels))
        .route("/labels/{name}", put(set_label_settings).delete(remove_label_settings))
        .route("/directories", get(directories))
        .route("/creations", get(creations).post(create))
        .route("/creations/{id}", axum::routing::delete(drop_creation))
        .route("/creations/{id}/file", get(creation_file))
        .route("/status", get(status))
        .route("/bans", get(bans).post(ban))
        .route("/bans/{address}", axum::routing::delete(unban))
        .route("/settings", get(settings).put(set_settings))
        .route("/settings/network", get(network).put(set_network).delete(reset_network))
        .route("/events", get(events))
        .layer(middleware::from_fn_with_state(state.clone(), require_credential));
    let api = Router::new().route("/login", post(login)).merge(protected);
    let app = Router::new().nest("/api/v1", api);
    #[cfg(feature = "webui")]
    let app = app.fallback(crate::webui::serve);
    app.layer(middleware::from_fn_with_state(state.hsts, guard)).layer(DefaultBodyLimit::max(MAX_BODY)).with_state(state)
}

fn failure(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn internal(context: &str, error: impl std::fmt::Display) -> Response {
    error!(%error, "{context}");
    failure(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

impl IntoResponse for manager::Error {
    fn into_response(self) -> Response {
        match &self {
            manager::Error::Invalid(_)
            | manager::Error::Magnet(_)
            | manager::Error::NoSuchFile(_)
            | manager::Error::NoSuchPath
            | manager::Error::Place(_)
            | manager::Error::BadTracker(_)
            | manager::Error::BadWebSeed(_)
            | manager::Error::TooManyWebSeeds
            | manager::Error::BadPeers
            | manager::Error::BadDirectory(_)
            | manager::Error::BadLabel
            | manager::Error::BadTags
            | manager::Error::BadColor
            | manager::Error::TooManyLabels
            | manager::Error::BadCreation(_)
            | manager::Error::TooManyTrackers => failure(StatusCode::BAD_REQUEST, &self.to_string()),
            manager::Error::Pending | manager::Error::Duplicate | manager::Error::Moving | manager::Error::Move(_) | manager::Error::TooManyBans => {
                failure(StatusCode::CONFLICT, &self.to_string())
            }
            manager::Error::TooManyCreations | manager::Error::CreationUnfinished => failure(StatusCode::CONFLICT, &self.to_string()),
            manager::Error::NotFound | manager::Error::NotBanned | manager::Error::NoSuchCreation => failure(StatusCode::NOT_FOUND, &self.to_string()),
            manager::Error::Db(error) => internal("database operation failed", error),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Refuses cross-origin requests and hardens every response.
async fn guard(State(hsts): State<bool>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    if let Some(origin) = headers.get(ORIGIN) {
        let origin_host = origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, host)| host);
        let host = headers.get(HOST).and_then(|h| h.to_str().ok());
        if origin_host.is_none() || origin_host != host {
            return failure(StatusCode::FORBIDDEN, "cross-origin request refused");
        }
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    // Static UI assets set their own caching; everything else must not be stored.
    headers.entry(CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if hsts {
        headers.insert(axum::http::header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    }
    response
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE_NAME)?.strip_prefix('='))
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token.trim())
}

/// Admits requests with a valid API token or session cookie and notes
/// which of the two it was. A token, when present, is the one that counts.
async fn require_credential(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let headers = request.headers();
    let credential = match (bearer_token(headers), session_token(headers)) {
        (Some(token), _) => Credential::Token(auth::token_digest(token)),
        (None, Some(token)) => Credential::Session(auth::token_digest(token)),
        (None, None) => return failure(StatusCode::UNAUTHORIZED, "authentication required"),
    };
    let reading = matches!(*request.method(), axum::http::Method::GET | axum::http::Method::HEAD);
    match credential.access(&state.db) {
        Ok(Some(Access::Read)) if !reading => failure(StatusCode::FORBIDDEN, "this API token may only read"),
        Ok(Some(_)) => {
            request.extensions_mut().insert(credential);
            next.run(request).await
        }
        Ok(None) => failure(StatusCode::UNAUTHORIZED, "authentication required"),
        Err(error) => internal("credential lookup failed", error),
    }
}

/// For routes that an API token must not reach. Runs after `require_credential`.
async fn require_session(request: Request, next: Next) -> Response {
    match request.extensions().get::<Credential>() {
        Some(Credential::Session(_)) => next.run(request).await,
        _ => failure(StatusCode::FORBIDDEN, "this needs a login session; API tokens are not accepted"),
    }
}

/// The session cookie. Without `max_age` the browser keeps it until it
/// is closed; the daemon ends the session by its own clock either way.
fn cookie(secure: bool, token: &str, max_age: Option<u64>) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    let max_age = max_age.map(|seconds| format!("; Max-Age={seconds}")).unwrap_or_default();
    let value = format!("{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict{max_age}{secure}");
    HeaderValue::from_str(&value).expect("cookie is ASCII")
}

#[derive(Deserialize)]
struct Login {
    password: String,
    /// "Keep me signed in": the session lasts weeks and not hours.
    #[serde(default)]
    remember: bool,
}

/// Checks the password on behalf of `client`, counting failures against
/// its address. Returns the response to send if the check did not pass.
async fn check_password(state: &AppState, client: &Client, password: String) -> Result<(), Response> {
    if state.throttle.lock().expect("throttle lock").blocked(client.address) {
        return Err(failure(StatusCode::TOO_MANY_REQUESTS, "too many failed logins; try again later"));
    }
    let hash = match state.db.password_hash() {
        Ok(Some(hash)) => hash,
        Ok(None) => {
            return Err(failure(StatusCode::SERVICE_UNAVAILABLE, "no password is set; run `athelion-daemon set-password` on the server"));
        }
        Err(error) => return Err(internal("password lookup failed", error)),
    };
    // Argon2 is deliberately slow; keep it off the async threads.
    if spawn_blocking(move || auth::verify_password(&password, &hash)).await.unwrap_or(false) {
        return Ok(());
    }
    warn!(address = %client.address, "failed password check");
    state.throttle.lock().expect("throttle lock").record(client.address);
    Err(failure(StatusCode::UNAUTHORIZED, "wrong password"))
}

/// Starts a session and returns the cookie that carries it.
fn open_session(state: &AppState, client: &Client, life: SessionLife) -> Result<(HeaderValue, [u8; 32]), Response> {
    let token = auth::new_token();
    let digest = auth::token_digest(&token);
    let kept = (life.idle > auth::SESSION.idle).then_some(life.max);
    match state.db.add_session(&digest, unix_now(), life) {
        Ok(()) => Ok((cookie(state.secure_cookies || client.https, &token, kept), digest)),
        Err(error) => Err(internal("could not store session", error)),
    }
}

async fn login(State(state): State<AppState>, parts: Parts, Json(login): Json<Login>) -> Response {
    let client = client(&state.trusted_proxies, &parts);
    if let Err(response) = check_password(&state, &client, login.password).await {
        return response;
    }
    let life = if login.remember { auth::REMEMBERED_SESSION } else { auth::SESSION };
    match open_session(&state, &client, life) {
        Ok((cookie, _)) => (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie)]).into_response(),
        Err(response) => response,
    }
}

async fn logout(State(state): State<AppState>, parts: Parts) -> Response {
    if let Some(token) = session_token(&parts.headers)
        && let Err(error) = state.db.remove_session(&auth::token_digest(token))
    {
        return internal("could not remove session", error);
    }
    let secure = state.secure_cookies || client(&state.trusted_proxies, &parts).https;
    (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie(secure, "", Some(0)))]).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordChange {
    current: String,
    new: String,
}

/// Changes the password. Every other session is logged out; API tokens
/// stay valid, as they are revoked one by one.
async fn change_password(State(state): State<AppState>, parts: Parts, Json(change): Json<PasswordChange>) -> Response {
    if change.new.chars().count() < auth::MIN_PASSWORD_LENGTH {
        let message = format!("the password must have at least {} characters", auth::MIN_PASSWORD_LENGTH);
        return failure(StatusCode::BAD_REQUEST, &message);
    }
    let client = client(&state.trusted_proxies, &parts);
    if let Err(response) = check_password(&state, &client, change.current).await {
        return response;
    }
    // The session that follows lasts as this one was to.
    let life = session_token(&parts.headers).and_then(|token| state.db.session_life(&auth::token_digest(token), unix_now()).ok()?);
    let hash = spawn_blocking(move || auth::hash_password(&change.new)).await;
    let stored = match hash {
        // Storing the hash ends all sessions, this one included.
        Ok(hash) => state.db.set_password_hash(&hash),
        Err(error) => return internal("password hashing failed", error),
    };
    if let Err(error) = stored {
        return internal("could not store the password", error);
    }
    match open_session(&state, &client, life.unwrap_or(auth::SESSION)) {
        Ok((cookie, _)) => (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie)]).into_response(),
        Err(response) => response,
    }
}

async fn tokens(State(state): State<AppState>) -> Response {
    match state.db.api_tokens() {
        Ok(tokens) => Json(tokens).into_response(),
        Err(error) => internal("could not list API tokens", error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewToken {
    /// What the token is for; shown in the list.
    name: String,
    /// Refuse every request that would change something.
    #[serde(default)]
    read_only: bool,
    /// Days until the token stops working; left out for never.
    #[serde(default)]
    expires_in_days: Option<u32>,
}

/// The longest a token with an expiry may last: ten years.
const MAX_TOKEN_DAYS: u32 = 3660;

/// Creates an API token. This response is the only time it is shown.
async fn create_token(State(state): State<AppState>, Json(new): Json<NewToken>) -> Response {
    let name = new.name.trim();
    if name.is_empty() || name.chars().count() > MAX_TOKEN_NAME || name.chars().any(char::is_control) {
        return failure(StatusCode::BAD_REQUEST, "a token needs a name of at most 64 characters");
    }
    if new.expires_in_days.is_some_and(|days| !(1..=MAX_TOKEN_DAYS).contains(&days)) {
        return failure(StatusCode::BAD_REQUEST, "a token expires after 1 to 3660 days, or never");
    }
    let token = auth::new_api_token();
    let now = unix_now();
    let described = db::ApiToken {
        id: String::new(),
        name: name.to_owned(),
        created_at: now,
        read_only: new.read_only,
        expires_at: new.expires_in_days.map(|days| now + u64::from(days) * 86_400),
    };
    match state.db.add_api_token(&auth::token_digest(&token), &described, MAX_API_TOKENS) {
        Ok(Some(stored)) => {
            let mut body = serde_json::to_value(&stored).expect("a token serialises");
            body["token"] = json!(token);
            (StatusCode::CREATED, Json(body)).into_response()
        }
        Ok(None) => failure(StatusCode::CONFLICT, "the limit of 32 API tokens is reached; revoke one first"),
        Err(error) => internal("could not store the API token", error),
    }
}

/// Revokes every API token, for example after one may have leaked.
async fn revoke_tokens(State(state): State<AppState>) -> Response {
    match state.db.remove_api_tokens() {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => internal("could not revoke the API tokens", error),
    }
}

async fn revoke_token(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.remove_api_token(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => failure(StatusCode::NOT_FOUND, "no such API token"),
        Err(error) => internal("could not revoke the API token", error),
    }
}

/// The open login sessions. Only their times are kept: no address and no
/// browser is recorded for a session.
async fn sessions(State(state): State<AppState>, Extension(credential): Extension<Credential>) -> Response {
    let current = match &credential {
        Credential::Session(digest) => db::token_id(digest),
        Credential::Token(_) => String::new(),
    };
    match state.db.sessions(unix_now()) {
        Ok(open) => {
            let view = |session: db::OpenSession| {
                json!({
                    "current": session.id == current,
                    "id": session.id,
                    "created_at": session.created,
                    "expires_at": session.expires,
                    "ends_at": session.ends,
                    "remembered": session.idle > auth::SESSION.idle,
                })
            };
            Json(open.into_iter().map(view).collect::<Vec<_>>()).into_response()
        }
        Err(error) => internal("could not list the sessions", error),
    }
}

async fn end_session(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.remove_session_id(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => failure(StatusCode::NOT_FOUND, "no such session"),
        Err(error) => internal("could not end the session", error),
    }
}

/// Signs out everywhere else.
async fn end_other_sessions(State(state): State<AppState>, Extension(credential): Extension<Credential>) -> Response {
    let Credential::Session(digest) = credential else {
        return failure(StatusCode::FORBIDDEN, "this needs a login session; API tokens are not accepted");
    };
    match state.db.remove_other_sessions(&digest) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => internal("could not end the other sessions", error),
    }
}

fn parse_id(id: &str) -> Result<InfoHash, Response> {
    auth::unhex(id).ok_or_else(|| failure(StatusCode::BAD_REQUEST, "malformed torrent id"))
}

async fn list(State(state): State<AppState>) -> Response {
    Json(state.manager.list()).into_response()
}

/// Adds a torrent. The request body is the raw `.torrent` file; the
/// directory, the label and whether it starts paused are in the query.
async fn add(State(state): State<AppState>, Query(new): Query<manager::NewTorrent>, body: Bytes) -> Response {
    match state.manager.add(body.to_vec(), new).await {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": auth::hex(&id) }))).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Tells what a torrent file holds, without adding it. The request body
/// is the raw `.torrent` file.
async fn inspect(State(state): State<AppState>, body: Bytes) -> Response {
    match state.manager.inspect(&body) {
        Ok(inspected) => Json(inspected).into_response(),
        Err(error) => error.into_response(),
    }
}

#[derive(Deserialize)]
struct MagnetLink {
    uri: String,
    #[serde(flatten)]
    new: manager::NewTorrent,
}

/// Adds a torrent by magnet link.
async fn add_magnet(State(state): State<AppState>, Json(link): Json<MagnetLink>) -> Response {
    match state.manager.add_magnet(&link.uri, link.new).await {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": auth::hex(&id) }))).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn detail(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id).map(|id| state.manager.detail(&id)) {
        Ok(Some(detail)) => Json(detail).into_response(),
        Ok(None) => manager::Error::NotFound.into_response(),
        Err(response) => response,
    }
}

fn done(result: Result<(), manager::Error>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    }
}

/// Torrents one request may act on.
const MAX_BATCH: usize = 5000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    ids: Vec<String>,
    action: BatchAction,
    /// For `remove`: also delete the downloaded files.
    #[serde(default)]
    delete_data: bool,
    /// For `label`: the label to set; `null` or empty removes it.
    #[serde(default)]
    label: Option<String>,
    /// For `tag` and `untag`: the tag to add to those of each torrent, or
    /// to take away from them.
    #[serde(default)]
    tag: Option<String>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum BatchAction {
    Pause,
    Resume,
    Recheck,
    Announce,
    Remove,
    Label,
    Tag,
    Untag,
}

/// Does one thing to several torrents. Nothing is done unless every
/// identifier names a torrent and the request as a whole is acceptable;
/// after that each torrent is handled by itself, and those for which the
/// action failed are listed in the answer with the reason.
async fn batch(State(state): State<AppState>, Json(batch): Json<Batch>) -> Response {
    if batch.ids.len() > MAX_BATCH {
        return failure(StatusCode::BAD_REQUEST, "too many torrents in one request");
    }
    let mut ids = Vec::with_capacity(batch.ids.len());
    for id in &batch.ids {
        match parse_id(id) {
            Ok(id) if state.manager.contains(&id) => ids.push(id),
            Ok(_) => return manager::Error::NotFound.into_response(),
            Err(response) => return response,
        }
    }
    let label = match manager::checked_label(batch.label) {
        Ok(label) => label,
        Err(error) => return error.into_response(),
    };
    let tag = batch.tag.unwrap_or_default();
    if matches!(batch.action, BatchAction::Tag | BatchAction::Untag) && tag.trim().is_empty() {
        return manager::Error::BadTags.into_response();
    }
    let mut failed = Vec::new();
    for id in &ids {
        let result = match batch.action {
            BatchAction::Tag => state.manager.change_tag(id, &tag, true).await,
            BatchAction::Untag => state.manager.change_tag(id, &tag, false).await,
            BatchAction::Pause => state.manager.pause(id).await,
            BatchAction::Resume => state.manager.resume(id).await,
            BatchAction::Recheck => state.manager.recheck(id).await,
            BatchAction::Announce => state.manager.announce(id),
            BatchAction::Remove => state.manager.remove(id, batch.delete_data).await,
            BatchAction::Label => state.manager.set_label(id, label.clone()).await,
        };
        match result {
            Ok(()) => {}
            Err(manager::Error::Db(error)) => {
                error!(%error, "database operation failed");
                failed.push(json!({ "id": auth::hex(id), "error": "internal error" }));
            }
            Err(error) => failed.push(json!({ "id": auth::hex(id), "error": error.to_string() })),
        }
    }
    Json(json!({ "done": ids.len() - failed.len(), "failed": failed })).into_response()
}

async fn pause(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.pause(&id).await),
        Err(response) => response,
    }
}

async fn resume(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.resume(&id).await),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSelection {
    /// Indices of the files that are not to be downloaded.
    unwanted: Vec<usize>,
    /// Indices of the files to download before the others.
    #[serde(default)]
    high: Vec<usize>,
    /// Indices of the files to download after the others.
    #[serde(default)]
    low: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackerTiers {
    tiers: Vec<Vec<String>>,
}

async fn web_seeds(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => match state.manager.web_seeds(&id).await {
            Ok(seeds) => Json(seeds).into_response(),
            Err(error) => error.into_response(),
        },
        Err(response) => response,
    }
}

async fn trackers(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => match state.manager.trackers(&id).await {
            Ok(trackers) => Json(trackers).into_response(),
            Err(error) => error.into_response(),
        },
        Err(response) => response,
    }
}

/// The torrent as a `.torrent` file with its trackers as they are now.
/// The name it is offered under is the identifier: the torrent's own name
/// comes from whoever made it and does not belong in a header.
async fn torrent_file(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let parsed = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.manager.torrent_file(&parsed).await {
        Ok((name, file)) => {
            let headers = [
                (axum::http::header::CONTENT_TYPE, "application/x-bittorrent".to_owned()),
                (axum::http::header::CONTENT_DISPOSITION, saved_as(&format!("{}.torrent", auth::hex(&parsed)), &name)),
            ];
            (headers, file).into_response()
        }
        Err(error) => error.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSeeds {
    /// The addresses to use; `null` for the torrent's own.
    web_seeds: Option<Vec<String>>,
}

async fn set_web_seeds(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<WebSeeds>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.set_web_seeds(&id, body.web_seeds).await),
        Err(response) => response,
    }
}

async fn set_trackers(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<TrackerTiers>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.set_trackers(&id, body.tiers).await),
        Err(response) => response,
    }
}

/// Closes the connection to one peer, named as `address:port`.
async fn disconnect(State(state): State<AppState>, Path((id, address)): Path<(String, String)>) -> Response {
    let Ok(peer) = address.parse::<SocketAddr>() else {
        return failure(StatusCode::BAD_REQUEST, "a peer is named by its address and port");
    };
    match parse_id(&id) {
        Ok(id) => done(state.manager.disconnect(&id, peer)),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeersNamed {
    /// Each an address and port, such as `192.0.2.7:6881`.
    peers: Vec<String>,
}

/// Has the torrent call on the peers named, if it is running.
async fn add_peers(State(state): State<AppState>, Path(id): Path<String>, Json(named): Json<PeersNamed>) -> Response {
    let Ok(peers) = named.peers.iter().map(|peer| peer.parse::<SocketAddr>()).collect::<Result<Vec<_>, _>>() else {
        return failure(StatusCode::BAD_REQUEST, "a peer is named by its address and port");
    };
    match parse_id(&id) {
        Ok(id) => done(state.manager.add_peers(&id, peers)),
        Err(response) => response,
    }
}

async fn announce(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.announce(&id)),
        Err(response) => response,
    }
}

async fn recheck(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.recheck(&id).await),
        Err(response) => response,
    }
}

async fn select_files(State(state): State<AppState>, Path(id): Path<String>, Json(selection): Json<FileSelection>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.set_files(&id, selection.unwanted, selection.high, selection.low).await),
        Err(response) => response,
    }
}

async fn peers(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => match state.manager.peers(&id).await {
            Ok(peers) => Json(peers).into_response(),
            Err(error) => error.into_response(),
        },
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Location {
    download_dir: PathBuf,
}

/// Moves a torrent's data. The answer comes when the move is over.
async fn relocate(State(state): State<AppState>, Path(id): Path<String>, Json(location): Json<Location>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.relocate(&id, location.download_dir).await),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Label {
    /// `null` or an empty text removes the label.
    label: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Queued {
    /// `top`, `up`, `down` or `bottom`.
    to: manager::QueueMove,
}

/// Moves a torrent in the order in which downloads take their turn.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renamed {
    /// The path of a file or a directory of the torrent as it is now.
    from: String,
    /// The path it gets, below the download directory.
    to: String,
}

async fn rename(State(state): State<AppState>, Path(id): Path<String>, Json(renamed): Json<Renamed>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.rename(&id, &renamed.from, &renamed.to).await),
        Err(response) => response,
    }
}

async fn move_in_queue(State(state): State<AppState>, Path(id): Path<String>, Json(queued): Json<Queued>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.move_in_queue(&id, queued.to).await),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tags {
    /// The tags the torrent is to have; an empty list removes them all.
    tags: Vec<String>,
}

async fn set_tags(State(state): State<AppState>, Path(id): Path<String>, Json(tags): Json<Tags>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.set_tags(&id, tags.tags).await),
        Err(response) => response,
    }
}

async fn set_label(State(state): State<AppState>, Path(id): Path<String>, Json(label): Json<Label>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.set_label(&id, label.label).await),
        Err(response) => response,
    }
}

async fn set_options(State(state): State<AppState>, Path(id): Path<String>, Json(options): Json<manager::TorrentOptions>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.set_options(&id, options).await),
        Err(response) => response,
    }
}

/// Which pieces are there: their number and a bitfield in hexadecimal.
async fn pieces(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.manager.pieces(&id).await {
        Some((total, have, fetching, absent)) => {
            Json(json!({ "total": total, "have": auth::hex(&have), "fetching": auth::hex(&fetching), "absent": auth::hex(&absent) })).into_response()
        }
        None => failure(StatusCode::NOT_FOUND, "no such torrent"),
    }
}

async fn status(State(state): State<AppState>) -> Response {
    Json(state.manager.status()).into_response()
}

/// The last lines of the daemon's log, oldest first: what it wrote at the
/// level of information or above since it started, up to a bound.
async fn log() -> Response {
    Json(crate::log::lines()).into_response()
}

/// The rates of all torrents together over the last minutes and the last
/// day, and the totals since they were first counted.
async fn history(State(state): State<AppState>) -> Response {
    Json(state.manager.history()).into_response()
}

async fn torrent_history(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match parse_id(&id) {
        Ok(id) => match state.manager.torrent_history(&id) {
            Ok(series) => Json(series).into_response(),
            Err(error) => error.into_response(),
        },
        Err(response) => response,
    }
}

/// The labels in use or with settings: limits their torrents share, a
/// colour, and a directory for what is added under them.
async fn labels(State(state): State<AppState>) -> Response {
    Json(state.manager.labels()).into_response()
}

async fn set_label_settings(State(state): State<AppState>, Path(name): Path<String>, Json(settings): Json<crate::db::LabelSettings>) -> Response {
    done(state.manager.set_label_settings(name, Some(settings)).await)
}

/// Takes the settings from a label; the torrents keep the label.
async fn remove_label_settings(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    done(state.manager.set_label_settings(name, None).await)
}

async fn locations(State(state): State<AppState>) -> Response {
    Json(state.manager.locations()).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryQuery {
    path: Option<PathBuf>,
    /// Also the files, for choosing what to make a torrent of.
    #[serde(default)]
    files: bool,
}

/// The directories in one of the locations, for choosing where to save.
async fn directories(State(state): State<AppState>, Query(query): Query<DirectoryQuery>) -> Response {
    match state.manager.directories(query.path, query.files).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => error.into_response(),
    }
}

/// The torrents being made of data in the locations, and those made.
async fn creations(State(state): State<AppState>) -> Response {
    Json(state.manager.creations_view()).into_response()
}

/// Starts making a torrent of a file or directory in one of the locations.
async fn create(State(state): State<AppState>, Json(new): Json<crate::creation::NewCreation>) -> Response {
    match state.manager.create(new).await {
        Ok(id) => (StatusCode::ACCEPTED, Json(json!({ "id": id }))).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn drop_creation(State(state): State<AppState>, Path(id): Path<u64>) -> Response {
    done(state.manager.drop_creation(id))
}

/// The value of `Content-Disposition` for a torrent file: a plain name
/// for every client and, for those that read it (RFC 6266), the name of
/// the torrent, whatever characters it has.
fn saved_as(plain: &str, name: &str) -> String {
    let mut encoded = String::new();
    for byte in format!("{name}.torrent").bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => encoded.push(char::from(byte)),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

/// The torrent file a creation made.
async fn creation_file(State(state): State<AppState>, Path(id): Path<u64>) -> Response {
    match state.manager.creation_file(id) {
        Ok((name, file)) => {
            let headers = [
                (axum::http::header::CONTENT_TYPE, "application/x-bittorrent".to_owned()),
                (axum::http::header::CONTENT_DISPOSITION, saved_as(&format!("made-{id}.torrent"), &name)),
            ];
            (headers, file.as_ref().clone()).into_response()
        }
        Err(error) => error.into_response(),
    }
}

async fn bans(State(state): State<AppState>) -> Response {
    Json(state.manager.bans()).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BanRequest {
    address: String,
}

/// An IP address as text, with or without the port the peer list shows,
/// or a range such as `192.0.2.0/24`.
fn parse_address(text: &str) -> Result<BanTarget, Response> {
    let text = text.trim();
    let parsed = match text.contains('/') {
        true => text.parse().map(BanTarget::Range).ok(),
        false => text.parse::<IpAddr>().or_else(|_| text.parse::<SocketAddr>().map(|socket| socket.ip())).map(BanTarget::Address).ok(),
    };
    let message = "not an IP address or a range of at least /8 (IPv4) or /16 (IPv6)";
    parsed.ok_or_else(|| failure(StatusCode::BAD_REQUEST, message))
}

async fn ban(State(state): State<AppState>, Json(request): Json<BanRequest>) -> Response {
    match parse_address(&request.address) {
        Ok(address) => done(state.manager.ban(address).await),
        Err(response) => response,
    }
}

async fn unban(State(state): State<AppState>, Path(address): Path<String>) -> Response {
    match parse_address(&address) {
        Ok(address) => done(state.manager.unban(address).await),
        Err(response) => response,
    }
}

async fn settings(State(state): State<AppState>) -> Response {
    Json(state.manager.limits()).into_response()
}

async fn set_settings(State(state): State<AppState>, Json(limits): Json<manager::Limits>) -> Response {
    done(state.manager.set_limits(limits).await)
}

/// The network settings: as stored through the API (`chosen`, if any), as
/// the configuration file has them, and as this process runs with them.
async fn network(State(state): State<AppState>) -> Response {
    let Some(control) = &state.network else { return failure(StatusCode::NOT_FOUND, "not available") };
    let db = state.db.clone();
    match spawn_blocking(move || db.network()).await.expect("database task panicked") {
        Ok(chosen) => {
            // What an earlier version stored leaves open is the file's.
            let settings = chosen.map_or(control.file, |chosen| chosen.over(control.file));
            Json(json!({ "settings": settings, "file": control.file, "chosen": chosen.is_some(), "restarting": settings != *control.running.lock().expect("network lock") })).into_response()
        }
        Err(error) => internal("could not read the network settings", error),
    }
}

/// Stores network settings and has the daemon start anew with them, a
/// moment later so that this answer still arrives.
async fn set_network(State(state): State<AppState>, Json(wanted): Json<Network>) -> Response {
    if let Some(why) = wanted.refusal() {
        return failure(StatusCode::BAD_REQUEST, why);
    }
    // Another port is tried before it is stored: the daemon starts anew
    // with it, and must be able to.
    let Some(control) = state.network.clone() else { return failure(StatusCode::NOT_FOUND, "not available") };
    // What is not said stays as it runs.
    let running = *control.running.lock().expect("network lock");
    let wanted = wanted.over(running);
    if let (Some(port), true) = (wanted.port, wanted.port != running.port) {
        if port < crate::config::MIN_PORT {
            return failure(StatusCode::BAD_REQUEST, "port must be between 1024 and 65535");
        }
        let at = std::net::SocketAddr::new(control.listen, port);
        let free = std::net::TcpListener::bind(at).map(drop).and_then(|()| std::net::UdpSocket::bind(at).map(drop));
        if let Err(error) = free {
            return failure(StatusCode::CONFLICT, &format!("port {port} cannot be used: {error}"));
        }
    }
    store_network(state, Some(wanted)).await
}

/// Back to what the configuration file says.
async fn reset_network(State(state): State<AppState>) -> Response {
    store_network(state, None).await
}

async fn store_network(state: AppState, wanted: Option<Network>) -> Response {
    let Some(control) = state.network.clone() else { return failure(StatusCode::NOT_FOUND, "not available") };
    let db = state.db.clone();
    if let Err(error) = spawn_blocking(move || db.set_network(wanted.as_ref())).await.expect("database task panicked") {
        return internal("could not store the network settings", error);
    }
    let wanted = wanted.unwrap_or(control.file);
    let restarting = {
        let mut running = control.running.lock().expect("network lock");
        // What only shapes the connections made from now on is taken at
        // once, unless the daemon has to start anew for the rest anyway:
        // the obfuscation, the number of connections, and whether uTP
        // comes first where uTP runs (or is of no account, where not).
        let mut taken = *running;
        (taken.encryption, taken.max_connections) = (wanted.encryption, wanted.max_connections);
        if wanted.utp == running.utp {
            taken.utp_first = wanted.utp_first;
        }
        if taken == wanted && wanted != *running {
            state.manager.set_connections(wanted.encryption.into(), wanted.max_connections, wanted.utp.then_some(wanted.utp_first));
            info!("network settings changed through the API; taken without starting anew");
            *running = wanted;
        }
        wanted != *running
    };
    if restarting {
        info!("network settings changed through the API; starting anew with them");
        tokio::spawn(async move {
            tokio::time::sleep(RESTART_DELAY).await;
            control.restart.notify_one();
        });
    }
    Json(json!({ "restarting": restarting })).into_response()
}

#[derive(Deserialize)]
struct RemoveOptions {
    /// Also delete the downloaded files.
    #[serde(default)]
    delete_data: bool,
}

async fn remove(State(state): State<AppState>, Path(id): Path<String>, Query(options): Query<RemoveOptions>) -> Response {
    match parse_id(&id) {
        Ok(id) => done(state.manager.remove(&id, options.delete_data).await),
        Err(response) => response,
    }
}

/// WebSocket that pushes the torrent list, checked once per second: the
/// whole list first (`torrents`), then what differs from the time before
/// (`changes`: the torrents that are new or different, and the
/// identifiers of those that are gone).
async fn events(State(state): State<AppState>, Extension(credential): Extension<Credential>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| push_events(socket, state, credential))
}

async fn push_events(mut socket: WebSocket, state: AppState, credential: Credential) {
    let mut recheck = tokio::time::interval(STREAM_RECHECK);
    let mut feed = state.feed.subscribe(&state.manager);
    // The whole list first, then what changed since the list last sent.
    let mut last = feed.borrow_and_update().clone();
    let whole = json!({ "type": "torrents", "torrents": *last });
    if socket.send(Message::Text(whole.to_string().into())).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            // The stream ends with its session or token.
            _ = recheck.tick() => {
                if !matches!(credential.access(&state.db), Ok(Some(_))) {
                    return;
                }
            }
            changed = feed.changed() => {
                if changed.is_err() {
                    return;
                }
                let torrents = feed.borrow_and_update().clone();
                let message = {
                    let old: HashMap<&str, &manager::TorrentView> = last.iter().map(|torrent| (torrent.id.as_str(), torrent)).collect();
                    let changed: Vec<&manager::TorrentView> =
                        torrents.iter().filter(|torrent| old.get(torrent.id.as_str()).is_none_or(|before| *before != *torrent)).collect();
                    let now: HashSet<&str> = torrents.iter().map(|torrent| torrent.id.as_str()).collect();
                    let removed: Vec<&str> = old.keys().copied().filter(|id| !now.contains(id)).collect();
                    json!({ "type": "changes", "changed": changed, "removed": removed }).to_string()
                };
                if socket.send(Message::Text(message.into())).await.is_err() {
                    return;
                }
                last = torrents;
            }
            incoming = socket.recv() => {
                // Clients have nothing to say; anything but a ping/pong ends the stream.
                match incoming {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    _ => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(peer: &str, forwarded_for: Option<&str>, proto: Option<&str>) -> Parts {
        let mut builder = Request::builder().extension(ConnectInfo(SocketAddr::new(peer.parse().unwrap(), 40000)));
        if let Some(value) = forwarded_for {
            builder = builder.header("x-forwarded-for", value);
        }
        if let Some(value) = proto {
            builder = builder.header("x-forwarded-proto", value);
        }
        builder.body(()).unwrap().into_parts().0
    }

    #[test]
    fn forwarding_headers_count_only_from_trusted_proxies() {
        let proxies: Vec<IpAddr> = vec!["127.0.0.1".parse().unwrap()];
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();

        // Anyone can send these headers; from elsewhere they are ignored.
        let forged = client(&proxies, &request("198.51.100.7", Some("203.0.113.1"), Some("https")));
        assert_eq!((forged.address, forged.https), (ip("198.51.100.7"), false));
        let direct = client(&[], &request("127.0.0.1", Some("203.0.113.1"), Some("https")));
        assert_eq!((direct.address, direct.https), (ip("127.0.0.1"), false));

        // From the proxy, the address it appended itself is the client's.
        let proxied = client(&proxies, &request("127.0.0.1", Some("10.9.9.9, 203.0.113.1"), Some("https")));
        assert_eq!((proxied.address, proxied.https), (ip("203.0.113.1"), true));
        let plain = client(&proxies, &request("127.0.0.1", Some("nonsense"), None));
        assert_eq!((plain.address, plain.https), (ip("127.0.0.1"), false));

        // A line the client sent itself, before the one the proxy added,
        // counts for nothing; neither does its claim of HTTPS.
        let mut two_lines = request("127.0.0.1", Some("192.0.2.99"), Some("https"));
        two_lines.headers.append("x-forwarded-for", "203.0.113.1".parse().unwrap());
        two_lines.headers.append("x-forwarded-proto", "http".parse().unwrap());
        let appended = client(&proxies, &two_lines);
        assert_eq!((appended.address, appended.https), (ip("203.0.113.1"), false));
        let listed = client(&proxies, &request("127.0.0.1", Some("203.0.113.1"), Some("https, http")));
        assert!(!listed.https, "the last entry is what the proxy itself saw");

        // IPv6 clients are counted by network, and mapped IPv4 as IPv4.
        let v6 = client(&proxies, &request("2001:db8:1:2:3:4:5:6", None, None));
        assert_eq!(v6.address, ip("2001:db8:1:2::"));
        assert_eq!(client(&proxies, &request("::ffff:198.51.100.7", None, None)).address, ip("198.51.100.7"));
    }

    #[test]
    fn throttles_each_address_and_all_together() {
        let (a, b): (IpAddr, IpAddr) = ("198.51.100.7".parse().unwrap(), "198.51.100.8".parse().unwrap());
        let mut throttle = Throttle::default();
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(!throttle.blocked(a));
            throttle.record(a);
        }
        assert!(throttle.blocked(a) && !throttle.blocked(b));
        for n in 0..MAX_TOTAL_LOGIN_FAILURES as u32 {
            throttle.record(IpAddr::from(n.to_be_bytes()));
        }
        assert!(throttle.blocked(b), "many addresses together are held back as well");
    }
}
