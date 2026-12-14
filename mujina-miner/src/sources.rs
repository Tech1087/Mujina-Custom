//! Mining sources: which lanes run, built from the settings, and swapped
//! live when the settings change.
//!
//! A *lane* is where a board's work comes from:
//!
//! - `pool`: a Stratum V1 or V2 pool (`MUJINA_STRATUM_URL`, `_USER`,
//!   `_PASS`, `MUJINA_STRATUM_COIN`);
//! - `btc`: your Bitcoin Core node, over IPC, RPC or both
//!   (`MUJINA_BTC_LINK`, `MUJINA_BTC_IPC_SOCKET`, `MUJINA_BTC_RPC_URL`,
//!   `MUJINA_BTC_COOKIE` or `MUJINA_BTC_RPC_USER` / `_PASSWORD`,
//!   `MUJINA_BTC_ADDRESS`);
//! - `bch`: your Bitcoin Cash Node, over RPC (`MUJINA_BCH_URL`,
//!   `MUJINA_BCH_COOKIE` or `_RPC_USER` / `_RPC_PASSWORD`,
//!   `MUJINA_BCH_ADDRESS`).
//!
//! `MUJINA_LANES` lists the lanes in use (default: every lane that is set
//! up). Each board belongs to one of them (`MUJINA_BOARD_CHAINS`,
//! `board=pool|btc|bch`; boards no rule names go to `MUJINA_DEFAULT_LANE`,
//! or are balanced).
//!
//! # Fallback
//!
//! A board whose lane has had no work for `MUJINA_CHAIN_FAILOVER_SECS`
//! (120 s) mines something else until its lane has work again, best first:
//!
//! 1. the backup pool (`MUJINA_STRATUM2_*`), for pool boards;
//! 2. another lane in use;
//! 3. the lanes that are set up but not in use (`MUJINA_FALLBACK`, on by
//!    default): your nodes when you mine to a pool, the pool and then the
//!    backup pool when you mine to your nodes.
//!
//! The backup pool and the lanes not in use are started only when they are
//! needed (half the failover time into an outage, so they are connected by
//! the time boards move), and stopped 5 minutes after they last were.
//! Boards move back up the chain as soon as something higher has work.
//!
//! There is no default payout address: a node lane without a valid address
//! for its chain does not start, and says why.
//!
//! # Live changes
//!
//! [`SourceManager::apply`] compares the new settings with what runs. A
//! lane whose settings changed gets a new source registered next to the old
//! one; the scheduler keeps the boards on the old source until the new one
//! has sent work, then retires the old one. A lane turned off is removed,
//! and its boards move to what still runs. Nothing restarts.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use crate::api::commands::SchedulerCommand;
use crate::config::{MinerSettings, PoolSettings, Settings};
use crate::job_source::pool_stats::Pool;
use crate::job_source::{
    SourceCommand, SourceEvent,
    bitcoin_ipc::BitcoinIpcConfig,
    core_link::{CoreLinkConfig, CoreLinkSource, Link},
    dummy::DummySource,
    forced_rate::{ForcedRateConfig, ForcedRateSource},
    gbt::{GbtConfig, GbtSource},
    stratum_v1::StratumV1Source,
    stratum_v2::{StratumV2Source, Sv2PoolConfig},
};
use crate::scheduler::{BACKUP_POOL, RoutingConfig, SourceRegistration, SourceUse};
use crate::stratum_v1::{PoolConfig as StratumPoolConfig, TcpConnector};
use crate::tracing::prelude::*;

const USER_AGENT: &str = concat!("mujina-miner/", env!("CARGO_PKG_VERSION"));

/// The pool lane's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolLane {
    pub url: String,
    /// The worker string actually sent (user, plus `.name` when the miner
    /// has a name).
    pub worker: String,
    pub password: String,
    /// "btc" or "bch", for the dashboard.
    pub coin: String,
}

/// Every lane's settings, read at one moment.
#[derive(Debug, Clone)]
pub struct SourcesSpec {
    pub pool: Option<PoolLane>,
    /// The backup pool (pool 2), used when the pool has no work.
    pub pool2: Option<PoolLane>,
    pub btc: Option<CoreLinkConfig>,
    pub bch: Option<GbtConfig>,
    /// Lanes boards belong to (`MUJINA_LANES`, else every lane set up).
    pub primary: Vec<&'static str>,
    /// Lanes set up but not in use, started only when every lane in use
    /// has no work; best first (`MUJINA_FALLBACK=off`: none).
    pub standby: Vec<&'static str>,
    /// `MUJINA_FALLBACK`: fall back to the lanes not in use (default on).
    pub fallback_on: bool,
    /// Synthetic work (development; `MUJINA_DUMMY_SOURCE=1`).
    pub dummy: bool,
    pub routing: RoutingConfig,
    /// Lanes that are set up but cannot run, and why.
    pub problems: BTreeMap<String, String>,
}

fn worker_name(settings: &MinerSettings, get: &dyn Fn(&str) -> Option<String>) -> String {
    settings
        .name
        .clone()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .or_else(|| get("MUJINA_WORKER_NAME"))
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
        })
        .unwrap_or_else(|| "rig".into())
}

impl SourcesSpec {
    /// Read the lanes from the settings. Lanes that can't run are listed in
    /// `problems` (not an error: the others still run). Only a malformed
    /// routing setting is an error.
    pub fn read(settings: &Settings, miner: &MinerSettings) -> Result<Self> {
        let get = |k: &str| settings.get(k);
        let routing = RoutingConfig::from_lookup(&get).map_err(|e| anyhow!(e))?;
        let wanted: Option<Vec<String>> = get("MUJINA_LANES").map(|v| {
            v.split([',', ' '])
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        });
        let on = |lane: &str| wanted.as_ref().is_none_or(|w| w.iter().any(|x| x == lane));
        let fallback_on = !matches!(
            get("MUJINA_FALLBACK")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "off" | "0" | "no" | "false"
        );
        let mut problems = BTreeMap::new();
        let mut primary = Vec::new();
        let mut spare = Vec::new();

        // Pool: the web page's MUJINA_STRATUM_*, else upstream's
        // MUJINA_POOL_* or the API's saved pool, when they name a pool.
        let mut pool = None;
        let from_api = miner
            .pool
            .clone()
            .filter(|p| crate::config::is_pool_url(&p.url));
        let stratum = get("MUJINA_STRATUM_URL")
            .filter(|u| !u.trim().is_empty())
            .map(|url| PoolSettings {
                url,
                user: get("MUJINA_STRATUM_USER").unwrap_or_default(),
                password: get("MUJINA_STRATUM_PASS").unwrap_or_else(|| "x".into()),
            });
        let upstream = get("MUJINA_POOL_URL")
            .filter(|u| crate::config::is_pool_url(u))
            .map(|url| PoolSettings {
                url,
                user: get("MUJINA_POOL_USER").unwrap_or_default(),
                password: get("MUJINA_POOL_PASS").unwrap_or_else(|| "x".into()),
            });
        let coin = get("MUJINA_STRATUM_COIN").unwrap_or_else(|| "btc".into());
        if let Some(p) = stratum.or(from_api).or(upstream) {
            match pool_lane(p, &coin, miner) {
                Ok(l) => {
                    pool = Some(l);
                    if on("pool") {
                        primary.push("pool");
                    } else {
                        spare.push("pool");
                    }
                }
                Err(e) if on("pool") => {
                    problems.insert("pool".into(), e);
                }
                Err(_) => {}
            }
        }

        // The backup pool: only with a pool 1.
        let mut pool2 = None;
        if let Some(url) = get("MUJINA_STRATUM2_URL").filter(|u| !u.trim().is_empty()) {
            let p = PoolSettings {
                url,
                user: get("MUJINA_STRATUM2_USER").unwrap_or_default(),
                password: get("MUJINA_STRATUM2_PASS").unwrap_or_else(|| "x".into()),
            };
            let coin2 = get("MUJINA_STRATUM2_COIN").unwrap_or_else(|| coin.clone());
            match pool_lane(p, &coin2, miner) {
                Ok(_) if pool.is_none() => {
                    problems.insert(
                        BACKUP_POOL.into(),
                        "the backup pool needs a pool 1 set up first".into(),
                    );
                }
                Ok(l) => pool2 = Some(l),
                Err(e) => {
                    problems.insert(BACKUP_POOL.into(), format!("backup pool: {e}"));
                }
            }
        }

        // Bitcoin Core.
        let mut btc = None;
        match read_btc(&get, miner) {
            Ok(Some(c)) => {
                btc = Some(c);
                if on("btc") {
                    primary.push("btc");
                } else {
                    spare.push("btc");
                }
            }
            Ok(None) => {}
            Err(e) if on("btc") => {
                problems.insert("btc".into(), e.to_string());
            }
            Err(_) => {}
        }

        // Bitcoin Cash Node.
        let mut bch = None;
        match GbtConfig::bch_from(&get) {
            Ok(Some(c)) => {
                bch = Some(c);
                if on("bch") {
                    primary.push("bch");
                } else {
                    spare.push("bch");
                }
            }
            Ok(None) => {}
            Err(e) if on("bch") => {
                problems.insert("bch".into(), e.to_string());
            }
            Err(_) => {}
        }

        // Fallback order. Mining to a pool: your nodes, the one for the
        // pool's coin first. Mining to your nodes: the other node, then
        // the pool (the backup pool follows it).
        let mut standby: Vec<&'static str> = Vec::new();
        if fallback_on && !primary.is_empty() {
            let nodes: [&'static str; 2] = if coin.eq_ignore_ascii_case("bch") {
                ["bch", "btc"]
            } else {
                ["btc", "bch"]
            };
            for n in nodes {
                if spare.contains(&n) {
                    standby.push(n);
                }
            }
            if spare.contains(&"pool") {
                standby.push("pool");
            }
        }

        let dummy = get("MUJINA_DUMMY_SOURCE").is_some_and(|v| v == "1")
            && primary.is_empty()
            && pool.is_none()
            && btc.is_none()
            && bch.is_none();
        let mut routing = routing;
        routing.fallback = standby.iter().map(|l| l.to_string()).collect();
        Ok(Self {
            pool,
            pool2,
            btc,
            bch,
            primary,
            standby,
            fallback_on,
            dummy,
            routing,
            problems,
        })
    }

    /// Which lanes will run (the lanes in use).
    pub fn lanes(&self) -> Vec<&'static str> {
        self.primary.clone()
    }

    /// The fallback chain as it applies now, best first: the backup pool
    /// (when the pool is in use), then the lanes not in use (the backup
    /// pool after the pool).
    pub fn fallback_chain(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.pool2.is_some() && self.primary.contains(&"pool") {
            v.push(BACKUP_POOL);
        }
        for l in &self.standby {
            v.push(*l);
            if *l == "pool" && self.pool2.is_some() {
                v.push(BACKUP_POOL);
            }
        }
        v
    }
}

/// A pool's settings, checked, with the worker name added.
fn pool_lane(p: PoolSettings, coin: &str, miner: &MinerSettings) -> Result<PoolLane, String> {
    check_pool(&p)?;
    let worker = match miner.name.as_deref().map(str::trim) {
        Some(n) if !n.is_empty() => format!("{}.{n}", p.user),
        _ => p.user.clone(),
    };
    Ok(PoolLane {
        url: p.url,
        worker,
        password: p.password,
        coin: if coin.eq_ignore_ascii_case("bch") {
            "bch".into()
        } else {
            "btc".into()
        },
    })
}

fn check_pool(p: &PoolSettings) -> Result<(), String> {
    if p.user.trim().is_empty() {
        return Err("the pool needs your user or payout address (MUJINA_STRATUM_USER)".into());
    }
    crate::config::validate_pool_url(&p.url).map_err(str::to_string)?;
    if crate::stratum_v2::is_sv2_url(&p.url) {
        crate::stratum_v2::url::Sv2PoolUrl::parse(&p.url)
            .map_err(|e| format!("not a usable Stratum V2 URL ({e})"))?;
    }
    Ok(())
}

/// The Bitcoin lane: `MUJINA_BTC_*`, or (as earlier builds wrote it) an
/// `ipc://` pool URL with an `sri/solo/<address>/<worker>` user.
fn read_btc(
    get: &dyn Fn(&str) -> Option<String>,
    miner: &MinerSettings,
) -> Result<Option<CoreLinkConfig>> {
    let legacy_ipc =
        get("MUJINA_POOL_URL").filter(|u| crate::job_source::bitcoin_ipc::is_ipc_url(u));
    let socket = get("MUJINA_BTC_IPC_SOCKET").or_else(|| {
        legacy_ipc
            .as_deref()
            .and_then(|u| u.strip_prefix("ipc://"))
            .map(str::to_string)
    });
    let rpc_url = get("MUJINA_BTC_RPC_URL");
    if socket.is_none() && rpc_url.is_none() {
        return Ok(None);
    }
    let address = get("MUJINA_BTC_ADDRESS").or_else(|| {
        legacy_ipc.as_ref().and_then(|_| {
            get("MUJINA_POOL_USER").and_then(|u| {
                crate::stratum_v2::payout::expected_payout(&u)
                    .ok()
                    .flatten()
                    .map(|p| p.address)
            })
        })
    });
    let Some(address) = address else {
        return Err(anyhow!(
            "Bitcoin is set up but has no payout address (MUJINA_BTC_ADDRESS): Mujina does not mine without one"
        ));
    };
    let payout =
        crate::job_source::gbt::NodePayout::parse(crate::job_source::gbt::Coin::Btc, &address)
            .map_err(|e| anyhow!("MUJINA_BTC_ADDRESS: {e}"))?;
    let link = match get("MUJINA_BTC_LINK") {
        Some(v) => Link::parse(&v).map_err(|e| anyhow!("MUJINA_BTC_LINK: {e}"))?,
        None if socket.is_some() && rpc_url.is_some() => Link::Both,
        None if socket.is_some() => Link::Ipc,
        None => Link::Rpc,
    };
    let worker = worker_name(miner, get);
    let ipc = match socket.filter(|_| link != Link::Rpc) {
        Some(sock) => {
            let path = if sock.starts_with('/') {
                sock
            } else {
                return Err(anyhow!("MUJINA_BTC_IPC_SOCKET must be an absolute path"));
            };
            Some(BitcoinIpcConfig::from_lookup(
                get,
                format!("ipc://{path}"),
                format!("sri/solo/{}/{worker}", payout.address),
            )?)
        }
        None => None,
    };
    let rpc = if link == Link::Ipc {
        None
    } else {
        GbtConfig::btc_from(get)?
    };
    let cfg = CoreLinkConfig { link, ipc, rpc };
    cfg.validate()?;
    Ok(Some(cfg))
}

// ---------------------------------------------------------------------------
// What runs, for the web page
// ---------------------------------------------------------------------------

/// One step of the fallback chain and what it is doing.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct FallbackLane {
    /// "pool", "pool2" (the backup pool), "btc" or "bch".
    pub lane: String,
    /// "ready" (set up, not running), "connecting" (started, no work
    /// yet), "standing by" (has work, no boards), "in use", or "could not
    /// start: ...".
    pub state: String,
    /// Boards mining it now.
    pub boards: usize,
}

/// The lanes as last applied.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct LanesStatus {
    /// Lanes in use, running (or starting).
    pub running: Vec<String>,
    /// Lanes set up but not running, and why.
    pub problems: BTreeMap<String, String>,
    /// The Bitcoin Core link in use ("ipc", "rpc", "both").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub btc_link: Option<String>,
    /// Unix seconds of the last apply.
    pub applied_at: u64,
    /// Falling back to the lanes not in use is on (`MUJINA_FALLBACK`).
    pub fallback_on: bool,
    /// The fallback chain, best first.
    pub fallback: Vec<FallbackLane>,
    /// Boards are mining a fallback now, in one sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_note: Option<String>,
}

static STATUS: OnceLock<Mutex<LanesStatus>> = OnceLock::new();

pub fn status() -> LanesStatus {
    STATUS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_status(s: LanesStatus) {
    *STATUS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = s;
}

/// A lane in words.
pub fn lane_name(lane: &str) -> &'static str {
    match lane {
        "pool" => "the pool",
        BACKUP_POOL => "the backup pool",
        "btc" => "Bitcoin Core",
        "bch" => "Bitcoin Cash Node",
        _ => "a source",
    }
}

// ---------------------------------------------------------------------------
// The fallback chain
// ---------------------------------------------------------------------------

/// A fallback lane is stopped this long after it was last needed (and
/// only once no board mines it).
const STANDBY_LINGER: Duration = Duration::from_secs(300);
/// How often the fallback lanes are checked.
const SUPERVISE_EVERY: Duration = Duration::from_secs(5);

/// Which fallback lanes should run now, given what the sources are doing.
///
/// A lane is started half the failover time into an outage, so it has
/// connected by the time boards may move to it; the next lane down the
/// chain starts once this one has had half the failover time without
/// work (or could not start).
fn needed_fallbacks(
    spec: &SourcesSpec,
    usage: &[SourceUse],
    failed: &BTreeMap<&'static str, String>,
) -> Vec<&'static str> {
    let Some(after) = spec.routing.failover_after else {
        return Vec::new();
    };
    let half = (after / 2).as_secs();
    // None: not running; Some(None): has work; Some(Some(s)): none for s.
    let state = |lane: &str| -> Option<Option<u64>> {
        usage
            .iter()
            .find(|u| u.lane == lane && !u.pending)
            .map(|u| (!u.up).then(|| u.down_secs.unwrap_or(0)))
    };
    let down_half = |lane: &str| matches!(state(lane), Some(Some(d)) if d >= half);
    let tried = |lane: &'static str| match state(lane) {
        Some(Some(d)) => d >= half,
        Some(None) => false,
        None => failed.contains_key(lane),
    };
    let mut needed = Vec::new();
    let pool_backup = spec.pool2.is_some() && spec.primary.contains(&"pool");
    if pool_backup && down_half("pool") {
        needed.push(BACKUP_POOL);
    }
    let mut go = !spec.primary.is_empty() && spec.primary.iter().all(|l| down_half(l));
    if go && pool_backup {
        go = tried(BACKUP_POOL);
    }
    let mut rest = Vec::new();
    for l in &spec.standby {
        rest.push(*l);
        if *l == "pool" && spec.pool2.is_some() {
            rest.push(BACKUP_POOL);
        }
    }
    for lane in rest {
        if !go {
            break;
        }
        needed.push(lane);
        go = tried(lane);
    }
    needed
}

/// What the chain is doing, for the page.
fn describe(
    spec: &SourcesSpec,
    usage: &[SourceUse],
    running: &BTreeMap<&'static str, Running>,
    failed: &BTreeMap<&'static str, String>,
) -> (Vec<FallbackLane>, Option<String>) {
    let lanes = spec
        .fallback_chain()
        .into_iter()
        .map(|lane| {
            let u = usage.iter().find(|u| u.lane == lane && !u.pending);
            let (state, boards) = match (running.contains_key(lane), u) {
                (true, Some(u)) if u.boards > 0 => ("in use".to_string(), u.boards),
                (true, Some(u)) if u.up => ("standing by".to_string(), 0),
                (true, _) => ("connecting".to_string(), 0),
                (false, _) => match failed.get(lane) {
                    Some(e) => (format!("could not start: {e}"), 0),
                    None => ("ready".to_string(), 0),
                },
            };
            FallbackLane {
                lane: lane.to_string(),
                state,
                boards,
            }
        })
        .collect();
    // Boards away from their own lane: on a fallback lane, or lent from a
    // lane in use that has had no work.
    let after = spec
        .routing
        .failover_after
        .unwrap_or(Duration::MAX)
        .as_secs();
    let down: Vec<&SourceUse> = usage
        .iter()
        .filter(|u| !u.fallback && !u.pending && !u.up && u.own_boards > 0)
        .filter(|u| u.down_secs.is_some_and(|d| d >= after))
        .collect();
    let on: Vec<&SourceUse> = usage
        .iter()
        .filter(|u| u.boards > 0 && (u.fallback || !down.is_empty()))
        .filter(|u| !down.iter().any(|d| d.lane == u.lane))
        .collect();
    let note = (!down.is_empty() && !on.is_empty()).then(|| {
        let names = |v: &[&SourceUse]| {
            v.iter()
                .map(|u| lane_name(&u.lane))
                .collect::<Vec<_>>()
                .join(" and ")
        };
        let secs = down.iter().filter_map(|u| u.down_secs).max().unwrap_or(0);
        let how_long = if secs < 120 {
            format!("{secs} s")
        } else {
            format!("{} min", secs / 60)
        };
        // The boards away from home are the down lanes' own boards (a lane
        // they were lent to also carries its own).
        let boards: usize = down.iter().map(|u| u.own_boards).sum();
        format!(
            "{} {} had no work for {how_long}: {boards} board{} mine{} {} until {} has work again.",
            capitalize(&names(&down)),
            if down.len() == 1 { "has" } else { "have" },
            if boards == 1 { "" } else { "s" },
            if boards == 1 { "s" } else { "" },
            names(&on),
            if down.len() == 1 { "it" } else { "one of them" },
        )
    });
    (lanes, note)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// The manager
// ---------------------------------------------------------------------------

struct Running {
    fingerprint: String,
    stop: CancellationToken,
}

/// A fallback lane the supervisor started.
struct Standby {
    last_needed: Instant,
}

static MANAGER: OnceLock<std::sync::Arc<tokio::sync::Mutex<SourceManager>>> = OnceLock::new();

/// Make the daemon's manager reachable from the web page and the API, and
/// start the fallback supervisor.
pub fn install(manager: SourceManager) {
    let shutdown = manager.shutdown.clone();
    let m = std::sync::Arc::new(tokio::sync::Mutex::new(manager));
    if MANAGER.set(m.clone()).is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SUPERVISE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => m.lock().await.supervise().await,
                _ = shutdown.cancelled() => break,
            }
        }
    });
}

/// Re-read the settings and apply them now (after the page or the API
/// saved them). `Err` when no daemon runs (tests) or the settings are bad.
pub async fn reload() -> Result<ApplyReport> {
    let m = MANAGER
        .get()
        .ok_or_else(|| anyhow!("mining sources are not running"))?
        .clone();
    let mut m = m.lock().await;
    m.reload().await
}

/// Starts, replaces and stops the lanes' sources, and the fallback lanes
/// when they are needed.
pub struct SourceManager {
    shutdown: CancellationToken,
    reg_tx: mpsc::Sender<SourceRegistration>,
    cmd_tx: mpsc::Sender<SchedulerCommand>,
    running: BTreeMap<&'static str, Running>,
    /// Running fallback lanes (also in `running`).
    standby: BTreeMap<&'static str, Standby>,
    /// Fallback lanes that could not start, and why.
    failed: BTreeMap<&'static str, String>,
    spec: Option<SourcesSpec>,
    problems: BTreeMap<String, String>,
    applied_at: u64,
}

/// The result of [`SourceManager::apply`], for the page.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct ApplyReport {
    pub started: Vec<String>,
    /// Replaced: boards stay on the old source until the new one has work.
    pub switching: Vec<String>,
    pub stopped: Vec<String>,
    pub unchanged: Vec<String>,
    pub problems: BTreeMap<String, String>,
}

/// What identifies a lane's settings: a change means a new source.
fn fingerprint(lane: &str, spec: &SourcesSpec) -> Option<String> {
    match lane {
        "pool" => spec.pool.as_ref().map(|p| format!("{p:?}")),
        BACKUP_POOL => spec.pool2.as_ref().map(|p| format!("{p:?}")),
        "btc" => spec.btc.as_ref().map(|c| {
            format!(
                "{:?}{:?}{:?}",
                c.link,
                c.ipc.as_ref().map(|i| (
                    &i.url,
                    &i.user_identity,
                    &i.coinbase_tag,
                    i.core_version,
                    i.fee_threshold,
                    i.min_interval,
                    i.shares_per_minute
                )),
                c.rpc
            )
        }),
        "bch" => spec.bch.as_ref().map(|c| format!("{c:?}")),
        "dummy" => spec.dummy.then(String::new),
        _ => None,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

impl SourceManager {
    pub fn new(
        shutdown: CancellationToken,
        reg_tx: mpsc::Sender<SourceRegistration>,
        cmd_tx: mpsc::Sender<SchedulerCommand>,
    ) -> Self {
        Self {
            shutdown,
            reg_tx,
            cmd_tx,
            running: BTreeMap::new(),
            standby: BTreeMap::new(),
            failed: BTreeMap::new(),
            spec: None,
            problems: BTreeMap::new(),
            applied_at: 0,
        }
    }

    /// Read the settings now and apply them.
    pub async fn reload(&mut self) -> Result<ApplyReport> {
        let spec = SourcesSpec::read(&Settings::now(), &MinerSettings::load())?;
        self.apply(spec).await
    }

    /// Bring the running lanes in line with `spec`.
    pub async fn apply(&mut self, spec: SourcesSpec) -> Result<ApplyReport> {
        let mut report = ApplyReport {
            problems: spec.problems.clone(),
            ..Default::default()
        };
        for (lane, problem) in &spec.problems {
            warn!(lane = %lane, problem = %problem, "Mining lane not started");
        }

        // Routing first, so boards moved to a lane go there as soon as it
        // has work.
        let _ = self
            .cmd_tx
            .send(SchedulerCommand::SetRouting {
                routing: spec.routing.clone(),
            })
            .await;

        // Fallback lanes now running: one now in use stays (it is a lane
        // like the others now); one still in the chain and unchanged stays
        // for the supervisor; the rest stop.
        let chain = spec.fallback_chain();
        for lane in self.standby.keys().copied().collect::<Vec<_>>() {
            let same = self
                .running
                .get(lane)
                .is_some_and(|r| fingerprint(lane, &spec).as_ref() == Some(&r.fingerprint));
            if spec.primary.contains(&lane) && same {
                self.standby.remove(lane);
            } else if !(chain.contains(&lane) && same) {
                self.stop_lane(lane).await;
                self.standby.remove(lane);
                report.stopped.push(lane.to_string());
            }
        }
        self.failed.clear();

        let mut wanted: Vec<(&'static str, String)> = spec
            .primary
            .iter()
            .filter_map(|l| fingerprint(l, &spec).map(|f| (*l, f)))
            .collect();
        if let Some(f) = fingerprint("dummy", &spec) {
            wanted.push(("dummy", f));
        }

        for (lane, fp) in &wanted {
            match self.running.get(lane) {
                Some(r) if &r.fingerprint == fp => {
                    report.unchanged.push(lane.to_string());
                    continue;
                }
                Some(_) => report.switching.push(lane.to_string()),
                None => report.started.push(lane.to_string()),
            }
            let stop = self.shutdown.child_token();
            if let Err(e) = self.start(lane, &spec, stop.clone()).await {
                error!(lane, error = %e, "Could not start the mining source");
                report.problems.insert(lane.to_string(), e.to_string());
                report.started.retain(|l| l != lane);
                report.switching.retain(|l| l != lane);
                continue;
            }
            // The old source (if any) is stopped by the scheduler once this
            // one has work.
            self.running.insert(
                lane,
                Running {
                    fingerprint: fp.clone(),
                    stop,
                },
            );
        }
        let gone: Vec<&'static str> = self
            .running
            .keys()
            .copied()
            .filter(|l| !wanted.iter().any(|(w, _)| w == l) && !self.standby.contains_key(l))
            .collect();
        for lane in gone {
            self.stop_lane(lane).await;
            report.stopped.push(lane.to_string());
        }
        self.problems = report.problems.clone();
        self.applied_at = unix_now();
        self.spec = Some(spec);
        self.publish(&crate::scheduler::usage());
        if self.running.is_empty() {
            info!(
                "No mining source set up: the boards wait. Set one up in the web page (Settings → Mining source)."
            );
        }
        Ok(report)
    }

    /// Start the fallback lanes that are needed now, and stop the ones
    /// that have not been for a while. Runs every few seconds.
    pub async fn supervise(&mut self) {
        let Some(spec) = self.spec.clone() else {
            return;
        };
        let usage = crate::scheduler::usage();
        let now = Instant::now();
        let needed = needed_fallbacks(&spec, &usage, &self.failed);
        for lane in &needed {
            if let Some(sb) = self.standby.get_mut(lane) {
                sb.last_needed = now;
                continue;
            }
            if self.running.contains_key(lane) || self.failed.contains_key(lane) {
                continue;
            }
            let Some(fp) = fingerprint(lane, &spec) else {
                continue;
            };
            info!(
                lane = %lane,
                "Fallback: starting {} (what comes before it in the chain has no work)",
                lane_name(lane)
            );
            let stop = self.shutdown.child_token();
            match self.start(lane, &spec, stop.clone()).await {
                Ok(()) => {
                    self.running.insert(
                        lane,
                        Running {
                            fingerprint: fp,
                            stop,
                        },
                    );
                    self.standby.insert(lane, Standby { last_needed: now });
                }
                Err(e) => {
                    warn!(lane = %lane, error = %e, "Fallback lane could not start");
                    self.failed.insert(lane, e.to_string());
                }
            }
        }
        let idle: Vec<&'static str> = self
            .standby
            .iter()
            .filter(|(l, sb)| {
                !needed.contains(l)
                    && now.duration_since(sb.last_needed) >= STANDBY_LINGER
                    && !usage.iter().any(|u| u.lane == **l && u.boards > 0)
            })
            .map(|(l, _)| *l)
            .collect();
        for lane in idle {
            info!(
                lane = %lane,
                "Fallback: stopping {} (not needed for 5 min)",
                lane_name(lane)
            );
            self.stop_lane(lane).await;
            self.standby.remove(lane);
        }
        // A failed start is tried again once the outage that needed it ends.
        if needed.is_empty() {
            self.failed.clear();
        }
        self.publish(&usage);
    }

    fn publish(&self, usage: &[SourceUse]) {
        let Some(spec) = &self.spec else {
            return;
        };
        let (fallback, fallback_note) = describe(spec, usage, &self.running, &self.failed);
        set_status(LanesStatus {
            running: self
                .running
                .keys()
                .filter(|l| !self.standby.contains_key(*l) && **l != "dummy")
                .map(|l| l.to_string())
                .collect(),
            problems: self.problems.clone(),
            btc_link: spec.btc.as_ref().map(|c| c.link.as_str().to_string()),
            applied_at: self.applied_at,
            fallback_on: spec.fallback_on,
            fallback,
            fallback_note,
        });
    }

    /// Stop a lane's sources and forget its record.
    async fn stop_lane(&mut self, lane: &'static str) {
        let Some(r) = self.running.remove(lane) else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let label = if lane == "dummy" { "" } else { lane };
        if self
            .cmd_tx
            .send(SchedulerCommand::RemoveLane {
                lane: label.into(),
                reply: tx,
            })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
        r.stop.cancel();
        match lane {
            "pool" => Pool::MAIN.clear(),
            BACKUP_POOL => Pool::BACKUP.clear(),
            "btc" => crate::job_source::core_link::clear(),
            "bch" => crate::job_source::gbt::clear_stats(crate::job_source::gbt::Coin::Bch),
            _ => {}
        }
        info!(lane, "Mining lane stopped");
    }

    /// Start a pool source; its name and URL.
    fn start_pool(
        &self,
        p: &PoolLane,
        stats: Pool,
        cmd_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        stop: CancellationToken,
    ) -> Result<(String, Option<String>)> {
        stats.set_coin(&p.coin);
        info!(url = %p.url, worker = %p.worker, pool = stats.number(), "Pool: connecting");
        if crate::stratum_v2::is_sv2_url(&p.url) {
            let src = StratumV2Source::new(
                Sv2PoolConfig {
                    url: p.url.clone(),
                    user_identity: p.worker.clone(),
                    user_agent: USER_AGENT.into(),
                },
                cmd_rx,
                event_tx,
                stop.clone(),
            )?
            .with_stats(stats);
            let name = src.name();
            tokio::spawn(async move {
                if let Err(e) = src.run().await {
                    error!("Stratum V2 source error: {e}");
                }
            });
            return Ok((name, Some(p.url.clone())));
        }
        let cfg = StratumPoolConfig {
            url: p.url.clone(),
            username: p.worker.clone(),
            password: p.password.clone(),
            user_agent: USER_AGENT.into(),
        };
        if let Some(forced) = ForcedRateConfig::from_env() {
            let (ie_tx, ie_rx) = mpsc::channel::<SourceEvent>(100);
            let (ic_tx, ic_rx) = mpsc::channel::<SourceCommand>(10);
            let src = StratumV1Source::new(
                cfg,
                ic_rx,
                ie_tx,
                stop.clone(),
                Box::new(TcpConnector::new(p.url.clone())),
            )
            .with_stats(stats);
            let name = format!("{} (forced-rate)", src.name());
            tokio::spawn(async move {
                if let Err(e) = src.run().await {
                    error!("Stratum v1 source error: {e}");
                }
            });
            let wrap = ForcedRateSource::new(forced, ie_rx, event_tx, ic_tx, cmd_rx, stop);
            tokio::spawn(async move {
                if let Err(e) = wrap.run().await {
                    error!("Forced rate wrapper error: {e}");
                }
            });
            return Ok((name, Some(p.url.clone())));
        }
        let src = StratumV1Source::new(
            cfg,
            cmd_rx,
            event_tx,
            stop,
            Box::new(TcpConnector::new(p.url.clone())),
        )
        .with_stats(stats);
        let name = src.name();
        tokio::spawn(async move {
            if let Err(e) = src.run().await {
                error!("Stratum v1 source error: {e}");
            }
        });
        Ok((name, Some(p.url.clone())))
    }

    /// Start one lane's source and register it with the scheduler.
    async fn start(&self, lane: &str, spec: &SourcesSpec, stop: CancellationToken) -> Result<()> {
        let (event_tx, event_rx) = mpsc::channel::<SourceEvent>(100);
        let (cmd_tx, cmd_rx) = mpsc::channel::<SourceCommand>(100);
        let (name, url): (String, Option<String>) = match lane {
            "pool" => {
                let p = spec.pool.clone().ok_or_else(|| anyhow!("no pool set up"))?;
                self.start_pool(&p, Pool::MAIN, cmd_rx, event_tx, stop.clone())?
            }
            BACKUP_POOL => {
                let p = spec
                    .pool2
                    .clone()
                    .ok_or_else(|| anyhow!("no backup pool set up"))?;
                self.start_pool(&p, Pool::BACKUP, cmd_rx, event_tx, stop.clone())?
            }
            "btc" => {
                let cfg = spec
                    .btc
                    .clone()
                    .ok_or_else(|| anyhow!("no Bitcoin Core set up"))?;
                let src = CoreLinkSource::new(cfg, cmd_rx, event_tx, stop.clone())?;
                let name = src.name();
                tokio::spawn(async move {
                    if let Err(e) = src.run().await {
                        error!("Bitcoin Core source error: {e}");
                    }
                });
                (name, None)
            }
            "bch" => {
                let cfg = spec
                    .bch
                    .clone()
                    .ok_or_else(|| anyhow!("no Bitcoin Cash Node set up"))?;
                let url = format!("bch+{}", cfg.rpc_url);
                let src = GbtSource::new(cfg, cmd_rx, event_tx, stop.clone())?;
                let name = src.name();
                tokio::spawn(async move {
                    if let Err(e) = src.run().await {
                        error!("Bitcoin Cash source error: {e}");
                    }
                });
                (name, Some(url))
            }
            "dummy" => {
                info!("Synthetic work (MUJINA_DUMMY_SOURCE=1): nothing is mined for real");
                let src = DummySource::new(
                    cmd_rx,
                    event_tx,
                    stop.clone(),
                    tokio::time::Duration::from_secs(30),
                )?;
                tokio::spawn(async move {
                    if let Err(e) = src.run().await {
                        error!("Dummy source error: {e}");
                    }
                });
                ("dummy".into(), None)
            }
            other => return Err(anyhow!("unknown lane {other}")),
        };
        self.reg_tx
            .send(SourceRegistration {
                name,
                url,
                event_rx,
                command_tx: cmd_tx,
                chain: (lane != "dummy").then(|| lane.to_string()),
                stop: Some(stop),
            })
            .await
            .map_err(|_| anyhow!("scheduler is gone"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(pairs: &[(&str, &str)]) -> SourcesSpec {
        let map = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        SourcesSpec::read(&Settings::from_map(map), &MinerSettings::default()).unwrap()
    }

    #[test]
    fn nothing_set_up_runs_nothing() {
        let s = spec(&[]);
        assert!(s.lanes().is_empty());
        assert!(s.problems.is_empty());
        assert!(!s.dummy);
    }

    #[test]
    fn a_node_lane_without_a_payout_address_does_not_start() {
        let s = spec(&[
            ("MUJINA_BTC_IPC_SOCKET", "/var/lib/bitcoind/node.sock"),
            ("MUJINA_BCH_URL", "bch+http://127.0.0.1:18443"),
            ("MUJINA_BCH_COOKIE", "/var/lib/bchn/.cookie"),
        ]);
        assert!(s.btc.is_none() && s.bch.is_none());
        assert!(s.problems["btc"].contains("no payout address"));
        assert!(s.problems["bch"].contains("no payout address"));
    }

    #[test]
    fn a_payout_address_for_the_other_chain_is_refused() {
        let s = spec(&[
            ("MUJINA_BTC_IPC_SOCKET", "/var/lib/bitcoind/node.sock"),
            (
                "MUJINA_BTC_ADDRESS",
                "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
            ),
        ]);
        assert!(s.btc.is_none());
        assert!(s.problems["btc"].contains("Bitcoin Cash address"));
    }

    #[test]
    fn btc_link_defaults_from_what_is_set() {
        let s = spec(&[
            ("MUJINA_BTC_IPC_SOCKET", "/var/lib/bitcoind/node.sock"),
            ("MUJINA_BTC_RPC_URL", "http://127.0.0.1:8332"),
            ("MUJINA_BTC_COOKIE", "/var/lib/bitcoind/.cookie"),
            (
                "MUJINA_BTC_ADDRESS",
                "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
            ),
        ]);
        let b = s.btc.unwrap();
        assert_eq!(b.link, Link::Both);
        assert!(
            b.ipc
                .as_ref()
                .unwrap()
                .user_identity
                .starts_with("sri/solo/bc1qw508")
        );
        assert_eq!(b.rpc.unwrap().rpc_url, "http://127.0.0.1:8332");

        let s = spec(&[
            ("MUJINA_BTC_LINK", "rpc"),
            ("MUJINA_BTC_RPC_URL", "http://198.51.100.7:8332"),
            ("MUJINA_BTC_RPC_USER", "miner"),
            ("MUJINA_BTC_RPC_PASSWORD", "secret"),
            (
                "MUJINA_BTC_ADDRESS",
                "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
            ),
        ]);
        assert_eq!(s.btc.unwrap().link, Link::Rpc);
    }

    #[test]
    fn pools_need_a_user() {
        let s = spec(&[("MUJINA_STRATUM_URL", "stratum+tcp://pool.example:3333")]);
        assert!(s.pool.is_none());
        assert!(s.problems["pool"].contains("user"));
        let s = spec(&[
            ("MUJINA_STRATUM_URL", "stratum+tcp://pool.example:3333"),
            (
                "MUJINA_STRATUM_USER",
                "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
            ),
        ]);
        assert_eq!(s.lanes(), vec!["pool"]);
    }

    const ADDR: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    const KEY: &str = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";

    fn everything(lanes: &str) -> Vec<(&'static str, String)> {
        vec![
            ("MUJINA_LANES", lanes.to_string()),
            (
                "MUJINA_STRATUM_URL",
                "stratum+tcp://pool.example:3333".into(),
            ),
            ("MUJINA_STRATUM_USER", ADDR.into()),
            (
                "MUJINA_STRATUM2_URL",
                format!("stratum2+tcp://192.0.2.18:3336/{KEY}"),
            ),
            ("MUJINA_STRATUM2_USER", ADDR.into()),
            (
                "MUJINA_BTC_IPC_SOCKET",
                "/var/lib/bitcoind/node.sock".into(),
            ),
            ("MUJINA_BTC_ADDRESS", ADDR.into()),
            ("MUJINA_BCH_URL", "bch+http://127.0.0.1:8332".into()),
            ("MUJINA_BCH_COOKIE", "/var/lib/bchn/.cookie".into()),
            (
                "MUJINA_BCH_ADDRESS",
                "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a".into(),
            ),
        ]
    }

    fn spec_of(pairs: Vec<(&'static str, String)>) -> SourcesSpec {
        let map = pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        SourcesSpec::read(&Settings::from_map(map), &MinerSettings::default()).unwrap()
    }

    #[test]
    fn pool_mode_falls_back_to_the_backup_pool_then_the_nodes() {
        let s = spec_of(everything("pool"));
        assert_eq!(s.lanes(), vec!["pool"]);
        assert_eq!(s.standby, vec!["btc", "bch"]);
        assert_eq!(s.fallback_chain(), vec![BACKUP_POOL, "btc", "bch"]);
        assert_eq!(s.routing.fallback, vec!["btc", "bch"]);
        // A BCH pool falls back to the BCH node first.
        let mut p = everything("pool");
        p.push(("MUJINA_STRATUM_COIN", "bch".into()));
        assert_eq!(spec_of(p).standby, vec!["bch", "btc"]);
    }

    #[test]
    fn node_mode_falls_back_to_the_other_node_then_the_pools() {
        let s = spec_of(everything("btc,bch"));
        assert_eq!(s.lanes(), vec!["btc", "bch"]);
        assert_eq!(s.fallback_chain(), vec!["pool", BACKUP_POOL]);
        let s = spec_of(everything("btc"));
        assert_eq!(s.fallback_chain(), vec!["bch", "pool", BACKUP_POOL]);
    }

    #[test]
    fn fallback_off_keeps_only_the_backup_pool() {
        let mut p = everything("pool");
        p.push(("MUJINA_FALLBACK", "off".into()));
        let s = spec_of(p);
        assert!(s.standby.is_empty() && !s.fallback_on);
        assert_eq!(s.fallback_chain(), vec![BACKUP_POOL]);
        // With every lane in use there is nothing to fall back to but the
        // backup pool.
        let s = spec_of(everything(""));
        assert_eq!(s.lanes(), vec!["pool", "btc", "bch"]);
        assert_eq!(s.fallback_chain(), vec![BACKUP_POOL]);
    }

    #[test]
    fn a_backup_pool_needs_a_pool_and_a_good_url() {
        let s = spec(&[
            ("MUJINA_STRATUM2_URL", "stratum+tcp://backup.example:3333"),
            ("MUJINA_STRATUM2_USER", "someone"),
        ]);
        assert!(s.pool2.is_none());
        assert!(s.problems[BACKUP_POOL].contains("pool 1"));
        let mut p = everything("pool");
        p.retain(|(k, _)| *k != "MUJINA_STRATUM2_URL");
        p.push(("MUJINA_STRATUM2_URL", "stratum+tcp://3336:3333".into()));
        let s = spec_of(p);
        assert!(s.pool2.is_none());
        assert!(s.problems[BACKUP_POOL].contains("not the port"));
    }

    fn up(lane: &str, boards: usize) -> SourceUse {
        SourceUse {
            lane: lane.into(),
            name: lane.into(),
            up: true,
            down_secs: None,
            boards,
            own_boards: 0,
            pending: false,
            fallback: lane != "pool" && lane != "btc" && lane != "bch",
        }
    }

    fn down(lane: &str, secs: u64) -> SourceUse {
        SourceUse {
            up: false,
            down_secs: Some(secs),
            boards: 0,
            ..up(lane, 0)
        }
    }

    #[test]
    fn the_supervisor_starts_each_fallback_in_turn() {
        let s = spec_of(everything("pool"));
        let none = BTreeMap::new();
        // Pool 1 fine, or down under half the failover time: nothing.
        assert!(needed_fallbacks(&s, &[up("pool", 2)], &none).is_empty());
        assert!(needed_fallbacks(&s, &[down("pool", 59)], &none).is_empty());
        // 60 s: the backup pool starts (boards move at 120 s).
        assert_eq!(
            needed_fallbacks(&s, &[down("pool", 60)], &none),
            vec![BACKUP_POOL]
        );
        // The backup pool has work: nothing further.
        assert_eq!(
            needed_fallbacks(&s, &[down("pool", 300), up(BACKUP_POOL, 2)], &none),
            vec![BACKUP_POOL]
        );
        // The backup pool had no work for 60 s: Bitcoin Core.
        assert_eq!(
            needed_fallbacks(&s, &[down("pool", 300), down(BACKUP_POOL, 60)], &none),
            vec![BACKUP_POOL, "btc"]
        );
        // Bitcoin Core has none either: Bitcoin Cash Node.
        let u = [down("pool", 400), down(BACKUP_POOL, 200), down("btc", 60)];
        assert_eq!(
            needed_fallbacks(&s, &u, &none),
            vec![BACKUP_POOL, "btc", "bch"]
        );
        // A fallback that could not start is passed over.
        let failed = BTreeMap::from([("btc", "no socket".to_string())]);
        let u = [down("pool", 400), down(BACKUP_POOL, 200)];
        assert_eq!(
            needed_fallbacks(&s, &u, &failed),
            vec![BACKUP_POOL, "btc", "bch"]
        );
        // No failover time: no fallback.
        let mut off = s.clone();
        off.routing.failover_after = None;
        assert!(needed_fallbacks(&off, &[down("pool", 4000)], &none).is_empty());
    }

    #[test]
    fn in_node_mode_the_pools_start_only_when_every_node_is_down() {
        let s = spec_of(everything("btc,bch"));
        let none = BTreeMap::new();
        assert!(needed_fallbacks(&s, &[down("btc", 600), up("bch", 2)], &none).is_empty());
        assert_eq!(
            needed_fallbacks(&s, &[down("btc", 600), down("bch", 60)], &none),
            vec!["pool"]
        );
        assert_eq!(
            needed_fallbacks(
                &s,
                &[down("btc", 600), down("bch", 600), down("pool", 60)],
                &none
            ),
            vec!["pool", BACKUP_POOL]
        );
    }

    #[test]
    fn the_page_is_told_where_the_boards_went() {
        let s = spec_of(everything("pool"));
        let mut pool = down("pool", 240);
        pool.own_boards = 2;
        let u = [pool, up(BACKUP_POOL, 2)];
        let running = BTreeMap::from([(
            BACKUP_POOL,
            Running {
                fingerprint: String::new(),
                stop: CancellationToken::new(),
            },
        )]);
        let (lanes, note) = describe(&s, &u, &running, &BTreeMap::new());
        assert_eq!(lanes[0].lane, BACKUP_POOL);
        assert_eq!((lanes[0].state.as_str(), lanes[0].boards), ("in use", 2));
        assert_eq!(lanes[1].state, "ready");
        assert_eq!(
            note.unwrap(),
            "The pool has had no work for 4 min: 2 boards mine the backup pool until it has work again."
        );
        // Bitcoin Cash Node down: its one board on Bitcoin Core, which
        // also has its own board.
        let s2 = spec_of(everything("btc,bch"));
        let mut bch = down("bch", 130);
        bch.own_boards = 1;
        let mut btc = up("btc", 2);
        btc.own_boards = 1;
        let (_, note) = describe(&s2, &[btc, bch], &BTreeMap::new(), &BTreeMap::new());
        assert!(
            note.unwrap()
                .contains("no work for 2 min: 1 board mines Bitcoin Core")
        );
        // Everything at home: no note.
        let (_, note) = describe(&s, &[up("pool", 2)], &BTreeMap::new(), &BTreeMap::new());
        assert!(note.is_none());
    }

    #[test]
    fn lanes_can_be_turned_off_without_losing_their_settings() {
        let s = spec(&[
            ("MUJINA_LANES", "pool"),
            ("MUJINA_STRATUM_URL", "stratum+tcp://pool.example:3333"),
            ("MUJINA_STRATUM_USER", "someone"),
            ("MUJINA_BCH_URL", "bch+http://127.0.0.1:18443"),
            ("MUJINA_BCH_COOKIE", "/x/.cookie"),
            (
                "MUJINA_BCH_ADDRESS",
                "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
            ),
        ]);
        assert_eq!(s.lanes(), vec!["pool"]);
    }
}
