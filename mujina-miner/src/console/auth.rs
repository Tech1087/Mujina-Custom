//! Who may change things from the web page.
//!
//! The page is on the LAN and can edit node configs, restart node services,
//! flash boards and move the miner's work. So:
//!
//! - **First run**: until an admin password is set, nothing can be changed.
//!   The installer prints a one-time setup code (also in
//!   `<state>/setup-code`, readable by root and Mujina's user only); the
//!   page asks for it and a new password. `mujinactl reset-password` makes
//!   a new code.
//! - **Viewing** is open on the LAN by default
//!   (`MUJINA_UI_VIEW_NEEDS_LOGIN=1` closes it).
//! - **Every change** needs a login session: an HttpOnly, SameSite=Strict
//!   cookie (12 h idle), and a per-session token in the
//!   `X-Mujina-CSRF` header; a cross-site `Origin` is refused.
//! - **Node changes** (bitcoin.conf edits, node restarts, helper rollbacks)
//!   also need the password again within the last 5 minutes.
//! - **Scripts** use an API token (`Authorization: Bearer ...`), made in
//!   Settings: read-only or admin. Tokens can't make node changes.
//! - Wrong passwords: 5 tries, then a pause that doubles up to 15 minutes,
//!   per client address.
//! - Requests from outside private address ranges are refused unless
//!   `MUJINA_UI_ALLOW_PUBLIC=1`.
//!
//! The password is stored as an Argon2id hash in `<state>/console-auth.json`
//! (mode 0600); tokens as SHA-256 hashes. Sessions live in memory: a restart
//! logs everyone out.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::tracing::prelude::*;

const SESSION_IDLE: Duration = Duration::from_secs(12 * 3600);
const REAUTH_FOR: Duration = Duration::from_secs(5 * 60);
const COOKIE: &str = "mujina_session";
const MIN_PASSWORD: usize = 10;

/// The client's address, as the listener saw it.
#[derive(Clone, Copy, Debug)]
pub struct PeerAddr(pub SocketAddr);

impl
    axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>>
    for PeerAddr
{
    fn connect_info(s: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        PeerAddr(*s.remote_addr())
    }
}

impl
    axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, super::tls::TlsListener>>
    for PeerAddr
{
    fn connect_info(s: axum::serve::IncomingStream<'_, super::tls::TlsListener>) -> Self {
        PeerAddr(*s.remote_addr())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    tokens: Vec<StoredToken>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    id: String,
    name: String,
    /// SHA-256 of the token, hex.
    hash: String,
    /// "read" or "admin".
    scope: String,
    created: u64,
}

struct Session {
    csrf: String,
    last_seen: Instant,
    reauth_at: Option<Instant>,
}

#[derive(Default)]
struct Throttle {
    failures: u32,
    until: Option<Instant>,
}

/// The page's access control.
pub struct Auth {
    path: PathBuf,
    setup_code_path: PathBuf,
    stored: Mutex<Stored>,
    sessions: Mutex<HashMap<String, Session>>,
    throttle: Mutex<HashMap<IpAddr, Throttle>>,
    pub view_needs_login: bool,
    pub allow_public: bool,
    pub https: bool,
}

/// What a request may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    Nobody,
    Reader,
    Admin { session: bool, fresh: bool },
}

fn random_token(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    hex::encode(b)
}

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Constant-time string comparison.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// LAN, loopback and link-local addresses.
pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.octets()[0] == 100 && (64..128).contains(&v.octets()[1])
        }
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return is_private(IpAddr::V4(m));
            }
            v.is_loopback()
                || (v.segments()[0] & 0xfe00) == 0xfc00
                || (v.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

impl Auth {
    pub fn load(state_dir: &std::path::Path, https: bool) -> Self {
        let path = state_dir.join("console-auth.json");
        let stored: Stored = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let env = |k: &str| crate::config::process_env(k).is_some_and(|v| v == "1");
        let me = Self {
            path,
            setup_code_path: state_dir.join("setup-code"),
            stored: Mutex::new(stored),
            sessions: Mutex::default(),
            throttle: Mutex::default(),
            view_needs_login: env("MUJINA_UI_VIEW_NEEDS_LOGIN"),
            allow_public: env("MUJINA_UI_ALLOW_PUBLIC"),
            https,
        };
        if !me.has_password() {
            let code = me.setup_code();
            warn!(
                code_file = %me.setup_code_path.display(),
                "No admin password yet: open the web page and enter the setup code (sudo mujinactl setup-code shows it)"
            );
            if code.is_none() {
                error!("Could not write a setup code; the page can't be set up");
            }
        }
        me
    }

    pub fn has_password(&self) -> bool {
        self.stored
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .password
            .is_some()
    }

    /// The one-time setup code, made (0600) if there is none.
    fn setup_code(&self) -> Option<String> {
        if let Ok(t) = std::fs::read_to_string(&self.setup_code_path) {
            let t = t.trim().to_string();
            if t.len() >= 8 {
                return Some(t);
            }
        }
        // 12 characters, easy to read and type: no 0/O, 1/l/I.
        const A: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
        let raw = random_token(12);
        let code: String = raw
            .as_bytes()
            .chunks(2)
            .map(|c| {
                A[u8::from_str_radix(std::str::from_utf8(c).unwrap_or("00"), 16).unwrap_or(0)
                    as usize
                    % A.len()] as char
            })
            .collect();
        let code = format!("{}-{}-{}", &code[0..4], &code[4..8], &code[8..12]);
        write_private(&self.setup_code_path, &code).ok()?;
        Some(code)
    }

    fn save(&self, s: &Stored) -> Result<(), String> {
        let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
        write_private(&self.path, &text).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    fn hash(password: &str) -> Result<String, String> {
        let salt = SaltString::encode_b64(&random_token(16).into_bytes()[..16])
            .map_err(|e| e.to_string())?;
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| e.to_string())
    }

    fn verify(&self, password: &str) -> bool {
        let stored = self
            .stored
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .password
            .clone();
        let Some(h) = stored else { return false };
        PasswordHash::new(&h)
            .map(|p| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &p)
                    .is_ok()
            })
            .unwrap_or(false)
    }

    fn throttled(&self, ip: IpAddr) -> Option<u64> {
        let t = self.throttle.lock().unwrap_or_else(|e| e.into_inner());
        t.get(&ip)
            .and_then(|x| x.until)
            .and_then(|u| u.checked_duration_since(Instant::now()))
            .map(|d| d.as_secs() + 1)
    }

    fn record(&self, ip: IpAddr, ok: bool) {
        let mut t = self.throttle.lock().unwrap_or_else(|e| e.into_inner());
        if ok {
            t.remove(&ip);
            return;
        }
        let e = t.entry(ip).or_default();
        e.failures += 1;
        if e.failures >= 5 {
            let secs = (30u64 << (e.failures - 5).min(5)).min(900);
            e.until = Some(Instant::now() + Duration::from_secs(secs));
            warn!(client = %ip, failures = e.failures, pause_s = secs, "Web UI: wrong password");
        }
    }

    fn new_session(&self, fresh: bool) -> (String, String) {
        let token = random_token(32);
        let csrf = random_token(16);
        let mut s = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|_, v| v.last_seen.elapsed() < SESSION_IDLE);
        s.insert(
            sha256_hex(&token),
            Session {
                csrf: csrf.clone(),
                last_seen: Instant::now(),
                reauth_at: fresh.then(Instant::now),
            },
        );
        (token, csrf)
    }

    fn cookie_header(&self, token: &str, max_age: u64) -> HeaderValue {
        let secure = if self.https { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"
        ))
        .unwrap_or(HeaderValue::from_static(""))
    }

    fn session_token(headers: &HeaderMap) -> Option<String> {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|kv| kv.trim().split_once('='))
            .find(|(k, _)| *k == COOKIE)
            .map(|(_, v)| v.to_string())
    }

    /// Who this request is, and the session's CSRF token if any.
    fn who(&self, headers: &HeaderMap) -> (Who, Option<String>) {
        if let Some(bearer) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        {
            let h = sha256_hex(bearer.trim());
            let stored = self.stored.lock().unwrap_or_else(|e| e.into_inner());
            return match stored.tokens.iter().find(|t| same(&t.hash, &h)) {
                Some(t) if t.scope == "admin" => (
                    Who::Admin {
                        session: false,
                        fresh: false,
                    },
                    None,
                ),
                Some(_) => (Who::Reader, None),
                None => (Who::Nobody, None),
            };
        }
        let Some(token) = Self::session_token(headers) else {
            return (Who::Nobody, None);
        };
        let mut s = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match s.get_mut(&sha256_hex(&token)) {
            Some(sess) if sess.last_seen.elapsed() < SESSION_IDLE => {
                sess.last_seen = Instant::now();
                let fresh = sess.reauth_at.is_some_and(|t| t.elapsed() < REAUTH_FOR);
                (
                    Who::Admin {
                        session: true,
                        fresh,
                    },
                    Some(sess.csrf.clone()),
                )
            }
            _ => (Who::Nobody, None),
        }
    }
}

fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Requests that need the password again (node changes).
fn needs_fresh(path: &str) -> bool {
    matches!(
        path,
        "/console/nodes/fix/apply" | "/console/nodes/rollback" | "/console/auth/password"
    )
}

/// Always open: the page itself and logging in.
fn open(path: &str) -> bool {
    matches!(
        path,
        "/" | "/index.html" | "/app.js" | "/app.css" | "/icon.svg" | "/favicon.ico"
    ) || path.starts_with("/fonts/")
        || matches!(
            path,
            "/console/auth/status"
                | "/console/auth/login"
                | "/console/auth/setup"
                | "/console/auth/logout"
        )
}

fn deny(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"ok": false, "error": msg, "auth": true}))).into_response()
}

/// The middleware in front of every route of the page and its API.
pub async fn layer(State(auth): State<Arc<Auth>>, req: Request, next: Next) -> Response {
    let ip = req
        .extensions()
        .get::<ConnectInfo<PeerAddr>>()
        .map(|p| p.0.0.ip());
    if let Some(ip) = ip
        && !auth.allow_public
        && !is_private(ip)
    {
        return deny(
            StatusCode::FORBIDDEN,
            "the web page only answers this machine's local network",
        );
    }
    let path = req.uri().path().to_string();
    if open(&path) {
        return next.run(req).await;
    }
    let (who, csrf) = auth.who(req.headers());
    let write = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if !write {
        if auth.view_needs_login && who == Who::Nobody {
            return deny(StatusCode::UNAUTHORIZED, "log in to view");
        }
        return next.run(req).await;
    }
    if !auth.has_password() {
        return deny(
            StatusCode::UNAUTHORIZED,
            "set the admin password first (setup code)",
        );
    }
    let Who::Admin { session, fresh } = who else {
        return deny(StatusCode::UNAUTHORIZED, "log in to change settings");
    };
    if session {
        // A cross-site page can't make the browser send this header.
        let sent = req
            .headers()
            .get("x-mujina-csrf")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if csrf.as_deref().is_none_or(|c| !same(c, sent)) {
            return deny(
                StatusCode::FORBIDDEN,
                "missing or stale page token; reload the page",
            );
        }
        if let (Some(origin), Some(host)) = (
            req.headers()
                .get(header::ORIGIN)
                .and_then(|v| v.to_str().ok()),
            req.headers()
                .get(header::HOST)
                .and_then(|v| v.to_str().ok()),
        ) && origin.split("://").nth(1) != Some(host)
        {
            return deny(StatusCode::FORBIDDEN, "request from another site refused");
        }
    }
    if needs_fresh(&path) && !(session && fresh) {
        return deny(
            StatusCode::UNAUTHORIZED,
            "enter the password again to change a node",
        );
    }
    next.run(req).await
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

type A = State<Arc<Auth>>;

fn peer_ip(p: &Option<Extension<ConnectInfo<PeerAddr>>>) -> IpAddr {
    p.as_ref()
        .map(|c| c.0.0.0.ip())
        .unwrap_or(IpAddr::from([127, 0, 0, 1]))
}

/// `GET /console/auth/status`
pub async fn status(State(auth): A, headers: HeaderMap) -> Json<Value> {
    let (who, csrf) = auth.who(&headers);
    let (logged_in, fresh) = match who {
        Who::Admin {
            session: true,
            fresh,
        } => (true, fresh),
        _ => (false, false),
    };
    let tokens: Vec<Value> = auth
        .stored
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .tokens
        .iter()
        .filter(|_| logged_in)
        .map(|t| json!({"id": t.id, "name": t.name, "scope": t.scope, "created": t.created}))
        .collect();
    Json(json!({
        "setup_needed": !auth.has_password(),
        "logged_in": logged_in,
        "fresh": fresh,
        "csrf": csrf,
        "view_needs_login": auth.view_needs_login,
        "https": auth.https,
        "tokens": tokens,
    }))
}

#[derive(Deserialize)]
pub struct SetupReq {
    code: String,
    password: String,
}

fn password_problem(p: &str) -> Option<String> {
    (p.chars().count() < MIN_PASSWORD).then(|| format!("use at least {MIN_PASSWORD} characters"))
}

/// `POST /console/auth/setup`: the setup code and a new password.
pub async fn setup(
    State(auth): A,
    peer: Option<Extension<ConnectInfo<PeerAddr>>>,
    Json(r): Json<SetupReq>,
) -> Response {
    let ip = peer_ip(&peer);
    if let Some(s) = auth.throttled(ip) {
        return deny(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("too many tries; wait {s} s"),
        );
    }
    if auth.has_password() {
        return deny(StatusCode::CONFLICT, "already set up; log in");
    }
    let code = auth.setup_code().unwrap_or_default();
    let norm = |s: &str| s.trim().to_ascii_uppercase().replace([' ', '-'], "");
    if code.is_empty() || !same(&norm(&code), &norm(&r.code)) {
        auth.record(ip, false);
        return deny(StatusCode::UNAUTHORIZED, "wrong setup code");
    }
    if let Some(p) = password_problem(&r.password) {
        return deny(StatusCode::BAD_REQUEST, &p);
    }
    let hash = match Auth::hash(&r.password) {
        Ok(h) => h,
        Err(e) => return deny(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let snapshot = {
        let mut s = auth.stored.lock().unwrap_or_else(|e| e.into_inner());
        s.password = Some(hash);
        s.clone()
    };
    if let Err(e) = auth.save(&snapshot) {
        return deny(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }
    let _ = std::fs::remove_file(&auth.setup_code_path);
    auth.record(ip, true);
    info!(client = %ip, "Web UI: admin password set");
    let (token, csrf) = auth.new_session(true);
    let mut resp = Json(json!({"ok": true, "csrf": csrf})).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        auth.cookie_header(&token, SESSION_IDLE.as_secs()),
    );
    resp
}

#[derive(Deserialize)]
pub struct LoginReq {
    password: String,
}

/// `POST /console/auth/login` (also re-authenticates a session).
pub async fn login(
    State(auth): A,
    peer: Option<Extension<ConnectInfo<PeerAddr>>>,
    headers: HeaderMap,
    Json(r): Json<LoginReq>,
) -> Response {
    let ip = peer_ip(&peer);
    if let Some(s) = auth.throttled(ip) {
        return deny(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("too many tries; wait {s} s"),
        );
    }
    if !auth.has_password() {
        return deny(StatusCode::CONFLICT, "not set up yet: enter the setup code");
    }
    // Argon2 takes a while on purpose; keep it off the async threads.
    let ok = {
        let auth = auth.clone();
        let pw = r.password.clone();
        tokio::task::spawn_blocking(move || auth.verify(&pw))
            .await
            .unwrap_or(false)
    };
    auth.record(ip, ok);
    if !ok {
        return deny(StatusCode::UNAUTHORIZED, "wrong password");
    }
    // An existing session is refreshed in place (re-auth); otherwise a new one.
    if let Some(t) = Auth::session_token(&headers) {
        let mut s = auth.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = s.get_mut(&sha256_hex(&t)) {
            sess.reauth_at = Some(Instant::now());
            sess.last_seen = Instant::now();
            return Json(json!({"ok": true, "csrf": sess.csrf})).into_response();
        }
    }
    info!(client = %ip, "Web UI: logged in");
    let (token, csrf) = auth.new_session(true);
    let mut resp = Json(json!({"ok": true, "csrf": csrf})).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        auth.cookie_header(&token, SESSION_IDLE.as_secs()),
    );
    resp
}

/// `POST /console/auth/logout`
pub async fn logout(State(auth): A, headers: HeaderMap) -> Response {
    if let Some(t) = Auth::session_token(&headers) {
        auth.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sha256_hex(&t));
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, auth.cookie_header("", 0));
    resp
}

#[derive(Deserialize)]
pub struct PasswordReq {
    new_password: String,
}

/// `POST /console/auth/password`: change it (needs a fresh login).
pub async fn change_password(State(auth): A, Json(r): Json<PasswordReq>) -> Response {
    if let Some(p) = password_problem(&r.new_password) {
        return deny(StatusCode::BAD_REQUEST, &p);
    }
    let hash = match Auth::hash(&r.new_password) {
        Ok(h) => h,
        Err(e) => return deny(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let snapshot = {
        let mut s = auth.stored.lock().unwrap_or_else(|e| e.into_inner());
        s.password = Some(hash);
        s.clone()
    };
    if let Err(e) = auth.save(&snapshot) {
        return deny(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }
    info!("Web UI: admin password changed");
    Json(json!({"ok": true})).into_response()
}

#[derive(Deserialize)]
pub struct TokenReq {
    name: String,
    scope: String,
}

/// `POST /console/auth/tokens`: a new API token (shown once).
pub async fn new_token(State(auth): A, Json(r): Json<TokenReq>) -> Response {
    if !matches!(r.scope.as_str(), "read" | "admin") {
        return deny(StatusCode::BAD_REQUEST, "scope must be read or admin");
    }
    let name: String = r
        .name
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect();
    let token = format!("mjn_{}", random_token(24));
    let id = random_token(4);
    let snapshot = {
        let mut s = auth.stored.lock().unwrap_or_else(|e| e.into_inner());
        s.tokens.push(StoredToken {
            id: id.clone(),
            name: if name.trim().is_empty() {
                "token".into()
            } else {
                name
            },
            hash: sha256_hex(&token),
            scope: r.scope.clone(),
            created: unix_now(),
        });
        s.clone()
    };
    if let Err(e) = auth.save(&snapshot) {
        return deny(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }
    Json(json!({"ok": true, "id": id, "token": token, "scope": r.scope})).into_response()
}

#[derive(Deserialize)]
pub struct TokenDel {
    id: String,
}

/// `POST /console/auth/tokens/delete`
pub async fn delete_token(State(auth): A, Json(r): Json<TokenDel>) -> Response {
    let snapshot = {
        let mut s = auth.stored.lock().unwrap_or_else(|e| e.into_inner());
        s.tokens.retain(|t| t.id != r.id);
        s.clone()
    };
    match auth.save(&snapshot) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => deny(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        routing::{get, post},
    };
    use tower::ServiceExt;

    fn make_app(auth: Arc<Auth>) -> Router {
        Router::new()
            .route("/console/data", get(|| async { "data" }))
            .route("/console/env", post(|| async { "saved" }))
            .route("/console/nodes/fix/apply", post(|| async { "fixed" }))
            .route("/console/auth/status", get(status))
            .route("/console/auth/setup", post(setup))
            .route("/console/auth/login", post(login))
            .layer(axum::middleware::from_fn_with_state(auth.clone(), layer))
            .with_state(auth)
    }

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mujina-auth-{}-{}",
            std::process::id(),
            random_token(4)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn call(
        app: &Router,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        csrf: Option<&str>,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut b = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(c) = cookie {
            b = b.header("cookie", format!("{COOKIE}={c}"));
        }
        if let Some(c) = csrf {
            b = b.header("x-mujina-csrf", c);
        }
        let resp = app
            .clone()
            .oneshot(b.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn cookie_of(h: &HeaderMap) -> String {
        h.get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .split_once('=')
            .unwrap()
            .1
            .to_string()
    }

    #[tokio::test]
    async fn first_run_setup_login_csrf_and_reauth() {
        let d = dir();
        let auth = Arc::new(Auth::load(&d, false));
        let app = make_app(auth.clone());
        // Viewing is open; changing is not, before setup.
        assert_eq!(
            call(&app, "GET", "/console/data", None, None, json!({}))
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "POST", "/console/env", None, None, json!({}))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        // Wrong code, then the right one.
        let code = std::fs::read_to_string(d.join("setup-code")).unwrap();
        let mode = std::fs::metadata(d.join("setup-code")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        let (s, ..) = call(
            &app,
            "POST",
            "/console/auth/setup",
            None,
            None,
            json!({"code": "AAAA-BBBB-CCCC", "password": "long enough pw"}),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, ..) = call(
            &app,
            "POST",
            "/console/auth/setup",
            None,
            None,
            json!({"code": code.to_lowercase(), "password": "short"}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, h, v) = call(
            &app,
            "POST",
            "/console/auth/setup",
            None,
            None,
            json!({"code": code, "password": "long enough pw"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(!d.join("setup-code").exists(), "the code is used up");
        let cookie = cookie_of(&h);
        let csrf = v["csrf"].as_str().unwrap().to_string();
        assert!(
            h.get("set-cookie")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("HttpOnly; SameSite=Strict")
        );
        // A change needs the session and its CSRF token.
        assert_eq!(
            call(&app, "POST", "/console/env", Some(&cookie), None, json!({}))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(
                &app,
                "POST",
                "/console/env",
                Some(&cookie),
                Some(&csrf),
                json!({})
            )
            .await
            .0,
            StatusCode::OK
        );
        // Just logged in: node changes allowed for 5 minutes.
        assert_eq!(
            call(
                &app,
                "POST",
                "/console/nodes/fix/apply",
                Some(&cookie),
                Some(&csrf),
                json!({})
            )
            .await
            .0,
            StatusCode::OK
        );
        // The stored password is a hash.
        let stored = std::fs::read_to_string(d.join("console-auth.json")).unwrap();
        assert!(stored.contains("$argon2id$") && !stored.contains("long enough pw"));
        // A new process (restart): logged out; login works, wrong one doesn't.
        let auth2 = Arc::new(Auth::load(&d, false));
        let app2 = make_app(auth2);
        assert_eq!(
            call(
                &app2,
                "POST",
                "/console/env",
                Some(&cookie),
                Some(&csrf),
                json!({})
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                &app2,
                "POST",
                "/console/auth/login",
                None,
                None,
                json!({"password": "nope"})
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        let (s, ..) = call(
            &app2,
            "POST",
            "/console/auth/login",
            None,
            None,
            json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn wrong_passwords_are_throttled() {
        let d = dir();
        let auth = Arc::new(Auth::load(&d, false));
        let app = make_app(auth.clone());
        let code = std::fs::read_to_string(d.join("setup-code")).unwrap();
        call(
            &app,
            "POST",
            "/console/auth/setup",
            None,
            None,
            json!({"code": code, "password": "long enough pw"}),
        )
        .await;
        for _ in 0..5 {
            call(
                &app,
                "POST",
                "/console/auth/login",
                None,
                None,
                json!({"password": "wrong"}),
            )
            .await;
        }
        let (s, ..) = call(
            &app,
            "POST",
            "/console/auth/login",
            None,
            None,
            json!({"password": "long enough pw"}),
        )
        .await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn private_addresses() {
        for a in ["192.0.2.1", "8.8.8.8"] {
            assert!(!is_private(a.parse().unwrap()), "{a}");
        }
        for a in [
            "10.1.2.3",
            "172.16.0.9",
            "192.168.1.5",
            "127.0.0.1",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "::1",
            "::ffff:192.168.1.2",
            "100.64.0.1",
        ] {
            assert!(is_private(a.parse().unwrap()), "{a}");
        }
    }
}
