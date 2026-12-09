//! Bitcoin Core IPC job source: solo mining straight from the node.
//!
//! Mujina talks to Bitcoin Core's Cap'n Proto mining interface over the
//! node's unix socket (`bitcoin-node -ipcbind=unix`) and builds its own work.
//! No pool process sits in between.
//!
//! # What does the work
//!
//! Nothing protocol-critical is new code. The two halves are the libraries
//! that pool_sv2 (sv2-apps v0.8.0) itself is built from, at the same versions:
//!
//! - **Talking to Core**: `bitcoin_core_sv2` 0.6.0, the crate pool_sv2 uses
//!   for its `[template_provider_type.BitcoinCoreIpc]` mode. It runs Core's
//!   `createNewBlock` / `waitNext` loop, pushes a new template the moment the
//!   tip changes, refreshes on mempool fee gains (`fee_threshold`, at most
//!   every `min_interval` seconds), and hands solved blocks back with
//!   `submitSolution`. It also writes every solved block to
//!   `<state dir>/btc-solutions/<hash>.dat` as a backup (never holding up
//!   the block).
//! - **Building the coinbase and checking shares**: the server-side
//!   `ExtendedChannel` from `channels_sv2` (via `stratum-core` 0.6.0), the
//!   same object pool_sv2 keeps for each miner. It assembles the coinbase
//!   (BIP34 height, `Sv2/<tag>//` signature, extranonce, payout output,
//!   witness commitment), validates every share, and recognises a share that
//!   meets the network target as a block.
//!
//! This module is glue: it feeds Core's templates into the channel, turns
//! the channel's jobs into [`JobTemplate`]s with the same converter the
//! Stratum V2 source uses, and turns Mujina's shares into channel
//! submissions. A block is submitted to Core in-process the instant the
//! share is checked.
//!
//! # Payout
//!
//! The identity is the same string the pool used (`sri/solo/<address>/...`),
//! and 100% of the block reward goes to that address. Every job's coinbase
//! is checked against it before the boards see it, exactly as the Stratum
//! V2 source checks a pool's jobs.
//!
//! # Threads
//!
//! The capnp RPC client is `!Send`, so the Core side runs on its own thread
//! with a single-threaded runtime and a `LocalSet`, as in pool_sv2. The two
//! sides talk over unbounded channels carrying Template Distribution
//! messages. If Core goes away (restart, upgrade), the session ends, work is
//! cleared, and Mujina reconnects with backoff.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use bitcoin::{
    Amount, BlockHash, CompactTarget, ScriptBuf, Target, Transaction, TxIn, TxOut, Witness,
    absolute::LockTime, hashes::Hash, transaction::Version as TxVersion,
};
use bitcoin_core_sv2::runtime_api::{BitcoinCoreVersion, template_distribution_protocol};
use serde::Serialize;
use stratum_core::{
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
    parsers_sv2::TemplateDistributionOwned,
    template_distribution_sv2::{
        CoinbaseOutputConstraintsOwned, NewTemplateOwned, RequestTransactionDataOwned,
        SetNewPrevHashOwned, SubmitSolutionOwned,
    },
};
use tokio::sync::mpsc;
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use crate::stratum_v2::payout::{self, ExpectedPayout};
use crate::tracing::prelude::*;
use crate::types::HashRate;

use super::stratum_v2::{
    ChainTip, PoolJob, build_template, extranonce_split, fmt_difficulty, verify_payout,
};
use super::{Share, SourceCommand, SourceEvent};

/// URL scheme selecting this source: `ipc:///var/lib/bitcoind/node.sock`.
pub const URL_SCHEME: &str = "ipc://";

/// Extranonce bytes Mujina rolls. One more byte, the channel's index from
/// the allocator, sits in front of them.
const ROLLABLE_EXTRANONCE: u8 = 8;
/// The one channel this source keeps.
const CHANNEL_ID: u32 = 1;
/// Acknowledge every share; nothing is sent anywhere, it only drives counters.
const SHARE_BATCH_SIZE: usize = 1;

const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);
const STABLE_SESSION_THRESHOLD: Duration = Duration::from_secs(60);
/// How long to wait for Core's first template after connecting. Core
/// answers in well under a second once synced.
const FIRST_TEMPLATE_TIMEOUT: Duration = Duration::from_secs(120);
/// Recycle the IPC session if Core sends nothing this long. On mainnet the
/// mempool alone produces a template every few seconds; this only catches a
/// wedged connection.
const MAX_TEMPLATE_GAP: Duration = Duration::from_secs(30 * 60);
/// How long to wait for the Core thread to finish after cancelling it.
const THREAD_JOIN_TIMEOUT: Duration = Duration::from_secs(15);
/// How often the share difficulty is re-checked against the real share
/// rate, as pool_sv2's vardiff loop does.
const VARDIFF_INTERVAL: Duration = Duration::from_secs(60);

/// How long to wait at startup for a board's hashrate to size the first
/// share target. After that the source connects anyway, on standby: with
/// every board on another chain, Bitcoin still has to have work ready, or
/// a board moved here (or failing over here) would wait forever for work
/// that only arrives once a board is here.
const STANDBY_WAIT: Duration = Duration::from_secs(20);

/// Hashrate the first share target is sized for when no board mines
/// Bitcoin yet. Resized as soon as one arrives.
const STANDBY_SEED_HS: f32 = 1e12;
/// Found blocks kept in the stats.
const MAX_BLOCKS_IN_STATS: usize = 20;

// Safety margins pool_sv2 adds to the coinbase output constraints it sends
// Core (`stratum-apps/src/coinbase_output_constraints.rs`, sv2-apps
// v0.8.0): the largest standard output (p2tr) and the most sigops (p2pkh),
// so no address type can overflow the space Core reserves.
const CONSTRAINT_SIZE_MARGIN: u32 = 43;
const CONSTRAINT_SIGOPS_MARGIN: u16 = 4;

/// Configuration for the Bitcoin Core IPC source.
#[derive(Debug, Clone)]
pub struct BitcoinIpcConfig {
    /// `ipc://<absolute path to node.sock>`
    pub url: String,
    /// Payout identity: `sri/solo/<address>/<worker>`, `<address>` or
    /// `<address>.<worker>`. All of the reward goes to the address.
    pub user_identity: String,
    /// Written into the coinbase scriptSig as `Sv2/<tag>//`, like
    /// pool_sv2's `pool_signature`.
    pub coinbase_tag: String,
    /// Bitcoin Core major version, which selects the IPC schema. `None` =
    /// auto: asked of the node on every connect (v32 moved submitSolution, so
    /// the wrong schema would get work but have every found block refused).
    pub core_version: Option<u8>,
    /// Mempool fee gain, in sats, that makes Core send a fresher template.
    pub fee_threshold: u64,
    /// Minimum seconds between mempool-driven templates. A new tip is never
    /// delayed.
    pub min_interval: u8,
    /// Shares per minute to aim for (sets the share target; stats only).
    pub shares_per_minute: f32,
    /// When set (the Bitcoin Core link's "both" mode), every block found
    /// here is also assembled in full and sent on this channel, so it can be
    /// handed to Core over RPC as well (`submitblock`).
    pub block_copy: Option<mpsc::UnboundedSender<(BlockHash, Vec<u8>)>>,
}

impl BitcoinIpcConfig {
    /// Build from a URL and identity, taking the tuning knobs from the
    /// environment (all optional; defaults match pool_sv2's examples).
    pub fn from_env(url: String, user_identity: String) -> Result<Self> {
        Self::from_lookup(&crate::config::process_env, url, user_identity)
    }

    /// The same, from any settings lookup (the env file on a reload).
    pub fn from_lookup(
        get: &dyn Fn(&str) -> Option<String>,
        url: String,
        user_identity: String,
    ) -> Result<Self> {
        fn var<T: std::str::FromStr>(
            get: &dyn Fn(&str) -> Option<String>,
            name: &str,
            default: T,
        ) -> Result<T> {
            match get(name) {
                Some(v) => v
                    .parse()
                    .map_err(|_| anyhow!("{name}='{v}' is not a valid value")),
                None => Ok(default),
            }
        }
        Ok(Self {
            url,
            user_identity,
            coinbase_tag: get("MUJINA_BTC_COINBASE_TAG")
                .or_else(|| get("MUJINA_COINBASE_TAG"))
                .unwrap_or_default()
                .trim_matches('"')
                .to_string(),
            core_version: parse_core_version(get("MUJINA_BITCOIN_CORE_VERSION").as_deref())?,
            fee_threshold: var(get, "MUJINA_IPC_FEE_THRESHOLD", 100u64)?,
            min_interval: var(get, "MUJINA_IPC_MIN_INTERVAL", 5u8)?,
            shares_per_minute: var(get, "MUJINA_IPC_SHARES_PER_MINUTE", 18.0f32)?,
            block_copy: None,
        })
    }
}

/// Bitcoin Core major versions whose IPC schema this build was compiled
/// with. `mujina-minerd --supported-core-versions` prints these for the
/// update script.
pub fn supported_core_versions() -> Vec<u8> {
    (0..=u8::MAX)
        .filter(|v| BitcoinCoreVersion::try_from(*v).is_ok())
        .collect()
}

/// `MUJINA_BITCOIN_CORE_VERSION`: empty, unset or `auto` = detect on connect;
/// otherwise a Core major this build has a schema for.
fn parse_core_version(v: Option<&str>) -> Result<Option<u8>> {
    match v.map(str::trim) {
        None | Some("") => Ok(None),
        Some(a) if a.eq_ignore_ascii_case("auto") => Ok(None),
        Some(n) => {
            let major: u8 = n.parse().map_err(|_| {
                anyhow!("MUJINA_BITCOIN_CORE_VERSION='{n}' is not 'auto' or a Core major version")
            })?;
            BitcoinCoreVersion::try_from(major).map_err(|v| {
                anyhow!("Bitcoin Core v{v} is not supported over IPC by this build (supported: 30, 31, 32, or auto)")
            })?;
            Ok(Some(major))
        }
    }
}

/// Pick the IPC schema for this connection from the setting and what the node
/// answered to the v32 probe. Errors name the fix; mining on a mismatched
/// schema would lose every block it found.
fn choose_core_version(
    setting: Option<u8>,
    node_is_v32: bool,
) -> Result<BitcoinCoreVersion, String> {
    match (setting, node_is_v32) {
        (None, true) => Ok(BitcoinCoreVersion::V32X),
        (None, false) => Ok(BitcoinCoreVersion::V31X),
        (Some(32), true) => Ok(BitcoinCoreVersion::V32X),
        (Some(32), false) => Err(
            "Bitcoin Core is older than v32 but MUJINA_BITCOIN_CORE_VERSION=32; \
            not mining, since Core would refuse every block. Set it to auto (or 31)"
                .into(),
        ),
        (Some(v), true) => Err(format!(
            "Bitcoin Core is v32 or newer but MUJINA_BITCOIN_CORE_VERSION={v}; \
            not mining, since Core would refuse every block. Set it to auto (or 32)"
        )),
        (Some(v), false) => {
            BitcoinCoreVersion::try_from(v).map_err(|v| format!("unsupported Core v{v}"))
        }
    }
}

/// Whether `url` selects the Bitcoin Core IPC source.
pub fn is_ipc_url(url: &str) -> bool {
    url.trim().starts_with(URL_SCHEME)
}

/// Socket path from an `ipc://` URL. The path must be absolute, so the URL
/// has three slashes: `ipc:///var/lib/bitcoind/node.sock`.
pub fn parse_ipc_url(url: &str) -> Result<PathBuf, &'static str> {
    let path = url
        .trim()
        .strip_prefix(URL_SCHEME)
        .ok_or("Bitcoin Core IPC URL must start with ipc://")?;
    if path.is_empty() {
        return Err(
            "Bitcoin Core IPC URL needs the node's socket path, e.g. ipc:///var/lib/bitcoind/node.sock",
        );
    }
    if !path.starts_with('/') {
        return Err(
            "Bitcoin Core IPC socket path must be absolute: ipc:///path/to/node.sock (three slashes)",
        );
    }
    Ok(PathBuf::from(path))
}

/// The address all of the reward goes to, from the identity.
///
/// Donation identities make no sense without a pool to donate to, so they
/// are refused rather than quietly paying 100% to the address.
fn solo_payout(identity: &str) -> Result<ExpectedPayout> {
    if identity.trim().starts_with("sri/donate/") {
        bail!(
            "'{identity}' is a pool donation identity; mining to your own node needs sri/solo/<address>/<worker>"
        );
    }
    match payout::expected_payout(identity).map_err(|e| anyhow!(e))? {
        Some(p) => Ok(ExpectedPayout {
            min_percent: 100,
            ..p
        }),
        None => {
            bail!("identity '{identity}' names no payout address; use sri/solo/<address>/<worker>")
        }
    }
}

/// Size and sigops Core must reserve for our coinbase outputs, computed the
/// way pool_sv2 does (exact cost plus the p2tr / p2pkh margins).
fn coinbase_output_constraints(outputs: &[TxOut]) -> CoinbaseOutputConstraintsOwned {
    let size: u32 = outputs.iter().map(|o| o.size() as u32).sum();
    let dummy = Transaction {
        version: TxVersion::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: bitcoin::OutPoint::null(),
            script_sig: ScriptBuf::new(),
            sequence: bitcoin::Sequence::MAX,
            witness: Witness::from(vec![vec![0; 32]]),
        }],
        output: outputs.to_vec(),
    };
    let sigops = dummy.total_sigop_cost(|_| None) as u16;
    CoinbaseOutputConstraintsOwned {
        coinbase_output_max_additional_size: size + CONSTRAINT_SIZE_MARGIN,
        coinbase_output_max_additional_sigops: sigops + CONSTRAINT_SIGOPS_MARGIN,
    }
}

/// Block height from a template's coinbase scriptSig prefix (BIP34 push).
pub(super) fn bip34_height(script_sig_prefix: &[u8]) -> Option<u32> {
    let (&first, rest) = script_sig_prefix.split_first()?;
    match first {
        // OP_1..OP_16 (heights 1-16 on a fresh regtest chain).
        0x51..=0x60 => Some(u32::from(first - 0x50)),
        n @ 1..=4 if rest.len() >= n as usize => {
            let mut bytes = [0u8; 4];
            bytes[..n as usize].copy_from_slice(&rest[..n as usize]);
            Some(u32::from_le_bytes(bytes))
        }
        _ => None,
    }
}

pub(super) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Stats, served at GET /api/v0/node
// ---------------------------------------------------------------------------

/// A block this miner solved and handed to Bitcoin Core.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct FoundBlock {
    pub hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Unix seconds when the share was found.
    pub found_at: u64,
    /// Coinbase value (subsidy + fees) in sats.
    pub reward_sats: u64,
    /// Set once Core announced this block as its new chain tip.
    pub became_tip: bool,
    /// Milliseconds from handing the block to Core to Core announcing it
    /// as the new chain tip (validation and connection included).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tip_after_ms: Option<f64>,
}

/// What the direct-to-node source is doing. Replaces the numbers that used
/// to come from pool_sv2's monitoring API.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct NodeStats {
    /// IPC session to Core is up and has delivered work.
    pub connected: bool,
    pub socket: String,
    pub core_version: u8,
    pub payout_address: String,
    pub coinbase_tag: String,
    /// Height of the block being mined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mining_height: Option<u32>,
    /// Previous block hash (the current chain tip).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tip: Option<String>,
    /// Coinbase value of the current template (subsidy + fees), sats.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_reward_sats: Option<u64>,
    /// Transactions in the current template (from its merkle path, so a
    /// power-of-two bound: 2^(depth-1) < n <= 2^depth).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_merkle_depth: Option<usize>,
    /// Templates received from Core since start.
    pub templates: u64,
    /// Chain tip changes seen since start.
    pub new_tips: u64,
    /// Unix seconds of the last template from Core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_template_at: Option<u64>,
    /// Time from Core's new-tip message to the new work being handed to the
    /// scheduler, microseconds (last tip change).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tip_to_work_us: Option<u64>,
    /// Current share difficulty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_difficulty: Option<f64>,
    /// Network difficulty of the block being mined (from the tip's nBits).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_difficulty: Option<f64>,
    /// Time to check the last share against the job and the block
    /// target, microseconds. Shares are checked here, in Mujina; only a
    /// share that solves a block is handed to Core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_check_us: Option<f64>,
    /// Running average of `share_check_us` (about the last 50 shares).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_check_avg_us: Option<f64>,
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub shares_stale: u64,
    /// Best share difficulty seen since start.
    pub best_share_difficulty: f64,
    pub blocks_found: u64,
    /// Most recent found blocks, newest first.
    pub blocks: Vec<FoundBlock>,
    /// IPC sessions opened since start (1 = never reconnected).
    pub sessions: u64,
    /// How Mujina reaches Core: "ipc", "rpc" or "both".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub link: String,
    /// The path work comes from right now ("ipc" or "rpc").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub active_path: String,
    /// Switches between IPC and RPC ("both" mode).
    #[serde(default)]
    pub failovers: u64,
    /// Core's RPC address, when the RPC path is set up.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rpc_url: String,
    /// One line per path: "mining", "standby, has work", "no work: …".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_status: Option<String>,
    /// Node user agent (RPC path), e.g. "/Satoshi:30.0.0/".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub node_version: String,
    /// Node chain (RPC path), e.g. "main".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chain: String,
    /// One-line state.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
}

static STATS: OnceLock<Arc<Mutex<NodeStats>>> = OnceLock::new();

/// Stats of the IPC path, or `None` when it has never run. The API serves
/// [`super::core_link::node_snapshot`], which combines both paths.
pub fn stats_snapshot() -> Option<NodeStats> {
    STATS
        .get()
        .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

/// Forget the IPC path's stats (Bitcoin was turned off, or relinked).
pub fn clear_stats() {
    if let Some(s) = STATS.get() {
        *s.lock().unwrap_or_else(|e| e.into_inner()) = NodeStats::default();
    }
}

fn stats() -> &'static Arc<Mutex<NodeStats>> {
    STATS.get_or_init(|| Arc::new(Mutex::new(NodeStats::default())))
}

fn with_stats(f: impl FnOnce(&mut NodeStats)) {
    f(&mut stats().lock().unwrap_or_else(|e| e.into_inner()));
}

// ---------------------------------------------------------------------------
// The source
// ---------------------------------------------------------------------------

/// Job source mining directly against Bitcoin Core over IPC.
pub struct BitcoinIpcSource {
    config: BitcoinIpcConfig,
    socket: PathBuf,
    /// `None` = auto (see `BitcoinIpcConfig::core_version`).
    core_version: Option<u8>,
    payout: ExpectedPayout,
    event_tx: mpsc::Sender<SourceEvent>,
    command_rx: mpsc::Receiver<SourceCommand>,
    shutdown: CancellationToken,
    expected_hashrate: HashRate,
    /// Hashrate the share difficulty last settled on (vardiff). Carried into
    /// the next IPC session so a Core restart doesn't reset the difficulty to
    /// the boards' declared estimate.
    settled_hashrate: Option<f32>,
    /// Bumped per IPC session and prefixed to job ids, so a share that
    /// straggles in from a previous session can never be checked against a
    /// new session's job that happens to reuse its number.
    epoch: u64,
}

enum Outcome {
    Shutdown,
    Disconnected,
}

/// One IPC session: the Core thread plus the channel built on its templates.
struct Session {
    to_core: async_channel::Sender<TemplateDistributionOwned>,
    from_core: async_channel::Receiver<TemplateDistributionOwned>,
    cancel: CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
    channel: ExtendedChannel,
    tip: Option<ChainTip>,
    /// Template id -> (height, coinbase value), for the block log.
    templates: std::collections::HashMap<u64, (Option<u32>, u64)>,
    sequence: u32,
    /// Blocks handed to Core (and when), waiting to show up as the new tip.
    submitted: Vec<(BlockHash, std::time::Instant)>,
    /// Share-rate controller (SRI's, as used by pool_sv2).
    vardiff: VardiffState,
    /// Template id -> coinbase merkle path, to assemble a found block.
    merkle_paths: std::collections::HashMap<u64, Vec<[u8; 32]>>,
    /// Blocks submitted over IPC whose full copy is being assembled for
    /// [`BitcoinIpcConfig::block_copy`]: template id -> (hash, header, coinbase).
    copies: std::collections::HashMap<u64, (BlockHash, bitcoin::block::Header, Vec<u8>)>,
}

impl BitcoinIpcSource {
    /// Create the source. Configuration errors (bad URL, identity without
    /// an address, unsupported Core version) fail here, at startup.
    pub fn new(
        config: BitcoinIpcConfig,
        command_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        let socket = parse_ipc_url(&config.url).map_err(|e| anyhow!(e))?;
        // Checked when the config was read; detection happens per connect.
        let core_version = config.core_version;
        let payout = solo_payout(&config.user_identity)?;
        if !(0.1..=1000.0).contains(&config.shares_per_minute) {
            bail!(
                "MUJINA_IPC_SHARES_PER_MINUTE={} is out of range (0.1-1000)",
                config.shares_per_minute
            );
        }
        // Fail now, not at the first template, if the tag can't fit.
        ExtendedChannel::new_for_pool(
            CHANNEL_ID,
            config.user_identity.clone(),
            ExtranonceAllocator::new(vec![], 1 + ROLLABLE_EXTRANONCE, 256)
                .map_err(|e| anyhow!("{e:?}"))?
                .allocate_extended(ROLLABLE_EXTRANONCE as usize)
                .map_err(|e| anyhow!("{e:?}"))?,
            max_share_target(),
            1e12,
            true,
            ROLLABLE_EXTRANONCE as u16,
            SHARE_BATCH_SIZE,
            config.shares_per_minute,
            config.coinbase_tag.clone(),
            None,
        )
        .map_err(|e| {
            anyhow!(
                "coinbase tag '{}' does not fit in the coinbase ({e:?}); shorten MUJINA_COINBASE_TAG",
                config.coinbase_tag
            )
        })?;

        with_stats(|s| {
            s.socket = socket.display().to_string();
            s.core_version = config.core_version.unwrap_or(0);
            s.payout_address = payout.address.clone();
            s.coinbase_tag = config.coinbase_tag.clone();
        });

        Ok(Self {
            config,
            socket,
            core_version,
            payout,
            event_tx,
            command_rx,
            shutdown,
            expected_hashrate: HashRate::default(),
            settled_hashrate: None,
            epoch: 0,
        })
    }

    /// Display name for the source list.
    pub fn name(&self) -> String {
        format!("bitcoin-core-ipc ({})", self.socket.display())
    }

    /// Run until shutdown. Core restarts are survived by reconnecting.
    pub async fn run(mut self) -> Result<()> {
        info!(
            socket = %self.socket.display(),
            core = %self.config.core_version.map_or("auto".to_string(), |v| v.to_string()),
            address = %self.payout.address,
            tag = %self.config.coinbase_tag,
            "Solo mining direct to Bitcoin Core over IPC; 100% of each block to the address"
        );
        // The share target is sized from the boards' hashrate: give them a
        // moment to report it, then connect whether or not any mines here.
        let standby = time::sleep(STANDBY_WAIT);
        tokio::pin!(standby);
        loop {
            tokio::select! {
                Some(cmd) = self.command_rx.recv() => {
                    if let SourceCommand::UpdateHashRate(rate) = cmd {
                        self.expected_hashrate = rate;
                        if !rate.is_zero() { break; }
                    }
                }
                _ = &mut standby => {
                    info!("No board mines Bitcoin right now; connecting to Bitcoin Core anyway, so work is ready for a board moved or failing over here");
                    break;
                }
                _ = self.shutdown.cancelled() => return Ok(()),
            }
        }

        let mut delay = INITIAL_RECONNECT_DELAY;
        loop {
            self.epoch += 1;
            with_stats(|s| s.sessions += 1);
            let started = Instant::now();
            let outcome = self.session().await;
            match outcome {
                // Stopped (shutdown, or replaced): a replacement may own the
                // stats by now, so leave them.
                Outcome::Shutdown => return Ok(()),
                Outcome::Disconnected => {
                    with_stats(|s| s.connected = false);
                    let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                    if started.elapsed() >= STABLE_SESSION_THRESHOLD {
                        delay = INITIAL_RECONNECT_DELAY;
                    }
                    info!(
                        delay_secs = delay.as_secs(),
                        "Reconnecting to Bitcoin Core after delay"
                    );
                    tokio::select! {
                        _ = time::sleep(delay) => {}
                        _ = self.shutdown.cancelled() => return Ok(()),
                    }
                    delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                }
            }
        }
    }

    /// Start the Core thread, open the channel, and mine until something
    /// ends the session.
    async fn session(&mut self) -> Outcome {
        info!(socket = %self.socket.display(), "Connecting to Bitcoin Core IPC");
        let mut s = match self.open_session() {
            Ok(s) => s,
            Err(e) => {
                error!(error = %e, "Could not set up the mining channel");
                return Outcome::Disconnected;
            }
        };
        let outcome = self.drive(&mut s).await;

        // Stop the Core thread and wait for it, so its IPC objects are torn
        // down before a new session opens.
        s.cancel.cancel();
        s.to_core.close();
        if let Some(thread) = s.thread.take() {
            let joined = tokio::task::spawn_blocking(move || thread.join());
            match time::timeout(THREAD_JOIN_TIMEOUT, joined).await {
                Ok(Ok(Ok(()))) => debug!("Bitcoin Core IPC thread stopped"),
                Ok(_) => warn!("Bitcoin Core IPC thread ended abnormally"),
                Err(_) => warn!("Bitcoin Core IPC thread did not stop in time; leaving it"),
            }
        }
        let acct = s.channel.get_share_accounting();
        info!(
            accepted = acct.get_shares_accepted(),
            rejected = acct.get_rejected_shares_count(),
            blocks = acct.get_blocks_found(),
            "Bitcoin Core IPC session ended"
        );
        outcome
    }

    fn open_session(&self) -> Result<Session> {
        let (to_core, core_rx) = async_channel::unbounded::<TemplateDistributionOwned>();
        let (core_tx, from_core) = async_channel::unbounded::<TemplateDistributionOwned>();
        let cancel = CancellationToken::new();

        // Our outputs: the whole reward to the payout script. Core needs the
        // constraints before it builds the first template.
        let outputs = vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: self.payout.script.clone(),
        }];
        to_core
            .try_send(TemplateDistributionOwned::CoinbaseOutputConstraints(
                coinbase_output_constraints(&outputs),
            ))
            .map_err(|e| anyhow!("queueing coinbase constraints: {e}"))?;

        let thread = {
            let socket = self.socket.clone();
            let version = self.core_version;
            let fee_threshold = self.config.fee_threshold;
            let min_interval = self.config.min_interval;
            let cancel = cancel.clone();
            std::thread::Builder::new()
                .name("bitcoin-core-ipc".into())
                .spawn(move || {
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            error!(error = %e, "Could not start the Bitcoin Core IPC runtime");
                            cancel.cancel();
                            return;
                        }
                    };
                    let local = tokio::task::LocalSet::new();
                    local.block_on(&rt, async move {
                        // Which schema does this node speak? Asked on every
                        // connect, so a Core upgrade or rollback is followed.
                        let node_is_v32 = match bitcoin_core_sv2::unix_capnp::v32x::probe::has_v32_mining_interface(&socket).await {
                            Ok(v32) => v32,
                            Err(e) => {
                                error!(error = %e, socket = %socket.display(),
                                       "Could not connect to Bitcoin Core IPC (is bitcoind running with -ipcbind=unix?)");
                                cancel.cancel();
                                return;
                            }
                        };
                        let version = match choose_core_version(version, node_is_v32) {
                            Ok(v) => v,
                            Err(msg) => {
                                error!("{msg}");
                                cancel.cancel();
                                return;
                            }
                        };
                        info!(core_schema = version.as_major(),
                              detected = if node_is_v32 { "v32 or newer" } else { "older than v32" },
                              "Bitcoin Core IPC schema chosen");
                        with_stats(|s| s.core_version = version.as_major());
                        let mut tdp = match template_distribution_protocol::new(
                            version,
                            &socket,
                            fee_threshold,
                            min_interval,
                            core_rx,
                            core_tx,
                            cancel.clone(),
                        )
                        .await
                        {
                            Ok(tdp) => tdp,
                            Err(e) => {
                                error!(error = %e, socket = %socket.display(),
                                       "Could not connect to Bitcoin Core IPC (is bitcoind running with -ipcbind=unix?)");
                                cancel.cancel();
                                return;
                            }
                        };
                        // The backup copy of each solved block goes to
                        // Mujina's own folder; it may not write in Core's.
                        tdp.set_solutions_dir(crate::config::state_dir().join("btc-solutions"));
                        tdp.run().await;
                    });
                })?
        };

        let mut allocator = ExtranonceAllocator::new(vec![], 1 + ROLLABLE_EXTRANONCE, 256)
            .map_err(|e| anyhow!("extranonce allocator: {e:?}"))?;
        let prefix = allocator
            .allocate_extended(ROLLABLE_EXTRANONCE as usize)
            .map_err(|e| anyhow!("extranonce prefix: {e:?}"))?;
        // Start from where vardiff last settled; on first start, from the
        // boards' declared hashrate (vardiff corrects it within minutes).
        let hashrate = self
            .settled_hashrate
            .unwrap_or(if self.expected_hashrate.is_zero() {
                STANDBY_SEED_HS
            } else {
                f64::from(self.expected_hashrate) as f32
            });
        let channel = ExtendedChannel::new_for_pool(
            CHANNEL_ID,
            self.config.user_identity.clone(),
            prefix,
            max_share_target(),
            hashrate,
            true,
            ROLLABLE_EXTRANONCE as u16,
            SHARE_BATCH_SIZE,
            self.config.shares_per_minute,
            self.config.coinbase_tag.clone(),
            None,
        )
        .map_err(|e| anyhow!("extended channel: {e:?}"))?;
        info!(
            extranonce_prefix = %hex::encode(channel.get_extranonce_prefix()),
            rollable = channel.get_rollable_extranonce_size(),
            difficulty = fmt_difficulty(*channel.get_target()),
            "Mining channel ready"
        );

        Ok(Session {
            to_core,
            from_core,
            cancel,
            thread: Some(thread),
            channel,
            tip: None,
            templates: Default::default(),
            sequence: 0,
            submitted: Vec::new(),
            vardiff: VardiffState::new().map_err(|e| anyhow!("vardiff: {e:?}"))?,
            merkle_paths: Default::default(),
            copies: Default::default(),
        })
    }

    async fn drive(&mut self, s: &mut Session) -> Outcome {
        let gap = time::sleep(FIRST_TEMPLATE_TIMEOUT);
        tokio::pin!(gap);
        let mut have_work = false;
        let mut vardiff_tick = time::interval(VARDIFF_INTERVAL);
        vardiff_tick.tick().await;

        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return Outcome::Shutdown,

                _ = s.cancel.cancelled() => {
                    warn!("Lost the Bitcoin Core IPC connection");
                    return Outcome::Disconnected;
                }

                msg = s.from_core.recv() => match msg {
                    Ok(msg) => {
                        gap.as_mut().reset(Instant::now() + MAX_TEMPLATE_GAP);
                        match self.handle_core_message(s, msg).await {
                            Ok(true) if !have_work => {
                                have_work = true;
                                with_stats(|st| st.connected = true);
                                info!("Bitcoin Core is supplying work");
                            }
                            Ok(_) => {}
                            Err(o) => return o,
                        }
                    }
                    Err(_) => {
                        warn!("Bitcoin Core IPC thread stopped");
                        return Outcome::Disconnected;
                    }
                },

                Some(cmd) = self.command_rx.recv() => {
                    if let Some(o) = self.handle_command(s, cmd).await {
                        return o;
                    }
                }

                _ = vardiff_tick.tick() => {
                    // With no board here there are no shares to measure:
                    // vardiff would only walk the difficulty down (and log
                    // it every minute). Leave it until a board arrives.
                    if self.expected_hashrate.is_zero() {
                        continue;
                    }
                    if let Some(adj) = run_vardiff(&mut s.channel, &mut s.vardiff) {
                        self.settled_hashrate = Some(adj.hashrate);
                        with_stats(|st| st.share_difficulty = Some(adj.new_difficulty));
                        info!(
                            from = fmt_difficulty_f64(adj.old_difficulty),
                            to = fmt_difficulty_f64(adj.new_difficulty),
                            hashrate_ths = format!("{:.2}", adj.hashrate as f64 / 1e12),
                            "Share difficulty adjusted to the measured share rate (from the next job)"
                        );
                    }
                }

                _ = &mut gap => {
                    if have_work {
                        warn!(gap_mins = MAX_TEMPLATE_GAP.as_secs() / 60,
                              "No template from Bitcoin Core in a long time; reconnecting");
                    } else {
                        warn!(secs = FIRST_TEMPLATE_TIMEOUT.as_secs(),
                              "Bitcoin Core sent no template (still syncing?); reconnecting");
                    }
                    return Outcome::Disconnected;
                }
            }
        }
    }

    /// Returns `Ok(true)` when work was handed to the scheduler.
    async fn handle_core_message(
        &mut self,
        s: &mut Session,
        msg: TemplateDistributionOwned,
    ) -> Result<bool, Outcome> {
        match msg {
            TemplateDistributionOwned::NewTemplate(t) => {
                let future = t.future_template;
                self.on_new_template(s, t)?;
                // A future template waits for the SetNewPrevHash that
                // follows it. A current one is a mempool refresh on the same
                // tip: it becomes the active job right away, and shares on
                // the previous job stay valid.
                if future {
                    return Ok(false);
                }
                match s.channel.get_active_job().cloned() {
                    Some(job) => self.issue(s, &job, false).await.map(|_| true),
                    None => Ok(false),
                }
            }
            TemplateDistributionOwned::SetNewPrevHash(p) => {
                let received = std::time::Instant::now();
                self.on_set_new_prev_hash(s, p)?;
                let Some(job) = s.channel.get_active_job().cloned() else {
                    warn!("New tip but no job to activate; clearing work");
                    let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                    return Ok(false);
                };
                self.issue(s, &job, true).await?;
                let us = received.elapsed().as_micros() as u64;
                with_stats(|st| st.tip_to_work_us = Some(us));
                Ok(true)
            }
            TemplateDistributionOwned::RequestTransactionDataSuccess(r) => {
                self.on_block_copy(s, r.template_id, r.transaction_list.into_inner());
                Ok(false)
            }
            TemplateDistributionOwned::RequestTransactionDataError(e) => {
                s.copies.remove(&e.template_id);
                warn!(template_id = e.template_id, error = ?e.error_code,
                      "Could not fetch the block's transactions for the RPC copy (it was handed to Core over IPC)");
                Ok(false)
            }
            other => {
                debug!(message = %other, "Ignoring message from Bitcoin Core runtime");
                Ok(false)
            }
        }
    }

    fn on_new_template(&mut self, s: &mut Session, t: NewTemplateOwned) -> Result<(), Outcome> {
        let height = bip34_height(t.coinbase_prefix.as_bytes());
        let value = t.coinbase_tx_value_remaining;
        debug!(
            template_id = t.template_id,
            future = t.future_template,
            height = ?height,
            reward_sats = value,
            "Template from Bitcoin Core"
        );
        with_stats(|st| {
            st.templates += 1;
            st.last_template_at = Some(unix_now());
            if !t.future_template {
                st.template_reward_sats = Some(value);
                st.template_merkle_depth = Some(t.merkle_path.len());
                st.mining_height = height.or(st.mining_height);
            }
        });
        // Bound the bookkeeping; templates older than a handful of tips are
        // never submitted against.
        if s.templates.len() > 512 {
            let cutoff = t.template_id.saturating_sub(256);
            s.templates.retain(|id, _| *id >= cutoff);
        }
        s.templates.insert(t.template_id, (height, value));
        if self.config.block_copy.is_some() {
            if s.merkle_paths.len() > 512 {
                let cutoff = t.template_id.saturating_sub(256);
                s.merkle_paths.retain(|id, _| *id >= cutoff);
            }
            s.merkle_paths.insert(
                t.template_id,
                t.merkle_path
                    .clone()
                    .into_inner()
                    .iter()
                    .map(|h| h.to_array())
                    .collect(),
            );
        }
        self.build_jobs(s, t)
    }

    /// Hand a template to the channel.
    fn build_jobs(&mut self, s: &mut Session, t: NewTemplateOwned) -> Result<(), Outcome> {
        let value = t.coinbase_tx_value_remaining;
        let outputs = vec![TxOut {
            value: Amount::from_sat(value),
            script_pubkey: self.payout.script.clone(),
        }];
        let future = t.future_template;
        if let Err(e) = s.channel.on_new_template(t, outputs) {
            error!(error = ?e, future, "Could not build a job from Core's template");
            return Err(Outcome::Disconnected);
        }
        Ok(())
    }

    fn on_set_new_prev_hash(
        &mut self,
        s: &mut Session,
        p: SetNewPrevHashOwned,
    ) -> Result<(), Outcome> {
        let prev_hash = BlockHash::from_byte_array(p.prev_hash.to_array());
        let tip = ChainTip {
            prev_hash,
            nbits: CompactTarget::from_consensus(p.n_bits),
            min_ntime: p.header_timestamp,
        };
        let network_difficulty = Target::from_compact(tip.nbits).difficulty_float();
        with_stats(|st| st.network_difficulty = Some(network_difficulty));
        let template = s.templates.get(&p.template_id).copied();
        if let Err(e) = s.channel.on_set_new_prev_hash(p) {
            error!(error = ?e, "Could not activate the job for the new tip");
            return Err(Outcome::Disconnected);
        }
        s.tip = Some(tip);

        if let Some(i) = s.submitted.iter().position(|(h, _)| *h == prev_hash) {
            let (_, handed_at) = s.submitted.remove(i);
            let ms = handed_at.elapsed().as_secs_f64() * 1000.0;
            info!(hash = %prev_hash, accepted_after_ms = format!("{ms:.1}"), "Our block is now Bitcoin Core's chain tip");
            with_stats(|st| {
                if let Some(b) = st
                    .blocks
                    .iter_mut()
                    .find(|b| b.hash == prev_hash.to_string())
                {
                    b.became_tip = true;
                    b.tip_after_ms = Some(ms);
                }
            });
        }

        let (height, value) = template.unwrap_or((None, 0));
        info!(
            prev_hash = %prev_hash,
            height = ?height,
            reward_btc = format!("{:.8}", value as f64 / 1e8),
            "New block template"
        );
        with_stats(|st| {
            st.new_tips += 1;
            st.tip = Some(prev_hash.to_string());
            st.mining_height = height.or(st.mining_height);
            if value > 0 {
                st.template_reward_sats = Some(value);
            }
        });
        Ok(())
    }

    /// Convert a channel job and hand it to the scheduler.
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
                // Stop hashing stale work and wait for the next template;
                // reconnecting would only fetch the same template again.
                error!(job_id = pool_job.job_id, error = %e, "Malformed job; not mining it");
                let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                return Ok(());
            }
        };
        // Same guard as for pool work: the coinbase must pay our address in
        // full before a single hash is spent on it.
        if let Err(e) = verify_payout(&template, &self.payout) {
            error!(job_id = pool_job.job_id, error = %e, "Job does not pay the configured address; refusing it");
            let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
            return Ok(());
        }
        template.id = format!("{}:{}", self.epoch, pool_job.job_id);
        with_stats(|st| st.share_difficulty = Some(target.difficulty_float()));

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

    async fn handle_command(&mut self, s: &mut Session, cmd: SourceCommand) -> Option<Outcome> {
        match cmd {
            SourceCommand::SubmitShare(share) => self.on_share(s, share).await,
            SourceCommand::UpdateHashRate(rate) => {
                // Seeds the first channel; after that the measured share
                // rate (vardiff) sets the difficulty -- except when boards
                // arrive on an idle channel: size the share target for them
                // now (from the next job) instead of from the standby seed.
                let was_idle = self.expected_hashrate.is_zero();
                self.expected_hashrate = rate;
                if was_idle && !rate.is_zero() {
                    let h = f64::from(rate) as f32;
                    if s.channel.update_channel(h, None).is_ok() {
                        if let Ok(v) = VardiffState::new() {
                            s.vardiff = v;
                        }
                        with_stats(|st| {
                            st.share_difficulty = Some(s.channel.get_target().difficulty_float())
                        });
                        info!(
                            hashrate_ths = format!("{:.2}", h as f64 / 1e12),
                            difficulty = fmt_difficulty(*s.channel.get_target()),
                            "A board is mining Bitcoin: share target sized for it (from the next job)"
                        );
                    }
                }
                None
            }
        }
    }

    async fn on_share(&mut self, s: &mut Session, share: Share) -> Option<Outcome> {
        let Some((epoch, job_id)) = share.job_id.split_once(':') else {
            debug!(job_id = %share.job_id, "Share for a job this source did not issue");
            return None;
        };
        let (Ok(epoch), Ok(job_id)) = (epoch.parse::<u64>(), job_id.parse::<u32>()) else {
            debug!(job_id = %share.job_id, "Share with an unparseable job id");
            return None;
        };
        if epoch != self.epoch {
            with_stats(|st| st.shares_stale += 1);
            debug!(job_id = %share.job_id, "Share from a previous Core session; dropped");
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
            extranonce: match extranonce.try_into() {
                Ok(x) => x,
                Err(_) => {
                    error!("Extranonce too long for a share");
                    return None;
                }
            },
        };

        // Every submission counts toward the share rate, as in pool_sv2.
        s.vardiff.increment_shares_since_last_update();
        let checking = std::time::Instant::now();
        let result = s.channel.validate_share(submit);
        let us = checking.elapsed().as_secs_f64() * 1e6;
        with_stats(|st| {
            st.share_check_us = Some(us);
            st.share_check_avg_us = Some(match st.share_check_avg_us {
                Some(avg) => avg + (us - avg) * 0.02,
                None => us,
            });
        });
        match result {
            Ok(ShareValidationResult::Valid(_)) => {
                let acct = s.channel.get_share_accounting();
                if acct.get_shares_accepted() == 1 {
                    info!("First share checked and accepted");
                }
                let best = acct.get_best_diff();
                with_stats(|st| {
                    st.shares_accepted += 1;
                    st.best_share_difficulty = st.best_share_difficulty.max(best);
                });
                None
            }
            Ok(ShareValidationResult::BlockFound(hash, template_id, coinbase)) => {
                let block_hash = BlockHash::from_byte_array(*hash.as_ref());
                self.on_block(s, block_hash, template_id, coinbase, &share)
                    .await
            }
            Err(ShareValidationError::Stale(_)) => {
                with_stats(|st| st.shares_stale += 1);
                debug!(job_id, "Stale share (tip moved)");
                None
            }
            Err(ShareValidationError::SeenSharesBudgetExhausted) => {
                warn!("Share bookkeeping is full for this tip; starting a fresh session");
                Some(Outcome::Disconnected)
            }
            Err(ShareValidationError::DoesNotMeetTarget(_)) => {
                // Shares found against a pre-retarget job at the old,
                // easier difficulty land here; nothing is wrong.
                with_stats(|st| st.shares_rejected += 1);
                debug!(job_id, "Share below the job's difficulty");
                None
            }
            Err(e) => {
                with_stats(|st| st.shares_rejected += 1);
                warn!(job_id, error = ?e, "Share rejected");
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
    ) -> Option<Outcome> {
        let Some(template_id) = template_id else {
            error!(%hash, "Block found on a job with no template; cannot submit");
            return None;
        };
        let (height, reward) = s.templates.get(&template_id).copied().unwrap_or((None, 0));
        info!(%hash, height = ?height, reward_btc = format!("{:.8}", reward as f64 / 1e8),
              "BLOCK FOUND! Submitting to Bitcoin Core");

        let coinbase_tx = match coinbase.try_into() {
            Ok(c) => c,
            Err(e) => {
                error!(%hash, error = ?e, "Coinbase too large to submit");
                return None;
            }
        };
        let solution = SubmitSolutionOwned {
            template_id,
            version: share.version.to_consensus() as u32,
            header_timestamp: share.time,
            header_nonce: share.nonce,
            coinbase_tx,
        };
        let coinbase_bytes = solution.coinbase_tx.to_owned_bytes();
        if let Err(e) = s
            .to_core
            .send(TemplateDistributionOwned::SubmitSolution(solution))
            .await
        {
            error!(%hash, error = %e, "Could not hand the block to Bitcoin Core; it is saved under <state dir>/btc-solutions only if the runtime got it");
            return Some(Outcome::Disconnected);
        }
        // "both" mode: fetch the transactions and hand a full copy to the
        // RPC path as well (after the IPC submit, so it costs it nothing).
        if self.config.block_copy.is_some()
            && let (Some(tip), Some(path)) = (s.tip, s.merkle_paths.get(&template_id))
        {
            let stripped = super::gbt::strip_witness(&coinbase_bytes).unwrap_or_default();
            let txid = bitcoin::hashes::sha256d::Hash::hash(&stripped).to_byte_array();
            let header = bitcoin::block::Header {
                version: bitcoin::block::Version::from_consensus(share.version.to_consensus()),
                prev_blockhash: tip.prev_hash,
                merkle_root: super::gbt::merkle_root(txid, path),
                time: share.time,
                bits: tip.nbits,
                nonce: share.nonce,
            };
            if header.block_hash() == hash {
                s.copies.insert(template_id, (hash, header, coinbase_bytes));
                let _ = s
                    .to_core
                    .send(TemplateDistributionOwned::RequestTransactionData(
                        RequestTransactionDataOwned { template_id },
                    ))
                    .await;
            } else {
                warn!(%hash, "Rebuilt header does not match the block; no RPC copy");
            }
        }
        s.submitted.push((hash, std::time::Instant::now()));
        if s.submitted.len() > MAX_BLOCKS_IN_STATS {
            s.submitted.remove(0);
        }
        with_stats(|st| {
            st.blocks_found += 1;
            st.blocks.insert(
                0,
                FoundBlock {
                    hash: hash.to_string(),
                    height,
                    found_at: unix_now(),
                    reward_sats: reward,
                    became_tip: false,
                    tip_after_ms: None,
                },
            );
            st.blocks.truncate(MAX_BLOCKS_IN_STATS);
        });
        None
    }
}

impl BitcoinIpcSource {
    /// The transactions of a block found here arrived: assemble it and send
    /// it to the RPC path.
    fn on_block_copy(
        &mut self,
        s: &mut Session,
        template_id: u64,
        txs: Vec<stratum_core::binary_sv2::B016MOwned>,
    ) {
        let Some((hash, header, coinbase)) = s.copies.remove(&template_id) else {
            return;
        };
        let Some(out) = &self.config.block_copy else {
            return;
        };
        let mut block = bitcoin::consensus::serialize(&header);
        block.extend(super::gbt::compact_size(1 + txs.len() as u64));
        block.extend(&coinbase);
        for tx in &txs {
            block.extend(tx.as_ref());
        }
        info!(%hash, bytes = block.len(), "Block also handed to the RPC path");
        let _ = out.send((hash, block));
    }
}

/// A share-difficulty change made by [`run_vardiff`].
pub(super) struct VardiffAdjustment {
    pub(super) old_difficulty: f64,
    pub(super) new_difficulty: f64,
    pub(super) hashrate: f32,
}

/// One vardiff round, the way pool_sv2 runs it for each extended channel:
/// compare the realized share rate with the target rate and, when they
/// differ enough, resize the channel's target. Jobs already issued keep the
/// target they were issued with, so no share in flight changes meaning.
pub(super) fn run_vardiff(
    channel: &mut ExtendedChannel,
    vardiff: &mut VardiffState,
) -> Option<VardiffAdjustment> {
    let old_difficulty = channel.get_target().difficulty_float();
    let new_hashrate = match vardiff.try_vardiff(
        channel.get_nominal_hashrate(),
        channel.get_target(),
        channel.get_shares_per_minute(),
    ) {
        Ok(Some(h)) => h,
        Ok(None) => {
            channel.set_stable_hashrate(true);
            return None;
        }
        Err(e) => {
            debug!(error = ?e, "Vardiff round failed");
            return None;
        }
    };
    channel.set_stable_hashrate(false);
    if let Err(e) = channel.update_channel(new_hashrate, None) {
        debug!(error = ?e, "Vardiff produced an unusable hashrate; difficulty unchanged");
        return None;
    }
    Some(VardiffAdjustment {
        old_difficulty,
        new_difficulty: channel.get_target().difficulty_float(),
        hashrate: new_hashrate,
    })
}

pub(super) fn fmt_difficulty_f64(d: f64) -> String {
    if d < 1.0 {
        format!("{d:.6}")
    } else {
        format!("{d:.1}")
    }
}

/// Easiest share target the channel may use. Sized like the Stratum V2
/// source's requested maximum: anything goes, the hashrate decides.
pub(super) fn max_share_target() -> Target {
    Target::from_le_bytes([0xff; 32])
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "bc1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3qccfmv3";

    #[test]
    fn urls() {
        assert!(is_ipc_url("ipc:///var/lib/bitcoind/node.sock"));
        assert!(!is_ipc_url("stratum2+tcp://127.0.0.1:43333/key"));
        assert_eq!(
            parse_ipc_url("ipc:///var/lib/bitcoind/node.sock").unwrap(),
            PathBuf::from("/var/lib/bitcoind/node.sock")
        );
        assert!(parse_ipc_url("ipc://").is_err());
        assert!(parse_ipc_url("ipc://var/lib/bitcoind/node.sock").is_err());
    }

    #[test]
    fn identities() {
        let p = solo_payout(&format!("sri/solo/{ADDR}/rig1")).unwrap();
        assert_eq!(p.address, ADDR);
        assert_eq!(p.min_percent, 100);
        // Legacy forms pay 100% here: there is no pool to take a cut.
        assert_eq!(
            solo_payout(&format!("{ADDR}.rig")).unwrap().min_percent,
            100
        );
        assert!(solo_payout(&format!("sri/donate/2/{ADDR}/w")).is_err());
        assert!(solo_payout("sri/donate/w").is_err());
        assert!(solo_payout("worker-only").is_err());
    }

    #[test]
    fn heights() {
        // 3-byte push of 881423 (0x0d730f)
        assert_eq!(bip34_height(&[0x03, 0x0f, 0x73, 0x0d]), Some(881_423));
        assert_eq!(bip34_height(&[0x51]), Some(1));
        assert_eq!(bip34_height(&[0x01, 0x11]), Some(17));
        assert_eq!(bip34_height(&[]), None);
        assert_eq!(bip34_height(&[0x03, 0x01]), None);
    }

    #[test]
    fn constraints_match_pool_sv2() {
        // One P2WSH output (your address type): 8 value + 1 len + 34 script
        // = 43 bytes, no sigops; plus pool_sv2's margins.
        let script = solo_payout(&format!("sri/solo/{ADDR}/m")).unwrap().script;
        let c = coinbase_output_constraints(&[TxOut {
            value: Amount::ZERO,
            script_pubkey: script,
        }]);
        assert_eq!(c.coinbase_output_max_additional_size, 43 + 43);
        assert_eq!(c.coinbase_output_max_additional_sigops, 4);
    }

    fn test_channel(nominal_hashrate: f32) -> ExtendedChannel {
        ExtendedChannel::new_for_pool(
            CHANNEL_ID,
            format!("sri/solo/{ADDR}/rig1"),
            ExtranonceAllocator::new(vec![], 1 + ROLLABLE_EXTRANONCE, 256)
                .unwrap()
                .allocate_extended(ROLLABLE_EXTRANONCE as usize)
                .unwrap(),
            max_share_target(),
            nominal_hashrate,
            true,
            ROLLABLE_EXTRANONCE as u16,
            SHARE_BATCH_SIZE,
            18.0,
            "t".to_string(),
            None,
        )
        .unwrap()
    }

    fn vardiff_after(secs: u64, shares: u32) -> VardiffState {
        let mut v = VardiffState::new().unwrap();
        v.timestamp_of_last_update -= secs;
        v.set_shares_since_last_update(shares);
        v
    }

    #[test]
    fn vardiff_raises_difficulty_to_the_real_hashrate() {
        // As seen on a real two-board install: boards declared ~2.4 TH/s (difficulty ~1,863) but
        // delivered ~10.5 TH/s, so shares came at ~4x the 18/min target.
        let mut channel = test_channel(2.4e12);
        let start = channel.get_target().difficulty_float();
        assert!((start - 1863.0).abs() < 20.0, "start difficulty {start}");

        let mut v = vardiff_after(60, 72);
        let adj = run_vardiff(&mut channel, &mut v).expect("4x the target rate must retarget");
        assert!(
            (adj.new_difficulty / adj.old_difficulty - 4.0).abs() < 0.2,
            "difficulty should rise ~4x, went {} -> {}",
            adj.old_difficulty,
            adj.new_difficulty
        );
        assert!(
            (adj.hashrate / 9.6e12 - 1.0).abs() < 0.05,
            "hashrate {}",
            adj.hashrate
        );
        assert_eq!(
            v.shares_since_last_update(),
            0,
            "counter resets after a change"
        );

        // On target: nothing to do.
        let mut v = vardiff_after(60, 18);
        assert!(run_vardiff(&mut channel, &mut v).is_none());
    }

    #[test]
    fn core_version_setting() {
        assert_eq!(parse_core_version(None).unwrap(), None);
        assert_eq!(parse_core_version(Some("")).unwrap(), None);
        assert_eq!(parse_core_version(Some(" Auto ")).unwrap(), None);
        assert_eq!(parse_core_version(Some("32")).unwrap(), Some(32));
        assert!(parse_core_version(Some("33")).is_err());
        assert!(parse_core_version(Some("v32")).is_err());

        use BitcoinCoreVersion::*;
        assert_eq!(choose_core_version(None, true), Ok(V32X));
        assert_eq!(choose_core_version(None, false), Ok(V31X));
        assert_eq!(choose_core_version(Some(32), true), Ok(V32X));
        assert_eq!(choose_core_version(Some(31), false), Ok(V31X));
        assert_eq!(choose_core_version(Some(30), false), Ok(V30X));
        // A mismatch refuses to mine rather than lose blocks.
        assert!(choose_core_version(Some(31), true).is_err());
        assert!(choose_core_version(Some(32), false).is_err());
    }

    #[test]
    fn core_versions() {
        // 30 and 31 from bitcoin_core_sv2 0.6.0; 32 from the vendored v32x module.
        for v in [30u8, 31, 32] {
            assert_eq!(BitcoinCoreVersion::try_from(v).map(|c| c.as_major()), Ok(v));
        }
        assert!(BitcoinCoreVersion::try_from(29).is_err());
        assert!(BitcoinCoreVersion::try_from(33).is_err());
    }

    #[test]
    fn network_difficulty_from_nbits() {
        // Genesis nBits is difficulty 1; regtest's 0x207fffff is the easiest.
        let d1 = Target::from_compact(CompactTarget::from_consensus(0x1d00ffff)).difficulty_float();
        assert!((d1 - 1.0).abs() < 1e-9);
        // Block 840,000 (nBits 0x17034219): about 86.39 T.
        let d = Target::from_compact(CompactTarget::from_consensus(0x17034219)).difficulty_float();
        assert!((d / 86.388e12 - 1.0).abs() < 1e-3, "{d}");
    }

    #[test]
    fn vardiff_waits_for_enough_time() {
        // SRI's rule: never retarget on less than 15 s of data.
        let mut channel = test_channel(2.4e12);
        let mut v = vardiff_after(10, 50);
        assert!(run_vardiff(&mut channel, &mut v).is_none());
    }

    #[test]
    fn signature_fits() {
        // A long tag with emoji (multi-byte UTF-8) must fit with our extranonce.
        let channel = ExtendedChannel::new_for_pool(
            CHANNEL_ID,
            format!("sri/solo/{ADDR}/rig1"),
            ExtranonceAllocator::new(vec![], 1 + ROLLABLE_EXTRANONCE, 256)
                .unwrap()
                .allocate_extended(ROLLABLE_EXTRANONCE as usize)
                .unwrap(),
            max_share_target(),
            12e12,
            true,
            ROLLABLE_EXTRANONCE as u16,
            SHARE_BATCH_SIZE,
            18.0,
            "⛏ Example Miner Tag 🇺🇳".to_string(),
            None,
        );
        assert!(channel.is_ok());
    }
}
