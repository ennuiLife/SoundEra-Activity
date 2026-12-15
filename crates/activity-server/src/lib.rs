//! SoundEra Activity: login through Navidrome, then presence (what each person plays now) over HTTP and WebSocket.

pub mod config;
pub mod db;
pub mod navidrome;
pub mod update;

use activity_core::devices::{self, Command, Delivery, DeviceBoard, DeviceInfo};
use activity_core::{mixes, PresenceBoard, PresenceUpdate, SessionKey};
use axum::{
    extract::{ws::{Message, WebSocket, WebSocketUpgrade}, ConnectInfo, DefaultBodyLimit, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use config::Config;
use navidrome::{Credentials, Verdict};
use rand::{rngs::StdRng, SeedableRng};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;

const LOGIN_FAILS_MAX: u32 = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);
/// A pairing (one device handing its login to another, see `pair_put`) waits this long to be picked up.
const PAIR_TTL: Duration = Duration::from_secs(5 * 60);
/// The biggest sealed login a pairing may hold, and how many may wait at once.
const PAIR_MAX_BLOB: usize = 2048;
const PAIR_MAX_WAITING: usize = 256;
/// How many pairings one address may start in a minute.
const PAIR_PUTS_PER_MINUTE: u32 = 20;
const MAX_NAME: usize = 128;
const MAX_SECRET: usize = 512;
/// The biggest picture a person may upload (the service keeps a small square PNG made from it).
const MAX_AVATAR_UPLOAD: usize = 4 * 1024 * 1024;
/// The side of the stored square picture.
const AVATAR_SIDE: u32 = 256;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Presence { entry: activity_core::presence::PresenceEntry },
    PresenceEnded { user: String },
    Reaction { from: String, to: String, song_id: String, kind: String },
    Chat { message: activity_core::ChatMessage },
    ChatDeleted { id: i64 },
    /// Someone started listening along with `host` (told to the host).
    ListenerJoined { host: String, listener: String },
    /// A listener stopped (told to the host).
    ListenerLeft { host: String, listener: String },
    /// The host stopped playing or sharing, so everyone listening along is let go (told to those listeners).
    ListenEnded { host: String, listeners: Vec<String> },
}

impl Event {
    /// Should `viewer` get this event? Nobody gets an echo of their own action, a reaction goes only to the person
    /// it is for, and nothing from someone the viewer has blocked is delivered.
    fn is_for(&self, viewer: &str, db: &rusqlite::Connection) -> bool {
        let blocked = |who: &str| db::is_blocked(db, viewer, who).unwrap_or(false);
        // Presence is hidden both ways between two people when either has blocked the other.
        let either = |who: &str| blocked(who) || db::is_blocked(db, who, viewer).unwrap_or(false);
        match self {
            Event::Presence { entry } => entry.user != viewer && !either(&entry.user),
            Event::PresenceEnded { user } => user != viewer && !either(user),
            Event::Reaction { from, to, .. } => to == viewer && !blocked(from),
            Event::Chat { message } => message.from != viewer && !blocked(&message.from) && message.to.as_deref().is_none_or(|t| t == viewer),
            Event::ChatDeleted { .. } => true,
            Event::ListenerJoined { host, .. } | Event::ListenerLeft { host, .. } => host == viewer,
            Event::ListenEnded { listeners, .. } => listeners.iter().any(|l| l == viewer),
        }
    }
}

/// The biggest command one device may leave for another (a queue of songs with their words).
const MAX_COMMAND_BYTES: usize = 192 * 1024;
/// How long leaving a command waits to hear that it arrived (a listening device says so at once).
const PICK_UP_WAIT: Duration = Duration::from_millis(devices::PICK_UP_MS);

/// Sealed logins waiting to be picked up: pairing id -> (the bytes, when they were left).
type Pairs = HashMap<String, (Vec<u8>, Instant)>;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    key: SessionKey,
    db: Arc<Mutex<rusqlite::Connection>>,
    board: Arc<Mutex<PresenceBoard>>,
    events: broadcast::Sender<Event>,
    http: reqwest::Client,
    fails: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    chat_times: Arc<Mutex<HashMap<String, Vec<u64>>>>,
    /// Who listens along with whom: listener -> host. In memory, like presence.
    listens: Arc<Mutex<HashMap<String, String>>>,
    /// Parties and their invitations. In memory, like presence.
    parties: Arc<Mutex<activity_core::party::Parties>>,
    /// Sealed logins waiting to be picked up by the device that asked for them (id -> bytes, when). In memory; the service cannot read them.
    pairs: Arc<Mutex<Pairs>>,
    /// Each user's own devices and what waits for them. In memory, like presence.
    devices: Arc<Mutex<DeviceBoard>>,
    /// Rings when a command was left for a device, for the requests that wait for one.
    bell: Arc<tokio::sync::Notify>,
    /// How many requests each user has waiting for a party change, so one user cannot hold many open.
    sync_waits: Arc<Mutex<HashMap<String, usize>>>,
    /// Who was already told, in the DJ's name, that a party needs a newer app (party, user): told once, not on every try.
    told_update: Arc<Mutex<std::collections::HashSet<(u64, String)>>>,
}

impl AppState {
    pub fn new(config: Config, key: SessionKey, db: rusqlite::Connection) -> AppState {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).redirect(reqwest::redirect::Policy::none()).build().expect("http client");
        AppState { config: Arc::new(config), key, db: Arc::new(Mutex::new(db)), board: Arc::default(), events: broadcast::channel(256).0, http, fails: Arc::default(), chat_times: Arc::default(), listens: Arc::default(), parties: Arc::default(), pairs: Arc::default(), devices: Arc::default(), bell: Arc::default(), sync_waits: Arc::default(), told_update: Arc::default() }
    }

    /// The address a request really comes from. Behind a reverse proxy every connection comes from the proxy, so the limits on
    /// wrong logins and on pairings would be one shared limit for everybody: when `CLIENT_IP_HEADER` names the header the proxy
    /// fills in, and the connection comes from this machine or the private network (the proxy), that header's address is used.
    fn client_ip(&self, peer: SocketAddr, headers: &HeaderMap) -> std::net::IpAddr {
        let from_proxy = match peer.ip() {
            std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
            std::net::IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
        };
        let named = self.config.client_ip_header.as_deref().filter(|_| from_proxy).and_then(|h| headers.get(h)).and_then(|v| v.to_str().ok());
        // `X-Forwarded-For` is a list: the proxy adds the address it saw last, so the last one is the one to trust.
        named.and_then(|v| v.rsplit(',').next()).and_then(|v| v.trim().parse().ok()).unwrap_or(peer.ip())
    }

    fn too_many_fails(&self, who: &str) -> bool {
        let mut fails = self.fails.lock().unwrap();
        fails.retain(|_, (_, at)| at.elapsed() < LOGIN_WINDOW);
        fails.get(who).is_some_and(|(n, _)| *n >= LOGIN_FAILS_MAX)
    }

    fn note_fail(&self, who: &str) {
        let mut fails = self.fails.lock().unwrap();
        let e = fails.entry(who.to_string()).or_insert((0, Instant::now()));
        e.0 += 1;
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/activity/v1/login", post(login))
        .route("/activity/v1/me", get(me))
        .route("/activity/v1/me/settings", put(set_settings))
        .route("/activity/v1/presence", get(list_presence).put(put_presence).delete(delete_presence))
        .route("/activity/v1/follows", get(list_follows))
        .route("/activity/v1/follows/{user}", put(follow_user).delete(unfollow_user))
        .route("/activity/v1/feed", get(feed))
        .route("/activity/v1/reactions", get(list_reactions).post(post_reaction))
        .route("/activity/v1/chat", get(list_chat).post(post_chat))
        .route("/activity/v1/chat/{id}", axum::routing::delete(delete_chat))
        .route("/activity/v1/chat/{id}/reactions", put(react_to_message))
        .route("/activity/v1/profile", put(put_profile))
        .route("/activity/v1/profile/{user}", get(get_profile))
        .route("/activity/v1/avatar", put(put_avatar).delete(delete_avatar).layer(DefaultBodyLimit::max(MAX_AVATAR_UPLOAD)))
        .route("/activity/v1/avatar/{user}", get(get_avatar))
        .route("/activity/v1/blocks", get(list_blocks))
        .route("/activity/v1/blocks/{user}", put(block_user).delete(unblock_user))
        .route("/activity/v1/listen", get(listen_state).delete(listen_leave))
        .route("/activity/v1/listen/{host}", put(listen_join))
        .route("/activity/v1/party", get(party_state).delete(party_leave))
        .route("/activity/v1/party/invite/{user}", put(party_invite))
        .route("/activity/v1/party/accept/{id}", put(party_accept))
        .route("/activity/v1/party/invites/{id}", axum::routing::delete(party_decline))
        .route("/activity/v1/party/leader/{user}", put(party_set_leader))
        .route("/activity/v1/party/members/{user}", axum::routing::delete(party_kick))
        .route("/activity/v1/party/sync", get(party_sync_get).put(party_sync_put))
        .route("/activity/v1/time", get(service_time))
        .route("/activity/v1/pair/{id}", get(pair_get).put(pair_put))
        .route("/activity/v1/devices", get(list_devices))
        .route("/activity/v1/devices/{id}", put(put_device).delete(delete_device))
        .route("/activity/v1/devices/{id}/inbox", get(read_inbox).post(leave_command).layer(DefaultBodyLimit::max(MAX_COMMAND_BYTES)))
        .route("/activity/v1/devices/{id}/inbox/{ticket}", axum::routing::post(confirm_command))
        .route("/activity/v1/mixes", get(get_mixes))
        .route("/activity/v1/mixes/share", put(put_mix_share))
        .route("/activity/v1/mixes/listening", put(put_listening).layer(DefaultBodyLimit::max(MAX_LISTENING_BYTES)))
        .route("/activity/v1/mixes/today", put(put_today))
        .route("/activity/v1/mixes/playlist", put(put_mix_playlist))
        .route("/activity/v1/mixes/written", put(put_mix_written))
        .route("/activity/v1/health", get(health))
        .route("/activity/v1/ws", get(ws))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state)
}

struct ApiError(StatusCode, &'static str);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}
type ApiResult<T> = Result<T, ApiError>;

fn internal<E: std::fmt::Display>(e: E) -> ApiError {
    tracing::error!("internal error: {e}");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

fn user_from(state: &AppState, token: &str) -> ApiResult<String> {
    let now = now_ms() / 1000;
    state.key.verify(token, now).ok_or(ApiError(StatusCode::UNAUTHORIZED, "sign in again"))
}

fn bearer(headers: &HeaderMap) -> ApiResult<String> {
    let value = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).ok_or(ApiError(StatusCode::UNAUTHORIZED, "sign in first"))?;
    Ok(value.to_string())
}

fn authed(state: &AppState, headers: &HeaderMap) -> ApiResult<String> {
    user_from(state, &bearer(headers)?)
}

#[derive(Deserialize)]
struct LoginRequest {
    user: String,
    token: Option<String>,
    salt: Option<String>,
    password: Option<String>,
}

#[derive(Serialize)]
struct LoginResponse {
    session: String,
    expires_at: u64,
}

async fn login(State(state): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(req): Json<LoginRequest>) -> ApiResult<Json<LoginResponse>> {
    let user = req.user.trim().to_string();
    if user.is_empty() || user.chars().count() > MAX_NAME || user.chars().any(|c| c.is_control()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "bad user name"));
    }
    let secret_len = req.token.as_deref().map_or(0, str::len) + req.salt.as_deref().map_or(0, str::len) + req.password.as_deref().map_or(0, str::len);
    if secret_len > MAX_SECRET {
        return Err(ApiError(StatusCode::BAD_REQUEST, "credentials too long"));
    }
    let credentials = match (&req.token, &req.salt, &req.password) {
        (Some(t), Some(s), None) if !t.is_empty() && !s.is_empty() => Credentials::TokenSalt { token: t, salt: s },
        (None, None, Some(p)) if !p.is_empty() => Credentials::Password(p),
        _ => return Err(ApiError(StatusCode::BAD_REQUEST, "send token and salt, or a password")),
    };
    let (ip_key, user_key) = (format!("ip:{}", state.client_ip(peer, &headers)), format!("user:{}", user.to_lowercase()));
    if state.too_many_fails(&ip_key) || state.too_many_fails(&user_key) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "too many tries, wait a minute"));
    }
    match navidrome::verify(&state.http, &state.config.navidrome_url, &user, &credentials).await {
        Verdict::Good => {}
        Verdict::Refused => {
            state.note_fail(&ip_key);
            state.note_fail(&user_key);
            return Err(ApiError(StatusCode::UNAUTHORIZED, "the server did not accept that login"));
        }
        Verdict::Unavailable => return Err(ApiError(StatusCode::BAD_GATEWAY, "the music server could not be reached")),
    }
    let now = now_ms() / 1000;
    db::touch_user(&state.db.lock().unwrap(), &user, now).map_err(internal)?;
    let session = state.key.issue(&user, now, state.config.session_ttl_secs);
    Ok(Json(LoginResponse { session, expires_at: now + state.config.session_ttl_secs }))
}

#[derive(Serialize)]
struct Me {
    user: String,
    share_presence: bool,
}

async fn me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Me>> {
    let user = authed(&state, &headers)?;
    let share_presence = db::share_presence(&state.db.lock().unwrap(), &user).map_err(internal)?;
    Ok(Json(Me { user, share_presence }))
}

#[derive(Deserialize)]
struct Settings {
    share_presence: bool,
}

async fn set_settings(State(state): State<AppState>, headers: HeaderMap, Json(s): Json<Settings>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    {
        let conn = state.db.lock().unwrap();
        db::touch_user(&conn, &user, now_ms() / 1000).map_err(internal)?;
        db::set_share_presence(&conn, &user, s.share_presence).map_err(internal)?;
    }
    if !s.share_presence {
        end_presence(&state, &user);
        let _ = db::delete_profile(&state.db.lock().unwrap(), &user);
    }
    Ok(StatusCode::NO_CONTENT)
}

fn end_presence(state: &AppState, user: &str) {
    if state.board.lock().unwrap().remove(user) {
        let _ = state.events.send(Event::PresenceEnded { user: user.to_string() });
    }
    release_listeners(state, user);
}

/// Everyone who listened along with `host` is let go (the host stopped, or blocked or was blocked).
fn release_listeners(state: &AppState, host: &str) {
    let gone: Vec<String> = {
        let mut listens = state.listens.lock().unwrap();
        let gone: Vec<String> = listens.iter().filter(|(_, h)| h.as_str() == host).map(|(l, _)| l.clone()).collect();
        for l in &gone {
            listens.remove(l);
        }
        gone
    };
    if !gone.is_empty() {
        let _ = state.events.send(Event::ListenEnded { host: host.to_string(), listeners: gone });
    }
}

#[derive(Serialize)]
struct Health {
    status: &'static str,
    version: &'static str,
}

/// A pairing id: what the device that wants to sign in made up (22 characters of base64url, 128 random bits, so it cannot be guessed).
fn good_pair_id(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Signing a device in from another one (a computer from the phone, say): the device that wants the login shows a code with a
/// pairing id and a key; the device that has the login seals it with that key and leaves it here; the first device picks it up.
/// No login is needed (the first device has none yet), the service sees only sealed bytes and keeps them five minutes, in memory.
async fn pair_put(State(state): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>, body: axum::body::Bytes) -> ApiResult<StatusCode> {
    if !good_pair_id(&id) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "bad pairing id"));
    }
    if body.is_empty() || body.len() > PAIR_MAX_BLOB {
        return Err(ApiError(StatusCode::BAD_REQUEST, "bad size"));
    }
    {
        let mut fails = state.fails.lock().unwrap();
        fails.retain(|_, (_, at)| at.elapsed() < LOGIN_WINDOW);
        let e = fails.entry(format!("pair:{}", state.client_ip(peer, &headers))).or_insert((0, Instant::now()));
        if e.0 >= PAIR_PUTS_PER_MINUTE {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "too many tries, wait a minute"));
        }
        e.0 += 1;
    }
    let mut pairs = state.pairs.lock().unwrap();
    pairs.retain(|_, (_, at)| at.elapsed() < PAIR_TTL);
    if pairs.contains_key(&id) {
        return Err(ApiError(StatusCode::CONFLICT, "already sent"));
    }
    if pairs.len() >= PAIR_MAX_WAITING {
        return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "too many waiting, try again in a few minutes"));
    }
    pairs.insert(id, (body.to_vec(), Instant::now()));
    Ok(StatusCode::NO_CONTENT)
}

/// The device that wants the login asks until it is there (404 until then); it is handed over once and forgotten.
async fn pair_get(State(state): State<AppState>, axum::extract::Path(id): axum::extract::Path<String>) -> ApiResult<Response> {
    if !good_pair_id(&id) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "bad pairing id"));
    }
    let mut pairs = state.pairs.lock().unwrap();
    pairs.retain(|_, (_, at)| at.elapsed() < PAIR_TTL);
    match pairs.remove(&id) {
        Some((bytes, _)) => Ok(([(header::CONTENT_TYPE, "application/octet-stream"), (header::CACHE_CONTROL, "no-store")], bytes).into_response()),
        None => Err(ApiError(StatusCode::NOT_FOUND, "nothing yet")),
    }
}

/// For load balancers and Docker health checks: no login, and nothing but the version.
async fn health() -> Json<Health> {
    Json(Health { status: "ok", version: env!("CARGO_PKG_VERSION") })
}

#[derive(Serialize)]
struct ListenState {
    listening_to: Option<String>,
    listeners: Vec<String>,
}

/// Listen along with someone who is playing now: you get their current presence back (to start in step) and from
/// then on their presence updates (song, position, play or pause) are what to follow. They are told you joined.
async fn listen_join(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(host): axum::extract::Path<String>) -> ApiResult<Json<activity_core::presence::PresenceEntry>> {
    let user = authed(&state, &headers)?;
    if host == user {
        return Err(ApiError(StatusCode::BAD_REQUEST, "you cannot listen along with yourself"));
    }
    let mut live = state.board.lock().unwrap().visible_to(&user, now_ms());
    hide_blocked(&state, &user, &mut live);
    let entry = live.into_iter().find(|e| e.user == host).ok_or(ApiError(StatusCode::CONFLICT, "that person is not playing anything you can join"))?;
    let previous = state.listens.lock().unwrap().insert(user.clone(), host.clone());
    if let Some(old) = previous.filter(|o| *o != host) {
        let _ = state.events.send(Event::ListenerLeft { host: old, listener: user.clone() });
    }
    let _ = state.events.send(Event::ListenerJoined { host, listener: user });
    Ok(Json(entry))
}

async fn listen_leave(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    if let Some(host) = state.listens.lock().unwrap().remove(&user) {
        let _ = state.events.send(Event::ListenerLeft { host, listener: user });
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Who you listen along with, and who listens along with you (only while those people still play).
async fn listen_state(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<ListenState>> {
    let user = authed(&state, &headers)?;
    let playing: std::collections::HashSet<String> = state.board.lock().unwrap().visible_to("", now_ms()).into_iter().map(|e| e.user).collect();
    let mut listens = state.listens.lock().unwrap();
    listens.retain(|_, host| playing.contains(host));
    let listening_to = listens.get(&user).cloned();
    let mut listeners: Vec<String> = listens.iter().filter(|(_, h)| **h == user).map(|(l, _)| l.clone()).collect();
    listeners.sort();
    Ok(Json(ListenState { listening_to, listeners }))
}

async fn put_presence(State(state): State<AppState>, headers: HeaderMap, Json(update): Json<PresenceUpdate>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    update.validate().map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    if !db::share_presence(&state.db.lock().unwrap(), &user).map_err(internal)? {
        return Err(ApiError(StatusCode::FORBIDDEN, "sharing is switched off"));
    }
    let entry = state.board.lock().unwrap().set(&user, update, now_ms());
    let _ = state.events.send(Event::Presence { entry });
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct FromDevice {
    #[serde(default)]
    device_id: String,
}

async fn delete_presence(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<FromDevice>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    if state.board.lock().unwrap().remove_from(&user, &q.device_id) {
        let _ = state.events.send(Event::PresenceEnded { user: user.clone() });
        release_listeners(&state, &user);
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---- A user's own devices: which are there, and "play this there". Everything is asked and answered for the signed-in user only. ----

fn device_id_ok(id: &str) -> ApiResult<()> {
    if devices::good_id(id) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::BAD_REQUEST, "bad device id"))
    }
}

async fn put_device(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>, Json(info): Json<DeviceInfo>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    device_id_ok(&id)?;
    info.validate().map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    state.devices.lock().unwrap().put(&user, &id, info, now_ms()).map_err(|m| ApiError(StatusCode::CONFLICT, m))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_device(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    state.devices.lock().unwrap().remove(&user, &id);
    state.bell.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

async fn list_devices(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Vec<devices::Device>>> {
    let user = authed(&state, &headers)?;
    let list = state.devices.lock().unwrap().list(&user, now_ms());
    Ok(Json(list))
}

#[derive(Deserialize)]
struct InboxQuery {
    #[serde(default)]
    wait: u64,
    /// The app will say that it received what it is given.
    #[serde(default)]
    confirm: bool,
}

#[derive(Serialize)]
struct Inbox {
    command: Option<Command>,
    /// What to confirm the command with.
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket: Option<u64>,
}

/// Waits up to `wait` seconds for something left for this device.
async fn read_inbox(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>, Query(q): Query<InboxQuery>) -> ApiResult<Json<Inbox>> {
    let user = authed(&state, &headers)?;
    device_id_ok(&id)?;
    let until = tokio::time::Instant::now() + Duration::from_secs(q.wait.min(devices::MAX_WAIT_SECS));
    let unknown = || ApiError(StatusCode::NOT_FOUND, "tell about this device first");
    let turn = state.devices.lock().unwrap().begin_wait(&user, &id, now_ms()).ok_or_else(unknown)?;
    // An older request for this device is over.
    state.bell.notify_waiters();
    let empty = || Json(Inbox { command: None, ticket: None });
    loop {
        // Listen for the bell before looking, so a command left in between is not slept through.
        let bell = state.bell.notified();
        tokio::pin!(bell);
        bell.as_mut().enable();
        let found = state.devices.lock().unwrap().take(&user, &id, turn, q.confirm, now_ms()).ok_or_else(unknown)?;
        let Ok(found) = found else { return Ok(empty()) };
        if let Some((ticket, command)) = found {
            // For an app that does not confirm, whoever left it can hear now that it was picked up.
            if !q.confirm {
                state.bell.notify_waiters();
            }
            return Ok(Json(Inbox { command: Some(command), ticket: q.confirm.then_some(ticket) }));
        }
        if tokio::time::Instant::now() >= until {
            return Ok(empty());
        }
        tokio::select! {
            _ = &mut bell => {}
            _ = tokio::time::sleep_until(until) => {}
        }
    }
}

async fn leave_command(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>, Json(command): Json<Command>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    device_id_ok(&id)?;
    command.validate().map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    let gone = || ApiError(StatusCode::NOT_FOUND, "that device is not there");
    let ticket = state.devices.lock().unwrap().send(&user, &id, command, now_ms()).ok_or_else(gone)?;
    state.bell.notify_waiters();
    // The sender stops its own music on a yes, so the answer waits until the device really has it: one that was closed or
    // cut off a moment ago is still listed, but receives nothing.
    let until = tokio::time::Instant::now() + PICK_UP_WAIT;
    loop {
        let bell = state.bell.notified();
        tokio::pin!(bell);
        bell.as_mut().enable();
        match state.devices.lock().unwrap().delivery(&user, &id, ticket) {
            Some(Delivery::Received) => return Ok(StatusCode::NO_CONTENT),
            Some(Delivery::OnItsWay) => {}
            // Replaced by a newer one, or the device left while this was waiting.
            Some(Delivery::Dropped) | None => return Err(gone()),
        }
        if tokio::time::Instant::now() >= until {
            let arrived = state.devices.lock().unwrap().withdraw(&user, &id, ticket);
            return if arrived { Ok(StatusCode::NO_CONTENT) } else { Err(gone()) };
        }
        tokio::select! {
            _ = &mut bell => {}
            _ = tokio::time::sleep_until(until) => {}
        }
    }
}

/// A device says it has what it was given. 410 when it is too late: the sender has been told it did not arrive.
async fn confirm_command(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path((id, ticket)): axum::extract::Path<(String, u64)>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    device_id_ok(&id)?;
    if !state.devices.lock().unwrap().confirm(&user, &id, ticket, now_ms()) {
        return Err(ApiError(StatusCode::GONE, "too late"));
    }
    state.bell.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

/// Leave out people who have blocked `viewer`, or whom `viewer` has blocked.
fn hide_blocked(state: &AppState, viewer: &str, entries: &mut Vec<activity_core::presence::PresenceEntry>) {
    let conn = state.db.lock().unwrap();
    entries.retain(|e| !db::is_blocked(&conn, viewer, &e.user).unwrap_or(false) && !db::is_blocked(&conn, &e.user, viewer).unwrap_or(false));
}

async fn list_presence(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Vec<activity_core::presence::PresenceEntry>>> {
    let user = authed(&state, &headers)?;
    let mut all = state.board.lock().unwrap().visible_to(&user, now_ms());
    hide_blocked(&state, &user, &mut all);
    Ok(Json(all))
}

#[derive(Serialize)]
struct Follows {
    following: Vec<String>,
    followers: Vec<String>,
}

async fn list_follows(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Follows>> {
    let user = authed(&state, &headers)?;
    let conn = state.db.lock().unwrap();
    Ok(Json(Follows { following: db::following(&conn, &user).map_err(internal)?, followers: db::followers(&conn, &user).map_err(internal)? }))
}

async fn follow_user(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    if target == user {
        return Err(ApiError(StatusCode::BAD_REQUEST, "you cannot follow yourself"));
    }
    let conn = state.db.lock().unwrap();
    if !db::user_exists(&conn, &target).map_err(internal)? {
        return Err(ApiError(StatusCode::NOT_FOUND, "that person has not used the activity service yet"));
    }
    db::follow(&conn, &user, &target, now_ms() / 1000).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unfollow_user(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    db::unfollow(&state.db.lock().unwrap(), &user, &target).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// What the people you follow are playing now.
async fn feed(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Vec<activity_core::presence::PresenceEntry>>> {
    let user = authed(&state, &headers)?;
    let following = db::following(&state.db.lock().unwrap(), &user).map_err(internal)?;
    let mut all = state.board.lock().unwrap().visible_to(&user, now_ms());
    all.retain(|e| following.contains(&e.user));
    hide_blocked(&state, &user, &mut all);
    Ok(Json(all))
}

#[derive(Deserialize)]
struct ReactionRequest {
    to: String,
    song_id: String,
    kind: String,
}

/// React to what someone is playing right now. The person must be playing that very song (so reactions cannot be
/// aimed at nothing), cannot be yourself, and must not have blocked you.
async fn post_reaction(State(state): State<AppState>, headers: HeaderMap, Json(req): Json<ReactionRequest>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    if !activity_core::social::valid_reaction(&req.kind) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "unknown reaction"));
    }
    let kind = req.kind.clone();
    if req.to == user {
        return Err(ApiError(StatusCode::BAD_REQUEST, "you cannot react to yourself"));
    }
    let playing_it = state.board.lock().unwrap().visible_to(&user, now_ms()).iter().any(|e| e.user == req.to && e.presence.song_id == req.song_id);
    if !playing_it {
        return Err(ApiError(StatusCode::CONFLICT, "that person is not playing that song now"));
    }
    let now = now_ms();
    let is_new = {
        let conn = state.db.lock().unwrap();
        if db::is_blocked(&conn, &req.to, &user).map_err(internal)? {
            // Do not tell the sender they are blocked: the reaction simply goes nowhere.
            return Ok(StatusCode::NO_CONTENT);
        }
        db::add_reaction(&conn, &user, &req.to, &req.song_id, &kind, now).map_err(internal)?
    };
    if is_new {
        let _ = state.events.send(Event::Reaction { from: user, to: req.to, song_id: req.song_id, kind });
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct ReactionOut {
    from: String,
    song_id: String,
    kind: String,
    created_at_ms: u64,
}

/// Reactions you received in the last 7 days, newest first (for a client that was offline).
async fn list_reactions(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Vec<ReactionOut>>> {
    let user = authed(&state, &headers)?;
    let since = now_ms().saturating_sub(7 * 24 * 3600 * 1000);
    let rows = db::reactions_for(&state.db.lock().unwrap(), &user, since, 50).map_err(internal)?;
    Ok(Json(rows.into_iter().map(|r| ReactionOut { from: r.from, song_id: r.song_id, kind: r.kind, created_at_ms: r.created_at_ms }).collect()))
}

#[derive(Deserialize)]
struct ChatRequest {
    body: String,
    /// The id of the message this one replies to.
    #[serde(default)]
    reply_to: Option<i64>,
    /// A whisper to this person: only they and the writer see it.
    #[serde(default)]
    to: Option<String>,
    /// A song suggested to `to` (a whisper that carries a song).
    #[serde(default)]
    song_id: Option<String>,
}

async fn post_chat(State(state): State<AppState>, headers: HeaderMap, Json(req): Json<ChatRequest>) -> ApiResult<Json<activity_core::ChatMessage>> {
    let user = authed(&state, &headers)?;
    let body = activity_core::social::clean_chat_body(&req.body).map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    let now = now_ms();
    {
        let mut times = state.chat_times.lock().unwrap();
        if !activity_core::social::chat_allowed(times.entry(user.clone()).or_default(), now) {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "slow down a little"));
        }
    }
    let (id, reply) = {
        let conn = state.db.lock().unwrap();
        db::touch_user(&conn, &user, now / 1000).map_err(internal)?;
        if let Some(target) = req.reply_to {
            // A reply to a whisper you cannot see looks the same as a reply to a message that is gone.
            if !db::message_visible_to(&conn, target, &user).map_err(internal)? {
                return Err(ApiError(StatusCode::BAD_REQUEST, "that message is gone"));
            }
        }
        if req.song_id.as_ref().is_some_and(|s| s.is_empty() || s.len() > 128 || s.chars().any(char::is_control)) || (req.song_id.is_some() && req.to.is_none()) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "a suggestion needs a song and a person"));
        }
        if let Some(to) = &req.to {
            if to.eq_ignore_ascii_case(&user) {
                return Err(ApiError(StatusCode::BAD_REQUEST, "you cannot whisper to yourself"));
            }
            if req.reply_to.is_some() {
                return Err(ApiError(StatusCode::BAD_REQUEST, "a whisper cannot be a reply"));
            }
            if !db::user_exists(&conn, to).map_err(internal)? {
                return Err(ApiError(StatusCode::NOT_FOUND, "that person has not used the activity service yet"));
            }
            if db::is_blocked(&conn, &user, to).map_err(internal)? || db::is_blocked(&conn, to, &user).map_err(internal)? {
                return Err(ApiError(StatusCode::FORBIDDEN, "you cannot whisper to that person"));
            }
        }
        let id = db::add_message(&conn, &user, &body, req.reply_to, req.to.as_deref(), req.song_id.as_deref(), now, activity_core::social::CHAT_KEEP_MS).map_err(internal)?;
        let reply = match req.reply_to {
            Some(target) => Some(db::reply_ref(&conn, target).map_err(internal)?),
            None => None,
        };
        (id, reply)
    };
    let message = activity_core::ChatMessage { id, from: user, body, created_at_ms: now, reply, to: req.to.clone(), song_id: req.song_id.clone(), reactions: Vec::new() };
    let _ = state.events.send(Event::Chat { message: message.clone() });
    Ok(Json(message))
}

/// Send your own profile summary (plays, liked songs, playlists, top artists and genres) so other people can see it.
/// Only while sharing is on; switching sharing off removes it.
async fn put_profile(State(state): State<AppState>, headers: HeaderMap, Json(summary): Json<activity_core::ProfileSummary>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    summary.validate().map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    let conn = state.db.lock().unwrap();
    if !db::share_presence(&conn, &user).map_err(internal)? {
        return Err(ApiError(StatusCode::FORBIDDEN, "sharing is switched off"));
    }
    let json = serde_json::to_string(&summary).map_err(internal)?;
    db::put_profile(&conn, &user, &json, now_ms()).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct ProfileOut {
    user: String,
    summary: activity_core::ProfileSummary,
    updated_at_ms: u64,
    followers: usize,
    following: usize,
    /// Who they are, without anyone you blocked or who blocked you (0.5.0 and up).
    follower_names: Vec<String>,
    following_names: Vec<String>,
    you_follow: bool,
    playing_now: bool,
}

/// Someone else's profile. Hidden (404) when they share nothing, or when either of you blocked the other.
async fn get_profile(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<Json<ProfileOut>> {
    let user = authed(&state, &headers)?;
    let not_found = ApiError(StatusCode::NOT_FOUND, "no profile to show");
    let (summary, updated_at_ms, followers, following, follower_names, following_names, you_follow) = {
        let conn = state.db.lock().unwrap();
        if target != user
            && (db::is_blocked(&conn, &user, &target).map_err(internal)? || db::is_blocked(&conn, &target, &user).map_err(internal)? || !db::share_presence(&conn, &target).map_err(internal)?)
        {
            return Err(not_found);
        }
        let Some((json, at)) = db::get_profile(&conn, &target).map_err(internal)? else { return Err(not_found) };
        let summary: activity_core::ProfileSummary = serde_json::from_str(&json).map_err(internal)?;
        let followers = db::followers(&conn, &target).map_err(internal)?;
        let following = db::following(&conn, &target).map_err(internal)?;
        let you_follow = followers.contains(&user);
        let seen = |names: &[String]| -> ApiResult<Vec<String>> {
            let mut out = Vec::new();
            for n in names {
                if *n == user || !(db::is_blocked(&conn, &user, n).map_err(internal)? || db::is_blocked(&conn, n, &user).map_err(internal)?) {
                    out.push(n.clone());
                }
            }
            Ok(out)
        };
        let (follower_names, following_names) = (seen(&followers)?, seen(&following)?);
        (summary, at, followers.len(), following.len(), follower_names, following_names, you_follow)
    };
    let playing_now = state.board.lock().unwrap().visible_to(&user, now_ms()).iter().any(|e| e.user == target);
    Ok(Json(ProfileOut { user: target, summary, updated_at_ms, followers, following, follower_names, following_names, you_follow, playing_now }))
}

/// Turn an uploaded picture (PNG or JPEG, any size up to the limits) into a small square PNG, or say why not.
fn make_avatar(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    use image::{ImageFormat, ImageReader};
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().map_err(|_| "that is not a picture")?;
    if !matches!(reader.format(), Some(ImageFormat::Png) | Some(ImageFormat::Jpeg)) {
        return Err("only PNG and JPEG pictures are accepted");
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode().map_err(|_| "that picture could not be read")?;
    let (w, h) = (picture.width(), picture.height());
    if w == 0 || h == 0 {
        return Err("that picture is empty");
    }
    // The middle square, made small.
    let side = w.min(h);
    let square = picture.crop_imm((w - side) / 2, (h - side) / 2, side, side).resize_exact(AVATAR_SIDE, AVATAR_SIDE, image::imageops::FilterType::Lanczos3);
    let mut out = std::io::Cursor::new(Vec::new());
    square.write_to(&mut out, ImageFormat::Png).map_err(|_| "that picture could not be saved")?;
    Ok(out.into_inner())
}

/// Set your own picture: send a PNG or JPEG as the request body (up to 4 MB).
async fn put_avatar(State(state): State<AppState>, headers: HeaderMap, body: axum::body::Bytes) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    let png = make_avatar(&body).map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    let conn = state.db.lock().unwrap();
    db::touch_user(&conn, &user, now_ms() / 1000).map_err(internal)?;
    db::put_avatar(&conn, &user, &png, now_ms()).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_avatar(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    db::delete_avatar(&state.db.lock().unwrap(), &user).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Someone's picture as a PNG (404 when they have none, or when either of you blocked the other).
async fn get_avatar(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<Response> {
    let user = authed(&state, &headers)?;
    let conn = state.db.lock().unwrap();
    if target != user && (db::is_blocked(&conn, &user, &target).map_err(internal)? || db::is_blocked(&conn, &target, &user).map_err(internal)?) {
        return Err(ApiError(StatusCode::NOT_FOUND, "no picture"));
    }
    let Some((png, at)) = db::get_avatar(&conn, &target).map_err(internal)? else { return Err(ApiError(StatusCode::NOT_FOUND, "no picture")) };
    Ok(([(header::CONTENT_TYPE, "image/png".to_string()), (header::ETAG, format!("\"{at}\"")), (header::CACHE_CONTROL, "private, max-age=60".to_string())], png).into_response())
}

#[derive(Deserialize)]
struct ChatQuery {
    #[serde(default)]
    after: i64,
    limit: Option<u32>,
}

async fn list_chat(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ChatQuery>) -> ApiResult<Json<Vec<activity_core::ChatMessage>>> {
    let user = authed(&state, &headers)?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let conn = state.db.lock().unwrap();
    // Reading also clears what is older than the history limit, so nothing old is shown while the chat is quiet.
    db::prune_messages(&conn, now_ms(), activity_core::social::CHAT_KEEP_MS).map_err(internal)?;
    Ok(Json(db::messages_for(&conn, &user, q.after, limit).map_err(internal)?))
}

async fn delete_chat(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<i64>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    if !db::delete_own_message(&state.db.lock().unwrap(), &user, id).map_err(internal)? {
        return Err(ApiError(StatusCode::NOT_FOUND, "no such message of yours"));
    }
    let _ = state.events.send(Event::ChatDeleted { id });
    Ok(StatusCode::NO_CONTENT)
}

async fn list_blocks(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Vec<String>>> {
    let user = authed(&state, &headers)?;
    Ok(Json(db::blocked_by(&state.db.lock().unwrap(), &user).map_err(internal)?))
}

async fn block_user(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    if target.eq_ignore_ascii_case(&user) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "you cannot block yourself"));
    }
    let conn = state.db.lock().unwrap();
    db::block(&conn, &user, &target).map_err(internal)?;
    // Blocking also ends following in both directions.
    let _ = db::unfollow(&conn, &user, &target);
    let _ = db::unfollow(&conn, &target, &user);
    drop(conn);
    // ...and sharing a party: the blocked person is sent away (or you leave, when they are the DJ).
    state.parties.lock().unwrap().separate(&user, &target);
    party_changed(&state);
    // ...and listening along, both ways.
    let was_mine = {
        let mut listens = state.listens.lock().unwrap();
        let mine = (listens.get(&user).map(String::as_str) == Some(target.as_str())).then(|| listens.remove(&user)).flatten();
        let theirs = (listens.get(&target).map(String::as_str) == Some(user.as_str())).then(|| listens.remove(&target)).flatten();
        (mine, theirs)
    };
    if was_mine.0.is_some() {
        let _ = state.events.send(Event::ListenerLeft { host: target.clone(), listener: user.clone() });
    }
    if was_mine.1.is_some() {
        let _ = state.events.send(Event::ListenerLeft { host: user.clone(), listener: target.clone() });
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn unblock_user(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    db::unblock(&state.db.lock().unwrap(), &user, &target).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct WsQuery {
    session: String,
}

async fn ws(State(state): State<AppState>, Query(q): Query<WsQuery>, upgrade: WebSocketUpgrade) -> ApiResult<Response> {
    let user = user_from(&state, &q.session)?;
    Ok(upgrade.max_message_size(4096).on_upgrade(move |socket| ws_loop(state, user, socket)))
}

async fn ws_loop(state: AppState, user: String, mut socket: WebSocket) {
    let mut events = state.events.subscribe();
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => {
                    let wanted = event.is_for(&user, &state.db.lock().unwrap());
                    if !wanted { continue }
                    let Ok(text) = serde_json::to_string(&event) else { continue };
                    if socket.send(Message::Text(text.into())).await.is_err() { break }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {} // clients send nothing over the socket; ignore anything else
            },
        }
    }
}

// ---- Parties: a few people, one DJ who decides what plays for everyone. Followers poll `GET /party`. ----

#[derive(Serialize)]
struct PartyOut {
    party: Option<activity_core::party::PartyView>,
    invites: Vec<activity_core::party::InviteView>,
}

fn party_error(e: activity_core::party::PartyError) -> ApiError {
    use activity_core::party::PartyError as E;
    let code = match e {
        E::NotLeader => StatusCode::FORBIDDEN,
        E::NotInParty | E::NoSuchInvite | E::NotMember => StatusCode::NOT_FOUND,
        E::NeedsUpdate => StatusCode::UPGRADE_REQUIRED,
        _ => StatusCode::CONFLICT,
    };
    ApiError(code, e.message())
}

/// The party protocol the app speaks, from its `X-SoundEra-Party` header (none: 1, the apps before the shared state).
fn party_protocol(headers: &HeaderMap) -> u32 {
    headers.get("x-soundera-party").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok()).unwrap_or(1)
}

/// The signed-in user of a party call, noting which party protocol their app speaks.
fn party_user(state: &AppState, headers: &HeaderMap) -> ApiResult<String> {
    let user = authed(state, headers)?;
    state.parties.lock().unwrap().note_protocol(&user, party_protocol(headers));
    Ok(user)
}

/// Something in a party changed: the requests waiting for one look again.
fn party_changed(state: &AppState) {
    state.bell.notify_waiters();
}

#[derive(Deserialize)]
struct SyncQuery {
    #[serde(default)]
    after: u64,
    #[serde(default)]
    wait: u64,
}

#[derive(Serialize)]
struct SyncOut {
    revision: u64,
    party: Option<activity_core::party::PartyView>,
    /// The state the DJ wrote last, as written (with `revision` and `dj` set by the service).
    sync: Option<serde_json::Value>,
}

/// Longest wait of a request for a party change.
const SYNC_MAX_WAIT_SECS: u64 = 25;
/// Most requests one user may have waiting for a party change at once.
const SYNC_MAX_WAITERS: usize = 4;

/// The party's state: at once when it changed since `after`, otherwise once it changes (or after `wait` seconds).
async fn party_sync_get(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<SyncQuery>) -> ApiResult<Json<SyncOut>> {
    let user = party_user(&state, &headers)?;
    let until = tokio::time::Instant::now() + Duration::from_secs(q.wait.min(SYNC_MAX_WAIT_SECS));
    // A user waits on a few requests at most (their computer and phone, say); past that one is answered at once. The count
    // is given back when the request ends, also when the app goes away while it waits.
    struct Waiting(Arc<Mutex<HashMap<String, usize>>>, String);
    impl Drop for Waiting {
        fn drop(&mut self) {
            let mut waits = self.0.lock().unwrap();
            if let Some(n) = waits.get_mut(&self.1) {
                *n -= 1;
                if *n == 0 {
                    waits.remove(&self.1);
                }
            }
        }
    }
    let may_wait = {
        let mut waits = state.sync_waits.lock().unwrap();
        let n = waits.entry(user.clone()).or_default();
        *n += 1;
        *n <= SYNC_MAX_WAITERS
    };
    let _waiting = Waiting(state.sync_waits.clone(), user.clone());
    loop {
        let bell = state.bell.notified();
        tokio::pin!(bell);
        bell.as_mut().enable();
        let found = state.parties.lock().unwrap().sync_of(&user, now_ms());
        let revision = found.as_ref().map_or(0, |(v, _)| v.revision);
        if revision != q.after || !may_wait || tokio::time::Instant::now() >= until {
            let (party, sync) = match found {
                Some((v, s)) => (Some(v), s.and_then(|s| serde_json::from_str(&s).ok())),
                None => (None, None),
            };
            return Ok(Json(SyncOut { revision, party, sync }));
        }
        tokio::select! {
            _ = &mut bell => {}
            _ = tokio::time::sleep_until(until) => {}
            // A DJ who goes quiet is noticed even when nothing else rings.
            _ = tokio::time::sleep(Duration::from_millis(activity_core::party::DJ_GONE_MS / 4)) => {}
        }
    }
}

/// The DJ writes the party's state (any JSON object; `revision` and `dj` are set here).
async fn party_sync_put(State(state): State<AppState>, headers: HeaderMap, body: axum::body::Bytes) -> ApiResult<Json<SyncOut>> {
    let user = party_user(&state, &headers)?;
    if body.len() > activity_core::party::MAX_SYNC_BYTES {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "the party's state is too big"));
    }
    let mut value: serde_json::Value = serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST, "the party's state is not JSON"))?;
    let Some(obj) = value.as_object_mut() else { return Err(ApiError(StatusCode::BAD_REQUEST, "the party's state is not an object")) };
    obj.insert("dj".into(), serde_json::Value::String(user.clone()));
    let revision = state
        .parties
        .lock()
        .unwrap()
        .put_sync(&user, now_ms(), |rev| {
            obj.insert("revision".into(), serde_json::Value::from(rev));
            serde_json::Value::Object(obj.clone()).to_string()
        })
        .map_err(party_error)?;
    party_changed(&state);
    let party = state.parties.lock().unwrap().party_of(&user);
    Ok(Json(SyncOut { revision, party, sync: Some(value) }))
}

#[derive(Serialize)]
struct TimeOut {
    now_ms: u64,
}

/// The service's clock, for the apps to measure theirs against (no login: it tells nothing).
async fn service_time() -> Json<TimeOut> {
    Json(TimeOut { now_ms: now_ms() })
}

async fn party_state(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<PartyOut>> {
    let user = party_user(&state, &headers)?;
    let mut parties = state.parties.lock().unwrap();
    let invites = parties.invites_for(&user, now_ms());
    Ok(Json(PartyOut { party: parties.party_of(&user), invites }))
}

/// Only people you follow can be invited, and never someone who blocked you or whom you blocked.
async fn party_invite(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<StatusCode> {
    let user = party_user(&state, &headers)?;
    {
        let conn = state.db.lock().unwrap();
        if !db::following(&conn, &user).map_err(internal)?.contains(&target) {
            return Err(ApiError(StatusCode::FORBIDDEN, "you can only invite people you follow"));
        }
        if db::is_blocked(&conn, &user, &target).map_err(internal)? || db::is_blocked(&conn, &target, &user).map_err(internal)? {
            return Err(ApiError(StatusCode::FORBIDDEN, "you cannot invite that person"));
        }
    }
    state.parties.lock().unwrap().invite(&user, &target, now_ms()).map_err(party_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn party_accept(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<u64>) -> ApiResult<Json<activity_core::party::PartyView>> {
    let user = party_user(&state, &headers)?;
    let accepted = state.parties.lock().unwrap().accept(&user, id, now_ms());
    if accepted == Err(activity_core::party::PartyError::NeedsUpdate) {
        // An old app shows its own words for a refused call, which would mislead: a whisper from the DJ says what to do.
        let leader = state.parties.lock().unwrap().leader_of_party(id);
        let first = {
            let mut told = state.told_update.lock().unwrap();
            // (A bound on what is remembered: at worst someone is told twice.)
            if told.len() > 10_000 {
                told.clear();
            }
            told.insert((id, user.clone()))
        };
        if let (Some(leader), true) = (leader, first) {
            let conn = state.db.lock().unwrap();
            let _ = db::add_message(&conn, &leader, "This party needs a newer SoundEra. Update to join.", None, Some(&user), None, now_ms(), activity_core::social::CHAT_KEEP_MS);
        }
    }
    let view = accepted.map_err(party_error)?;
    party_changed(&state);
    Ok(Json(view))
}

async fn party_decline(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<u64>) -> ApiResult<StatusCode> {
    let user = party_user(&state, &headers)?;
    state.parties.lock().unwrap().decline(&user, id);
    Ok(StatusCode::NO_CONTENT)
}

async fn party_leave(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let user = party_user(&state, &headers)?;
    state.parties.lock().unwrap().leave(&user);
    party_changed(&state);
    Ok(StatusCode::NO_CONTENT)
}

async fn party_set_leader(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<Json<activity_core::party::PartyView>> {
    let user = party_user(&state, &headers)?;
    let view = state.parties.lock().unwrap().set_leader(&user, &target).map_err(party_error)?;
    party_changed(&state);
    Ok(Json(view))
}

async fn party_kick(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(target): axum::extract::Path<String>) -> ApiResult<Json<activity_core::party::PartyView>> {
    let user = party_user(&state, &headers)?;
    let view = state.parties.lock().unwrap().kick(&user, &target).map_err(party_error)?;
    party_changed(&state);
    Ok(Json(view))
}

#[derive(Deserialize)]
struct MessageReactionRequest {
    emoji: String,
}

/// Put an emoji on a chat message you can see, or take yours off again (the same call twice).
async fn react_to_message(State(state): State<AppState>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<i64>, Json(req): Json<MessageReactionRequest>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    if !activity_core::social::valid_emoji(&req.emoji) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "that is not one emoji"));
    }
    let conn = state.db.lock().unwrap();
    // A message you cannot see (a whisper for others) looks the same as one that is gone.
    if !db::message_visible_to(&conn, id, &user).map_err(internal)? {
        return Err(ApiError(StatusCode::NOT_FOUND, "that message is gone"));
    }
    db::touch_user(&conn, &user, now_ms() / 1000).map_err(internal)?;
    match db::toggle_message_reaction(&conn, id, &user, &req.emoji).map_err(internal)? {
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(ApiError(StatusCode::CONFLICT, "that message has enough different emoji")),
    }
}

// ---- Mixes. People who switch sharing on send what they listen to; from the others' comes the day's candidates.
// The app makes the list and the playlist; the service keeps what the user's devices must agree on. ----

const MAX_LISTENING_BYTES: usize = 4 * 1024 * 1024;
const DAY_CANDIDATES: usize = 20;
const MAX_DAY_SONGS: usize = 60;
const TODAY: &str = "today";

#[derive(Deserialize)]
struct MixShare {
    on: bool,
}

#[derive(Deserialize)]
struct Listening {
    date: String,
    songs: Vec<mixes::Heard>,
}

#[derive(Deserialize)]
struct MixDate {
    date: String,
}

#[derive(Deserialize)]
struct DayList {
    date: String,
    songs: Vec<String>,
}

#[derive(Deserialize)]
struct MixPlaylist {
    mix: String,
    playlist: String,
    replaces: Option<String>,
}

#[derive(Deserialize)]
struct MixWritten {
    mix: String,
    date: String,
}

fn check_date(date: &str) -> ApiResult<()> {
    if mixes::day_ok(date, now_ms()) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::BAD_REQUEST, "that date is not today"))
    }
}

fn check_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> ApiResult<()> {
    if ids.into_iter().all(|id| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::BAD_REQUEST, "bad id"))
    }
}

fn check_mix(mix: &str) -> ApiResult<()> {
    if mix == TODAY {
        Ok(())
    } else {
        Err(ApiError(StatusCode::BAD_REQUEST, "no such mix"))
    }
}

fn check_sharing(conn: &rusqlite::Connection, user: &str) -> ApiResult<()> {
    if db::share_mixes(conn, user).map_err(internal)? {
        Ok(())
    } else {
        Err(ApiError(StatusCode::FORBIDDEN, "sharing for mixes is off"))
    }
}

async fn put_mix_share(State(state): State<AppState>, headers: HeaderMap, Json(s): Json<MixShare>) -> ApiResult<Json<serde_json::Value>> {
    let user = authed(&state, &headers)?;
    let conn = state.db.lock().unwrap();
    db::touch_user(&conn, &user, now_ms() / 1000).map_err(internal)?;
    db::set_share_mixes(&conn, &user, s.on).map_err(internal)?;
    let playlists = if s.on { Vec::new() } else { db::forget_mixes(&conn, &user).map_err(internal)? };
    Ok(Json(serde_json::json!({ "playlists": playlists })))
}

async fn put_listening(State(state): State<AppState>, headers: HeaderMap, Json(l): Json<Listening>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    check_date(&l.date)?;
    mixes::validate(&l.songs).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e))?;
    let songs = serde_json::to_string(&l.songs).map_err(internal)?;
    let conn = state.db.lock().unwrap();
    check_sharing(&conn, &user)?;
    db::put_listening(&conn, &user, &l.date, &songs).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_mixes(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<MixDate>) -> ApiResult<Json<serde_json::Value>> {
    let user = authed(&state, &headers)?;
    check_date(&q.date)?;
    let heard = |json: &str| serde_json::from_str::<Vec<mixes::Heard>>(json).unwrap_or_default();
    let conn = state.db.lock().unwrap();
    let share = db::share_mixes(&conn, &user).map_err(internal)?;
    let mine = db::listening(&conn, &user).map_err(internal)?;
    let recent = db::recent_songs(&conn, &user, &q.date).map_err(internal)?;
    let (mut candidates, songs) = db::day_list(&conn, &user, &q.date).map_err(internal)?;
    // Made once, when this person's listening of today is in, and the same for every device after that.
    if let (true, None, Some((listened, mine))) = (share, &candidates, &mine) {
        if listened == &q.date {
            let others: Vec<_> = db::others_listening(&conn, &user).map_err(internal)?.iter().map(|j| heard(j)).collect();
            let picked = mixes::others_picks(&heard(mine), &others, &recent, DAY_CANDIDATES, &mut StdRng::from_entropy());
            let json = serde_json::to_string(&picked).map_err(internal)?;
            db::keep_day(&conn, &user, &q.date, Some(&json), None).map_err(internal)?;
            candidates = Some(picked);
        }
    }
    let (playlist, written) = db::mix_playlist(&conn, &user, TODAY).map_err(internal)?.map_or((None, None), |(p, w)| (Some(p), w));
    Ok(Json(serde_json::json!({
        "share": share,
        "listened": mine.map(|m| m.0),
        "today": { "songs": songs, "candidates": candidates.unwrap_or_default(), "recent": recent, "playlist": playlist, "written": written },
    })))
}

async fn put_today(State(state): State<AppState>, headers: HeaderMap, Json(l): Json<DayList>) -> ApiResult<Json<serde_json::Value>> {
    let user = authed(&state, &headers)?;
    check_date(&l.date)?;
    if l.songs.len() > MAX_DAY_SONGS {
        return Err(ApiError(StatusCode::BAD_REQUEST, "too many songs"));
    }
    check_ids(l.songs.iter().map(String::as_str))?;
    let json = serde_json::to_string(&l.songs).map_err(internal)?;
    let conn = state.db.lock().unwrap();
    check_sharing(&conn, &user)?;
    db::keep_day(&conn, &user, &l.date, None, Some(&json)).map_err(internal)?;
    let songs = db::day_list(&conn, &user, &l.date).map_err(internal)?.1;
    Ok(Json(serde_json::json!({ "songs": songs.unwrap_or_default() })))
}

async fn put_mix_playlist(State(state): State<AppState>, headers: HeaderMap, Json(p): Json<MixPlaylist>) -> ApiResult<Json<serde_json::Value>> {
    let user = authed(&state, &headers)?;
    check_mix(&p.mix)?;
    check_ids([p.playlist.as_str()])?;
    let conn = state.db.lock().unwrap();
    check_sharing(&conn, &user)?;
    db::put_mix_playlist(&conn, &user, &p.mix, &p.playlist, p.replaces.as_deref()).map_err(internal)?;
    let stored = db::mix_playlist(&conn, &user, &p.mix).map_err(internal)?.map(|s| s.0);
    Ok(Json(serde_json::json!({ "playlist": stored })))
}

async fn put_mix_written(State(state): State<AppState>, headers: HeaderMap, Json(w): Json<MixWritten>) -> ApiResult<StatusCode> {
    let user = authed(&state, &headers)?;
    check_mix(&w.mix)?;
    check_date(&w.date)?;
    db::mix_written(&state.db.lock().unwrap(), &user, &w.mix, &w.date).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
