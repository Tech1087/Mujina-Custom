//! Solo mining over a node's JSON-RPC: `getblocktemplate` for work and
//! `submitblock` for solved blocks. Two chains use it:
//!
//! - **Bitcoin Cash** (Bitcoin Cash Node), which has no IPC mining interface;
//! - **Bitcoin** (Bitcoin Core), as the RPC link to Core: for a node on
//!   another machine, a Core without `-ipcbind`, or as the standby path next
//!   to IPC (see [`super::core_link`]).
//!
//! # Same machinery as IPC
//!
//! Each template is turned into the Template Distribution messages Bitcoin
//! Core's IPC produces (`NewTemplate` + `SetNewPrevHash`) and fed to the same
//! SRI `ExtendedChannel` the IPC source uses. So the coinbase (BIP34 height,
//! `Sv2/<tag>//`, extranonce, payout output), the share checks, vardiff and
//! block detection are the code already mining over IPC. The block header and
//! merkle tree are identical on both chains.
//!
//! What differs by chain ([`Coin`]):
//!
//! - **Bitcoin**: templates are asked for with the `segwit` rule; the
//!   template's `default_witness_commitment` becomes the coinbase's second
//!   output and the coinbase keeps the witness reserve SRI attaches; the
//!   payout is a Bitcoin address checked against the node's chain; the node
//!   must not be a Bitcoin Cash node.
//! - **Bitcoin Cash**: no witness, so the coinbase SRI hands back for a found
//!   block is re-serialized without the witness it always attaches (merkle
//!   roots are always computed from the stripped form, so the work itself is
//!   unaffected); the payout is a CashAddr ([`super::cashaddr`]) checked
//!   against the node's chain; the node must say it is Bitcoin Cash Node
//!   (`MUJINA_BCH_ALLOW_ANY_NODE=1` for other BCH node software).
//!
//! Every found block is saved to `$MUJINA_STATE_DIR/<coin>-solutions/` before
//! it is submitted.
//!
//! A node that is syncing has no work for us; the source keeps checking and
//! starts as soon as it is ready. Until then, per-board routing in the
//! scheduler keeps the board on what it was mining (see
//! `MUJINA_CHAIN_FAILOVER_SECS`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bitcoin::{
    Address, Amount, BlockHash, CompactTarget, Network, ScriptBuf, Target, Transaction,
    TxMerkleNode, TxOut, Witness,
    block::{Header, Version as BlockVersion},
    consensus::{deserialize, serialize},
    hashes::{Hash, sha256d},
};
use serde::Serialize;
use serde_json::{Value, json};
use stratum_core::{
    binary_sv2::{B064KOwned, B0255Owned, Seq0255Owned, U256Owned},
    channels_sv2::{
        extranonce_manager::ExtranonceAllocator,
        server::{
            extended::ExtendedChannel,
            jobs::extended::ExtendedJob,
            share_accounting::{ShareValidationError, ShareValidationResult},
        },
        vardiff::{Vardiff, classic::VardiffState},
    },
    mining_sv2::SubmitSharesExtendedOwned,
    template_distribution_sv2::{NewTemplateOwned, SetNewPrevHashOwned},
};
use tokio::sync::mpsc;
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use crate::stratum_v2::payout::ExpectedPayout;
use crate::tracing::prelude::*;
use crate::types::HashRate;

use super::bitcoin_ipc::{
    FoundBlock, bip34_height, fmt_difficulty_f64, max_share_target, run_vardiff, unix_now,
};
use super::cashaddr::{self, BchNetwork};
use super::stratum_v2::{ChainTip, PoolJob, build_template, extranonce_split, verify_payout};
use super::{Share, SourceCommand, SourceEvent};

/// URL scheme selecting this source: `bch+http://127.0.0.1:<rpcport>`.
pub const URL_SCHEME: &str = "bch+http://";

const ROLLABLE_EXTRANONCE: u8 = 8;
const CHANNEL_ID: u32 = 1;
const SHARE_BATCH_SIZE: usize = 1;
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(2);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);
const STABLE_SESSION_THRESHOLD: Duration = Duration::from_secs(60);
/// How often a syncing node is asked again whether it is ready.
const SYNC_POLL: Duration = Duration::from_secs(30);
const VARDIFF_INTERVAL: Duration = Duration::from_secs(60);
const MAX_BLOCKS_IN_STATS: usize = 20;
/// Minimum transaction size on BCH (May 2023 rules). Our coinbase is far
/// larger; checked anyway, since a smaller one would make every block invalid.
const MIN_TX_SIZE: usize = 65;
/// Ordinary RPC calls.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Client-side limit on the open long-poll. BCHN normally answers it long
/// before (new block, or mempool changes after a minute).
const LONGPOLL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Hashrate assumed for the first share target when no board is mining BCH
/// yet. Vardiff corrects it within minutes once one is.
const SEED_HASHRATE: f32 = 1e12;

/// Which chain a [`GbtSource`] mines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Coin {
    /// Bitcoin, from Bitcoin Core.
    Btc,
    /// Bitcoin Cash, from Bitcoin Cash Node.
    Bch,
}

impl Coin {
    pub fn ticker(self) -> &'static str {
        match self {
            Coin::Btc => "BTC",
            Coin::Bch => "BCH",
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Coin::Btc => "btc",
            Coin::Bch => "bch",
        }
    }
    pub fn node_name(self) -> &'static str {
        match self {
            Coin::Btc => "Bitcoin Core",
            Coin::Bch => "Bitcoin Cash Node",
        }
    }
    /// The coinbase witness is kept (BTC) or stripped (BCH).
    fn segwit(self) -> bool {
        self == Coin::Btc
    }
    fn gbt_params(self, longpollid: Option<&str>) -> Value {
        match (self, longpollid) {
            (Coin::Btc, None) => json!([{"rules": ["segwit"]}]),
            (Coin::Btc, Some(id)) => json!([{"rules": ["segwit"], "longpollid": id}]),
            (Coin::Bch, None) => json!([]),
            (Coin::Bch, Some(id)) => json!([{"longpollid": id}]),
        }
    }
    /// Whether the node's user agent is software for this chain.
    pub fn agent_matches(self, agent: &str) -> bool {
        let bch = agent.contains("Bitcoin Cash Node") || agent.contains("Bitcoin Cash");
        match self {
            Coin::Bch => agent.contains("Bitcoin Cash Node"),
            Coin::Btc => !bch && agent.contains("Satoshi"),
        }
    }
}

/// Where the whole block reward goes, parsed for one chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePayout {
    pub coin: Coin,
    /// As the user wrote it (CashAddr with its prefix, for BCH).
    pub address: String,
    pub script: ScriptBuf,
    /// The network the address is for, as a node names its chain: "main",
    /// "test", "testnet4", "signet", "regtest" (for BCH "main", "test",
    /// "regtest", from the CashAddr prefix).
    networks: Vec<&'static str>,
}

impl NodePayout {
    /// Parse a payout address for `coin`. Refuses the other chain's
    /// addresses with a message that says so.
    pub fn parse(coin: Coin, address: &str) -> Result<Self, String> {
        let address = address.trim();
        if address.is_empty() {
            return Err(format!("no {} payout address set", coin.ticker()));
        }
        match coin {
            Coin::Bch => {
                let a = cashaddr::decode(address)?;
                let networks = match a.network {
                    BchNetwork::Main => vec!["main"],
                    BchNetwork::Test => vec!["test", "test4", "scale", "chip"],
                    BchNetwork::Regtest => vec!["regtest"],
                };
                Ok(Self {
                    coin,
                    script: a.script(),
                    address: a.address.clone(),
                    networks,
                })
            }
            Coin::Btc => {
                let lower = address.to_ascii_lowercase();
                if lower.starts_with("bitcoincash:")
                    || lower.starts_with("bchtest:")
                    || lower.starts_with("bchreg:")
                    || (lower.starts_with('q') || lower.starts_with('p')) && lower.len() == 42
                {
                    return Err(format!(
                        "'{address}' is a Bitcoin Cash address; Bitcoin needs a Bitcoin address (bc1…, 3…, 1…)"
                    ));
                }
                let unchecked: Address<bitcoin::address::NetworkUnchecked> = address
                    .parse()
                    .map_err(|e| format!("'{address}' is not a Bitcoin address ({e})"))?;
                let mut networks = Vec::new();
                for (name, net) in [
                    ("main", Network::Bitcoin),
                    ("test", Network::Testnet),
                    ("testnet4", Network::Testnet4),
                    ("signet", Network::Signet),
                    ("regtest", Network::Regtest),
                ] {
                    if unchecked.is_valid_for_network(net) {
                        networks.push(name);
                    }
                }
                let checked = unchecked.assume_checked();
                Ok(Self {
                    coin,
                    script: checked.script_pubkey(),
                    address: address.to_string(),
                    networks,
                })
            }
        }
    }

    /// `Ok` when the address can be paid on the node's chain.
    pub fn check_chain(&self, chain: &str) -> Result<(), String> {
        if self.networks.contains(&chain) {
            return Ok(());
        }
        let want = match self.networks.first() {
            Some(&"main") => "mainnet",
            Some(n) => n,
            None => "no known network",
        };
        Err(format!(
            "the payout address is for {want} but the node is on '{chain}'"
        ))
    }

    /// The network names this address is valid on.
    pub fn networks(&self) -> &[&'static str] {
        &self.networks
    }

    fn expected(&self) -> ExpectedPayout {
        ExpectedPayout {
            address: self.address.clone(),
            script: self.script.clone(),
            min_percent: 100,
        }
    }
}

/// Configuration for a getblocktemplate source.
#[derive(Debug, Clone)]
pub struct GbtConfig {
    pub coin: Coin,
    /// `http://host:port` of the node's RPC.
    pub rpc_url: String,
    /// The node's `.cookie` file. Re-read on every call, so a node restart
    /// is followed. Ignored when `rpc_user` is set.
    pub cookie: Option<PathBuf>,
    pub rpc_user: Option<String>,
    pub rpc_password: Option<String>,
    /// 100% of each block goes here.
    pub payout: NodePayout,
    /// Written into the coinbase as `Sv2/<tag>//`.
    pub coinbase_tag: String,
    pub shares_per_minute: f32,
    /// Fresh template (fees) at least this often, besides the long-poll.
    pub refresh: Duration,
    /// Accept a node whose user agent is not the expected software.
    pub allow_any_node: bool,
    /// Where found blocks are saved before submitting.
    pub solutions_dir: Option<PathBuf>,
}

/// Bitcoin Cash settings, for backwards compatibility with earlier names.
pub type BchConfig = GbtConfig;

impl GbtConfig {
    /// Bitcoin Cash Node from `MUJINA_BCH_*`; `None` when `MUJINA_BCH_URL`
    /// is unset.
    pub fn bch_from(get: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let Some(url) = get("MUJINA_BCH_URL") else {
            return Ok(None);
        };
        let rpc_url = parse_bch_url(&url).map_err(|e| anyhow!(e))?;
        let address = get("MUJINA_BCH_ADDRESS").ok_or_else(|| {
            anyhow!("Bitcoin Cash is set up but has no payout address (MUJINA_BCH_ADDRESS): Mujina does not mine without one")
        })?;
        let payout = NodePayout::parse(Coin::Bch, &address)
            .map_err(|e| anyhow!("MUJINA_BCH_ADDRESS: {e}"))?;
        Self::finish(
            get,
            Coin::Bch,
            rpc_url,
            payout,
            "MUJINA_BCH",
            get("MUJINA_BCH_COOKIE"),
            get("MUJINA_BCH_RPC_USER"),
            get("MUJINA_BCH_RPC_PASSWORD"),
        )
        .map(Some)
    }

    /// Bitcoin Core over RPC from `MUJINA_BTC_*`; `None` when
    /// `MUJINA_BTC_RPC_URL` is unset.
    pub fn btc_from(get: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let Some(url) = get("MUJINA_BTC_RPC_URL") else {
            return Ok(None);
        };
        let rpc_url = parse_http_url(&url).map_err(|e| anyhow!("MUJINA_BTC_RPC_URL: {e}"))?;
        let address = get("MUJINA_BTC_ADDRESS").ok_or_else(|| {
            anyhow!("Bitcoin is set up but has no payout address (MUJINA_BTC_ADDRESS): Mujina does not mine without one")
        })?;
        let payout = NodePayout::parse(Coin::Btc, &address)
            .map_err(|e| anyhow!("MUJINA_BTC_ADDRESS: {e}"))?;
        Self::finish(
            get,
            Coin::Btc,
            rpc_url,
            payout,
            "MUJINA_BTC",
            get("MUJINA_BTC_COOKIE"),
            get("MUJINA_BTC_RPC_USER"),
            get("MUJINA_BTC_RPC_PASSWORD"),
        )
        .map(Some)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        get: &dyn Fn(&str) -> Option<String>,
        coin: Coin,
        rpc_url: String,
        payout: NodePayout,
        prefix: &str,
        cookie: Option<String>,
        rpc_user: Option<String>,
        rpc_password: Option<String>,
    ) -> Result<Self> {
        let num = |k: &str, d: f32| -> Result<f32> {
            match get(k) {
                Some(v) => v.parse().map_err(|_| anyhow!("{k}='{v}' is not a number")),
                None => Ok(d),
            }
        };
        let spm_key = format!("{prefix}_SHARES_PER_MINUTE");
        let shares_per_minute = num(&spm_key, num("MUJINA_IPC_SHARES_PER_MINUTE", 18.0)?)?;
        if !(0.1..=1000.0).contains(&shares_per_minute) {
            bail!("{spm_key}={shares_per_minute} is out of range (0.1-1000)");
        }
        let refresh_key = format!("{prefix}_TEMPLATE_REFRESH");
        let refresh = num(&refresh_key, 30.0)?;
        if !(5.0..=600.0).contains(&refresh) {
            bail!("{refresh_key}={refresh} is out of range (5-600 seconds)");
        }
        if cookie.is_none() && rpc_user.is_none() {
            bail!(
                "{} RPC needs a cookie file ({prefix}_COOKIE) or a user and password ({prefix}_RPC_USER / _PASSWORD)",
                coin.node_name()
            );
        }
        Ok(Self {
            coin,
            rpc_url,
            cookie: cookie.map(PathBuf::from),
            rpc_user,
            rpc_password,
            payout,
            coinbase_tag: get(&format!("{prefix}_COINBASE_TAG"))
                .or_else(|| get("MUJINA_COINBASE_TAG"))
                .unwrap_or_default()
                .trim_matches('"')
                .to_string(),
            shares_per_minute,
            refresh: Duration::from_secs_f32(refresh),
            allow_any_node: get(&format!("{prefix}_ALLOW_ANY_NODE")).is_some_and(|v| v == "1"),
            solutions_dir: get("MUJINA_STATE_DIR")
                .map(|d| PathBuf::from(d).join(format!("{}-solutions", coin.key()))),
        })
    }

    /// Bitcoin Cash Node settings from the process environment.
    pub fn from_env() -> Result<Option<Self>> {
        Self::bch_from(&crate::config::process_env)
    }
}

/// `bch+http://host:port` -> `http://host:port`.
pub fn parse_bch_url(url: &str) -> Result<String, &'static str> {
    let rest = url
        .trim()
        .strip_prefix(URL_SCHEME)
        .ok_or("MUJINA_BCH_URL must look like bch+http://<host>:<rpcport>")?;
    if rest.is_empty() || rest.contains('/') && !rest.ends_with('/') {
        return Err("MUJINA_BCH_URL must be bch+http://host:port");
    }
    Ok(format!("http://{}", rest.trim_end_matches('/')))
}

/// `http://host:port` (a trailing `/` is dropped). The port is required:
/// nodes have no RPC on port 80.
pub fn parse_http_url(url: &str) -> Result<String, &'static str> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or("must look like http://<host>:<rpcport>")?
        .trim_end_matches('/');
    let Some((host, port)) = rest.rsplit_once(':') else {
        return Err("needs the RPC port: http://<host>:<rpcport>");
    };
    if host.is_empty() || host.contains('/') {
        return Err("must look like http://<host>:<rpcport>");
    }
    if port.parse::<u16>().map_or(true, |p| p == 0) {
        return Err("the RPC port must be a number from 1 to 65535");
    }
    Ok(format!("http://{rest}"))
}

// ---------------------------------------------------------------------------
// Stats: GET /api/v0/bch (BCH); the BTC RPC link's are part of GET /api/v0/node
// ---------------------------------------------------------------------------

/// What a getblocktemplate source is doing.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct GbtStats {
    /// Node answers and supplies work.
    pub connected: bool,
    /// One-line state: "mining", "node syncing", "node unreachable", ...
    pub status: String,
    pub rpc_url: String,
    /// Node's user agent, e.g. "/Bitcoin Cash Node:29.2.1(EB32.0)/".
    pub node_version: String,
    pub chain: String,
    /// Node is in initial block download.
    pub syncing: bool,
    /// Verification progress 0..1 while syncing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_blocks: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_headers: Option<u64>,
    pub payout_address: String,
    pub coinbase_tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mining_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_reward_sats: Option<u64>,
    /// Transactions in the current template (exact: GBT lists them).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_txs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_fees_sats: Option<u64>,
    pub templates: u64,
    pub new_tips: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_template_at: Option<u64>,
    /// New block on the node -> new work handed to the scheduler, microseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tip_to_work_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_difficulty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_difficulty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_check_us: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_check_avg_us: Option<f64>,
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub shares_stale: u64,
    pub best_share_difficulty: f64,
    pub blocks_found: u64,
    pub blocks: Vec<FoundBlock>,
    /// Why the last submitted block was refused, if it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reject: Option<String>,
    pub sessions: u64,
    /// Hashrate the scheduler currently routes here (boards on this chain).
    pub allocated_hashrate: u64,
}

/// Bitcoin Cash settings, for backwards compatibility with earlier names.
pub type BchStats = GbtStats;

static BCH_STATS: OnceLock<Arc<Mutex<Option<GbtStats>>>> = OnceLock::new();
static BTC_STATS: OnceLock<Arc<Mutex<Option<GbtStats>>>> = OnceLock::new();

fn slot(coin: Coin) -> &'static Arc<Mutex<Option<GbtStats>>> {
    match coin {
        Coin::Btc => BTC_STATS.get_or_init(Default::default),
        Coin::Bch => BCH_STATS.get_or_init(Default::default),
    }
}

/// Stats of the Bitcoin Cash source, or `None` when BCH mining is off.
pub fn stats_snapshot() -> Option<GbtStats> {
    coin_snapshot(Coin::Bch)
}

/// Stats of one chain's getblocktemplate source, if it runs.
pub fn coin_snapshot(coin: Coin) -> Option<GbtStats> {
    slot(coin).lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Forget a chain's stats (its source was removed).
pub fn clear_stats(coin: Coin) {
    *slot(coin).lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn with_stats(coin: Coin, f: impl FnOnce(&mut GbtStats)) {
    let mut g = slot(coin).lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(GbtStats::default));
}

// ---------------------------------------------------------------------------
// RPC
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum RpcError {
    /// Could not reach the node, or the call timed out.
    Transport(String, bool),
    /// The node answered with an error.
    Node(i64, String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Transport(m, _) => write!(f, "{m}"),
            RpcError::Node(c, m) => write!(f, "{m} (code {c})"),
        }
    }
}

#[derive(Clone)]
struct Rpc {
    http: reqwest::Client,
    url: String,
    cookie: Option<PathBuf>,
    user: Option<String>,
    password: Option<String>,
}

impl Rpc {
    fn new(cfg: &GbtConfig) -> Result<Self> {
        Ok(Self {
            // Local node: never through an HTTP proxy from the environment.
            // No idle keep-alive connections: the node closes them after
            // -rpcservertimeout (30 s), and reusing one just as it closes
            // fails the call ("error sending request") and ended the
            // session, which leaves its open long-poll stuck in the node.
            http: reqwest::Client::builder()
                .no_proxy()
                .pool_max_idle_per_host(0)
                .build()?,
            url: cfg.rpc_url.clone(),
            cookie: cfg.cookie.clone(),
            user: cfg.rpc_user.clone(),
            password: cfg.rpc_password.clone(),
        })
    }

    fn credentials(&self) -> Result<(String, String), RpcError> {
        if let Some(u) = &self.user {
            return Ok((u.clone(), self.password.clone().unwrap_or_default()));
        }
        let path = self
            .cookie
            .as_ref()
            .ok_or_else(|| RpcError::Transport("no RPC cookie or user set".into(), false))?;
        let text = std::fs::read_to_string(path).map_err(|e| {
            RpcError::Transport(
                format!("cannot read {} ({e}); is the node running, and may Mujina's user read its cookie?", path.display()),
                false,
            )
        })?;
        let (u, p) = text.trim().split_once(':').ok_or_else(|| {
            RpcError::Transport(format!("{} is not a cookie file", path.display()), false)
        })?;
        Ok((u.to_string(), p.to_string()))
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let (user, pass) = self.credentials()?;
        let body = json!({"jsonrpc": "1.0", "id": "mujina", "method": method, "params": params});
        let resp = self
            .http
            .post(&self.url)
            .basic_auth(user, Some(pass))
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| RpcError::Transport(format!("{method}: {e}"), e.is_timeout()))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(RpcError::Transport(
                format!("{method}: RPC login refused (stale cookie?)"),
                false,
            ));
        }
        let v: Value = resp.json().await.map_err(|e| {
            RpcError::Transport(
                format!("{method}: bad reply ({status}): {e}"),
                e.is_timeout(),
            )
        })?;
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            return Err(RpcError::Node(
                err.get("code").and_then(Value::as_i64).unwrap_or(0),
                err.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_string(),
            ));
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }
}

// ---------------------------------------------------------------------------
// Templates
// ---------------------------------------------------------------------------

/// The parts of a `getblocktemplate` answer this source uses.
#[derive(Debug, Clone)]
struct Gbt {
    height: u32,
    prev: BlockHash,
    bits: CompactTarget,
    version: u32,
    curtime: u32,
    mintime: u32,
    coinbase_value: u64,
    /// Transaction ids in block order, internal byte order.
    txids: Vec<[u8; 32]>,
    /// Raw transactions in block order.
    tx_data: Vec<Vec<u8>>,
    fees: u64,
    longpollid: Option<String>,
    /// BTC: the witness commitment output script from the template.
    witness_commitment: Option<ScriptBuf>,
}

fn parse_hash(s: &str) -> Result<[u8; 32]> {
    let mut b: [u8; 32] = hex::decode(s)?
        .try_into()
        .map_err(|_| anyhow!("'{s}' is not a 32-byte hash"))?;
    b.reverse(); // displayed big-endian, used little-endian
    Ok(b)
}

impl Gbt {
    fn parse(v: &Value) -> Result<Self> {
        let get_u = |k: &str| {
            v.get(k)
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("template has no '{k}'"))
        };
        let get_s = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("template has no '{k}'"))
        };
        let prev = BlockHash::from_byte_array(parse_hash(get_s("previousblockhash")?)?);
        let bits = u32::from_str_radix(get_s("bits")?, 16).map_err(|_| anyhow!("bad 'bits'"))?;
        let mut txids = Vec::new();
        let mut tx_data = Vec::new();
        let mut fees = 0u64;
        for tx in v
            .get("transactions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let data = tx
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("transaction without data"))?;
            let id = tx
                .get("txid")
                .or_else(|| tx.get("hash"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("transaction without txid"))?;
            txids.push(parse_hash(id)?);
            tx_data.push(hex::decode(data)?);
            fees += tx.get("fee").and_then(Value::as_u64).unwrap_or(0);
        }
        let curtime = get_u("curtime")? as u32;
        Ok(Self {
            height: get_u("height")? as u32,
            prev,
            bits: CompactTarget::from_consensus(bits),
            version: get_u("version")? as u32,
            curtime,
            mintime: v
                .get("mintime")
                .and_then(Value::as_u64)
                .map(|t| t as u32)
                .unwrap_or(curtime),
            coinbase_value: get_u("coinbasevalue")?,
            txids,
            tx_data,
            fees,
            longpollid: v
                .get("longpollid")
                .and_then(Value::as_str)
                .map(str::to_string),
            witness_commitment: match v.get("default_witness_commitment").and_then(Value::as_str) {
                Some(h) => Some(ScriptBuf::from_bytes(
                    hex::decode(h).map_err(|_| anyhow!("bad 'default_witness_commitment'"))?,
                )),
                None => None,
            },
        })
    }
}

/// Merkle branch for the coinbase (leaf 0) over `[coinbase, txids...]`.
fn coinbase_merkle_path(txids: &[[u8; 32]]) -> Vec<[u8; 32]> {
    let mut path = Vec::new();
    // Level with a hole at index 0 where the coinbase goes.
    let mut level: Vec<Option<[u8; 32]>> = std::iter::once(None)
        .chain(txids.iter().copied().map(Some))
        .collect();
    while level.len() > 1 {
        path.push(level[1].expect("only index 0 is unknown"));
        if level.len() % 2 == 1 {
            let last = *level.last().unwrap();
            level.push(last);
        }
        let mut next = vec![None];
        for pair in level[2..].chunks(2) {
            let (a, b) = (pair[0].unwrap(), pair[1].unwrap());
            let mut buf = [0u8; 64];
            buf[..32].copy_from_slice(&a);
            buf[32..].copy_from_slice(&b);
            next.push(Some(sha256d::Hash::hash(&buf).to_byte_array()));
        }
        level = next;
    }
    path
}

/// Fold a txid up a merkle branch.
pub(super) fn merkle_root(txid: [u8; 32], path: &[[u8; 32]]) -> TxMerkleNode {
    let mut h = txid;
    for b in path {
        let mut buf = [0u8; 64];
        buf[..32].copy_from_slice(&h);
        buf[32..].copy_from_slice(b);
        h = sha256d::Hash::hash(&buf).to_byte_array();
    }
    TxMerkleNode::from_byte_array(h)
}

/// BIP34 height push, as Bitcoin Core and Bitcoin Cash Node write it (`CScript() << height`).
fn bip34_push(height: u32) -> Vec<u8> {
    if height == 0 {
        return vec![0x00];
    }
    if height <= 16 {
        return vec![0x50 + height as u8];
    }
    let mut n = Vec::new();
    let mut v = height;
    while v > 0 {
        n.push((v & 0xff) as u8);
        v >>= 8;
    }
    if n.last().is_some_and(|b| b & 0x80 != 0) {
        n.push(0);
    }
    let mut out = vec![n.len() as u8];
    out.extend(n);
    out
}

/// A coinbase as BCH needs it: SRI always attaches a segwit witness; BCH has
/// no segwit, so serialize it without one.
pub(super) fn strip_witness(coinbase: &[u8]) -> Result<Vec<u8>> {
    let mut tx: Transaction =
        deserialize(coinbase).map_err(|e| anyhow!("coinbase does not parse: {e}"))?;
    for input in &mut tx.input {
        input.witness = Witness::new();
    }
    Ok(serialize(&tx))
}

pub(super) fn compact_size(n: u64) -> Vec<u8> {
    match n {
        0..=0xfc => vec![n as u8],
        0xfd..=0xffff => {
            let mut v = vec![0xfd];
            v.extend((n as u16).to_le_bytes());
            v
        }
        0x1_0000..=0xffff_ffff => {
            let mut v = vec![0xfe];
            v.extend((n as u32).to_le_bytes());
            v
        }
        _ => {
            let mut v = vec![0xff];
            v.extend(n.to_le_bytes());
            v
        }
    }
}

// ---------------------------------------------------------------------------
// The source
// ---------------------------------------------------------------------------

/// Kept per template id until it is too old to be mined on.
struct TemplateInfo {
    height: u32,
    value: u64,
    prev: BlockHash,
    bits: CompactTarget,
    merkle_path: Vec<[u8; 32]>,
    tx_data: Arc<Vec<Vec<u8>>>,
}

enum Feed {
    Template(Box<Gbt>),
    Syncing(Value),
    Lost(String),
}

enum Outcome {
    Shutdown,
    Disconnected,
}

struct Session {
    channel: ExtendedChannel,
    vardiff: VardiffState,
    tip: Option<ChainTip>,
    templates: std::collections::HashMap<u64, TemplateInfo>,
    next_template_id: u64,
    sequence: u32,
    /// Blocks handed to the node, waiting to show up as the new tip.
    submitted: Vec<(BlockHash, std::time::Instant)>,
    feed: mpsc::Receiver<Feed>,
    feed_cancel: CancellationToken,
}

/// Job source mining over a node's getblocktemplate.
pub struct GbtSource {
    config: GbtConfig,
    rpc: Rpc,
    payout: ExpectedPayout,
    event_tx: mpsc::Sender<SourceEvent>,
    command_rx: mpsc::Receiver<SourceCommand>,
    shutdown: CancellationToken,
    allocated: HashRate,
    settled_hashrate: Option<f32>,
    epoch: u64,
}

/// Earlier name.
pub type BchGbtSource = GbtSource;

impl GbtSource {
    pub fn new(
        config: GbtConfig,
        command_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        let payout = config.payout.expected();
        // Fail at startup, not at the first template, if the tag can't fit.
        Self::make_channel(&config, SEED_HASHRATE).map_err(|e| {
            anyhow!(
                "{} coinbase tag '{}' does not fit in the coinbase ({e}); shorten it",
                config.coin.ticker(),
                config.coinbase_tag
            )
        })?;
        with_stats(config.coin, |s| {
            s.rpc_url = config.rpc_url.clone();
            s.payout_address = config.payout.address.clone();
            s.coinbase_tag = config.coinbase_tag.clone();
            s.status = "starting".into();
        });
        Ok(Self {
            rpc: Rpc::new(&config)?,
            config,
            payout,
            event_tx,
            command_rx,
            shutdown,
            allocated: HashRate::default(),
            settled_hashrate: None,
            epoch: 0,
        })
    }

    pub fn name(&self) -> String {
        match self.config.coin {
            Coin::Bch => format!("bitcoin-cash-node ({})", self.config.rpc_url),
            Coin::Btc => format!("bitcoin-core-rpc ({})", self.config.rpc_url),
        }
    }

    fn make_channel(config: &GbtConfig, hashrate: f32) -> Result<ExtendedChannel> {
        let prefix = ExtranonceAllocator::new(vec![], 1 + ROLLABLE_EXTRANONCE, 256)
            .map_err(|e| anyhow!("{e:?}"))?
            .allocate_extended(ROLLABLE_EXTRANONCE as usize)
            .map_err(|e| anyhow!("{e:?}"))?;
        ExtendedChannel::new_for_pool(
            CHANNEL_ID,
            format!("{}/{}", config.coin.key(), config.payout.address),
            prefix,
            max_share_target(),
            hashrate,
            true,
            ROLLABLE_EXTRANONCE as u16,
            SHARE_BATCH_SIZE,
            config.shares_per_minute,
            config.coinbase_tag.clone(),
            None,
        )
        .map_err(|e| anyhow!("{e:?}"))
    }

    pub async fn run(mut self) -> Result<()> {
        info!(
            rpc = %self.config.rpc_url,
            address = %self.payout.address,
            tag = %self.config.coinbase_tag,
            coin = self.config.coin.ticker(),
            "Solo mining over the node's RPC (getblocktemplate); 100% of each block to the address"
        );
        let mut delay = INITIAL_RECONNECT_DELAY;
        loop {
            self.epoch += 1;
            let started = Instant::now();
            let outcome = self.session().await;
            match outcome {
                // Stopped (shutdown, or replaced by a new source): leave the
                // stats alone, a replacement may own them by now.
                Outcome::Shutdown => return Ok(()),
                Outcome::Disconnected => {
                    with_stats(self.config.coin, |s| s.connected = false);
                    let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                    if started.elapsed() >= STABLE_SESSION_THRESHOLD {
                        delay = INITIAL_RECONNECT_DELAY;
                    }
                    if self.sleep_handling_commands(delay).await {
                        return Ok(());
                    }
                    delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                }
            }
        }
    }

    /// Wait, but keep taking the scheduler's commands so its channel never
    /// fills while the node is away. `true` on shutdown.
    async fn sleep_handling_commands(&mut self, d: Duration) -> bool {
        let until = Instant::now() + d;
        loop {
            tokio::select! {
                _ = time::sleep_until(until) => return false,
                _ = self.shutdown.cancelled() => return true,
                Some(cmd) = self.command_rx.recv() => {
                    if let SourceCommand::UpdateHashRate(r) = cmd {
                        self.set_allocation(r, None);
                    }
                    // A share here belongs to no live job; nothing to do.
                }
            }
        }
    }

    fn set_allocation(&mut self, rate: HashRate, channel: Option<&mut ExtendedChannel>) {
        let was_zero = self.allocated.is_zero();
        self.allocated = rate;
        with_stats(self.config.coin, |s| s.allocated_hashrate = u64::from(rate));
        // A board just moved onto this chain: size the share target for it now
        // instead of letting vardiff climb from an idle channel's minimum.
        if was_zero
            && !rate.is_zero()
            && let Some(ch) = channel
        {
            let h = f64::from(rate) as f32;
            if ch.update_channel(h, None).is_ok() {
                debug!(
                    hashrate_ths = format!("{:.2}", h as f64 / 1e12),
                    coin = self.config.coin.ticker(),
                    "Share target sized for the boards now mining it"
                );
            }
        }
    }

    /// Check the node, then mine until something ends the session.
    async fn session(&mut self) -> Outcome {
        with_stats(self.config.coin, |s| s.sessions += 1);
        // Who is this, and which chain?
        let net = match self
            .rpc
            .call("getnetworkinfo", json!([]), RPC_TIMEOUT)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                with_stats(self.config.coin, |s| {
                    s.status = format!("node unreachable: {e}")
                });
                debug!(error = %e, node = self.config.coin.node_name(), "Node not reachable");
                return Outcome::Disconnected;
            }
        };
        let agent = net
            .get("subversion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        with_stats(self.config.coin, |s| s.node_version = agent.clone());
        if !self.config.allow_any_node && !self.config.coin.agent_matches(&agent) {
            error!(agent = %agent, expected = self.config.coin.node_name(),
                   "The node is not the expected software; not mining {} on it", self.config.coin.ticker());
            with_stats(self.config.coin, |s| {
                s.status = format!(
                    "refused: node is '{agent}', not {}",
                    self.config.coin.node_name()
                )
            });
            return Outcome::Disconnected;
        }
        let info = match self
            .rpc
            .call("getblockchaininfo", json!([]), RPC_TIMEOUT)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                with_stats(self.config.coin, |s| s.status = format!("node error: {e}"));
                return Outcome::Disconnected;
            }
        };
        let chain = info
            .get("chain")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        with_stats(self.config.coin, |s| s.chain = chain.clone());
        if let Err(e) = self.config.payout.check_chain(&chain) {
            error!(chain = %chain, address = %self.payout.address, error = %e,
                   "Payout address is not for the node's chain; not mining {}", self.config.coin.ticker());
            with_stats(self.config.coin, |s| s.status = format!("refused: {e}"));
            return Outcome::Disconnected;
        }
        self.record_sync(&info);
        if info
            .get("initialblockdownload")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            // Not an error: wait for the sync without backing off.
            if self.wait_for_sync().await.is_none() {
                return Outcome::Shutdown;
            }
        }

        let hashrate = self
            .settled_hashrate
            .unwrap_or_else(|| (f64::from(self.allocated) as f32).max(SEED_HASHRATE));
        let channel = match Self::make_channel(&self.config, hashrate) {
            Ok(c) => c,
            Err(e) => {
                error!(error = %e, coin = self.config.coin.ticker(), "Could not set up the mining channel");
                return Outcome::Disconnected;
            }
        };
        let (feed_tx, feed_rx) = mpsc::channel(8);
        let feed_cancel = CancellationToken::new();
        tokio::spawn(template_feed(
            self.rpc.clone(),
            feed_tx,
            feed_cancel.clone(),
            self.config.refresh,
            self.config.coin,
        ));
        let mut s = Session {
            channel,
            vardiff: match VardiffState::new() {
                Ok(v) => v,
                Err(e) => {
                    error!(error = ?e, "vardiff");
                    return Outcome::Disconnected;
                }
            },
            tip: None,
            templates: Default::default(),
            next_template_id: 1,
            sequence: 0,
            submitted: Vec::new(),
            feed: feed_rx,
            feed_cancel,
        };
        info!(agent = %agent, chain = %chain, "Connected to {} over RPC", self.config.coin.node_name());
        let outcome = self.drive(&mut s).await;
        s.feed_cancel.cancel();
        let acct = s.channel.get_share_accounting();
        info!(
            accepted = acct.get_shares_accepted(),
            blocks = acct.get_blocks_found(),
            coin = self.config.coin.ticker(),
            "RPC mining session ended"
        );
        outcome
    }

    fn record_sync(&self, info: &Value) {
        let syncing = info
            .get("initialblockdownload")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        with_stats(self.config.coin, |s| {
            s.syncing = syncing;
            s.sync_progress = info.get("verificationprogress").and_then(Value::as_f64);
            s.node_blocks = info.get("blocks").and_then(Value::as_u64);
            s.node_headers = info.get("headers").and_then(Value::as_u64);
            if syncing {
                s.status = format!(
                    "node syncing ({:.1}%)",
                    s.sync_progress.unwrap_or(0.0) * 100.0
                );
            }
        });
    }

    /// Poll a syncing node until it is ready. `None` on shutdown.
    async fn wait_for_sync(&mut self) -> Option<()> {
        info!(
            "{} is still syncing; {} mining starts when it is done",
            self.config.coin.node_name(),
            self.config.coin.ticker()
        );
        loop {
            if self.sleep_handling_commands(SYNC_POLL).await {
                return None;
            }
            match self
                .rpc
                .call("getblockchaininfo", json!([]), RPC_TIMEOUT)
                .await
            {
                Ok(info) => {
                    self.record_sync(&info);
                    if !info
                        .get("initialblockdownload")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                    {
                        info!("{} finished syncing", self.config.coin.node_name());
                        return Some(());
                    }
                }
                Err(e) => {
                    with_stats(self.config.coin, |s| {
                        s.status = format!("node unreachable: {e}")
                    });
                }
            }
        }
    }

    async fn drive(&mut self, s: &mut Session) -> Outcome {
        let mut vardiff_tick = time::interval(VARDIFF_INTERVAL);
        vardiff_tick.tick().await;
        let mut have_work = false;
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return Outcome::Shutdown,

                msg = s.feed.recv() => match msg {
                    Some(Feed::Template(gbt)) => {
                        match self.on_template(s, *gbt).await {
                            Ok(true) if !have_work => {
                                have_work = true;
                                with_stats(self.config.coin, |st| { st.connected = true; st.status = "mining".into(); st.syncing = false; });
                                info!("{} is supplying work over RPC", self.config.coin.node_name());
                            }
                            Ok(_) => {}
                            Err(o) => return o,
                        }
                    }
                    Some(Feed::Syncing(info)) => {
                        self.record_sync(&info);
                        warn!("{} went back to syncing; pausing {} work", self.config.coin.node_name(), self.config.coin.ticker());
                        return Outcome::Disconnected;
                    }
                    Some(Feed::Lost(e)) => {
                        // -9: the node has no peers yet (just started, or offline).
                        let status = if e.contains("code -9") {
                            "node has no peers yet".to_string()
                        } else {
                            format!("node error: {e}")
                        };
                        warn!(error = %e, "{} is not supplying work", self.config.coin.node_name());
                        with_stats(self.config.coin, |st| st.status = status);
                        return Outcome::Disconnected;
                    }
                    None => return Outcome::Disconnected,
                },

                Some(cmd) = self.command_rx.recv() => {
                    match cmd {
                        SourceCommand::SubmitShare(share) => {
                            if let Some(o) = self.on_share(s, share).await {
                                return o;
                            }
                        }
                        SourceCommand::UpdateHashRate(rate) => {
                            let was_zero = self.allocated.is_zero();
                            self.set_allocation(rate, Some(&mut s.channel));
                            // Boards just arrived: re-issue the current job with
                            // a share target sized for them, rather than wait
                            // for the next template.
                            if was_zero && !rate.is_zero()
                                && let Some(job) = s.channel.get_active_job().cloned()
                                && let Err(o) = self.issue(s, &job, false).await
                            {
                                return o;
                            }
                        }
                    }
                }

                _ = vardiff_tick.tick() => {
                    // An idle channel (no board on this chain) would only walk its
                    // difficulty down; leave it until there is hashrate.
                    if self.allocated.is_zero() {
                        continue;
                    }
                    if let Some(adj) = run_vardiff(&mut s.channel, &mut s.vardiff) {
                        self.settled_hashrate = Some(adj.hashrate);
                        with_stats(self.config.coin, |st| st.share_difficulty = Some(adj.new_difficulty));
                        info!(
                            from = fmt_difficulty_f64(adj.old_difficulty),
                            to = fmt_difficulty_f64(adj.new_difficulty),
                            hashrate_ths = format!("{:.2}", adj.hashrate as f64 / 1e12),
                            coin = self.config.coin.ticker(),
                            "Share difficulty adjusted to the measured share rate (from the next job)"
                        );
                    }
                }
            }
        }
    }

    /// Returns `Ok(true)` when work was handed to the scheduler.
    async fn on_template(&mut self, s: &mut Session, g: Gbt) -> Result<bool, Outcome> {
        let received = std::time::Instant::now();
        let new_tip = s.tip.map(|t| t.prev_hash) != Some(g.prev);
        let template_id = s.next_template_id;
        s.next_template_id += 1;
        let merkle_path = coinbase_merkle_path(&g.txids);
        let prefix = bip34_push(g.height);

        // BTC: the witness commitment rides as an extra coinbase output, as
        // in the templates Core sends over IPC.
        let (extra_count, extra_outputs) = match (&g.witness_commitment, self.config.coin.segwit())
        {
            (Some(script), true) => (
                1u32,
                serialize(&TxOut {
                    value: Amount::ZERO,
                    script_pubkey: script.clone(),
                }),
            ),
            _ => (0u32, Vec::new()),
        };
        let template = NewTemplateOwned {
            template_id,
            future_template: new_tip,
            version: g.version,
            coinbase_tx_version: 2,
            coinbase_prefix: B0255Owned::try_from(prefix).map_err(|_| Outcome::Disconnected)?,
            coinbase_tx_input_sequence: u32::MAX,
            coinbase_tx_value_remaining: g.coinbase_value,
            coinbase_tx_outputs_count: extra_count,
            coinbase_tx_outputs: B064KOwned::try_from(extra_outputs)
                .map_err(|_| Outcome::Disconnected)?,
            coinbase_tx_locktime: 0,
            merkle_path: Seq0255Owned::new(
                merkle_path.iter().map(|h| U256Owned::from(*h)).collect(),
            )
            .map_err(|_| {
                error!("Template merkle path too long");
                Outcome::Disconnected
            })?,
        };
        debug_assert_eq!(bip34_height(&bip34_push(g.height)), Some(g.height));
        let outputs = vec![TxOut {
            value: Amount::from_sat(g.coinbase_value),
            script_pubkey: self.payout.script.clone(),
        }];
        if let Err(e) = s.channel.on_new_template(template, outputs) {
            error!(error = ?e, "Could not build a job from {}'s template", self.config.coin.node_name());
            return Err(Outcome::Disconnected);
        }
        if s.templates.len() > 256 {
            let cutoff = template_id.saturating_sub(128);
            s.templates.retain(|id, _| *id >= cutoff);
        }
        s.templates.insert(
            template_id,
            TemplateInfo {
                height: g.height,
                value: g.coinbase_value,
                prev: g.prev,
                bits: g.bits,
                merkle_path,
                tx_data: Arc::new(g.tx_data),
            },
        );
        with_stats(self.config.coin, |st| {
            st.templates += 1;
            st.last_template_at = Some(unix_now());
            st.template_reward_sats = Some(g.coinbase_value);
            st.template_txs = Some(g.txids.len());
            st.template_fees_sats = Some(g.fees);
            st.mining_height = Some(g.height);
        });

        if new_tip {
            let target = Target::from_compact(g.bits);
            let header_time = g.curtime.max(g.mintime);
            let p = SetNewPrevHashOwned {
                template_id,
                prev_hash: U256Owned::from(g.prev.to_byte_array()),
                header_timestamp: header_time,
                n_bits: g.bits.to_consensus(),
                target: U256Owned::from(target.to_le_bytes()),
            };
            if let Err(e) = s.channel.on_set_new_prev_hash(p) {
                error!(error = ?e, coin = self.config.coin.ticker(), "Could not activate the job for the new tip");
                return Err(Outcome::Disconnected);
            }
            s.tip = Some(ChainTip {
                prev_hash: g.prev,
                nbits: g.bits,
                min_ntime: header_time,
            });
            if let Some(i) = s.submitted.iter().position(|(h, _)| *h == g.prev) {
                let (_, at) = s.submitted.remove(i);
                let ms = at.elapsed().as_secs_f64() * 1000.0;
                info!(hash = %g.prev, after_ms = format!("{ms:.1}"), "Our block is now the chain tip");
                with_stats(self.config.coin, |st| {
                    if let Some(b) = st.blocks.iter_mut().find(|b| b.hash == g.prev.to_string()) {
                        b.became_tip = true;
                        b.tip_after_ms = Some(ms);
                    }
                });
            }
            info!(
                prev_hash = %g.prev,
                height = g.height,
                txs = g.txids.len(),
                reward = format!("{:.8}", g.coinbase_value as f64 / 1e8),
                coin = self.config.coin.ticker(),
                "New block template"
            );
            with_stats(self.config.coin, |st| {
                st.new_tips += 1;
                st.tip = Some(g.prev.to_string());
                st.network_difficulty = Some(target.difficulty_float());
            });
        }

        let Some(job) = s.channel.get_active_job().cloned() else {
            return Ok(false);
        };
        self.issue(s, &job, new_tip).await?;
        if new_tip {
            with_stats(self.config.coin, |st| {
                st.tip_to_work_us = Some(received.elapsed().as_micros() as u64)
            });
        }
        Ok(true)
    }

    async fn issue(
        &mut self,
        s: &mut Session,
        job: &ExtendedJob,
        new_tip: bool,
    ) -> Result<(), Outcome> {
        let Some(tip) = s.tip else {
            return Ok(());
        };
        let mut pool_job = PoolJob::from_message(job.get_job_message());
        pool_job.min_ntime = job.get_min_ntime().or(Some(tip.min_ntime));
        let target = *s.channel.get_target();
        let mut template = match build_template(
            &pool_job,
            &tip,
            job.get_extranonce_prefix(),
            s.channel.get_rollable_extranonce_size() as usize,
            target,
        ) {
            Ok(t) => t,
            Err(e) => {
                error!(job_id = pool_job.job_id, error = %e, "Malformed job; not mining it");
                let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                return Ok(());
            }
        };
        if let Err(e) = verify_payout(&template, &self.payout) {
            error!(job_id = pool_job.job_id, error = %e, "Job does not pay the configured address; refusing it");
            let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
            return Ok(());
        }
        if let super::MerkleRootKind::Computed(m) = &template.merkle_root {
            let size = m.coinbase_prefix.len()
                + m.extranonce_prefix.len()
                + m.extranonce_range.width()
                + m.coinbase_suffix.len();
            if size < MIN_TX_SIZE {
                error!(
                    size,
                    "Coinbase would be under the 65-byte minimum; refusing the job"
                );
                let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                return Ok(());
            }
        }
        template.id = format!("{}:{}", self.epoch, pool_job.job_id);
        with_stats(self.config.coin, |st| {
            st.share_difficulty = Some(target.difficulty_float())
        });
        let event = if new_tip {
            SourceEvent::ReplaceJob(template)
        } else {
            SourceEvent::UpdateJob(template)
        };
        if self.event_tx.send(event).await.is_err() {
            return Err(Outcome::Shutdown);
        }
        Ok(())
    }

    async fn on_share(&mut self, s: &mut Session, share: Share) -> Option<Outcome> {
        let (epoch, job_id) = share.job_id.split_once(':')?;
        let (Ok(epoch), Ok(job_id)) = (epoch.parse::<u64>(), job_id.parse::<u32>()) else {
            return None;
        };
        if epoch != self.epoch {
            with_stats(self.config.coin, |st| st.shares_stale += 1);
            return None;
        }
        let rolled = extranonce_split(s.channel.get_rollable_extranonce_size() as usize).0;
        let mut extranonce = Vec::with_capacity(rolled);
        match &share.extranonce {
            Some(en2) => en2.extend_vec(&mut extranonce),
            None => extranonce.resize(rolled, 0),
        }
        s.sequence = s.sequence.wrapping_add(1);
        let submit = SubmitSharesExtendedOwned {
            channel_id: CHANNEL_ID,
            sequence_number: s.sequence,
            job_id,
            nonce: share.nonce,
            ntime: share.time,
            version: share.version.to_consensus() as u32,
            extranonce: extranonce.try_into().ok()?,
        };
        s.vardiff.increment_shares_since_last_update();
        let checking = std::time::Instant::now();
        let result = s.channel.validate_share(submit);
        let us = checking.elapsed().as_secs_f64() * 1e6;
        with_stats(self.config.coin, |st| {
            st.share_check_us = Some(us);
            st.share_check_avg_us = Some(st.share_check_avg_us.map_or(us, |a| a + (us - a) * 0.02));
        });
        match result {
            Ok(ShareValidationResult::Valid(_)) => {
                let acct = s.channel.get_share_accounting();
                if acct.get_shares_accepted() == 1 {
                    info!(
                        coin = self.config.coin.ticker(),
                        "First share checked and accepted"
                    );
                }
                let best = acct.get_best_diff();
                with_stats(self.config.coin, |st| {
                    st.shares_accepted += 1;
                    st.best_share_difficulty = st.best_share_difficulty.max(best);
                });
                None
            }
            Ok(ShareValidationResult::BlockFound(hash, template_id, coinbase)) => {
                let hash = BlockHash::from_byte_array(*hash.as_ref());
                // SRI's accounting leaves block shares out of its best.
                let diff = Target::from_le_bytes(hash.to_byte_array()).difficulty_float();
                with_stats(self.config.coin, |st| {
                    st.best_share_difficulty = st.best_share_difficulty.max(diff)
                });
                self.on_block(s, hash, template_id, coinbase, &share).await;
                None
            }
            Err(ShareValidationError::Stale(_)) => {
                with_stats(self.config.coin, |st| st.shares_stale += 1);
                None
            }
            Err(ShareValidationError::SeenSharesBudgetExhausted) => Some(Outcome::Disconnected),
            Err(ShareValidationError::DoesNotMeetTarget(_)) => {
                with_stats(self.config.coin, |st| st.shares_rejected += 1);
                None
            }
            Err(e) => {
                with_stats(self.config.coin, |st| st.shares_rejected += 1);
                warn!(job_id, error = ?e, coin = self.config.coin.ticker(), "Share rejected");
                None
            }
        }
    }

    async fn on_block(
        &mut self,
        s: &mut Session,
        hash: BlockHash,
        template_id: Option<u64>,
        coinbase: Vec<u8>,
        share: &Share,
    ) {
        let Some(info) = template_id.and_then(|id| s.templates.get(&id)) else {
            error!(%hash, "Block found on a template no longer kept; cannot submit");
            return;
        };
        info!(%hash, height = info.height, reward = format!("{:.8}", info.value as f64 / 1e8),
              coin = self.config.coin.ticker(),
              "BLOCK FOUND! Submitting to {} over RPC", self.config.coin.node_name());
        let block = match assemble_block(info, &coinbase, share, hash, self.config.coin.segwit()) {
            Ok(b) => b,
            Err(e) => {
                error!(%hash, error = %e, "Could not assemble the block");
                return;
            }
        };
        let height = info.height;
        let reward = info.value;
        let hex_block = hex::encode(&block);
        if let Some(dir) = &self.config.solutions_dir {
            let path = dir.join(format!("{hash}.hex"));
            if let Err(e) =
                std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&path, &hex_block))
            {
                warn!(path = %path.display(), error = %e, "Could not save the block before submitting");
            }
        }
        let result = self
            .rpc
            .call("submitblock", json!([hex_block]), RPC_TIMEOUT)
            .await;
        let reject = match &result {
            Ok(Value::Null) => None,
            Ok(Value::String(r)) if r == "inconclusive" || r == "duplicate" => None,
            Ok(other) => Some(other.to_string()),
            Err(e) => Some(e.to_string()),
        };
        match &reject {
            None => info!(%hash, "{} accepted the block", self.config.coin.node_name()),
            Some(r) => {
                error!(%hash, reason = %r, "{} refused the block (saved in the solutions folder)", self.config.coin.node_name())
            }
        }
        s.submitted.push((hash, std::time::Instant::now()));
        if s.submitted.len() > MAX_BLOCKS_IN_STATS {
            s.submitted.remove(0);
        }
        with_stats(self.config.coin, |st| {
            st.blocks_found += 1;
            st.last_reject = reject.clone();
            st.blocks.insert(
                0,
                FoundBlock {
                    hash: hash.to_string(),
                    height: Some(height),
                    found_at: unix_now(),
                    reward_sats: reward,
                    became_tip: false,
                    tip_after_ms: None,
                },
            );
            st.blocks.truncate(MAX_BLOCKS_IN_STATS);
        });
    }
}

/// The full block for `submitblock`: header, coinbase (with its witness
/// reserve on BTC, without a witness on BCH), and the template's
/// transactions. The header is rebuilt from the share and checked against
/// the hash the channel computed.
fn assemble_block(
    info: &TemplateInfo,
    coinbase: &[u8],
    share: &Share,
    expected: BlockHash,
    segwit: bool,
) -> Result<Vec<u8>> {
    let stripped = strip_witness(coinbase)?;
    if stripped.len() < MIN_TX_SIZE {
        bail!(
            "coinbase is {} bytes, under the {MIN_TX_SIZE}-byte minimum",
            stripped.len()
        );
    }
    let txid = sha256d::Hash::hash(&stripped).to_byte_array();
    let coinbase = if segwit { coinbase.to_vec() } else { stripped };
    let header = Header {
        version: BlockVersion::from_consensus(share.version.to_consensus()),
        prev_blockhash: info.prev,
        merkle_root: merkle_root(txid, &info.merkle_path),
        time: share.time,
        bits: info.bits,
        nonce: share.nonce,
    };
    if header.block_hash() != expected {
        bail!(
            "rebuilt header hashes to {} but the share was {expected}",
            header.block_hash()
        );
    }
    let mut block = serialize(&header);
    block.extend(compact_size(1 + info.tx_data.len() as u64));
    block.extend(&coinbase);
    for tx in info.tx_data.iter() {
        block.extend(tx);
    }
    Ok(block)
}

/// Hand a full block to the node (`submitblock`). `Ok(None)` = accepted;
/// `Ok(Some(reason))` = the node's answer otherwise ("duplicate",
/// "inconclusive", or why it refused).
pub async fn submit_block(cfg: &GbtConfig, block: &[u8]) -> Result<Option<String>> {
    let rpc = Rpc::new(cfg)?;
    match rpc
        .call("submitblock", json!([hex::encode(block)]), RPC_TIMEOUT)
        .await
    {
        Ok(Value::Null) => Ok(None),
        Ok(Value::String(r)) => Ok(Some(r)),
        Ok(other) => Ok(Some(other.to_string())),
        Err(e) => Err(anyhow!("{e}")),
    }
}

/// Fetch templates: one long-poll kept open for a new block, and a plain
/// fresh template every `refresh` (mempool fees) next to it.
///
/// The long-poll is never abandoned while the session lasts. The node answers it
/// only on a new block, or once a minute has passed with mempool changes,
/// and holds one of its few RPC threads (4 by default) until then, even
/// after the client has given up. Re-issuing it on a short client timeout
/// would pile those up while the mempool is quiet and leave the node unable to
/// answer anything until the next block. Sends `Lost` and stops on failure.
async fn template_feed(
    rpc: Rpc,
    tx: mpsc::Sender<Feed>,
    cancel: CancellationToken,
    refresh: Duration,
    coin: Coin,
) {
    // First template: plain.
    let first = tokio::select! {
        r = rpc.call("getblocktemplate", coin.gbt_params(None), RPC_TIMEOUT) => r,
        _ = cancel.cancelled() => return,
    };
    let Some(mut longpoll) = forward(&rpc, &tx, first).await else {
        return;
    };
    loop {
        let lp = rpc.call(
            "getblocktemplate",
            coin.gbt_params(Some(&longpoll)),
            LONGPOLL_TIMEOUT,
        );
        tokio::pin!(lp);
        let mut tick = time::interval_at(Instant::now() + refresh, refresh);
        let res = loop {
            tokio::select! {
                r = &mut lp => break r,
                _ = tick.tick() => {
                    // Fresh fees; the long-poll stays open meanwhile.
                    let r = tokio::select! {
                        r = rpc.call("getblocktemplate", coin.gbt_params(None), RPC_TIMEOUT) => r,
                        _ = cancel.cancelled() => return,
                    };
                    if forward(&rpc, &tx, r).await.is_none() {
                        return;
                    }
                }
                _ = cancel.cancelled() => return,
            }
        };
        match res {
            // Quiet chain and mempool for a long time: ask again.
            Err(RpcError::Transport(_, true)) => continue,
            r => match forward(&rpc, &tx, r).await {
                Some(id) => longpoll = id,
                None => return,
            },
        }
    }
}

/// Hand one `getblocktemplate` answer to the source. `Some(longpollid)` to
/// carry on, `None` to stop (node lost or syncing, or the source is gone).
async fn forward(
    rpc: &Rpc,
    tx: &mpsc::Sender<Feed>,
    res: Result<Value, RpcError>,
) -> Option<String> {
    let mut id = None;
    let msg = match res {
        Ok(v) => match Gbt::parse(&v) {
            Ok(g) => {
                id = g.longpollid.clone();
                if id.is_none() {
                    Feed::Lost("template has no longpollid".into())
                } else {
                    Feed::Template(Box::new(g))
                }
            }
            Err(e) => Feed::Lost(format!("unusable template: {e}")),
        },
        // -10: "... is downloading blocks" (initial sync)
        Err(RpcError::Node(-10, _)) => {
            match rpc.call("getblockchaininfo", json!([]), RPC_TIMEOUT).await {
                Ok(info) => Feed::Syncing(info),
                Err(e) => Feed::Lost(e.to_string()),
            }
        }
        Err(e) => Feed::Lost(e.to_string()),
    };
    let stop = matches!(msg, Feed::Lost(_) | Feed::Syncing(_));
    if tx.send(msg).await.is_err() || stop {
        return None;
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url() {
        assert_eq!(
            parse_bch_url("bch+http://127.0.0.1:18443").unwrap(),
            "http://127.0.0.1:18443"
        );
        assert!(parse_bch_url("http://127.0.0.1:18443").is_err());
        assert!(parse_bch_url("bch+http://").is_err());
    }

    #[test]
    fn bip34_pushes_match_core() {
        assert_eq!(bip34_push(1), vec![0x51]);
        assert_eq!(bip34_push(16), vec![0x60]);
        assert_eq!(bip34_push(17), vec![0x01, 17]);
        assert_eq!(bip34_push(128), vec![0x02, 0x80, 0x00]);
        assert_eq!(bip34_push(974_820), vec![0x03, 0xe4, 0xdf, 0x0e]);
        for h in [1u32, 16, 17, 127, 128, 255, 256, 65_535, 974_820] {
            assert_eq!(bip34_height(&bip34_push(h)), Some(h), "height {h}");
        }
    }

    fn h(n: u8) -> [u8; 32] {
        [n; 32]
    }

    fn full_root(leaves: &[[u8; 32]]) -> [u8; 32] {
        let mut level = leaves.to_vec();
        while level.len() > 1 {
            if level.len() % 2 == 1 {
                level.push(*level.last().unwrap());
            }
            level = level
                .chunks(2)
                .map(|p| {
                    let mut b = [0u8; 64];
                    b[..32].copy_from_slice(&p[0]);
                    b[32..].copy_from_slice(&p[1]);
                    sha256d::Hash::hash(&b).to_byte_array()
                })
                .collect();
        }
        level[0]
    }

    #[test]
    fn coinbase_branch_reproduces_the_full_tree() {
        for n in 0..12u8 {
            let txids: Vec<[u8; 32]> = (1..=n).map(h).collect();
            let cb = h(200);
            let mut leaves = vec![cb];
            leaves.extend(&txids);
            let path = coinbase_merkle_path(&txids);
            assert_eq!(
                merkle_root(cb, &path).to_byte_array(),
                full_root(&leaves),
                "{n} transactions"
            );
        }
    }

    #[test]
    fn compact_sizes() {
        assert_eq!(compact_size(1), vec![1]);
        assert_eq!(compact_size(252), vec![252]);
        assert_eq!(compact_size(253), vec![0xfd, 253, 0]);
        assert_eq!(compact_size(70_000), vec![0xfe, 0x70, 0x11, 0x01, 0x00]);
    }

    #[test]
    fn witness_is_stripped() {
        // A segwit-serialized coinbase like the one SRI hands back.
        let tx = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::null(),
                script_sig: bitcoin::ScriptBuf::from_bytes(vec![0x03, 1, 2, 3, 0x04, 9, 9, 9, 9]),
                sequence: bitcoin::Sequence::MAX,
                witness: Witness::from(vec![vec![0u8; 32]]),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(312_500_000),
                script_pubkey: NodePayout::parse(
                    Coin::Bch,
                    "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
                )
                .unwrap()
                .script,
            }],
        };
        let with = serialize(&tx);
        let stripped = strip_witness(&with).unwrap();
        assert_eq!(
            stripped[4], 1,
            "input count right after the version, no 0x00 0x01 marker"
        );
        assert!(stripped.len() < with.len());
        // The txid is unchanged: it never covered the witness.
        assert_eq!(
            sha256d::Hash::hash(&stripped).to_byte_array(),
            tx.compute_txid().to_byte_array()
        );
    }

    #[test]
    fn btc_payouts_and_chains() {
        // BIP-173 example (P2WPKH) and BIP-350 example (P2TR).
        let p = NodePayout::parse(Coin::Btc, "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4").unwrap();
        assert!(p.check_chain("main").is_ok());
        assert!(p.check_chain("regtest").unwrap_err().contains("mainnet"));
        let t = NodePayout::parse(
            Coin::Btc,
            "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0",
        )
        .unwrap();
        assert_eq!(t.script.len(), 34);
        // BIP-173 testnet example.
        let tn =
            NodePayout::parse(Coin::Btc, "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx").unwrap();
        assert!(tn.check_chain("test").is_ok() && tn.check_chain("main").is_err());
        assert!(
            NodePayout::parse(
                Coin::Btc,
                "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a"
            )
            .unwrap_err()
            .contains("Bitcoin Cash")
        );
        assert!(NodePayout::parse(Coin::Btc, "").is_err());
        assert!(NodePayout::parse(Coin::Btc, "bc1qnotanaddress").is_err());
        let b = NodePayout::parse(
            Coin::Bch,
            "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
        )
        .unwrap();
        assert!(b.check_chain("main").is_ok() && b.check_chain("regtest").is_err());
        assert!(
            NodePayout::parse(Coin::Bch, "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4").is_err()
        );
    }

    #[test]
    fn node_software_is_told_apart() {
        assert!(Coin::Btc.agent_matches("/Satoshi:30.0.0/"));
        assert!(Coin::Btc.agent_matches("/Satoshi:29.1.0/Knots:20250305/"));
        assert!(!Coin::Btc.agent_matches("/Bitcoin Cash Node:29.0.0(EB32.0)/"));
        assert!(Coin::Bch.agent_matches("/Bitcoin Cash Node:29.0.0(EB32.0)/"));
        assert!(!Coin::Bch.agent_matches("/Satoshi:30.0.0/"));
    }

    #[test]
    fn rpc_urls() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:8332/").unwrap(),
            "http://127.0.0.1:8332"
        );
        assert_eq!(
            parse_http_url("http://198.51.100.7:8332").unwrap(),
            "http://198.51.100.7:8332"
        );
        assert!(parse_http_url("http://127.0.0.1").is_err());
        assert!(parse_http_url("https://127.0.0.1:8332").is_err());
        assert!(parse_http_url("http://127.0.0.1:0").is_err());
    }

    #[test]
    fn gbt_rules_follow_the_chain() {
        assert_eq!(Coin::Btc.gbt_params(None), json!([{"rules": ["segwit"]}]));
        assert_eq!(
            Coin::Btc.gbt_params(Some("x")),
            json!([{"rules": ["segwit"], "longpollid": "x"}])
        );
        assert_eq!(Coin::Bch.gbt_params(None), json!([]));
    }

    #[test]
    fn parses_a_core_template_with_its_witness_commitment() {
        let v = json!({
            "version": 536870912u64, "previousblockhash": "00000000000000000001a0c7b5a6e5c2e2b1f0b9b8b7b6b5b4b3b2b1b0afaeab",
            "transactions": [{"data": "02000000000101", "txid": "bb".repeat(32), "hash": "cc".repeat(32), "fee": 900, "weight": 400}],
            "coinbasevalue": 312_500_900u64, "longpollid": "lp", "mintime": 1_700_000_000u64,
            "curtime": 1_700_000_100u64, "bits": "17034219", "height": 925_000u64,
            "default_witness_commitment": "6a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf9"
        });
        let g = Gbt::parse(&v).unwrap();
        // The merkle tree uses txid, not the witness hash.
        assert_eq!(g.txids[0], [0xbb; 32]);
        let wc = g.witness_commitment.unwrap();
        assert_eq!(wc.as_bytes()[..6], [0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed]);
    }

    #[test]
    fn btc_blocks_keep_the_coinbase_witness() {
        let tx = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output: bitcoin::OutPoint::null(),
                script_sig: bitcoin::ScriptBuf::from_bytes(vec![0x03, 1, 2, 3, 0x04, 9, 9, 9, 9]),
                sequence: bitcoin::Sequence::MAX,
                witness: Witness::from(vec![vec![0u8; 32]]),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(312_500_000),
                script_pubkey: NodePayout::parse(
                    Coin::Btc,
                    "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
                )
                .unwrap()
                .script,
            }],
        };
        let cb = serialize(&tx);
        let txid = tx.compute_txid().to_byte_array();
        let info = TemplateInfo {
            height: 1,
            value: 0,
            prev: BlockHash::from_byte_array([7; 32]),
            bits: CompactTarget::from_consensus(0x207f_ffff),
            merkle_path: vec![],
            tx_data: Arc::new(vec![]),
        };
        let header = Header {
            version: BlockVersion::from_consensus(0x2000_0000),
            prev_blockhash: info.prev,
            merkle_root: TxMerkleNode::from_byte_array(txid),
            time: 5,
            bits: info.bits,
            nonce: 9,
        };
        let share = Share {
            job_id: "1:1".into(),
            nonce: 9,
            time: 5,
            version: header.version,
            extranonce: None,
        };
        let btc = assemble_block(&info, &cb, &share, header.block_hash(), true).unwrap();
        let bch = assemble_block(&info, &cb, &share, header.block_hash(), false).unwrap();
        assert_eq!(&btc[81..], &cb[..], "BTC keeps the segwit coinbase");
        assert!(bch.len() < btc.len(), "BCH drops the witness");
    }

    #[test]
    fn parses_a_bchn_template() {
        let v = json!({
            "version": 536870912u64, "previousblockhash": "00000000000000000137c5b6a68bfbaab02a5e8a1d1f2b4f1d0c6f2c5f3b2e11",
            "transactions": [{"data": "0100", "txid": "aa".repeat(32), "hash": "aa".repeat(32), "fee": 250}],
            "coinbasevalue": 312_500_250u64, "longpollid": "abc", "target": "00", "mintime": 1_700_000_000u64,
            "curtime": 1_700_000_100u64, "bits": "18034b7a", "height": 974_821u64
        });
        let g = Gbt::parse(&v).unwrap();
        assert_eq!(g.height, 974_821);
        assert_eq!(g.bits.to_consensus(), 0x1803_4b7a);
        assert_eq!(g.txids.len(), 1);
        assert_eq!(g.fees, 250);
        assert_eq!(
            g.prev.to_string(),
            "00000000000000000137c5b6a68bfbaab02a5e8a1d1f2b4f1d0c6f2c5f3b2e11"
        );
        assert_eq!(g.longpollid.as_deref(), Some("abc"));
    }
}
