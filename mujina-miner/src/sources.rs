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
//! `MUJINA_LANES` lists the lanes that run (default: every lane that is
//! set up). Each board mines one lane (`MUJINA_BOARD_CHAINS`,
//! `board=pool|btc|bch`; boards no rule names go to `MUJINA_DEFAULT_LANE`,
//! or are balanced).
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

use anyhow::{Result, anyhow};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use crate::api::commands::SchedulerCommand;
use crate::config::{MinerSettings, PoolSettings, Settings};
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
use crate::scheduler::{RoutingConfig, SourceRegistration};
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
    pub btc: Option<CoreLinkConfig>,
    pub bch: Option<GbtConfig>,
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
        let mut problems = BTreeMap::new();

        // Pool: the web page's MUJINA_STRATUM_*, else upstream's
        // MUJINA_POOL_* or the API's saved pool, when they name a pool.
        let mut pool = None;
        let from_api = miner
            .pool
            .clone()
            .filter(|p| crate::config::is_pool_url(&p.url));
        let stratum = get("MUJINA_STRATUM_URL").map(|url| PoolSettings {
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
        if let Some(p) = stratum.or(from_api).or(upstream).filter(|_| on("pool")) {
            match check_pool(&p) {
                Ok(()) => {
                    let worker = match miner.name.as_deref().map(str::trim) {
                        Some(n) if !n.is_empty() => format!("{}.{n}", p.user),
                        _ => p.user.clone(),
                    };
                    pool = Some(PoolLane {
                        url: p.url,
                        worker,
                        password: p.password,
                        coin: get("MUJINA_STRATUM_COIN").unwrap_or_else(|| "btc".into()),
                    });
                }
                Err(e) => {
                    problems.insert("pool".into(), e);
                }
            }
        }

        // Bitcoin Core.
        let mut btc = None;
        if on("btc") {
            match read_btc(&get, miner) {
                Ok(c) => btc = c,
                Err(e) => {
                    problems.insert("btc".into(), e.to_string());
                }
            }
        }

        // Bitcoin Cash Node.
        let mut bch = None;
        if on("bch") {
            match GbtConfig::bch_from(&get) {
                Ok(c) => bch = c,
                Err(e) => {
                    problems.insert("bch".into(), e.to_string());
                }
            }
        }

        let dummy = get("MUJINA_DUMMY_SOURCE").is_some_and(|v| v == "1")
            && pool.is_none()
            && btc.is_none()
            && bch.is_none();
        Ok(Self {
            pool,
            btc,
            bch,
            dummy,
            routing,
            problems,
        })
    }

    /// Which lanes will run.
    pub fn lanes(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.pool.is_some() {
            v.push("pool");
        }
        if self.btc.is_some() {
            v.push("btc");
        }
        if self.bch.is_some() {
            v.push("bch");
        }
        v
    }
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

/// The lanes as last applied.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct LanesStatus {
    /// Lanes running (or starting).
    pub running: Vec<String>,
    /// Lanes set up but not running, and why.
    pub problems: BTreeMap<String, String>,
    /// The Bitcoin Core link in use ("ipc", "rpc", "both").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub btc_link: Option<String>,
    /// Unix seconds of the last apply.
    pub applied_at: u64,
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

// ---------------------------------------------------------------------------
// The manager
// ---------------------------------------------------------------------------

struct Running {
    fingerprint: String,
    stop: CancellationToken,
}

static MANAGER: OnceLock<std::sync::Arc<tokio::sync::Mutex<SourceManager>>> = OnceLock::new();

/// Make the daemon's manager reachable from the web page and the API.
pub fn install(manager: SourceManager) {
    let _ = MANAGER.set(std::sync::Arc::new(tokio::sync::Mutex::new(manager)));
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

/// Starts, replaces and stops the lanes' sources.
pub struct SourceManager {
    shutdown: CancellationToken,
    reg_tx: mpsc::Sender<SourceRegistration>,
    cmd_tx: mpsc::Sender<SchedulerCommand>,
    running: BTreeMap<&'static str, Running>,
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
        let wanted: Vec<(&'static str, String)> = [
            ("pool", spec.pool.as_ref().map(|p| format!("{p:?}"))),
            (
                "btc",
                spec.btc.as_ref().map(|c| {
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
            ),
            ("bch", spec.bch.as_ref().map(|c| format!("{c:?}"))),
            ("dummy", spec.dummy.then(String::new)),
        ]
        .into_iter()
        .filter_map(|(l, f)| f.map(|f| (l, f)))
        .collect();

        // Routing first, so boards moved to a lane go there as soon as it
        // has work.
        let _ = self
            .cmd_tx
            .send(SchedulerCommand::SetRouting {
                routing: spec.routing.clone(),
            })
            .await;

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
            .filter(|l| !wanted.iter().any(|(w, _)| w == l))
            .collect();
        for lane in gone {
            if let Some(r) = self.running.remove(lane) {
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
                    "pool" => crate::job_source::pool_stats::clear(),
                    "btc" => crate::job_source::core_link::clear(),
                    "bch" => crate::job_source::gbt::clear_stats(crate::job_source::gbt::Coin::Bch),
                    _ => {}
                }
                info!(lane, "Mining lane stopped");
                report.stopped.push(lane.to_string());
            }
        }
        set_status(LanesStatus {
            running: self.running.keys().map(|l| l.to_string()).collect(),
            problems: report.problems.clone(),
            btc_link: spec.btc.as_ref().map(|c| c.link.as_str().to_string()),
            applied_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default(),
        });
        if self.running.is_empty() {
            info!(
                "No mining source set up: the boards wait. Set one up in the web page (Settings → Mining source)."
            );
        }
        Ok(report)
    }

    /// Start one lane's source and register it with the scheduler.
    async fn start(&self, lane: &str, spec: &SourcesSpec, stop: CancellationToken) -> Result<()> {
        let (event_tx, event_rx) = mpsc::channel::<SourceEvent>(100);
        let (cmd_tx, cmd_rx) = mpsc::channel::<SourceCommand>(100);
        let (name, url): (String, Option<String>) = match lane {
            "pool" => {
                let p = spec.pool.clone().expect("pool lane");
                crate::job_source::pool_stats::set_coin(&p.coin);
                info!(url = %p.url, worker = %p.worker, "Pool lane: connecting");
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
                    )?;
                    let name = src.name();
                    tokio::spawn(async move {
                        if let Err(e) = src.run().await {
                            error!("Stratum V2 source error: {e}");
                        }
                    });
                    (name, Some(p.url))
                } else {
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
                        );
                        let name = format!("{} (forced-rate)", src.name());
                        tokio::spawn(async move {
                            if let Err(e) = src.run().await {
                                error!("Stratum v1 source error: {e}");
                            }
                        });
                        let wrap = ForcedRateSource::new(
                            forced,
                            ie_rx,
                            event_tx,
                            ic_tx,
                            cmd_rx,
                            stop.clone(),
                        );
                        tokio::spawn(async move {
                            if let Err(e) = wrap.run().await {
                                error!("Forced rate wrapper error: {e}");
                            }
                        });
                        (name, Some(p.url))
                    } else {
                        let src = StratumV1Source::new(
                            cfg,
                            cmd_rx,
                            event_tx,
                            stop.clone(),
                            Box::new(TcpConnector::new(p.url.clone())),
                        );
                        let name = src.name();
                        tokio::spawn(async move {
                            if let Err(e) = src.run().await {
                                error!("Stratum v1 source error: {e}");
                            }
                        });
                        (name, Some(p.url))
                    }
                }
            }
            "btc" => {
                let cfg = spec.btc.clone().expect("btc lane");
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
                let cfg = spec.bch.clone().expect("bch lane");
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
