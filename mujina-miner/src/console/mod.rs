//! The web UI ("console"), served by `mujina-minerd` itself on
//! `MUJINA_UI_LISTEN` (default `0.0.0.0:8088`). One page for the miner, the
//! boards and their tuner, the nodes (Bitcoin Core, Bitcoin Cash Node),
//! the machine, the logs and flashing the boards. It replaces the
//! Python dashboard of earlier builds.
//!
//! The listener serves the page, its data (`/console/...`) and the REST API
//! (`/api/v0/...`, the same as on `MUJINA_API_LISTEN`), so the page talks to
//! the API directly for board controls. Everything else the page shows is
//! gathered here by pollers: the nodes over their own RPC, the machine from
//! `/proc` and `/sys`, and the miner from the API in-process.

pub mod auth;
pub mod envfile;
pub mod flash;
pub mod github;
pub mod link;
pub mod logs;
pub mod miner;
pub mod nodes;
pub mod peerguard;
pub mod records;
pub mod rpc;
pub mod system;
pub mod tls;
mod web;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::backplane::BackplaneCommand;
use crate::tracing::prelude::*;
use crate::tuner::driver::SharedTuner;

/// Seconds since the epoch.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Where things are.
#[derive(Clone, Debug)]
pub struct ConsoleConfig {
    pub listen: String,
    /// The Mujina tree (systemd's WorkingDirectory).
    pub repo: PathBuf,
    pub env_path: PathBuf,
    pub state_dir: PathBuf,
    /// HTTPS certificate and key (PEM), when set.
    pub tls: Option<(PathBuf, PathBuf)>,
}

impl ConsoleConfig {
    /// From the environment; `None` when `MUJINA_UI_LISTEN=off`.
    pub fn from_env() -> Option<Self> {
        let listen = std::env::var("MUJINA_UI_LISTEN").unwrap_or_else(|_| "0.0.0.0:8088".into());
        if matches!(listen.trim(), "off" | "0" | "none" | "") {
            return None;
        }
        let listen = if listen.contains(':') {
            listen
        } else {
            format!("{listen}:8088")
        };
        let repo = std::env::var_os("MUJINA_REPO_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let env_path = std::env::var_os("MUJINA_ENV_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.join("deploy/systemd/mujina.env"));
        let state_dir = std::env::var_os("MUJINA_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.clone());
        let tls = match (
            crate::config::process_env("MUJINA_UI_TLS_CERT"),
            crate::config::process_env("MUJINA_UI_TLS_KEY"),
        ) {
            (Some(c), Some(k)) => Some((PathBuf::from(c), PathBuf::from(k))),
            _ => None,
        };
        Some(Self {
            listen,
            repo,
            env_path,
            state_dir,
            tls,
        })
    }
}

/// What the page's handlers share.
pub struct Console {
    pub cfg: ConsoleConfig,
    pub env: envfile::EnvFile,
    pub records: records::Records,
    pub flasher: Arc<flash::Flasher>,
    pub journal: Option<logs::JournalTail>,
    pub api: Router,
    pub tuner: SharedTuner,
    pub restart: Arc<Notify>,
    snap: Mutex<serde_json::Map<String, Value>>,
    pub core_paths: Mutex<Option<rpc::CoreConf>>,
    /// Who may change things (login, sessions, tokens).
    pub auth: Arc<auth::Auth>,
    /// Bitcoin Cash Node's data folder, once it answers.
    pub bch_dir: Mutex<Option<PathBuf>>,
    miner: tokio::sync::Mutex<miner::MinerPoller>,
}

impl Console {
    fn set(&self, key: &str, v: Value) {
        self.snap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.into(), v);
    }

    fn get(&self, key: &str) -> Value {
        self.snap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// Everything the page shows, in one object (`GET /console/data`).
    pub fn data(&self) -> Value {
        let env = self.env.read();
        let v = |k: &str| envfile::EnvFile::value(&env, k);
        let snap = self.snap.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let errors: serde_json::Map<String, Value> = snap
            .iter()
            .filter(|(k, v)| k.ends_with("_error") && !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let or_down = |k: &str, e: &str| {
            snap.get(k)
                .cloned()
                .filter(|v| !v.is_null())
                .unwrap_or_else(|| json!({"up": false, "error": e}))
        };
        json!({
            "version": env!("CARGO_PKG_VERSION"), "now": now(),
            "core": or_down("core", "starting"),
            "mujina": or_down("mujina", "starting"),
            "system": snap.get("system").cloned().unwrap_or(json!({})),
            "price": snap.get("price").cloned().unwrap_or(Value::Null),
            "bch_node": snap.get("bch_node").cloned().unwrap_or(Value::Null),
            "health_rules": miner::HEALTH,
            "settings": self.records.settings(),
            "errors": errors,
            "systemd": under_systemd(),
            "lanes": crate::sources::status(),
            "setup": {
                "needs_source": crate::sources::status().running.is_empty(),
                "needs_password": !self.auth.has_password(),
                "helper": link::helper_path(&self.cfg.repo).is_some(),
            },
            "env": {
                "tuner_mode": v("MUJINA_TUNER_MODE"), "fan_target": v("MUJINA_FAN_TARGET_C"),
                "shares_target": v("MUJINA_IPC_SHARES_PER_MINUTE"),
                "bch_on": nodes::side_config(nodes::Side::Bch, &env).is_some(),
                "btc_on": crate::sources::status().running.iter().any(|l| l == "btc"),
                "pool_on": crate::sources::status().running.iter().any(|l| l == "pool"),
                "default_lane": v("MUJINA_DEFAULT_LANE"),
                "board_chains": env.get("MUJINA_BOARD_CHAINS").cloned().unwrap_or_default(),
                "failover_s": v("MUJINA_CHAIN_FAILOVER_SECS"),
                "peer_guard_on": peerguard::installed(),
            },
        })
    }
}

/// Running as a systemd service (so a restart from the page comes back).
pub fn under_systemd() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

/// GET a JSON route of the in-process API.
pub async fn api_get(api: &Router, path: &str) -> Result<Value, String> {
    api_call(api, "GET", path, None).await
}

pub async fn api_call(
    api: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    use tower::ServiceExt;
    let mut req = axum::http::Request::builder().method(method).uri(path);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            axum::body::Body::from(b.to_string())
        }
        None => axum::body::Body::empty(),
    };
    let resp = api
        .clone()
        .oneshot(req.body(body).map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 16 << 20)
        .await
        .map_err(|e| e.to_string())?;
    if status.is_success() {
        Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    } else {
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        Err(if text.is_empty() {
            format!("HTTP {status}")
        } else {
            text
        })
    }
}

/// Run a poller every `every`, never letting it die.
fn every<F, Fut>(name: &'static str, every: Duration, shutdown: CancellationToken, mut f: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            let fut = f();
            if tokio::time::timeout(every.max(Duration::from_secs(30)) * 4, fut)
                .await
                .is_err()
            {
                warn!(poller = name, "web UI poller took too long");
            }
        }
    });
}

/// Start the pollers and serve the page until shutdown.
pub async fn serve(
    cfg: ConsoleConfig,
    api: Router,
    tuner: SharedTuner,
    backplane: Option<mpsc::Sender<BackplaneCommand>>,
    restart: Arc<Notify>,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let records = records::Records::load(
        cfg.state_dir.join("console-state.json"),
        &[cfg.repo.join("dashboard-state.json")],
    );
    let library = flash::Library::new(cfg.repo.join("firmware"), cfg.state_dir.join("firmware"));
    let journal = under_systemd().then(|| {
        logs::JournalTail::spawn(
            std::env::var("MUJINA_LOG_JOURNAL_UNIT").unwrap_or_else(|_| "mujina.service".into()),
        )
    });
    let console = Arc::new(Console {
        env: envfile::EnvFile::new(cfg.env_path.clone()),
        miner: tokio::sync::Mutex::new(miner::MinerPoller::new(&records)),
        records,
        flasher: Arc::new(flash::Flasher::new(library, backplane)),
        journal,
        api: api.clone(),
        tuner,
        restart,
        snap: Mutex::default(),
        core_paths: Mutex::default(),
        bch_dir: Mutex::default(),
        auth: Arc::new(auth::Auth::load(&cfg.state_dir, cfg.tls.is_some())),
        cfg: cfg.clone(),
    });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    // Bitcoin Core, every 3 s
    {
        let (c, client) = (console.clone(), client.clone());
        let poller = Arc::new(tokio::sync::Mutex::new(nodes::CorePoller::default()));
        every(
            "core",
            Duration::from_secs(3),
            shutdown.clone(),
            move || {
                let (c, client, poller) = (c.clone(), client.clone(), poller.clone());
                async move {
                    let tag = c
                        .env
                        .read()
                        .get("MUJINA_COINBASE_TAG")
                        .cloned()
                        .unwrap_or_default();
                    let mut p = poller.lock().await;
                    let v = p.poll(&client, &tag).await;
                    *c.core_paths.lock().unwrap_or_else(|e| e.into_inner()) = p.conf.clone();
                    c.set("core", v);
                }
            },
        );
    }
    // BCHN, every 5 s
    {
        let key = "bch_node";
        let (c, client) = (console.clone(), client.clone());
        let poller = Arc::new(tokio::sync::Mutex::new(nodes::SidePoller::new(
            nodes::Side::Bch,
        )));
        every(key, Duration::from_secs(5), shutdown.clone(), move || {
            let (c, client, poller) = (c.clone(), client.clone(), poller.clone());
            async move {
                let env = c.env.read();
                let mut p = poller.lock().await;
                let v = p.poll(&client, &env).await;
                *c.bch_dir.lock().unwrap_or_else(|e| e.into_inner()) =
                    p.datadir.clone().filter(|_| v.is_some());
                c.set(key, v.unwrap_or(Value::Null));
            }
        });
    }
    // the miner, every 2 s
    {
        let c = console.clone();
        every(
            "mujina",
            Duration::from_secs(2),
            shutdown.clone(),
            move || {
                let c = c.clone();
                async move { poll_miner(&c).await }
            },
        );
    }
    // the machine, every 2 s
    {
        let c = console.clone();
        let poller = Arc::new(tokio::sync::Mutex::new(system::SystemPoller::new()));
        every(
            "system",
            Duration::from_secs(2),
            shutdown.clone(),
            move || {
                let (c, poller) = (c.clone(), poller.clone());
                async move {
                    let dirs = {
                        let core = c
                            .core_paths
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        let bch = c.bch_dir.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        system::NodeDirs {
                            core: core.as_ref().map(|c| c.datadir.clone()),
                            core_net: core.as_ref().map(|c| c.netdir.clone()),
                            bch,
                        }
                    };
                    let v = poller.lock().await.poll(&dirs).await;
                    c.set("system", v);
                }
            },
        );
    }
    // the BTC price (mempool.space), every 5 minutes, unless switched off
    {
        let (c, client) = (console.clone(), client.clone());
        every(
            "price",
            Duration::from_secs(300),
            shutdown.clone(),
            move || {
                let (c, client) = (c.clone(), client.clone());
                async move { poll_price(&c, &client).await }
            },
        );
    }
    // save the records every 5 minutes
    {
        let c = console.clone();
        every(
            "records",
            Duration::from_secs(300),
            shutdown.clone(),
            move || {
                let c = c.clone();
                async move { save_records(&c).await }
            },
        );
    }

    // Every route of the page and the API mounted under it goes through
    // the login layer (see `auth`).
    let app = web::router(console.clone())
        .merge(api)
        .layer(axum::middleware::from_fn_with_state(
            console.auth.clone(),
            auth::layer,
        ))
        .layer(axum::middleware::from_fn(web::security_headers));
    let c = console.clone();
    match &cfg.tls {
        Some((cert, key)) => {
            let listener = tls::TlsListener::bind(
                &cfg.listen,
                &std::fs::read(cert).map_err(|e| anyhow::anyhow!("{}: {e}", cert.display()))?,
                &std::fs::read(key).map_err(|e| anyhow::anyhow!("{}: {e}", key.display()))?,
            )
            .await?;
            info!(url = %format!("https://{}", axum::serve::Listener::local_addr(&listener)?), env = %cfg.env_path.display(), "Web UI listening (HTTPS).");
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<auth::PeerAddr>(),
            )
            .with_graceful_shutdown(async move { shutdown.cancelled().await })
            .await?;
        }
        None => {
            let listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
            info!(url = %format!("http://{}", listener.local_addr()?), env = %cfg.env_path.display(), "Web UI listening.");
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<auth::PeerAddr>(),
            )
            .with_graceful_shutdown(async move { shutdown.cancelled().await })
            .await?;
        }
    }
    save_records(&c).await;
    Ok(())
}

async fn save_records(c: &Console) {
    let coarse = c.miner.lock().await.coarse();
    c.records.update(|p| p["coarse"] = coarse);
    c.records.flush();
}

async fn poll_miner(c: &Console) {
    let miner = match api_get(&c.api, "/api/v0/miner").await {
        Ok(m) => m,
        Err(e) => {
            let v = c.miner.lock().await.down(&e);
            c.set("mujina", v);
            return;
        }
    };
    let nodes = api_get(&c.api, "/api/v0/nodes")
        .await
        .unwrap_or(Value::Null);
    let settings = api_get(&c.api, "/api/v0/settings")
        .await
        .unwrap_or(Value::Null);
    let tuners = {
        let st = c.tuner.status.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::to_value(&*st).unwrap_or(Value::Null)
    };
    let targets = {
        let env = c.env.read();
        let v = |k: &str| envfile::EnvFile::value(&env, k).trim().parse::<f64>().ok();
        let btc = v("MUJINA_IPC_SHARES_PER_MINUTE").unwrap_or(18.0);
        miner::ShareTargets {
            btc,
            bch: v("MUJINA_BCH_SHARES_PER_MINUTE").unwrap_or(btc),
        }
    };
    let v = c
        .miner
        .lock()
        .await
        .poll(&miner, &tuners, &nodes, &settings, &c.records, targets);
    c.set("mujina", v);
}

async fn poll_price(c: &Console, client: &reqwest::Client) {
    if c.records.settings()["price"] != true {
        c.set("price", Value::Null);
        return;
    }
    let r = client
        .get("https://mempool.space/api/v1/prices")
        .timeout(Duration::from_secs(10))
        .send()
        .await;
    if let Ok(r) = r
        && let Ok(v) = r.json::<Value>().await
        && let Some(usd) = v["USD"].as_f64()
    {
        c.set(
            "price",
            json!({"usd": usd, "at": now(), "source": "mempool.space"}),
        );
    }
}
