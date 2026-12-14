//! API v0 endpoints.
//!
//! Version 0 signals an unstable API -- breaking changes are expected
//! until the miner reaches 1.0.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use utoipa_axum::{router::OpenApiRouter, routes};

use super::commands::{BoardCommand, FanControlUpdate, SchedulerCommand};
use super::server::SharedState;
use crate::api_client::types::{
    BoardTelemetry, FanControlRequest, LoggingSettings, MinerPatchRequest, MinerTelemetry,
    PoolSettingsView, SettingsPatch, SettingsResponse, SourceTelemetry, TuningRequest,
};
use crate::board::fan_control::FanCurve;
use crate::config::{MinerSettings, PoolSettings, validate_pool_url};
use crate::tracing::prelude::*;
use crate::tuner::driver::{TunerPatch, TunerRequest, TunerStatus};

/// Build the v0 API routes with OpenAPI metadata.
pub fn routes() -> OpenApiRouter<SharedState> {
    OpenApiRouter::new()
        .routes(routes!(health))
        .routes(routes!(get_miner, patch_miner))
        .routes(routes!(get_settings, patch_settings))
        .routes(routes!(get_boards))
        .routes(routes!(get_board))
        .routes(routes!(patch_board_fan))
        .routes(routes!(patch_board_tuning))
        .routes(routes!(get_board_tuner, patch_board_tuner))
        .routes(routes!(reset_board_tuner))
        .routes(routes!(get_node))
        .routes(routes!(get_nodes))
        .routes(routes!(get_bch))
        .routes(routes!(get_pool))
        .routes(routes!(get_lanes))
        .routes(routes!(get_logging, patch_logging))
        .routes(routes!(get_sources))
        .routes(routes!(get_source))
}

/// Health check endpoint.
#[utoipa::path(
    get,
    path = "/health",
    tag = "health",
    responses(
        (status = OK, description = "Server is running", body = String),
    ),
)]
async fn health() -> &'static str {
    "OK"
}

/// Return the current miner state snapshot.
#[utoipa::path(
    get,
    path = "/miner",
    tag = "miner",
    responses(
        (status = OK, description = "Current miner telemetry", body = MinerTelemetry),
    ),
)]
async fn get_miner(State(state): State<SharedState>) -> Json<MinerTelemetry> {
    Json(state.miner_telemetry())
}

/// Apply partial updates to the miner configuration.
#[utoipa::path(
    patch,
    path = "/miner",
    tag = "miner",
    request_body = MinerPatchRequest,
    responses(
        (status = OK, description = "Updated miner telemetry", body = MinerTelemetry),
        (status = INTERNAL_SERVER_ERROR, description = "Command channel error"),
    ),
)]
async fn patch_miner(
    State(state): State<SharedState>,
    Json(req): Json<MinerPatchRequest>,
) -> Result<Json<MinerTelemetry>, StatusCode> {
    if let Some(paused) = req.paused {
        let (tx, rx) = oneshot::channel();
        let cmd = if paused {
            SchedulerCommand::PauseMining { reply: tx }
        } else {
            SchedulerCommand::ResumeMining { reply: tx }
        };
        state
            .scheduler_cmd_tx
            .send(cmd)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        // Result layers: timeout / channel-closed / command-error.
        let Ok(Ok(Ok(()))) = tokio::time::timeout(Duration::from_secs(5), rx).await else {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        };
    }
    if let Some(rules) = req.board_chains {
        let (tx, rx) = oneshot::channel();
        state
            .scheduler_cmd_tx
            .send(SchedulerCommand::SetBoardChains { rules, reply: tx })
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => {
                warn!(error = %e, "Board chains not applied");
                return Err(StatusCode::BAD_REQUEST);
            }
            _ => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    Ok(Json(state.miner_telemetry()))
}

/// Render settings for the wire, redacting the password and reporting
/// whether the saved values differ from the ones this process is running.
fn settings_response(saved: &MinerSettings, running: &MinerSettings) -> SettingsResponse {
    SettingsResponse {
        name: saved.name.clone(),
        pool: saved.pool.as_ref().map(|p| PoolSettingsView {
            url: p.url.clone(),
            user: p.user.clone(),
            password_set: !p.password.is_empty(),
        }),
        worker_username: saved.worker_username(),
        restart_required: !settings_match(saved, running),
    }
}

/// Whether two settings describe the same pool session. Compares only what
/// the daemon acts on at startup: a differing password matters because it
/// is sent at authorize time.
fn settings_match(a: &MinerSettings, b: &MinerSettings) -> bool {
    if a.worker_username() != b.worker_username() || a.name != b.name {
        return false;
    }
    match (&a.pool, &b.pool) {
        (None, None) => true,
        (Some(x), Some(y)) => x.url == y.url && x.password == y.password,
        _ => false,
    }
}

/// Return the miner's name and pool settings.
#[utoipa::path(
    get,
    path = "/settings",
    tag = "miner",
    responses(
        (status = OK, description = "Current miner settings", body = SettingsResponse),
    ),
)]
async fn get_settings(State(state): State<SharedState>) -> Json<SettingsResponse> {
    let saved = state.settings.lock().unwrap_or_else(|e| e.into_inner());
    Json(settings_response(&saved, &state.running_settings))
}

/// Update the miner's name and/or pool settings.
///
/// The new values are persisted and applied at once: a changed pool is
/// connected next to the old one, and the boards move over when it sends
/// its first job. `restart_required` is false once applied.
#[utoipa::path(
    patch,
    path = "/settings",
    tag = "miner",
    request_body = SettingsPatch,
    responses(
        (status = OK, description = "Updated miner settings", body = SettingsResponse),
        (status = BAD_REQUEST, description = "Empty pool user, or an unusable pool URL"),
        (status = INTERNAL_SERVER_ERROR, description = "Settings could not be saved"),
    ),
)]
async fn patch_settings(
    State(state): State<SharedState>,
    Json(req): Json<SettingsPatch>,
) -> Result<Json<SettingsResponse>, (StatusCode, &'static str)> {
    let mut response = save_settings(&state, req)?;

    // Applied now: the pool is swapped live (boards keep the old pool's
    // work until the new one sends some).
    match crate::sources::reload().await {
        Ok(_) => response.restart_required = false,
        Err(e) => warn!(error = %e, "Miner settings saved; applying them failed"),
    }
    Ok(Json(response))
}

fn save_settings(
    state: &SharedState,
    req: SettingsPatch,
) -> Result<SettingsResponse, (StatusCode, &'static str)> {
    let mut saved = state.settings.lock().unwrap_or_else(|e| e.into_inner());

    // Built as a candidate and only committed to shared state once the
    // write succeeds. Mutating in place first would leave a failed save
    // reporting the new values back on the next GET, as though they had
    // been stored.
    let mut candidate = saved.clone();

    if let Some(name) = req.name {
        // An empty field is how a client clears the name; storing it as
        // Some("") would append a bare dot to the worker string.
        let name = name.trim();
        candidate.name = (!name.is_empty()).then(|| name.to_string());
    }

    if let Some(pool) = req.pool {
        let url = pool.url.trim();
        let user = pool.user.trim();
        if user.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "pool user must not be empty"));
        }
        // Checked here rather than at connect time: this is only read at
        // startup, so an unusable URL would otherwise surface after a
        // restart, with the miner down and unable to explain itself.
        validate_pool_url(url).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        // An absent password keeps the stored one, so a client that was
        // never shown the password can still edit the URL.
        let password = pool
            .password
            .or_else(|| candidate.pool.as_ref().map(|p| p.password.clone()))
            .unwrap_or_else(|| "x".to_string());
        candidate.pool = Some(PoolSettings {
            url: url.to_string(),
            user: user.to_string(),
            password,
        });
    }

    if let Err(e) = candidate.save() {
        error!(error = %e, "Failed to save miner settings");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "settings could not be written to disk",
        ));
    }
    *saved = candidate;
    Ok(settings_response(&saved, &state.running_settings))
}

/// Return all connected boards.
#[utoipa::path(
    get,
    path = "/boards",
    tag = "boards",
    responses(
        (status = OK, description = "List of connected boards", body = Vec<BoardTelemetry>),
    ),
)]
async fn get_boards(State(state): State<SharedState>) -> Json<Vec<BoardTelemetry>> {
    // Via miner_telemetry so each board carries its per-thread hashrate,
    // which only the scheduler measures.
    Json(state.miner_telemetry().boards)
}

/// Return a single board by name, or 404 if not found.
#[utoipa::path(
    get,
    path = "/boards/{name}",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Board details", body = BoardTelemetry),
        (status = NOT_FOUND, description = "Board not found"),
    ),
)]
async fn get_board(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<BoardTelemetry>, StatusCode> {
    state
        .miner_telemetry()
        .boards
        .into_iter()
        .find(|b| b.name == name)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Update a board's fan control policy.
#[utoipa::path(
    patch,
    path = "/boards/{name}/fan",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = FanControlRequest,
    responses(
        (status = OK, description = "Updated board details", body = BoardTelemetry),
        (status = NOT_FOUND, description = "Board not found or accepts no commands"),
        (status = INTERNAL_SERVER_ERROR, description = "Command channel error"),
    ),
)]
async fn patch_board_fan(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<FanControlRequest>,
) -> Result<Json<BoardTelemetry>, StatusCode> {
    let sender = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .command_sender(&name)
        .ok_or(StatusCode::NOT_FOUND)?;

    let curve = match &req.curve {
        Some(points) => Some(FanCurve::new(points).map_err(|_| StatusCode::BAD_REQUEST)?),
        None => None,
    };
    let (tx, rx) = oneshot::channel();
    let cmd = BoardCommand::SetFanControl {
        update: FanControlUpdate {
            auto: req.auto,
            target_c: req.target_c,
            min_percent: req.min_percent,
            percent: req.percent,
            curve,
            pid: None,
        },
        reply: tx,
    };
    sender
        .send(cmd)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // Result layers: timeout / channel-closed / command-error.
    let Ok(Ok(Ok(()))) = tokio::time::timeout(Duration::from_secs(5), rx).await else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };

    state
        .miner_telemetry()
        .boards
        .into_iter()
        .find(|b| b.name == name)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Send one board command and await its reply, mapping failures to 500.
async fn dispatch_board_command(
    sender: &mpsc::Sender<BoardCommand>,
    make: impl FnOnce(oneshot::Sender<anyhow::Result<()>>) -> BoardCommand,
) -> Result<(), StatusCode> {
    let (tx, rx) = oneshot::channel();
    // Bound the enqueue too: if the board's command buffer is full and its
    // monitor is wedged, we must not await the send forever.
    let Ok(Ok(())) = tokio::time::timeout(Duration::from_secs(5), sender.send(make(tx))).await
    else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    // A live frequency ramp can take a couple of seconds; allow headroom.
    let Ok(Ok(Ok(()))) = tokio::time::timeout(Duration::from_secs(15), rx).await else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    Ok(())
}

/// Set a board's ASIC frequency and/or core voltage (manual tuning).
#[utoipa::path(
    patch,
    path = "/boards/{name}/tuning",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = TuningRequest,
    responses(
        (status = OK, description = "Updated board details", body = BoardTelemetry),
        (status = NOT_FOUND, description = "Board not found or accepts no commands"),
        (status = CONFLICT, description = "The auto-tuner is enabled for this board; disable it first"),
        (status = INTERNAL_SERVER_ERROR, description = "Command channel error"),
    ),
)]
async fn patch_board_tuning(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<TuningRequest>,
) -> Result<Json<BoardTelemetry>, StatusCode> {
    // While the auto-tuner is enabled for this board it is the only
    // writer of its clocks and voltage. With it disabled, manual tuning is
    // allowed; the tuner re-reads clocks and setpoint when re-enabled.
    let model = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards(&[])
        .into_iter()
        .find(|b| b.name == name)
        .map(|b| b.model);
    if model.is_some_and(|m| state.tuner.owns(&m)) && state.tuner.enabled_for(&name) {
        return Err(StatusCode::CONFLICT);
    }
    let (sender, current_freq) = {
        let mut registry = state
            .board_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sender = registry
            .command_sender(&name)
            .ok_or(StatusCode::NOT_FOUND)?;
        let current_freq = registry
            // No thread data needed: only the tuning fields are read.
            .boards(&[])
            .into_iter()
            .find(|b| b.name == name)
            .and_then(|b| b.frequency_mhz);
        (sender, current_freq)
    };

    // Order the two changes by frequency direction so the chip is never
    // under-volted at a high clock during the multi-second transition:
    // when raising the clock, raise voltage first; when lowering, drop the
    // clock first, then the voltage. Default to voltage-first when the
    // current clock is unknown (the safer assumption).
    let raising = match (current_freq, req.frequency_mhz) {
        (Some(cur), Some(target)) => target > cur,
        _ => true,
    };

    for step_is_voltage in [raising, !raising] {
        if step_is_voltage {
            if let Some(mv) = req.core_voltage_mv {
                dispatch_board_command(&sender, |reply| BoardCommand::SetCoreVoltage {
                    millivolts: mv,
                    reply,
                })
                .await?;
            }
        } else if let Some(mhz) = req.frequency_mhz {
            match req.chip {
                Some(chip) => {
                    dispatch_board_command(&sender, |reply| BoardCommand::SetChipFrequency {
                        chip,
                        mhz,
                        reply,
                    })
                    .await?
                }
                None => {
                    dispatch_board_command(&sender, |reply| BoardCommand::SetFrequency {
                        mhz,
                        reply,
                    })
                    .await?
                }
            }
        }
    }

    state
        .miner_telemetry()
        .boards
        .into_iter()
        .find(|b| b.name == name)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Get a board's auto-tuner status: state, per-chip stability, what is
/// holding it back, the last proven point, recent decisions, settings.
#[utoipa::path(
    get,
    path = "/boards/{name}/tuner",
    tag = "boards",
    params(("name" = String, Path, description = "Board name")),
    responses(
        (status = OK, description = "Auto-tuner status", body = TunerStatus),
        (status = NOT_FOUND, description = "No tuned board by that name"),
    ),
)]
async fn get_board_tuner(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<TunerStatus>, StatusCode> {
    state
        .tuner
        .status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&name)
        .cloned()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Change a board's auto-tuner settings, fan settings or manual point, or
/// enable/disable the tuner.
///
/// Any subset of: `enabled`, `mode` (hashrate|efficiency), `freq_min`,
/// `freq_max`, `volt_min`, `volt_max`, `fan_cap`, `temp_limit`,
/// `power_cap`, `fan` (mode pid|manual, target_c, p, i, d,
/// manual_percent) and `manual` (frequency_mhz, core_voltage_mv). The
/// result is validated as a whole; a refused patch changes nothing and
/// answers 400 with the reason. Everything is saved per board.
#[utoipa::path(
    patch,
    path = "/boards/{name}/tuner",
    tag = "boards",
    params(("name" = String, Path, description = "Board name")),
    request_body = TunerPatch,
    responses(
        (status = OK, description = "Updated auto-tuner status", body = TunerStatus),
        (status = BAD_REQUEST, description = "Settings refused; body is the reason"),
        (status = NOT_FOUND, description = "No tuned board by that name"),
        (status = INTERNAL_SERVER_ERROR, description = "Tuner task not responding"),
    ),
)]
async fn patch_board_tuner(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(patch): Json<TunerPatch>,
) -> Result<Json<TunerStatus>, (StatusCode, String)> {
    tuner_request(&state, |reply| TunerRequest::Patch {
        board: name,
        patch,
        reply,
    })
    .await
}

/// Forget the board's learned (last proven) point; the tuner starts the
/// next climb from where the board runs now.
#[utoipa::path(
    post,
    path = "/boards/{name}/tuner/reset",
    tag = "boards",
    params(("name" = String, Path, description = "Board name")),
    responses(
        (status = OK, description = "Auto-tuner status", body = TunerStatus),
        (status = NOT_FOUND, description = "No tuned board by that name"),
        (status = INTERNAL_SERVER_ERROR, description = "Tuner task not responding"),
    ),
)]
async fn reset_board_tuner(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<TunerStatus>, (StatusCode, String)> {
    tuner_request(&state, |reply| TunerRequest::Reset { board: name, reply }).await
}

type TunerReply = oneshot::Sender<Option<Result<TunerStatus, String>>>;

async fn tuner_request(
    state: &SharedState,
    make: impl FnOnce(TunerReply) -> TunerRequest,
) -> Result<Json<TunerStatus>, (StatusCode, String)> {
    let requests = state.tuner.requests.clone();
    let (reply, rx) = oneshot::channel();
    let internal = |m: &str| (StatusCode::INTERNAL_SERVER_ERROR, m.to_string());
    let Ok(Ok(())) = tokio::time::timeout(Duration::from_secs(5), requests.send(make(reply))).await
    else {
        return Err(internal("tuner not responding"));
    };
    // The tuner may be mid-write (a clock ramp) when the request lands.
    match tokio::time::timeout(Duration::from_secs(120), rx).await {
        Ok(Ok(Some(Ok(status)))) => Ok(Json(status)),
        Ok(Ok(Some(Err(reason)))) => Err((StatusCode::BAD_REQUEST, reason)),
        Ok(Ok(None)) => Err((StatusCode::NOT_FOUND, "no tuned board by that name".into())),
        _ => Err(internal("tuner did not answer")),
    }
}

/// Direct-to-node mining status: chain tip, template, shares, found blocks.
///
/// Only present when the miner gets its work straight from Bitcoin Core
/// over IPC (`ipc://` pool URL); 404 otherwise.
#[utoipa::path(
    get,
    path = "/node",
    tag = "sources",
    responses(
        (status = OK, description = "Bitcoin Core IPC mining status", body = crate::job_source::bitcoin_ipc::NodeStats),
        (status = NOT_FOUND, description = "Not mining over Bitcoin Core IPC"),
    ),
)]
async fn get_node() -> Result<Json<crate::job_source::bitcoin_ipc::NodeStats>, StatusCode> {
    crate::job_source::core_link::node_snapshot()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Direct-to-node mining: Bitcoin Core over IPC and Bitcoin Cash Node.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct NodesStatus {
    /// Bitcoin Core over IPC, if in use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub btc: Option<crate::job_source::bitcoin_ipc::NodeStats>,
    /// Bitcoin Cash Node, when `MUJINA_BCH_URL` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bch: Option<crate::job_source::gbt::GbtStats>,
    /// The pool connection, whenever the pool lane runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<crate::job_source::pool_stats::PoolStats>,
}

/// Direct-to-node mining status for every chain this miner mines.
///
/// `btc` is the same object as `GET /node`, `bch` as `GET /bch`.
#[utoipa::path(
    get,
    path = "/nodes",
    tag = "sources",
    responses((status = OK, description = "Per-chain node mining status", body = NodesStatus)),
)]
async fn get_nodes() -> Json<NodesStatus> {
    Json(NodesStatus {
        btc: crate::job_source::core_link::node_snapshot(),
        bch: crate::job_source::gbt::stats_snapshot(),
        pool: crate::job_source::pool_stats::snapshot(),
    })
}

/// The pool connection (Stratum V1 or V2): state, difficulty, shares.
#[utoipa::path(
    get,
    path = "/pool",
    tag = "sources",
    responses(
        (status = OK, description = "Pool connection status", body = crate::job_source::pool_stats::PoolStats),
        (status = NOT_FOUND, description = "Not mining to a pool"),
    ),
)]
async fn get_pool() -> Result<Json<crate::job_source::pool_stats::PoolStats>, StatusCode> {
    crate::job_source::pool_stats::snapshot()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// The mining lanes: which are in use, the fallback chain and what each
/// step is doing, and where the boards are when they are on a fallback.
#[utoipa::path(
    get,
    path = "/lanes",
    tag = "sources",
    responses(
        (status = OK, description = "Lanes and the fallback chain", body = crate::sources::LanesStatus),
    ),
)]
async fn get_lanes() -> Json<crate::sources::LanesStatus> {
    Json(crate::sources::status())
}

/// Bitcoin Cash mining status (Bitcoin Cash Node over RPC).
#[utoipa::path(
    get,
    path = "/bch",
    tag = "sources",
    responses(
        (status = OK, description = "Bitcoin Cash Node mining status", body = crate::job_source::gbt::GbtStats),
        (status = NOT_FOUND, description = "Not mining Bitcoin Cash"),
    ),
)]
async fn get_bch() -> Result<Json<crate::job_source::gbt::GbtStats>, StatusCode> {
    crate::job_source::gbt::stats_snapshot()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Current logging mode (normal or debug).
#[utoipa::path(
    get,
    path = "/logging",
    tag = "miner",
    responses((status = OK, description = "Logging mode", body = LoggingSettings)),
)]
async fn get_logging() -> Json<LoggingSettings> {
    Json(LoggingSettings {
        mode: crate::tracing::log_mode(),
    })
}

/// Switch between normal and debug logging. Takes effect immediately and
/// is remembered across restarts.
#[utoipa::path(
    patch,
    path = "/logging",
    tag = "miner",
    request_body = LoggingSettings,
    responses(
        (status = OK, description = "Logging mode now in effect", body = LoggingSettings),
        (status = INTERNAL_SERVER_ERROR, description = "Could not switch or save"),
    ),
)]
async fn patch_logging(
    Json(req): Json<LoggingSettings>,
) -> Result<Json<LoggingSettings>, (StatusCode, String)> {
    crate::tracing::set_log_mode(req.mode).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(LoggingSettings {
        mode: crate::tracing::log_mode(),
    }))
}

/// Return all registered job sources.
#[utoipa::path(
    get,
    path = "/sources",
    tag = "sources",
    responses(
        (status = OK, description = "List of job sources", body = Vec<SourceTelemetry>),
    ),
)]
async fn get_sources(State(state): State<SharedState>) -> Json<Vec<SourceTelemetry>> {
    Json(state.miner_telemetry_rx.borrow().sources.clone())
}

/// Return a single source by name, or 404 if not found.
#[utoipa::path(
    get,
    path = "/sources/{name}",
    tag = "sources",
    params(
        ("name" = String, Path, description = "Source name"),
    ),
    responses(
        (status = OK, description = "Source details", body = SourceTelemetry),
        (status = NOT_FOUND, description = "Source not found"),
    ),
)]
async fn get_source(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<SourceTelemetry>, StatusCode> {
    state
        .miner_telemetry_rx
        .borrow()
        .sources
        .iter()
        .find(|s| s.name == name)
        .cloned()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}
