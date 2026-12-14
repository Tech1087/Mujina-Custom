//! The web UI's routes: the page itself, its data, and its actions.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Console, api_call, logs, now, under_systemd};
use crate::tracing::prelude::*;

const INDEX: &str = include_str!("assets/index.html");
const APP_JS: &str = include_str!("assets/app.js");
const APP_CSS: &str = include_str!("assets/app.css");
const ICON: &str = include_str!("assets/icon.svg");
/// The UI's two typefaces, served from here so the page makes no outside
/// calls for them (SIL Open Font License, see assets/fonts/).
const FONTS: &[(&str, &[u8])] = &[
    (
        "chakra-500.woff2",
        include_bytes!("assets/fonts/chakra-petch-latin-500-normal.woff2"),
    ),
    (
        "chakra-600.woff2",
        include_bytes!("assets/fonts/chakra-petch-latin-600-normal.woff2"),
    ),
    (
        "chakra-700.woff2",
        include_bytes!("assets/fonts/chakra-petch-latin-700-normal.woff2"),
    ),
    (
        "saira-400.woff2",
        include_bytes!("assets/fonts/saira-latin-400-normal.woff2"),
    ),
    (
        "saira-500.woff2",
        include_bytes!("assets/fonts/saira-latin-500-normal.woff2"),
    ),
    (
        "saira-600.woff2",
        include_bytes!("assets/fonts/saira-latin-600-normal.woff2"),
    ),
];

type S = State<Arc<Console>>;

pub fn router(console: Arc<Console>) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { asset(INDEX, "text/html; charset=utf-8") }),
        )
        .route(
            "/index.html",
            get(|| async { asset(INDEX, "text/html; charset=utf-8") }),
        )
        .route(
            "/app.js",
            get(|| async { asset(APP_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/app.css",
            get(|| async { asset(APP_CSS, "text/css; charset=utf-8") }),
        )
        .route("/icon.svg", get(|| async { asset(ICON, "image/svg+xml") }))
        .route("/fonts/{name}", get(font))
        .route(
            "/console/health",
            get(|| async { Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")})) }),
        )
        .route("/console/data", get(data))
        .route("/console/logs", get(read_logs))
        .route("/console/bundle", get(bundle))
        .route("/console/env", get(env_view).post(env_save))
        .route("/console/settings", post(page_settings))
        .route("/console/restart", post(restart))
        .route("/console/miner-settings", post(miner_settings))
        .route("/console/peer-guard", get(peer_guard))
        .route("/console/flash", get(flash_view))
        .route("/console/flash/start", post(flash_start))
        .route("/console/flash/cancel", post(flash_cancel))
        .route(
            "/console/flash/github",
            get(github_releases).post(github_download),
        )
        .route("/console/flash/images/{id}", delete(flash_remove))
        .route("/console/nodes/scan", get(nodes_scan))
        .route("/console/nodes/test", post(nodes_test))
        .route("/console/nodes/describe", post(nodes_describe))
        .route("/console/nodes/link", post(nodes_link))
        .route("/console/nodes/unlink", post(nodes_unlink))
        .route("/console/lanes/use", post(lanes_use))
        .route("/console/pool/remove-backup", post(pool_remove_backup))
        .route("/console/fallback", post(fallback_save))
        .route("/console/nodes/fix/plan", post(fix_plan))
        .route("/console/nodes/fix/apply", post(fix_apply))
        .route("/console/nodes/fix/job/{id}", get(fix_job))
        .route("/console/nodes/backups", get(fix_backups))
        .route("/console/nodes/rollback", post(fix_rollback))
        .route("/console/pool/test", post(pool_test))
        .route("/console/pool/save", post(pool_save))
        .route("/console/lanes", get(lanes_view).post(lanes_save))
        .with_state(console.clone())
        .merge(
            Router::new()
                .route("/console/auth/status", get(super::auth::status))
                .route("/console/auth/setup", post(super::auth::setup))
                .route("/console/auth/login", post(super::auth::login))
                .route("/console/auth/logout", post(super::auth::logout))
                .route("/console/auth/password", post(super::auth::change_password))
                .route("/console/auth/tokens", post(super::auth::new_token))
                .route(
                    "/console/auth/tokens/delete",
                    post(super::auth::delete_token),
                )
                .with_state(console.auth.clone()),
        )
}

/// Headers on every answer: no framing by other sites, no MIME sniffing,
/// no referrer leaks, and scripts only from this page.
pub async fn security_headers(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    if h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"))
    {
        h.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"),
        );
    }
    resp
}

// ---------------------------------------------------------------------------
// Mining source: nodes and pool
// ---------------------------------------------------------------------------

async fn nodes_scan(State(c): S) -> Json<Value> {
    Json(super::link::scan(&c.cfg.repo).await)
}

#[derive(Deserialize)]
struct DescribeReq {
    #[serde(default)]
    datadir: String,
    #[serde(default)]
    conf: String,
}

async fn nodes_describe(State(c): S, Json(r): Json<DescribeReq>) -> Response {
    let req = json!({"datadir": r.datadir.trim(), "conf": r.conf.trim()});
    let res = match super::link::helper(&c.cfg.repo, "describe", &req).await {
        Ok(v) => Ok(v),
        Err(_) => super::link::helper(&c.cfg.repo, "describe_unprivileged", &req).await,
    };
    match res {
        Ok(v) if v["ok"] == true => {
            (StatusCode::OK, Json(json!({"ok": true, "node": v["node"]}))).into_response()
        }
        Ok(v) => fail(
            StatusCode::BAD_REQUEST,
            v["error"]
                .as_str()
                .unwrap_or("could not read it")
                .to_string(),
        ),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

async fn nodes_test(Json(r): Json<super::link::NodeRequest>) -> Json<Value> {
    Json(super::link::test(&r).await)
}

async fn nodes_link(State(c): S, Json(r): Json<super::link::NodeRequest>) -> Response {
    let report = super::link::test(&r).await;
    if report["ok"] != true {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "fix the failing lines first", "test": report})),
        )
            .into_response();
    }
    let m = super::link::link_settings(&r, &super::link::lanes_now());
    if let Err(e) = c.env.write_link(&m) {
        return fail(StatusCode::BAD_REQUEST, e);
    }
    info!(lane = %r.lane, link = %r.link, "web UI: node linked");
    match crate::sources::reload().await {
        Ok(applied) => ok(json!({"test": report, "applied": applied})),
        Err(e) => fail(
            StatusCode::BAD_GATEWAY,
            format!("saved, but applying failed: {e}"),
        ),
    }
}

#[derive(Deserialize)]
struct LaneReq {
    lane: String,
}

/// Mine to a lane that is set up but only kept as a fallback.
async fn lanes_use(State(c): S, Json(r): Json<LaneReq>) -> Response {
    if !matches!(r.lane.as_str(), "pool" | "btc" | "bch") {
        return fail(StatusCode::BAD_REQUEST, "lane must be pool, btc or bch");
    }
    let mut lanes = super::link::lanes_now();
    if !lanes.contains(&r.lane) {
        lanes.push(r.lane.clone());
    }
    let mut m = BTreeMap::new();
    m.insert("MUJINA_LANES".to_string(), lanes.join(","));
    if let Err(e) = c.env.write_link(&m) {
        return fail(StatusCode::BAD_REQUEST, e);
    }
    info!(lane = %r.lane, "web UI: lane in use again");
    match crate::sources::reload().await {
        Ok(applied) => ok(json!({"applied": applied})),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

/// Forget the backup pool.
async fn pool_remove_backup(State(c): S) -> Response {
    let m: BTreeMap<String, String> = [
        "MUJINA_STRATUM2_URL",
        "MUJINA_STRATUM2_USER",
        "MUJINA_STRATUM2_PASS",
        "MUJINA_STRATUM2_COIN",
    ]
    .iter()
    .map(|k| (k.to_string(), String::new()))
    .collect();
    if let Err(e) = c.env.write_link(&m) {
        return fail(StatusCode::BAD_REQUEST, e);
    }
    info!("web UI: backup pool removed");
    match crate::sources::reload().await {
        Ok(applied) => ok(json!({"applied": applied})),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct FallbackReq {
    on: bool,
}

/// Falling back to the lanes set up but not in use, on or off.
async fn fallback_save(State(c): S, Json(r): Json<FallbackReq>) -> Response {
    let mut m = BTreeMap::new();
    m.insert(
        "MUJINA_FALLBACK".to_string(),
        if r.on { "" } else { "off" }.to_string(),
    );
    if let Err(e) = c.env.write_link(&m) {
        return fail(StatusCode::BAD_REQUEST, e);
    }
    info!(on = r.on, "web UI: fallback to the lanes not in use");
    match crate::sources::reload().await {
        Ok(applied) => ok(json!({"applied": applied})),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn nodes_unlink(State(c): S, Json(r): Json<LaneReq>) -> Response {
    if !matches!(r.lane.as_str(), "pool" | "btc" | "bch") {
        return fail(StatusCode::BAD_REQUEST, "lane must be pool, btc or bch");
    }
    let lanes: Vec<String> = super::link::lanes_now()
        .into_iter()
        .filter(|l| l != &r.lane)
        .collect();
    let mut m = BTreeMap::new();
    m.insert(
        "MUJINA_LANES".to_string(),
        if lanes.is_empty() {
            "none".into()
        } else {
            lanes.join(",")
        },
    );
    if let Err(e) = c.env.write_link(&m) {
        return fail(StatusCode::BAD_REQUEST, e);
    }
    info!(lane = %r.lane, "web UI: lane turned off (its settings are kept)");
    match crate::sources::reload().await {
        Ok(applied) => ok(json!({"applied": applied})),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct FixReq {
    node: String,
    fix: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    lane: String,
    #[serde(default)]
    rpc_password: String,
    /// The node's data folder (for a node typed in by hand).
    #[serde(default)]
    datadir: String,
}

const FIXES: &[&str] = &[
    "ipcbind",
    "cookie_group",
    "socket_group",
    "server",
    "rpcauth",
];

async fn fix_plan(State(c): S, Json(r): Json<FixReq>) -> Response {
    if !FIXES.contains(&r.fix.as_str()) {
        return fail(StatusCode::BAD_REQUEST, "unknown fix");
    }
    // rpcauth: Mujina picks the password; the same one goes into apply.
    let secret = (r.fix == "rpcauth").then(super::link::random_secret);
    let mut req = json!({"node": r.node, "fix": r.fix, "datadir": r.datadir});
    if let Some(s) = &secret {
        req["rpc_password"] = json!(s);
    }
    match super::link::helper(&c.cfg.repo, "plan", &req).await {
        Ok(mut v) => {
            if let Some(s) = secret {
                v["rpc_password"] = json!(s);
            }
            if v["ok"] == true {
                ok(v)
            } else {
                fail(
                    StatusCode::BAD_REQUEST,
                    v["error"]
                        .as_str()
                        .unwrap_or("the helper refused")
                        .to_string(),
                )
            }
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

async fn fix_apply(State(c): S, Json(r): Json<FixReq>) -> Response {
    if !FIXES.contains(&r.fix.as_str()) || r.token.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "confirm a plan first");
    }
    let mut req = json!({"node": r.node, "fix": r.fix, "token": r.token, "lane": r.lane, "datadir": r.datadir});
    if !r.rpc_password.is_empty() {
        req["rpc_password"] = json!(r.rpc_password);
    }
    let id = super::link::start_fix(c.cfg.repo.clone(), req, c.restart.clone());
    ok(json!({"job": id}))
}

async fn fix_job(Path(id): Path<String>) -> Response {
    match super::link::job(&id) {
        Some(v) => ok(v),
        None => fail(StatusCode::NOT_FOUND, "no such job"),
    }
}

async fn fix_backups(State(c): S) -> Response {
    match super::link::helper(&c.cfg.repo, "backups", &json!({})).await {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct RollbackReq {
    backup: String,
}

async fn fix_rollback(State(c): S, Json(r): Json<RollbackReq>) -> Response {
    warn!(backup = %r.backup, "Rolling back a node fix (asked for in the web UI)");
    match super::link::helper(&c.cfg.repo, "rollback", &json!({"backup": r.backup})).await {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

async fn pool_test(Json(r): Json<super::link::PoolRequest>) -> Json<Value> {
    Json(super::link::test_pool(&r).await)
}

async fn pool_save(State(c): S, Json(r): Json<super::link::PoolRequest>) -> Response {
    let report = super::link::test_pool(&r).await;
    if report["ok"] != true {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "fix the failing lines first", "test": report})),
        )
            .into_response();
    }
    let backup = r.slot == 2;
    let pre = if backup {
        "MUJINA_STRATUM2"
    } else {
        "MUJINA_STRATUM"
    };
    let mut lanes = super::link::lanes_now();
    if !backup && r.use_now && !lanes.iter().any(|l| l == "pool") {
        lanes.push("pool".into());
    }
    let mut m = BTreeMap::new();
    m.insert(format!("{pre}_URL"), r.url.trim().to_string());
    m.insert(format!("{pre}_USER"), r.user.trim().to_string());
    m.insert(
        format!("{pre}_PASS"),
        if r.password.trim().is_empty() {
            "x".into()
        } else {
            r.password.trim().to_string()
        },
    );
    m.insert(
        format!("{pre}_COIN"),
        if r.coin == "bch" {
            "bch".into()
        } else {
            "btc".into()
        },
    );
    // Pool 1 kept as a fallback: the lanes in use are written out, so the
    // pool is not taken for one of them.
    m.insert(
        "MUJINA_LANES".to_string(),
        if lanes.is_empty() {
            "none".into()
        } else {
            lanes.join(",")
        },
    );
    if let Err(e) = c.env.write_link(&m) {
        return fail(StatusCode::BAD_REQUEST, e);
    }
    info!(url = %r.url, slot = if backup { 2 } else { 1 }, use_now = r.use_now, "web UI: pool saved");
    match crate::sources::reload().await {
        Ok(applied) => ok(json!({"test": report, "applied": applied})),
        Err(e) => fail(
            StatusCode::BAD_GATEWAY,
            format!("saved, but applying failed: {e}"),
        ),
    }
}

async fn lanes_view() -> Json<Value> {
    Json(json!(crate::sources::status()))
}

#[derive(Deserialize)]
struct LanesReq {
    /// Lanes that run (pool, btc, bch).
    lanes: Vec<String>,
    /// Board -> lane.
    #[serde(default)]
    boards: BTreeMap<String, String>,
    #[serde(default)]
    default_lane: Option<String>,
}

async fn lanes_save(State(c): S, Json(r): Json<LanesReq>) -> Response {
    if r.lanes
        .iter()
        .chain(r.boards.values())
        .any(|l| !matches!(l.as_str(), "pool" | "btc" | "bch"))
        || r.boards
            .keys()
            .any(|b| b.is_empty() || b.contains([',', '=', '\n']))
    {
        return fail(StatusCode::BAD_REQUEST, "lanes are pool, btc or bch");
    }
    let mut m = BTreeMap::new();
    m.insert(
        "MUJINA_LANES".to_string(),
        if r.lanes.is_empty() {
            "none".into()
        } else {
            r.lanes.join(",")
        },
    );
    m.insert(
        "MUJINA_BOARD_CHAINS".to_string(),
        r.boards
            .iter()
            .map(|(b, l)| format!("{b}={l}"))
            .collect::<Vec<_>>()
            .join(","),
    );
    if let Some(d) = r.default_lane {
        m.insert("MUJINA_DEFAULT_LANE".to_string(), d);
    }
    if let Err(e) = c.env.write_link(&m) {
        return fail(StatusCode::BAD_REQUEST, e);
    }
    match crate::sources::reload().await {
        Ok(applied) => ok(json!({"applied": applied})),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn font(Path(name): Path<String>) -> Response {
    match FONTS.iter().find(|(n, _)| *n == name) {
        Some((_, body)) => (
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=604800"),
                ),
            ],
            *body,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn asset(body: &'static str, ctype: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(ctype)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
        .into_response()
}

fn ok(detail: Value) -> Response {
    Json(json!({"ok": true, "detail": detail})).into_response()
}

fn fail(code: StatusCode, detail: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "detail": detail.into()}))).into_response()
}

async fn data(State(c): S) -> Json<Value> {
    Json(c.data())
}

async fn peer_guard() -> Json<Value> {
    Json(super::peerguard::view().await)
}

#[derive(Deserialize)]
struct LogQuery {
    src: Option<String>,
    offset: Option<u64>,
}

async fn read_logs(State(c): S, Query(q): Query<LogQuery>) -> Json<Value> {
    let src = q.src.unwrap_or_else(|| "mujina".into());
    let off = q.offset.unwrap_or(0);
    let bch_dir = c.bch_dir.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let core_log = c
        .core_paths
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|p| p.debug_log.clone());
    let (path, (offset, lines)) = match src.as_str() {
        "core" => (
            core_log.as_ref().map(|p| p.display().to_string()),
            logs::tail_file(core_log.as_deref(), off),
        ),
        "bch" => {
            let p = bch_dir.map(|d| d.join("debug.log"));
            (
                p.as_ref().map(|p| p.display().to_string()),
                logs::tail_file(p.as_deref(), off),
            )
        }
        _ => match &c.journal {
            Some(j) => (Some(format!("journal: {}", j.unit)), j.read(off)),
            None => (
                Some("(not under systemd: Mujina logs to its terminal)".into()),
                (0, vec!["Mujina is not running as a systemd service, so its log is in the terminal it runs in.".into()]),
            ),
        },
    };
    Json(json!({"offset": offset, "lines": lines, "src": src, "path": path}))
}

#[derive(Deserialize)]
struct BundleQuery {
    hours: Option<u64>,
}

static BUNDLE_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn bundle(State(c): S, Query(q): Query<BundleQuery>) -> Response {
    if BUNDLE_BUSY.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return fail(
            StatusCode::TOO_MANY_REQUESTS,
            "a bundle is already being made; try again in a moment",
        );
    }
    let d = c.data();
    let core = c
        .core_paths
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let bch_dir = c.bch_dir.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ctx = logs::BundleContext {
        summary: logs::summary(&d),
        data: d,
        env_path: c.cfg.env_path.clone(),
        core_conf: core.as_ref().map(|p| p.conf_path.clone()),
        core_datadir: core.as_ref().map(|p| p.datadir.clone()),
        core_debug_log: core.as_ref().map(|p| p.debug_log.clone()),
        bch_dir,
        journal_unit: c.journal.as_ref().map(|j| j.unit.clone()),
        repo: c.cfg.repo.clone(),
    };
    let (name, text) = logs::build_bundle(q.hours.unwrap_or(24), ctx).await;
    BUNDLE_BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
                    .unwrap_or(HeaderValue::from_static("attachment")),
            ),
        ],
        text,
    )
        .into_response()
}

async fn env_view(State(c): S) -> Json<Value> {
    Json(c.env.view())
}

#[derive(Deserialize)]
struct EnvSave {
    #[serde(default)]
    values: BTreeMap<String, Value>,
    #[serde(default)]
    restart: bool,
}

async fn env_save(State(c): S, Json(req): Json<EnvSave>) -> Response {
    let values: BTreeMap<String, String> = req
        .values
        .into_iter()
        .map(|(k, v)| {
            let s = match v {
                Value::String(s) => s,
                Value::Null => String::new(),
                v => v.to_string(),
            };
            (k, s)
        })
        .collect();
    match c.env.write(&values) {
        Ok(saved) => {
            info!(keys = ?saved.keys().collect::<Vec<_>>(), "web UI: mujina.env changed");
            let mut detail = json!({"saved": saved});
            // Mining-source and routing settings apply now.
            if saved.keys().any(|k| {
                k.starts_with("MUJINA_STRATUM")
                    || k.starts_with("MUJINA_BTC")
                    || k.starts_with("MUJINA_BCH")
                    || matches!(
                        k.as_str(),
                        "MUJINA_LANES"
                            | "MUJINA_DEFAULT_LANE"
                            | "MUJINA_BOARD_CHAINS"
                            | "MUJINA_COINBASE_TAG"
                            | "MUJINA_WORKER_NAME"
                            | "MUJINA_CHAIN_FAILOVER_SECS"
                    )
            }) {
                match crate::sources::reload().await {
                    Ok(r) => detail["applied"] = json!(r),
                    Err(e) => detail["applied_error"] = json!(e.to_string()),
                }
            }
            if req.restart && !saved.is_empty() {
                match request_restart(&c) {
                    Ok(m) => detail["restart"] = json!(m),
                    Err(e) => return fail(StatusCode::BAD_GATEWAY, format!("saved, but: {e}")),
                }
            }
            ok(detail)
        }
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}

async fn page_settings(State(c): S, Json(req): Json<Value>) -> Response {
    let s = c.records.update(|p| {
        if !p["settings"].is_object() {
            p["settings"] = json!({});
        }
        if let Some(price) = req.get("price").and_then(Value::as_bool) {
            p["settings"]["price"] = json!(price);
        }
    });
    c.records.flush();
    if s["settings"]["price"] == false {
        c.set("price", Value::Null);
    }
    ok(c.records.settings())
}

fn request_restart(c: &Console) -> Result<String, String> {
    if !under_systemd() {
        return Err("Mujina is not running as a systemd service, so it would not come back; restart it by hand".into());
    }
    warn!("Restart requested from the web UI");
    c.restart.notify_one();
    Ok("Mujina is restarting (about 15 s); boards re-enumerate after".into())
}

async fn restart(State(c): S) -> Response {
    match request_restart(&c) {
        Ok(m) => ok(json!(m)),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

/// The miner name / pool form. A saved pool overrides `mujina.env` at every
/// start, which would freeze today's IPC socket and payout address, so saving
/// only the name drops a saved pool.
async fn miner_settings(State(c): S, Json(req): Json<Value>) -> Response {
    match api_call(&c.api, "PATCH", "/api/v0/settings", Some(req.clone())).await {
        Ok(v) => {
            if req.get("pool").is_none() {
                let path = c.cfg.state_dir.join("mujina-settings.json");
                if let Ok(text) = std::fs::read_to_string(&path)
                    && let Ok(mut s) = serde_json::from_str::<Value>(&text)
                    && s.as_object_mut().and_then(|o| o.remove("pool")).is_some()
                {
                    let _ = std::fs::write(&path, s.to_string());
                }
            }
            ok(v)
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

// ---------------------------------------------------------------------------
//  Flash
// ---------------------------------------------------------------------------

async fn flash_view(State(c): S) -> Json<Value> {
    // which raw boards Mujina is mining with, by USB serial
    let mining: BTreeMap<String, Value> = c.get("mujina")["boards"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| Some((b["serial"].as_str()?.to_string(), b["name"].clone())))
        .collect();
    let devices: Vec<Value> = super::flash::scan()
        .into_iter()
        .map(|d| {
            let mut v = serde_json::to_value(&d).unwrap_or(Value::Null);
            v["mining_as"] = d
                .serial
                .as_ref()
                .and_then(|s| mining.get(s).cloned())
                .unwrap_or(Value::Null);
            v
        })
        .collect();
    let lib = &c.flasher.library;
    Json(json!({
        "devices": devices,
        "images": lib.list(),
        "job": c.flasher.status(),
        "boards": super::flash::BOARDS.iter().map(|(id, l)| json!({"id": id, "label": l})).collect::<Vec<_>>(),
        "bundled_dir": lib.bundled, "upload_dir": lib.uploads,
        "linux": cfg!(target_os = "linux"),
        "now": now(),
    }))
}

async fn flash_start(State(c): S, Json(req): Json<super::flash::StartRequest>) -> Response {
    match c.flasher.start(req) {
        Ok(j) => ok(serde_json::to_value(j).unwrap_or(Value::Null)),
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}

async fn flash_cancel(State(c): S) -> Response {
    match c.flasher.cancel() {
        Ok(()) => ok(json!("cancelling")),
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct GithubQuery {
    board: String,
    #[serde(default, deserialize_with = "loose_bool")]
    refresh: bool,
}

/// `true`/`false`, also `1`/`0`, for query strings.
fn loose_bool<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let s = String::deserialize(d)?;
    match s.as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "" | "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(serde::de::Error::custom("refresh must be true or false")),
    }
}

/// Official ESP-Miner releases with a factory image for a board.
async fn github_releases(State(c): S, Query(q): Query<GithubQuery>) -> Response {
    match super::github::releases(&c.flasher.library, &q.board, q.refresh).await {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct GithubDownload {
    board: String,
    tag: String,
}

/// Download a release's factory image into the library; its image id.
async fn github_download(State(c): S, Json(req): Json<GithubDownload>) -> Response {
    match super::github::download(&c.flasher.library, &req.board, &req.tag).await {
        Ok(id) => ok(json!(id)),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

async fn flash_remove(State(c): S, Path(id): Path<String>) -> Response {
    match c.flasher.library.remove(&id) {
        Ok(()) => ok(json!("removed")),
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}
