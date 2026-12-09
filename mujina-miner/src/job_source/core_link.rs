//! The Bitcoin Core link: IPC, RPC, or both.
//!
//! Mujina can reach Bitcoin Core two ways:
//!
//! - **IPC** ([`super::bitcoin_ipc`]): Core's Cap'n Proto mining interface on
//!   its unix socket (`-ipcbind=unix`, Core 30 or newer, same machine). New
//!   work arrives the moment the tip changes.
//! - **RPC** ([`super::gbt`]): `getblocktemplate` and `submitblock` over
//!   JSON-RPC. Works with any recent Core, on this machine or another.
//!
//! In **both** mode IPC is the primary path and RPC a standby that is kept
//! running with its own templates:
//!
//! - IPC loses its work (socket gone, Core restarting its IPC side, no
//!   template) while RPC has work: switch to RPC at once.
//! - RPC has seen a new block that IPC still hasn't sent work for after
//!   [`STUCK_AFTER`]: IPC is stuck; switch to RPC.
//! - Back to IPC once it has had work for [`FAILBACK_AFTER`] and is on the
//!   same tip as RPC.
//!
//! The boards keep the old path's work until the new path's job is handed
//! over, so a switch costs at most one job. A block found over IPC is also
//! sent to Core over RPC (`submitblock`): if the IPC submit was lost, the
//! RPC copy still gets it in, and a duplicate is harmless. A block found
//! while RPC is the active path goes in over RPC only (IPC can only take
//! solutions for its own templates).
//!
//! The scheduler sees one source. Job ids are prefixed `i|` or `r|` so each
//! share goes back to the path whose job it solved.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow};
use bitcoin::BlockHash;
use tokio::sync::mpsc;
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;

use crate::tracing::prelude::*;
use crate::types::HashRate;

use super::bitcoin_ipc::{BitcoinIpcConfig, BitcoinIpcSource, NodeStats};
use super::gbt::{Coin, GbtConfig, GbtSource, GbtStats};
use super::{JobTemplate, SourceCommand, SourceEvent};

/// RPC on a newer tip than IPC for this long: IPC is stuck.
pub const STUCK_AFTER: Duration = Duration::from_secs(10);
/// IPC healthy this long (and on RPC's tip) before work moves back to it.
pub const FAILBACK_AFTER: Duration = Duration::from_secs(60);

/// How Mujina reaches Bitcoin Core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Ipc,
    Rpc,
    Both,
}

impl Link {
    pub fn parse(v: &str) -> Result<Self, String> {
        match v.trim().to_ascii_lowercase().as_str() {
            "ipc" => Ok(Link::Ipc),
            "rpc" => Ok(Link::Rpc),
            "both" => Ok(Link::Both),
            other => Err(format!("'{other}' should be ipc, rpc or both")),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Link::Ipc => "ipc",
            Link::Rpc => "rpc",
            Link::Both => "both",
        }
    }
}

/// The Bitcoin Core link's settings.
#[derive(Debug, Clone)]
pub struct CoreLinkConfig {
    pub link: Link,
    pub ipc: Option<BitcoinIpcConfig>,
    pub rpc: Option<GbtConfig>,
}

impl CoreLinkConfig {
    /// Check that the paths the link needs are configured.
    pub fn validate(&self) -> Result<()> {
        match self.link {
            Link::Ipc if self.ipc.is_none() => Err(anyhow!(
                "Bitcoin Core link is IPC but no IPC socket is set (MUJINA_BTC_IPC_SOCKET)"
            )),
            Link::Rpc if self.rpc.is_none() => Err(anyhow!(
                "Bitcoin Core link is RPC but no RPC address is set (MUJINA_BTC_RPC_URL)"
            )),
            Link::Both if self.ipc.is_none() || self.rpc.is_none() => Err(anyhow!(
                "Bitcoin Core link 'both' needs the IPC socket and the RPC address"
            )),
            _ => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Stats: GET /api/v0/node
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct LinkState {
    link: Option<Link>,
    active: Option<Path>,
    failovers: u64,
    ipc_status: Option<String>,
    rpc_status: Option<String>,
}

static LINK: OnceLock<Mutex<LinkState>> = OnceLock::new();

fn link_state() -> &'static Mutex<LinkState> {
    LINK.get_or_init(Default::default)
}

fn with_link(f: impl FnOnce(&mut LinkState)) {
    f(&mut link_state().lock().unwrap_or_else(|e| e.into_inner()));
}

/// Forget the Bitcoin link's stats (Bitcoin was turned off).
pub fn clear() {
    with_link(|l| *l = LinkState::default());
    super::bitcoin_ipc::clear_stats();
    super::gbt::clear_stats(Coin::Btc);
}

/// Bitcoin Core mining status, whichever path is in use: the active path's
/// live state, with counters added up over both paths.
pub fn node_snapshot() -> Option<NodeStats> {
    let l = link_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let link = l.link?;
    let ipc = super::bitcoin_ipc::stats_snapshot().filter(|_| link != Link::Rpc);
    let rpc = super::gbt::coin_snapshot(Coin::Btc).filter(|_| link != Link::Ipc);
    let active = l.active.unwrap_or(if link == Link::Rpc {
        Path::Rpc
    } else {
        Path::Ipc
    });
    let mut out = match (active, &ipc, &rpc) {
        (Path::Rpc, _, Some(r)) => from_gbt(r),
        (_, Some(i), _) => i.clone(),
        (_, None, Some(r)) => from_gbt(r),
        (_, None, None) => NodeStats::default(),
    };
    // Counters over both paths.
    if let (Some(i), Some(r)) = (&ipc, &rpc) {
        let (other, other_blocks) = if active == Path::Rpc {
            (i_counts(i), i.blocks.clone())
        } else {
            (r_counts(r), r.blocks.clone())
        };
        out.shares_accepted += other.0;
        out.shares_rejected += other.1;
        out.shares_stale += other.2;
        out.blocks_found += other.3;
        out.best_share_difficulty = out.best_share_difficulty.max(other.4);
        for blk in other_blocks {
            if !out.blocks.iter().any(|x| x.hash == blk.hash) {
                out.blocks.push(blk);
            }
        }
        out.blocks.sort_by_key(|b| std::cmp::Reverse(b.found_at));
        out.blocks.truncate(20);
    }
    if let Some(r) = &rpc {
        out.rpc_url = r.rpc_url.clone();
        out.node_version = r.node_version.clone();
        out.chain = r.chain.clone();
    }
    if let Some(i) = &ipc {
        out.socket = i.socket.clone();
        out.core_version = i.core_version;
    }
    out.link = link.as_str().into();
    out.active_path = active.as_str().into();
    out.failovers = l.failovers;
    out.ipc_status = l.ipc_status;
    out.rpc_status = l.rpc_status;
    Some(out)
}

fn i_counts(i: &NodeStats) -> (u64, u64, u64, u64, f64) {
    (
        i.shares_accepted,
        i.shares_rejected,
        i.shares_stale,
        i.blocks_found,
        i.best_share_difficulty,
    )
}

fn r_counts(r: &GbtStats) -> (u64, u64, u64, u64, f64) {
    (
        r.shares_accepted,
        r.shares_rejected,
        r.shares_stale,
        r.blocks_found,
        r.best_share_difficulty,
    )
}

/// The RPC path's stats in the IPC stats' shape (what the console reads).
fn from_gbt(r: &GbtStats) -> NodeStats {
    NodeStats {
        connected: r.connected,
        payout_address: r.payout_address.clone(),
        coinbase_tag: r.coinbase_tag.clone(),
        mining_height: r.mining_height,
        tip: r.tip.clone(),
        template_reward_sats: r.template_reward_sats,
        templates: r.templates,
        new_tips: r.new_tips,
        last_template_at: r.last_template_at,
        tip_to_work_us: r.tip_to_work_us,
        share_difficulty: r.share_difficulty,
        network_difficulty: r.network_difficulty,
        share_check_us: r.share_check_us,
        share_check_avg_us: r.share_check_avg_us,
        shares_accepted: r.shares_accepted,
        shares_rejected: r.shares_rejected,
        shares_stale: r.shares_stale,
        best_share_difficulty: r.best_share_difficulty,
        blocks_found: r.blocks_found,
        blocks: r.blocks.clone(),
        sessions: r.sessions,
        rpc_url: r.rpc_url.clone(),
        node_version: r.node_version.clone(),
        chain: r.chain.clone(),
        status: r.status.clone(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// The source
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    Ipc,
    Rpc,
}

impl Path {
    fn as_str(self) -> &'static str {
        match self {
            Path::Ipc => "ipc",
            Path::Rpc => "rpc",
        }
    }
    fn tag(self) -> &'static str {
        match self {
            Path::Ipc => "i|",
            Path::Rpc => "r|",
        }
    }
}

/// One path's latest state.
#[derive(Default)]
struct PathState {
    tx: Option<mpsc::Sender<SourceCommand>>,
    /// The newest job, re-issued when this path takes over.
    latest: Option<JobTemplate>,
    /// Since when this path has had work without a break.
    healthy_since: Option<Instant>,
    tip: Option<BlockHash>,
    /// When this path first sent work on `tip`.
    tip_at: Option<Instant>,
}

impl PathState {
    fn status(&self, active: bool) -> String {
        match (&self.latest, active) {
            (Some(_), true) => "mining".into(),
            (Some(_), false) => "standby, has work".into(),
            (None, _) if self.tx.is_none() => "stopped".into(),
            (None, _) => "no work".into(),
        }
    }
}

/// The Bitcoin Core link as one job source.
pub struct CoreLinkSource {
    config: CoreLinkConfig,
    command_rx: mpsc::Receiver<SourceCommand>,
    event_tx: mpsc::Sender<SourceEvent>,
    shutdown: CancellationToken,
}

impl CoreLinkSource {
    pub fn new(
        config: CoreLinkConfig,
        command_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            command_rx,
            event_tx,
            shutdown,
        })
    }

    pub fn name(&self) -> String {
        match self.config.link {
            Link::Ipc => format!(
                "bitcoin-core-ipc ({})",
                self.config
                    .ipc
                    .as_ref()
                    .map(|c| c.url.as_str())
                    .unwrap_or("")
            ),
            Link::Rpc => format!(
                "bitcoin-core-rpc ({})",
                self.config
                    .rpc
                    .as_ref()
                    .map(|c| c.rpc_url.as_str())
                    .unwrap_or("")
            ),
            Link::Both => "bitcoin-core (ipc + rpc)".into(),
        }
    }

    pub async fn run(mut self) -> Result<()> {
        let link = self.config.link;
        with_link(|l| {
            *l = LinkState {
                link: Some(link),
                ..Default::default()
            }
        });
        let inner = self.shutdown.child_token();
        let mut ipc = PathState::default();
        let mut rpc = PathState::default();
        let (ipc_ev_tx, mut ipc_ev) = mpsc::channel::<SourceEvent>(100);
        let (rpc_ev_tx, mut rpc_ev) = mpsc::channel::<SourceEvent>(100);
        let (copy_tx, mut copy_rx) = mpsc::unbounded_channel::<(BlockHash, Vec<u8>)>();

        if let Some(mut cfg) = self.config.ipc.clone().filter(|_| link != Link::Rpc) {
            if link == Link::Both {
                cfg.block_copy = Some(copy_tx.clone());
            }
            let (tx, rx) = mpsc::channel(100);
            let src = BitcoinIpcSource::new(cfg, rx, ipc_ev_tx, inner.clone())?;
            ipc.tx = Some(tx);
            tokio::spawn(async move {
                if let Err(e) = src.run().await {
                    error!(error = %e, "Bitcoin Core IPC path stopped");
                }
            });
        }
        let rpc_cfg = self.config.rpc.clone().filter(|_| link != Link::Ipc);
        if let Some(cfg) = rpc_cfg.clone() {
            let (tx, rx) = mpsc::channel(100);
            let src = GbtSource::new(cfg, rx, rpc_ev_tx, inner.clone())?;
            rpc.tx = Some(tx);
            tokio::spawn(async move {
                if let Err(e) = src.run().await {
                    error!(error = %e, "Bitcoin Core RPC path stopped");
                }
            });
        }
        drop(copy_tx);

        let mut active = if link == Link::Rpc {
            Path::Rpc
        } else {
            Path::Ipc
        };
        let mut rate = HashRate::default();
        let mut tick = time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        info!(link = link.as_str(), "Bitcoin Core link started");

        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,

                Some(ev) = ipc_ev.recv() => {
                    if self.on_event(Path::Ipc, active, ev, &mut ipc).await.is_err() { break; }
                    if link == Link::Both && active == Path::Ipc && ipc.latest.is_none() && rpc.latest.is_some() {
                        active = self.switch(Path::Rpc, "IPC has no work", &ipc, &rpc, rate).await;
                    }
                }
                Some(ev) = rpc_ev.recv() => {
                    if self.on_event(Path::Rpc, active, ev, &mut rpc).await.is_err() { break; }
                }

                Some(cmd) = self.command_rx.recv() => match cmd {
                    SourceCommand::SubmitShare(mut share) => {
                        let path = if let Some(id) = share.job_id.strip_prefix("i|") {
                            share.job_id = id.to_string();
                            Path::Ipc
                        } else if let Some(id) = share.job_id.strip_prefix("r|") {
                            share.job_id = id.to_string();
                            Path::Rpc
                        } else {
                            continue;
                        };
                        let st = if path == Path::Ipc { &ipc } else { &rpc };
                        if let Some(tx) = &st.tx {
                            let _ = tx.send(SourceCommand::SubmitShare(share)).await;
                        }
                    }
                    SourceCommand::UpdateHashRate(r) => {
                        rate = r;
                        send_rates(active, rate, &ipc, &rpc).await;
                    }
                },

                Some((hash, block)) = copy_rx.recv() => {
                    if let Some(cfg) = &rpc_cfg {
                        let cfg = cfg.clone();
                        tokio::spawn(async move {
                            match super::gbt::submit_block(&cfg, &block).await {
                                Ok(None) => info!(%hash, "Block also submitted over RPC: accepted"),
                                Ok(Some(r)) if r == "duplicate" || r == "inconclusive" =>
                                    info!(%hash, result = %r, "Block also submitted over RPC: Core already has it"),
                                Ok(Some(r)) => warn!(%hash, result = %r, "Block also submitted over RPC: Core says"),
                                Err(e) => warn!(%hash, error = %e, "Could not also submit the block over RPC"),
                            }
                        });
                    }
                }

                _ = tick.tick(), if link == Link::Both => {
                    if let Some((to, why)) = decide(active, &ipc, &rpc, Instant::now()) {
                        active = self.switch(to, why, &ipc, &rpc, rate).await;
                    }
                    with_link(|l| {
                        l.active = Some(active);
                        l.ipc_status = ipc.tx.as_ref().map(|_| ipc.status(active == Path::Ipc));
                        l.rpc_status = rpc.tx.as_ref().map(|_| rpc.status(active == Path::Rpc));
                    });
                }
            }
            if link != Link::Both {
                with_link(|l| {
                    l.active = Some(active);
                    l.ipc_status = ipc.tx.as_ref().map(|_| ipc.status(active == Path::Ipc));
                    l.rpc_status = rpc.tx.as_ref().map(|_| rpc.status(active == Path::Rpc));
                });
            }
        }
        inner.cancel();
        Ok(())
    }

    /// One event from a path: remember it, and pass it on if the path is
    /// the active one. `Err` when the scheduler is gone.
    async fn on_event(
        &mut self,
        path: Path,
        active: Path,
        ev: SourceEvent,
        st: &mut PathState,
    ) -> Result<(), ()> {
        let forward = match ev {
            SourceEvent::UpdateJob(mut t) | SourceEvent::ReplaceJob(mut t) => {
                t.id = format!("{}{}", path.tag(), t.id);
                let now = Instant::now();
                if st.tip != Some(t.prev_blockhash) {
                    st.tip = Some(t.prev_blockhash);
                    st.tip_at = Some(now);
                }
                st.healthy_since.get_or_insert(now);
                let replace = st
                    .latest
                    .as_ref()
                    .is_none_or(|l| l.prev_blockhash != t.prev_blockhash);
                st.latest = Some(t.clone());
                if replace {
                    SourceEvent::ReplaceJob(t)
                } else {
                    SourceEvent::UpdateJob(t)
                }
            }
            SourceEvent::ClearJobs => {
                st.latest = None;
                st.healthy_since = None;
                SourceEvent::ClearJobs
            }
        };
        if path == active && self.event_tx.send(forward).await.is_err() {
            return Err(());
        }
        Ok(())
    }

    /// Make `to` the active path: its newest job replaces the boards' work.
    async fn switch(
        &mut self,
        to: Path,
        why: &str,
        ipc: &PathState,
        rpc: &PathState,
        rate: HashRate,
    ) -> Path {
        let st = if to == Path::Ipc { ipc } else { rpc };
        let Some(job) = st.latest.clone() else {
            return if to == Path::Ipc {
                Path::Rpc
            } else {
                Path::Ipc
            };
        };
        warn!(
            to = to.as_str(),
            reason = why,
            "Bitcoin Core link: switching path"
        );
        with_link(|l| {
            l.failovers += 1;
            l.active = Some(to);
        });
        let _ = self.event_tx.send(SourceEvent::ReplaceJob(job)).await;
        send_rates(to, rate, ipc, rpc).await;
        to
    }
}

/// "Both" mode: whether to switch paths now, and why.
fn decide(
    active: Path,
    ipc: &PathState,
    rpc: &PathState,
    now: Instant,
) -> Option<(Path, &'static str)> {
    match active {
        Path::Ipc => {
            let stuck = match (rpc.tip, rpc.tip_at) {
                (Some(rt), Some(ra)) => {
                    ipc.tip != Some(rt)
                        && now.duration_since(ra) >= STUCK_AFTER
                        && ipc.tip_at.is_none_or(|ia| ia < ra)
                }
                _ => false,
            };
            if rpc.latest.is_none() {
                None
            } else if ipc.latest.is_none() {
                Some((Path::Rpc, "IPC has no work"))
            } else if stuck {
                Some((Path::Rpc, "IPC is behind: RPC has a newer block"))
            } else {
                None
            }
        }
        Path::Rpc => {
            let healthy = ipc.latest.is_some()
                && ipc
                    .healthy_since
                    .is_some_and(|t| now.duration_since(t) >= FAILBACK_AFTER)
                && (rpc.tip.is_none() || ipc.tip == rpc.tip);
            healthy.then_some((Path::Ipc, "IPC is healthy again"))
        }
    }
}

/// The boards' hashrate to the active path; the standby is told it has
/// none (it keeps its own templates, sized for standby).
async fn send_rates(active: Path, rate: HashRate, ipc: &PathState, rpc: &PathState) {
    for (path, st) in [(Path::Ipc, ipc), (Path::Rpc, rpc)] {
        if let Some(tx) = &st.tx {
            let r = if path == active {
                rate
            } else {
                HashRate::default()
            };
            let _ = tx.send(SourceCommand::UpdateHashRate(r)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_parse() {
        assert_eq!(Link::parse("IPC").unwrap(), Link::Ipc);
        assert_eq!(Link::parse(" both ").unwrap(), Link::Both);
        assert!(Link::parse("grpc").is_err());
    }

    fn job(prev: u8) -> JobTemplate {
        use crate::job_source::{
            ExtranonceRange, GeneralPurposeBits, MerkleRootKind, MerkleRootTemplate,
            VersionTemplate,
        };
        use bitcoin::hashes::Hash as _;
        JobTemplate {
            id: format!("j{prev}"),
            prev_blockhash: BlockHash::from_byte_array([prev; 32]),
            version: VersionTemplate::new(
                bitcoin::block::Version::from_consensus(0x2000_0000),
                GeneralPurposeBits::none(),
            )
            .unwrap(),
            bits: bitcoin::CompactTarget::from_consensus(0x207f_ffff),
            share_target: bitcoin::Target::MAX,
            time: 0,
            merkle_root: MerkleRootKind::Computed(MerkleRootTemplate {
                coinbase_prefix: vec![0; 10],
                extranonce_prefix: vec![],
                extranonce_range: ExtranonceRange::full(4).unwrap(),
                coinbase_suffix: vec![0; 10],
                merkle_branches: vec![],
            }),
        }
    }

    fn with_work(prev: u8, since: Instant) -> PathState {
        use bitcoin::hashes::Hash as _;
        PathState {
            tx: None,
            latest: Some(job(prev)),
            healthy_since: Some(since),
            tip: Some(BlockHash::from_byte_array([prev; 32])),
            tip_at: Some(since),
        }
    }

    #[test]
    fn both_mode_fails_over_and_back() {
        let t0 = Instant::now();
        let no_work = PathState::default();
        // IPC lost its work while RPC has some: switch at once.
        assert_eq!(
            decide(Path::Ipc, &no_work, &with_work(1, t0), t0).map(|d| d.0),
            Some(Path::Rpc)
        );
        // Both on the same tip: stay.
        assert!(
            decide(
                Path::Ipc,
                &with_work(1, t0),
                &with_work(1, t0),
                t0 + STUCK_AFTER * 3
            )
            .is_none()
        );
        // RPC saw block 2 and IPC is still on 1: wait STUCK_AFTER, then switch.
        let ipc = with_work(1, t0);
        let rpc = with_work(2, t0 + Duration::from_secs(1));
        assert!(decide(Path::Ipc, &ipc, &rpc, t0 + Duration::from_secs(5)).is_none());
        assert_eq!(
            decide(
                Path::Ipc,
                &ipc,
                &rpc,
                t0 + Duration::from_secs(1) + STUCK_AFTER
            )
            .map(|d| d.0),
            Some(Path::Rpc)
        );
        // Back to IPC only after FAILBACK_AFTER healthy on the same tip.
        let ipc = with_work(2, t0);
        let rpc = with_work(2, t0);
        assert!(decide(Path::Rpc, &ipc, &rpc, t0 + Duration::from_secs(30)).is_none());
        assert_eq!(
            decide(Path::Rpc, &ipc, &rpc, t0 + FAILBACK_AFTER).map(|d| d.0),
            Some(Path::Ipc)
        );
        // ...and not while it is on another tip.
        assert!(decide(Path::Rpc, &with_work(1, t0), &rpc, t0 + FAILBACK_AFTER * 2).is_none());
    }

    #[test]
    fn a_link_needs_its_paths() {
        let c = CoreLinkConfig {
            link: Link::Both,
            ipc: None,
            rpc: None,
        };
        assert!(c.validate().is_err());
    }
}
