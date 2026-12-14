//! Stratum V2 job source (extended channel).
//!
//! Connects to an SV2 pool such as SRI's pool_sv2 over Noise, opens one
//! extended mining channel, and translates the pool's jobs into
//! [`JobTemplate`]s for the scheduler. Shares come back as
//! `SubmitSharesExtended`.
//!
//! # Why an extended channel
//!
//! Extended-channel jobs carry the coinbase split around the extranonce plus
//! the merkle path, which is exactly the shape of a Stratum v1 job. They map
//! onto [`MerkleRootKind::Computed`] with no scheduler changes:
//!
//! | SV2                                   | Mujina                         |
//! |---------------------------------------|--------------------------------|
//! | `coinbase_tx_prefix`                  | `coinbase1`                    |
//! | channel `extranonce_prefix`           | `extranonce1`                  |
//! | rollable extranonce (`extranonce_size`) | `extranonce2_range`          |
//! | `coinbase_tx_suffix`                  | `coinbase2`                    |
//! | `merkle_path`                         | `merkle_branches`              |
//! | `SetNewPrevHash` prev_hash / nbits    | `prev_blockhash` / `bits`      |
//! | `SetTarget` / channel target          | `share_target`                 |
//!
//! Mujina rolls at most 8 extranonce bytes. If the pool grants more, the
//! extra leading bytes are pinned to zero and folded into `extranonce1`; the
//! submitted extranonce carries the same zeros, so pool and miner agree.
//!
//! # Job lifecycle
//!
//! `NewExtendedMiningJob` without `min_ntime` is a *future* job, held until a
//! `SetNewPrevHash` names it; that activation is sent as
//! [`SourceEvent::ReplaceJob`] because the chain tip moved. A job that arrives
//! with `min_ntime` is for the current tip and is sent as
//! [`SourceEvent::UpdateJob`] (older work stays valid). `SetTarget` takes
//! effect from the next job: re-issuing the active job with the new target
//! made the boards restart that job from its first extranonce and redo work
//! they had already done (the pool then rejects the repeats as
//! duplicate-share). Pools send new jobs every few seconds, so the window
//! in which the old target applies is short.
//!
//! # Payout guard
//!
//! If the channel's user identity names an address (`sri/solo/<addr>/...`),
//! every job's coinbase is checked against it before the job reaches the
//! scheduler. Work that does not pay the configured address is refused.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bitcoin::{BlockHash, CompactTarget, Target, TxMerkleNode, block, hashes::Hash};
use stratum_core::{
    channels_sv2::bip141::try_strip_bip141,
    common_messages_sv2::{Protocol, SetupConnectionOwned},
    mining_sv2::{
        NewExtendedMiningJobOwned, OpenExtendedMiningChannelOwned, SubmitSharesExtendedOwned,
        UpdateChannelOwned,
    },
    parsers_sv2::{AnyMessageOwned, CommonMessagesOwned, MiningOwned},
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;

use crate::stratum_v2::{
    Sv2PoolUrl, noise,
    payout::{self, ExpectedPayout},
};
use crate::tracing::prelude::*;
use crate::types::HashRate;

use super::{
    ExtranonceRange, GeneralPurposeBits, JobTemplate, MerkleRootKind, MerkleRootTemplate, Share,
    SourceCommand, SourceEvent, VersionTemplate,
};

/// BIP320 general-purpose version bits (13-28), the rollable region.
const BIP320_GP_MASK: u32 = 0x1fff_e000;
/// SV2 protocol version (the only one defined).
const PROTOCOL_VERSION: u16 = 2;
/// SetupConnection flag: REQUIRES_VERSION_ROLLING (bit 2), as SRI's own
/// translator sends for extended channels.
const FLAG_REQUIRES_VERSION_ROLLING: u32 = 0b100;
/// Rollable extranonce bytes to ask for. Mujina rolls up to 8.
const MIN_EXTRANONCE_SIZE: u16 = 4;
const MAX_ROLLED_EXTRANONCE: usize = 8;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);
/// After a refusal: long enough not to pester the pool, short enough to
/// come back from a fallback soon after the pool is fixed.
pub(crate) const REFUSED_RETRY: Duration = Duration::from_secs(300);
const STABLE_CONNECTION_THRESHOLD: Duration = Duration::from_secs(60);
/// Recycle the connection if the pool goes quiet this long. pool_sv2 pushes
/// new templates far more often; this only catches a silently dead link.
const MAX_JOB_GAP: Duration = Duration::from_secs(600);
/// Hashrate updates: send when the estimate moves this much, at most this often.
const HASHRATE_CHANGE_RATIO: f64 = 0.25;
const HASHRATE_UPDATE_INTERVAL: Duration = Duration::from_secs(30);

/// Configuration for a Stratum V2 pool connection.
#[derive(Debug, Clone)]
pub struct Sv2PoolConfig {
    /// `stratum2+tcp://host:port/<authority_pubkey>`
    pub url: String,
    /// Channel user identity, e.g. `sri/solo/<address>/<worker>`.
    pub user_identity: String,
    /// Reported as SetupConnection firmware string.
    pub user_agent: String,
}

/// Stratum V2 job source.
pub struct StratumV2Source {
    config: Sv2PoolConfig,
    url: Sv2PoolUrl,
    payout: Option<ExpectedPayout>,
    event_tx: mpsc::Sender<SourceEvent>,
    command_rx: mpsc::Receiver<SourceCommand>,
    shutdown: CancellationToken,
    expected_hashrate: HashRate,
    /// The pool record this source keeps (pool 1 or the backup pool).
    stats: super::pool_stats::Pool,
}

enum Outcome {
    Shutdown,
    /// Connection lost or failed, and why.
    Disconnected(String),
    /// The pool turned Mujina away (its error code). Tried again after
    /// [`REFUSED_RETRY`]: a fallback pool or node mines meanwhile, and
    /// Mujina comes back when this pool takes it.
    Refused(String),
    Fatal(anyhow::Error),
}

/// A job as received, kept so it can be activated (SetNewPrevHash) later.
///
/// Shared with the Bitcoin Core IPC source, whose jobs come out of SRI's
/// own channel code in exactly this message shape.
#[derive(Clone)]
pub(super) struct PoolJob {
    pub(super) job_id: u32,
    pub(super) version: u32,
    pub(super) version_rolling_allowed: bool,
    pub(super) merkle_path: Vec<[u8; 32]>,
    pub(super) coinbase_prefix: Vec<u8>,
    pub(super) coinbase_suffix: Vec<u8>,
    pub(super) min_ntime: Option<u32>,
}

impl PoolJob {
    pub(super) fn from_message(job: &NewExtendedMiningJobOwned) -> Self {
        Self {
            job_id: job.job_id,
            version: job.version,
            version_rolling_allowed: job.version_rolling_allowed,
            merkle_path: job.merkle_path.iter().map(|h| h.to_array()).collect(),
            coinbase_prefix: job.coinbase_tx_prefix.as_bytes().to_vec(),
            coinbase_suffix: job.coinbase_tx_suffix.as_bytes().to_vec(),
            min_ntime: job.min_ntime.clone().into_inner(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ChainTip {
    pub(super) prev_hash: BlockHash,
    pub(super) nbits: CompactTarget,
    pub(super) min_ntime: u32,
}

/// Per-connection state.
struct Session {
    writer: noise::NoiseWriter,
    channel_id: u32,
    group_channel_id: u32,
    target: Target,
    extranonce_prefix: Vec<u8>,
    rollable: usize,
    future_jobs: HashMap<u32, PoolJob>,
    tip: Option<ChainTip>,
    /// Active job and the extranonce prefix it was issued under.
    active: Option<(PoolJob, Vec<u8>)>,
    sequence: u32,
    accepted: u64,
    rejected: u64,
    last_hashrate_sent: f64,
    last_hashrate_at: Option<Instant>,
}

impl StratumV2Source {
    /// Create the source. Fails on a malformed URL or an identity whose
    /// payout address does not parse, so configuration errors surface at
    /// startup instead of as a reconnect loop.
    pub fn new(
        config: Sv2PoolConfig,
        command_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        let url = Sv2PoolUrl::parse(&config.url).map_err(|e| anyhow!("{e}"))?;
        let payout = payout::expected_payout(&config.user_identity).map_err(|e| anyhow!("{e}"))?;
        Ok(Self {
            config,
            url,
            payout,
            event_tx,
            command_rx,
            shutdown,
            expected_hashrate: HashRate::default(),
            stats: Default::default(),
        })
    }

    /// Keep this source's record as `pool` (pool 1 or the backup pool).
    pub fn with_stats(mut self, pool: super::pool_stats::Pool) -> Self {
        self.stats = pool;
        self
    }

    /// Display name: `host:port`.
    pub fn name(&self) -> String {
        self.url.endpoint()
    }

    /// Run until shutdown or a fatal pool error.
    pub async fn run(mut self) -> Result<()> {
        match &self.payout {
            Some(p) => info!(
                pool = %self.url.endpoint(), address = %p.address, min_percent = p.min_percent,
                "SV2 payout guard active"
            ),
            None => warn!(
                pool = %self.url.endpoint(), identity = %self.config.user_identity,
                "SV2 identity names no payout address; coinbase payouts will not be verified"
            ),
        }
        info!(pool = %self.url.endpoint(), "Waiting for hash threads before connecting");
        self.stats
            .init("Stratum V2", &self.config.url, &self.config.user_identity);

        // Wait for a non-zero hashrate: the pool sizes the first share target
        // from the nominal hashrate we declare when opening the channel.
        loop {
            tokio::select! {
                Some(cmd) = self.command_rx.recv() => {
                    if let SourceCommand::UpdateHashRate(rate) = cmd {
                        self.expected_hashrate = rate;
                        if !rate.is_zero() { break; }
                    }
                }
                _ = self.shutdown.cancelled() => return Ok(()),
            }
        }

        let mut delay = INITIAL_RECONNECT_DELAY;
        loop {
            info!(pool = %self.url.endpoint(), "Connecting to SV2 pool");
            self.stats.set_status("connecting");
            let started = Instant::now();
            match self.connect_and_run().await {
                Outcome::Shutdown => return Ok(()),
                Outcome::Refused(code) => {
                    self.stats.refused(&code, REFUSED_RETRY);
                    let (meaning, fix) =
                        super::pool_stats::explain_refusal("Stratum V2", &code, &self.config.url);
                    error!(pool = %self.url.endpoint(), code = %code, "Pool refused Mujina: {meaning} {fix} Trying again in 5 min.");
                    let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                    tokio::select! {
                        _ = time::sleep(REFUSED_RETRY) => {}
                        _ = self.shutdown.cancelled() => return Ok(()),
                    }
                    delay = INITIAL_RECONNECT_DELAY;
                }
                Outcome::Fatal(e) => {
                    error!(error = %e, "Fatal SV2 pool error, not reconnecting");
                    self.stats
                        .disconnected(&format!("fatal, not reconnecting: {e}"));
                    let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                    return Err(e);
                }
                Outcome::Disconnected(why) => {
                    self.stats.disconnected(&why);
                    let _ = self.event_tx.send(SourceEvent::ClearJobs).await;
                    if started.elapsed() >= STABLE_CONNECTION_THRESHOLD {
                        delay = INITIAL_RECONNECT_DELAY;
                    }
                    info!(pool = %self.url.endpoint(), delay_secs = delay.as_secs(), "Reconnecting after delay");
                    tokio::select! {
                        _ = time::sleep(delay) => {}
                        _ = self.shutdown.cancelled() => return Ok(()),
                    }
                    delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                }
            }
        }
    }

    async fn connect_and_run(&mut self) -> Outcome {
        // TCP + Noise.
        let addr = (self.url.host.as_str(), self.url.port);
        let tcp = match time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                warn!(error = %e, "TCP connect failed");
                return Outcome::Disconnected(super::pool_stats::why_connect_failed(
                    &e.to_string(),
                ));
            }
            Err(_) => {
                warn!("TCP connect timed out");
                return Outcome::Disconnected(super::pool_stats::why_connect_failed("timed out"));
            }
        };
        let _ = tcp.set_nodelay(true);
        let (reader, writer) = match noise::connect(
            tcp,
            self.url.authority_pubkey,
            HANDSHAKE_TIMEOUT,
        )
        .await
        {
            Ok(halves) => halves,
            Err(e) => {
                error!(error = %e, "Noise handshake failed");
                return Outcome::Disconnected(
                        "no Stratum V2 handshake: check that this is the pool's Stratum V2 port (not its V1 port) and that the authority key is right".into(),
                    );
            }
        };

        // Reader in its own task: NoiseReader::read_message is not
        // cancellation safe, so it must never sit in a select! arm.
        let (msg_tx, mut msg_rx) = mpsc::channel::<Result<AnyMessageOwned, String>>(64);
        let reader_task = ReaderTask(tokio::spawn(read_loop(reader, msg_tx)));

        let mut session = match self.setup(writer, &mut msg_rx).await {
            Ok(s) => s,
            Err(SetupError::Fatal(e)) => return Outcome::Fatal(e),
            Err(SetupError::Refused(code)) => return Outcome::Refused(code),
            Err(SetupError::Transient(e)) => {
                warn!(error = %e, "SV2 setup failed");
                return Outcome::Disconnected(format!("setup failed: {e}"));
            }
        };

        self.stats.connected();
        self.stats.difficulty(session.target.difficulty_float());
        self.stats
            .subscribed(&session.extranonce_prefix, session.rollable);
        let job_gap = time::sleep(MAX_JOB_GAP);
        tokio::pin!(job_gap);
        let mut hashrate_tick = time::interval(HASHRATE_UPDATE_INTERVAL);
        hashrate_tick.tick().await;

        let outcome = loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break Outcome::Shutdown,

                msg = msg_rx.recv() => match msg {
                    Some(Ok(message)) => {
                        let is_job = matches!(
                            message,
                            AnyMessageOwned::Mining(MiningOwned::NewExtendedMiningJob(_))
                                | AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(_))
                        );
                        if is_job {
                            job_gap.as_mut().reset(Instant::now() + MAX_JOB_GAP);
                        }
                        if let Some(outcome) = self.handle_message(&mut session, message).await {
                            break outcome;
                        }
                    }
                    Some(Err(e)) => {
                        warn!(error = %e, "SV2 connection lost");
                        break Outcome::Disconnected("connection lost".into());
                    }
                    None => break Outcome::Disconnected("connection lost".into()),
                },

                Some(cmd) = self.command_rx.recv() => {
                    if let Err(e) = self.handle_command(&mut session, cmd).await {
                        warn!(error = %e, "Failed to send to pool");
                        break Outcome::Disconnected("connection lost".into());
                    }
                }

                _ = hashrate_tick.tick() => {
                    if let Err(e) = self.maybe_update_hashrate(&mut session).await {
                        warn!(error = %e, "Failed to send UpdateChannel");
                        break Outcome::Disconnected("connection lost".into());
                    }
                }

                _ = &mut job_gap => {
                    warn!(gap_secs = MAX_JOB_GAP.as_secs(), "No work from pool; recycling connection");
                    break Outcome::Disconnected("connection lost".into());
                }
            }
        };

        info!(
            accepted = session.accepted,
            rejected = session.rejected,
            "SV2 session ended"
        );
        drop(reader_task);
        outcome
    }

    /// SetupConnection + OpenExtendedMiningChannel.
    async fn setup(
        &mut self,
        mut writer: noise::NoiseWriter,
        msg_rx: &mut mpsc::Receiver<Result<AnyMessageOwned, String>>,
    ) -> Result<Session, SetupError> {
        let setup = SetupConnectionOwned {
            protocol: Protocol::MiningProtocol,
            min_version: PROTOCOL_VERSION,
            max_version: PROTOCOL_VERSION,
            flags: FLAG_REQUIRES_VERSION_ROLLING,
            endpoint_host: str255(&self.url.host)?,
            endpoint_port: self.url.port,
            vendor: str255("mujina")?,
            hardware_version: str255("mujina-miner")?,
            firmware: str255(&self.config.user_agent)?,
            device_id: str255(&self.config.user_identity)?,
        };
        writer
            .send(AnyMessageOwned::Common(
                CommonMessagesOwned::SetupConnection(setup),
            ))
            .await
            .map_err(SetupError::Transient)?;

        match next(msg_rx).await? {
            AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(ok)) => {
                debug!(
                    used_version = ok.used_version,
                    flags = ok.flags,
                    "SetupConnection accepted"
                );
            }
            AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionError(e)) => {
                return Err(SetupError::Refused(
                    String::from_utf8_lossy(e.error_code.as_bytes()).into_owned(),
                ));
            }
            other => {
                return Err(SetupError::Transient(anyhow!(
                    "unexpected reply to SetupConnection: {other}"
                )));
            }
        }

        let hashrate = f64::from(self.expected_hashrate) as f32;
        let open = OpenExtendedMiningChannelOwned {
            request_id: 1,
            user_identity: str255(&self.config.user_identity)?,
            nominal_hash_rate: hashrate,
            max_target: [0xffu8; 32].into(),
            min_extranonce_size: MIN_EXTRANONCE_SIZE,
        };
        writer
            .send(AnyMessageOwned::Mining(
                MiningOwned::OpenExtendedMiningChannel(open),
            ))
            .await
            .map_err(SetupError::Transient)?;

        loop {
            match next(msg_rx).await? {
                AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(ok)) => {
                    let target = Target::from_le_bytes(ok.target.to_array());
                    let rollable = ok.extranonce_size as usize;
                    if rollable == 0 {
                        return Err(SetupError::Refused("no-rollable-extranonce".into()));
                    }
                    info!(
                        channel_id = ok.channel_id,
                        extranonce_prefix = %hex::encode(ok.extranonce_prefix.as_bytes()),
                        extranonce_size = rollable,
                        difficulty = fmt_difficulty(target),
                        "SV2 extended channel open"
                    );
                    return Ok(Session {
                        writer,
                        channel_id: ok.channel_id,
                        group_channel_id: ok.group_channel_id,
                        target,
                        extranonce_prefix: ok.extranonce_prefix.as_bytes().to_vec(),
                        rollable,
                        future_jobs: HashMap::new(),
                        tip: None,
                        active: None,
                        sequence: 0,
                        accepted: 0,
                        rejected: 0,
                        last_hashrate_sent: hashrate as f64,
                        last_hashrate_at: Some(Instant::now()),
                    });
                }
                AnyMessageOwned::Mining(MiningOwned::OpenMiningChannelError(e)) => {
                    return Err(SetupError::Refused(
                        String::from_utf8_lossy(e.error_code.as_bytes()).into_owned(),
                    ));
                }
                other => debug!(message = %other, "Ignoring message before channel open"),
            }
        }
    }

    /// Returns `Some` to end the session.
    async fn handle_message(
        &mut self,
        s: &mut Session,
        message: AnyMessageOwned,
    ) -> Option<Outcome> {
        match message {
            AnyMessageOwned::Mining(m) => match m {
                MiningOwned::NewExtendedMiningJob(job) => {
                    if job.channel_id != s.channel_id && job.channel_id != s.group_channel_id {
                        return None;
                    }
                    let job = PoolJob::from_message(&job);
                    match job.min_ntime {
                        None => {
                            debug!(job_id = job.job_id, "Future job stored");
                            s.future_jobs.insert(job.job_id, job);
                        }
                        Some(_) if s.tip.is_some() => {
                            let prefix = s.extranonce_prefix.clone();
                            return self.issue(s, job, prefix, false).await;
                        }
                        Some(_) => warn!(
                            job_id = job.job_id,
                            "Job for current tip before any SetNewPrevHash; ignoring"
                        ),
                    }
                }
                MiningOwned::SetNewPrevHash(p) => {
                    if p.channel_id != s.channel_id && p.channel_id != s.group_channel_id {
                        return None;
                    }
                    s.tip = Some(ChainTip {
                        prev_hash: BlockHash::from_byte_array(p.prev_hash.to_array()),
                        nbits: CompactTarget::from_consensus(p.nbits),
                        min_ntime: p.min_ntime,
                    });
                    let activated = s.future_jobs.remove(&p.job_id);
                    s.future_jobs.clear();
                    match activated {
                        Some(mut job) => {
                            job.min_ntime = Some(p.min_ntime);
                            info!(job_id = job.job_id, prev_hash = %BlockHash::from_byte_array(p.prev_hash.to_array()), "New block template");
                            let prefix = s.extranonce_prefix.clone();
                            return self.issue(s, job, prefix, true).await;
                        }
                        None => {
                            warn!(
                                job_id = p.job_id,
                                "SetNewPrevHash for unknown job; clearing work"
                            );
                            s.active = None;
                            if self.event_tx.send(SourceEvent::ClearJobs).await.is_err() {
                                return Some(Outcome::Shutdown);
                            }
                        }
                    }
                }
                MiningOwned::SetTarget(t) => {
                    if t.channel_id != s.channel_id {
                        return None;
                    }
                    s.target = Target::from_le_bytes(t.maximum_target.to_array());
                    self.stats.difficulty(s.target.difficulty_float());
                    info!(
                        difficulty = fmt_difficulty(s.target),
                        "Share target updated"
                    );
                    // Applied from the next job; see the module docs for
                    // why the active job is not re-issued.
                }
                MiningOwned::SetExtranoncePrefix(x) => {
                    if x.channel_id == s.channel_id {
                        info!(prefix = %hex::encode(x.extranonce_prefix.as_bytes()), "Extranonce prefix changed");
                        s.extranonce_prefix = x.extranonce_prefix.as_bytes().to_vec();
                    }
                }
                MiningOwned::SubmitSharesSuccess(ok) => {
                    if s.accepted == 0 {
                        info!("First share accepted by pool");
                    }
                    s.accepted += ok.new_submits_accepted_count as u64;
                    self.stats
                        .accepted(ok.new_submits_accepted_count as u64, None);
                    debug!(accepted = s.accepted, "Shares accepted");
                }
                MiningOwned::SubmitSharesError(e) => {
                    s.rejected += 1;
                    self.stats.rejected(
                        &String::from_utf8_lossy(e.error_code.as_bytes()),
                        None,
                        None,
                    );
                    warn!(
                        sequence = e.sequence_number,
                        error = %String::from_utf8_lossy(e.error_code.as_bytes()),
                        "Share rejected"
                    );
                }
                MiningOwned::UpdateChannelError(e) => {
                    warn!(error = %String::from_utf8_lossy(e.error_code.as_bytes()), "UpdateChannel rejected");
                }
                MiningOwned::CloseChannel(c) => {
                    warn!(reason = %String::from_utf8_lossy(c.reason_code.as_bytes()), "Pool closed the channel");
                    return Some(Outcome::Disconnected("connection lost".into()));
                }
                other => debug!(message = %other, "Ignoring mining message"),
            },
            AnyMessageOwned::Common(CommonMessagesOwned::Reconnect(_))
            | AnyMessageOwned::Common(CommonMessagesOwned::ChannelEndpointChanged(_)) => {
                info!("Pool asked us to reconnect");
                return Some(Outcome::Disconnected("connection lost".into()));
            }
            other => debug!(message = %other, "Ignoring message"),
        }
        None
    }

    /// Build, verify and send a job to the scheduler.
    async fn issue(
        &mut self,
        s: &mut Session,
        job: PoolJob,
        prefix: Vec<u8>,
        new_tip: bool,
    ) -> Option<Outcome> {
        let tip = s.tip.expect("issue() is only called with a known tip");
        self.stats.job(super::pool_stats::JobDetail {
            job_id: job.job_id.to_string(),
            clean: new_tip,
            prev_hash: Some(tip.prev_hash.to_string()),
            version: job.version,
            nbits: Some(tip.nbits.to_consensus()),
            ntime: Some(tip.min_ntime),
            merkle_branches: job.merkle_path.len(),
            coinbase1: &job.coinbase_prefix,
            coinbase2: &job.coinbase_suffix,
        });
        let template = match build_template(&job, &tip, &prefix, s.rollable, s.target) {
            Ok(t) => t,
            Err(e) => {
                error!(job_id = job.job_id, error = %e, "Malformed job from pool; not mining it");
                return None;
            }
        };
        if let Some(expected) = &self.payout
            && let Err(e) = verify_payout(&template, expected)
        {
            error!(job_id = job.job_id, error = %e, "Job does not pay the configured address; refusing it");
            s.active = None;
            if self.event_tx.send(SourceEvent::ClearJobs).await.is_err() {
                return Some(Outcome::Shutdown);
            }
            return None;
        }
        s.active = Some((job, prefix));
        let event = if new_tip {
            SourceEvent::ReplaceJob(template)
        } else {
            SourceEvent::UpdateJob(template)
        };
        if self.event_tx.send(event).await.is_err() {
            return Some(Outcome::Shutdown);
        }
        None
    }

    async fn handle_command(&mut self, s: &mut Session, cmd: SourceCommand) -> Result<()> {
        match cmd {
            SourceCommand::SubmitShare(share) => {
                let submit = build_submit(s, &share)?;
                self.stats
                    .submitted(&submit.job_id.to_string(), submit.nonce);
                debug!(
                    job_id = submit.job_id,
                    nonce = format!("{:08x}", submit.nonce),
                    "Submitting share"
                );
                s.writer
                    .send(AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(
                        submit,
                    )))
                    .await
            }
            SourceCommand::UpdateHashRate(rate) => {
                self.expected_hashrate = rate;
                self.maybe_update_hashrate(s).await
            }
        }
    }

    async fn maybe_update_hashrate(&mut self, s: &mut Session) -> Result<()> {
        let now = f64::from(self.expected_hashrate);
        if now <= 0.0 {
            return Ok(());
        }
        let changed = (now - s.last_hashrate_sent).abs() / s.last_hashrate_sent.max(1.0)
            >= HASHRATE_CHANGE_RATIO;
        let due = s
            .last_hashrate_at
            .is_none_or(|t| t.elapsed() >= HASHRATE_UPDATE_INTERVAL);
        if !(changed && due) {
            return Ok(());
        }
        let update = UpdateChannelOwned {
            channel_id: s.channel_id,
            nominal_hash_rate: now as f32,
            maximum_target: [0xffu8; 32].into(),
        };
        s.writer
            .send(AnyMessageOwned::Mining(MiningOwned::UpdateChannel(update)))
            .await?;
        debug!(hashrate = %self.expected_hashrate.to_human_readable(), "Sent UpdateChannel");
        s.last_hashrate_sent = now;
        s.last_hashrate_at = Some(Instant::now());
        Ok(())
    }
}

enum SetupError {
    Fatal(anyhow::Error),
    /// The pool's answer was no (its error code).
    Refused(String),
    Transient(anyhow::Error),
}

async fn next(
    rx: &mut mpsc::Receiver<Result<AnyMessageOwned, String>>,
) -> Result<AnyMessageOwned, SetupError> {
    match time::timeout(SETUP_TIMEOUT, rx.recv()).await {
        Ok(Some(Ok(m))) => Ok(m),
        Ok(Some(Err(e))) => Err(SetupError::Transient(anyhow!(e))),
        Ok(None) => Err(SetupError::Transient(anyhow!("connection closed"))),
        Err(_) => Err(SetupError::Transient(anyhow!(
            "pool did not answer in time"
        ))),
    }
}

fn str255<T>(s: &str) -> Result<T, SetupError>
where
    T: for<'a> TryFrom<&'a str>,
{
    T::try_from(s).map_err(|_| {
        SetupError::Fatal(anyhow!(
            "'{s}' is too long for an SV2 string (max 255 bytes)"
        ))
    })
}

/// Aborts the reader task when the session ends, however it ends.
struct ReaderTask(JoinHandle<()>);
impl Drop for ReaderTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn read_loop(
    mut reader: noise::NoiseReader,
    tx: mpsc::Sender<Result<AnyMessageOwned, String>>,
) {
    loop {
        let result = reader.read_message().await.map_err(|e| format!("{e:#}"));
        let failed = result.is_err();
        if tx.send(result).await.is_err() || failed {
            return;
        }
    }
}

/// How many rollable extranonce bytes Mujina rolls, and how many leading
/// zero bytes pad the rest of the pool's rollable space.
pub(super) fn extranonce_split(rollable: usize) -> (usize, usize) {
    let rolled = rollable.min(MAX_ROLLED_EXTRANONCE);
    (rolled, rollable - rolled)
}

/// Share difficulty for logs; pool targets range from far below 1 (tests,
/// CPU miners) to millions.
pub(super) fn fmt_difficulty(target: Target) -> String {
    let d = target.difficulty_float();
    if d < 1.0 {
        format!("{d:.6}")
    } else {
        format!("{d:.1}")
    }
}

pub(super) fn build_template(
    job: &PoolJob,
    tip: &ChainTip,
    extranonce_prefix: &[u8],
    rollable: usize,
    target: Target,
) -> Result<JobTemplate> {
    // pool_sv2 already sends the witness-stripped coinbase; strip
    // defensively in case another pool doesn't. Too-short parts can't hold
    // a marker/flag at all, so only try when there's room.
    let (coinbase1, coinbase2) = if job.coinbase_prefix.len() > 6 {
        match try_strip_bip141(&job.coinbase_prefix, &job.coinbase_suffix) {
            Ok(Some(stripped)) => stripped,
            _ => (job.coinbase_prefix.clone(), job.coinbase_suffix.clone()),
        }
    } else {
        (job.coinbase_prefix.clone(), job.coinbase_suffix.clone())
    };

    let (rolled, pad) = extranonce_split(rollable);
    let mut extranonce1 = extranonce_prefix.to_vec();
    extranonce1.resize(extranonce_prefix.len() + pad, 0);

    let (mask, base) = if job.version_rolling_allowed {
        // BIP320 reserves bits 13-28 as rollable nonce space. A template can
        // still arrive with one set -- regtest's `testdummy` deployment
        // signals on bit 28 -- and VersionTemplate needs that region clear
        // in the base. The bits are about to be rolled anyway, and the
        // share check only compares bits outside the rolling mask, so clear
        // them rather than refuse the work.
        (GeneralPurposeBits::full(), job.version & !BIP320_GP_MASK)
    } else {
        (GeneralPurposeBits::none(), job.version)
    };
    let version = VersionTemplate::new(block::Version::from_consensus(base as i32), mask)
        .map_err(|e| anyhow!("job version {:#010x}: {e:?}", job.version))?;

    let merkle = MerkleRootTemplate {
        coinbase_prefix: coinbase1,
        extranonce_prefix: extranonce1,
        extranonce_range: ExtranonceRange::full(rolled)?,
        coinbase_suffix: coinbase2,
        merkle_branches: job
            .merkle_path
            .iter()
            .map(|h| TxMerkleNode::from_byte_array(*h))
            .collect(),
    };
    // Prove the parts assemble into a transaction before handing them on.
    merkle
        .compute_merkle_root(&ExtranonceRange::full(rolled)?.start())
        .map_err(|e| {
            anyhow!(
                "coinbase parts do not form a valid transaction with a {}+{} byte extranonce ({e})",
                extranonce_prefix.len() + pad,
                rolled
            )
        })?;

    Ok(JobTemplate {
        id: job.job_id.to_string(),
        prev_blockhash: tip.prev_hash,
        version,
        bits: tip.nbits,
        share_target: target,
        time: job.min_ntime.unwrap_or(tip.min_ntime).max(tip.min_ntime),
        merkle_root: MerkleRootKind::Computed(merkle),
    })
}

pub(super) fn verify_payout(template: &JobTemplate, expected: &ExpectedPayout) -> Result<()> {
    let MerkleRootKind::Computed(m) = &template.merkle_root else {
        bail!("job has no coinbase to verify");
    };
    let mut coinbase = m.coinbase_prefix.clone();
    coinbase.extend_from_slice(&m.extranonce_prefix);
    coinbase.resize(coinbase.len() + m.extranonce_range.width(), 0);
    coinbase.extend_from_slice(&m.coinbase_suffix);
    payout::check_coinbase(&coinbase, expected).map_err(|e| anyhow!(e))
}

fn build_submit(s: &mut Session, share: &Share) -> Result<SubmitSharesExtendedOwned> {
    let job_id: u32 = share
        .job_id
        .parse()
        .map_err(|_| anyhow!("share for non-SV2 job id '{}'", share.job_id))?;
    let (rolled, pad) = extranonce_split(s.rollable);
    let mut extranonce = vec![0u8; pad];
    match &share.extranonce {
        Some(en2) => en2.extend_vec(&mut extranonce),
        None => extranonce.resize(pad + rolled, 0),
    }
    s.sequence = s.sequence.wrapping_add(1);
    Ok(SubmitSharesExtendedOwned {
        channel_id: s.channel_id,
        sequence_number: s.sequence,
        job_id,
        nonce: share.nonce,
        ntime: share.time,
        version: share.version.to_consensus() as u32,
        extranonce: extranonce
            .try_into()
            .map_err(|_| anyhow!("extranonce too long"))?,
    })
}

#[cfg(test)]
mod tests {
    //! End-to-end tests against a mock pool that speaks real SV2: a Noise
    //! responder with an authority key, SRI's own message types, and SRI's
    //! own merkle-root code to validate what Mujina submits. The job is
    //! mainnet block 881,423 split the way an SV2 pool would send it, so a
    //! correct round trip must reproduce that block's real header hash.

    use super::*;
    use crate::job_source::test_blocks::block_881423 as blk;
    use crate::stratum_v2::url::encode_authority_pubkey;
    use bitcoin::{
        Address, Network, Transaction,
        block::Header,
        consensus::deserialize,
        secp256k1::{Keypair, Secp256k1, SecretKey},
    };
    use stratum_core::{
        channels_sv2::merkle_root::merkle_root_from_path,
        common_messages_sv2::SetupConnectionSuccess,
        mining_sv2::{
            NewExtendedMiningJobOwned, OpenExtendedMiningChannelSuccessOwned,
            SetNewPrevHashOwned as MiningSetNewPrevHashOwned, SetTargetOwned, SubmitSharesSuccess,
        },
        noise_sv2::Responder,
    };
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    const GP_MASK: u32 = 0x1fff_e000;

    struct MockPool {
        url: String,
        /// Header hash rebuilt from the first share, as the pool sees it.
        share: oneshot::Receiver<(SubmitSharesExtendedOwned, BlockHash)>,
        identity: oneshot::Receiver<String>,
    }

    fn authority() -> ([u8; 32], [u8; 32]) {
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let (xonly, _) = Keypair::from_secret_key(&secp, &sk).x_only_public_key();
        (xonly.serialize(), sk.secret_bytes())
    }

    /// Payout identity matching the golden coinbase's main output.
    fn golden_identity() -> String {
        let tx: Transaction = deserialize(blk::COINBASE_TX).unwrap();
        let spendable: Vec<_> = tx.output.iter().filter(|o| o.value.to_sat() > 0).collect();
        let main = spendable.iter().max_by_key(|o| o.value).unwrap();
        let addr = Address::from_script(&main.script_pubkey, Network::Bitcoin).unwrap();
        if spendable.len() == 1 {
            format!("sri/solo/{addr}/test")
        } else {
            format!("{addr}.test")
        }
    }

    async fn spawn_mock_pool() -> MockPool {
        let (public, secret) = authority();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!(
            "stratum2+tcp://127.0.0.1:{port}/{}",
            encode_authority_pubkey(&public)
        );
        let (share_tx, share_rx) = oneshot::channel();
        let (id_tx, id_rx) = oneshot::channel();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let responder =
                Responder::from_authority_kp(&public, &secret, Duration::from_secs(3600)).unwrap();
            let (mut rx, mut tx) = noise::accept(tcp, responder, Duration::from_secs(5))
                .await
                .unwrap();

            // SetupConnection
            let AnyMessageOwned::Common(CommonMessagesOwned::SetupConnection(setup)) =
                rx.read_message().await.unwrap()
            else {
                panic!("expected SetupConnection")
            };
            assert_eq!((setup.min_version, setup.max_version), (2, 2));
            assert_eq!(
                setup.flags & FLAG_REQUIRES_VERSION_ROLLING,
                FLAG_REQUIRES_VERSION_ROLLING
            );
            tx.send(AnyMessageOwned::Common(
                CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                }),
            ))
            .await
            .unwrap();

            // OpenExtendedMiningChannel
            let AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(open)) =
                rx.read_message().await.unwrap()
            else {
                panic!("expected OpenExtendedMiningChannel")
            };
            assert!(open.nominal_hash_rate > 0.0);
            let _ = id_tx.send(String::from_utf8_lossy(open.user_identity.as_bytes()).into_owned());

            let en1 = blk::extranonce_prefix_bytes().to_vec();
            let rollable = blk::extranonce_bytes().len();
            tx.send(AnyMessageOwned::Mining(
                MiningOwned::OpenExtendedMiningChannelSuccess(
                    OpenExtendedMiningChannelSuccessOwned {
                        request_id: open.request_id,
                        channel_id: 7,
                        target: [0xffu8; 32].into(),
                        extranonce_size: rollable as u16,
                        extranonce_prefix: en1.clone().try_into().unwrap(),
                        group_channel_id: 1,
                    },
                ),
            ))
            .await
            .unwrap();

            // Future job + activation, coinbase witness-stripped like pool_sv2.
            let (prefix, suffix) =
                try_strip_bip141(blk::coinbase_prefix_bytes(), blk::coinbase_suffix_bytes())
                    .unwrap()
                    .unwrap();
            let path: Vec<_> = blk::MERKLE_BRANCHES_BYTES
                .iter()
                .map(|b| (*b).into())
                .collect();
            let base_version = (blk::VERSION.to_consensus() as u32) & !GP_MASK;
            tx.send(AnyMessageOwned::Mining(MiningOwned::NewExtendedMiningJob(
                NewExtendedMiningJobOwned {
                    channel_id: 7,
                    job_id: 1,
                    min_ntime: stratum_core::binary_sv2::Sv2OptionOwned::new(None),
                    version: base_version,
                    version_rolling_allowed: true,
                    merkle_path: path.try_into().unwrap(),
                    coinbase_tx_prefix: prefix.clone().try_into().unwrap(),
                    coinbase_tx_suffix: suffix.clone().try_into().unwrap(),
                },
            )))
            .await
            .unwrap();
            tx.send(AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(
                MiningSetNewPrevHashOwned {
                    channel_id: 7,
                    job_id: 1,
                    prev_hash: blk::PREV_BLOCKHASH.to_byte_array().into(),
                    min_ntime: blk::TIME,
                    nbits: blk::BITS.to_consensus(),
                },
            )))
            .await
            .unwrap();
            // Vardiff moves the target while the job is active. Per the spec
            // it applies to later jobs; the source must not re-issue the
            // active one (that restarted the boards on work already done).
            tx.send(AnyMessageOwned::Mining(MiningOwned::SetTarget(
                SetTargetOwned {
                    channel_id: 7,
                    maximum_target: [0x7fu8; 32].into(),
                },
            )))
            .await
            .unwrap();

            // First share: rebuild the header exactly as SRI's pool does.
            let Ok(AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(share))) =
                rx.read_message().await
            else {
                return; // payout-mismatch test: no share ever arrives
            };
            let mut extranonce = en1.clone();
            extranonce.extend_from_slice(share.extranonce.as_bytes());
            let root =
                merkle_root_from_path(&prefix, &suffix, &extranonce, &blk::MERKLE_BRANCHES_BYTES)
                    .unwrap();
            let header = Header {
                version: block::Version::from_consensus(share.version as i32),
                prev_blockhash: *blk::PREV_BLOCKHASH,
                merkle_root: TxMerkleNode::from_byte_array(root),
                time: share.ntime,
                bits: *blk::BITS,
                nonce: share.nonce,
            };
            tx.send(AnyMessageOwned::Mining(MiningOwned::SubmitSharesSuccess(
                SubmitSharesSuccess {
                    channel_id: 7,
                    last_sequence_number: share.sequence_number,
                    new_submits_accepted_count: 1,
                    new_shares_sum: 1,
                },
            )))
            .await
            .unwrap();
            let _ = share_tx.send((share, header.block_hash()));
            // Hold the connection open until the test finishes.
            let _ = rx.read_message().await;
        });

        MockPool {
            url,
            share: share_rx,
            identity: id_rx,
        }
    }

    fn start_source(
        url: String,
        identity: String,
    ) -> (
        mpsc::Sender<SourceCommand>,
        mpsc::Receiver<SourceEvent>,
        CancellationToken,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::channel(10);
        let (event_tx, event_rx) = mpsc::channel(10);
        let shutdown = CancellationToken::new();
        let source = StratumV2Source::new(
            Sv2PoolConfig {
                url,
                user_identity: identity,
                user_agent: "mujina-test".into(),
            },
            cmd_rx,
            event_tx,
            shutdown.clone(),
        )
        .unwrap();
        tokio::spawn(source.run());
        (cmd_tx, event_rx, shutdown)
    }

    async fn next_event(rx: &mut mpsc::Receiver<SourceEvent>) -> SourceEvent {
        time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for event")
            .unwrap()
    }

    #[tokio::test]
    async fn round_trip_reproduces_real_block() {
        let pool = spawn_mock_pool().await;
        let identity = golden_identity();
        let (cmd_tx, mut events, shutdown) = start_source(pool.url.clone(), identity.clone());
        cmd_tx
            .send(SourceCommand::UpdateHashRate(HashRate::from(
                1_000_000_000_000u64,
            )))
            .await
            .unwrap();

        assert_eq!(pool.identity.await.unwrap(), identity);

        let SourceEvent::ReplaceJob(template) = next_event(&mut events).await else {
            panic!("expected ReplaceJob for the activated future job");
        };
        assert_eq!(template.prev_blockhash, *blk::PREV_BLOCKHASH);
        assert_eq!(template.bits, *blk::BITS);
        assert_eq!(template.time, blk::TIME);
        let MerkleRootKind::Computed(merkle) = &template.merkle_root else {
            panic!("expected computed merkle root")
        };
        assert_eq!(
            merkle.compute_merkle_root(&blk::EXTRANONCE).unwrap(),
            *blk::MERKLE_ROOT
        );
        // The pool's SetTarget must not re-issue the active job.
        assert!(
            time::timeout(Duration::from_millis(500), events.recv())
                .await
                .is_err(),
            "SetTarget re-issued the active job"
        );

        cmd_tx
            .send(SourceCommand::SubmitShare(Share {
                job_id: template.id.clone(),
                nonce: blk::NONCE,
                time: blk::TIME,
                version: *blk::VERSION,
                extranonce: Some(blk::EXTRANONCE),
            }))
            .await
            .unwrap();

        let (share, hash) = time::timeout(Duration::from_secs(10), pool.share)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(share.channel_id, 7);
        assert_eq!(share.job_id, 1);
        assert_eq!(share.extranonce.as_bytes(), blk::extranonce_bytes());
        assert_eq!(
            hash,
            *blk::BLOCK_HASH,
            "pool-side header must be the real block 881,423"
        );
        shutdown.cancel();
    }

    #[tokio::test]
    async fn refuses_work_that_pays_someone_else() {
        let pool = spawn_mock_pool().await;
        let not_the_payee =
            "sri/solo/bc1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3qccfmv3/test";
        let (cmd_tx, mut events, shutdown) = start_source(pool.url, not_the_payee.into());
        cmd_tx
            .send(SourceCommand::UpdateHashRate(HashRate::from(
                1_000_000_000_000u64,
            )))
            .await
            .unwrap();

        match next_event(&mut events).await {
            SourceEvent::ClearJobs => {}
            SourceEvent::ReplaceJob(_) | SourceEvent::UpdateJob(_) => {
                panic!("job paying another address reached the scheduler")
            }
        }
        shutdown.cancel();
    }

    #[test]
    fn inconsistent_extranonce_size_is_reported_clearly() {
        // Golden coinbase has room for 4+4 extranonce bytes; claim 4+8.
        let (prefix, suffix) =
            try_strip_bip141(blk::coinbase_prefix_bytes(), blk::coinbase_suffix_bytes())
                .unwrap()
                .unwrap();
        let job = PoolJob {
            job_id: 1,
            version: 0x2000_0000,
            version_rolling_allowed: true,
            merkle_path: blk::MERKLE_BRANCHES_BYTES.to_vec(),
            coinbase_prefix: prefix,
            coinbase_suffix: suffix,
            min_ntime: Some(blk::TIME),
        };
        let tip = ChainTip {
            prev_hash: *blk::PREV_BLOCKHASH,
            nbits: *blk::BITS,
            min_ntime: blk::TIME,
        };
        let en1 = blk::extranonce_prefix_bytes();
        assert!(build_template(&job, &tip, en1, 4, Target::MAX).is_ok());
        let err = build_template(&job, &tip, en1, 8, Target::MAX)
            .unwrap_err()
            .to_string();
        assert!(err.contains("do not form a valid transaction"), "{err}");
    }

    #[test]
    fn wide_extranonce_is_padded_consistently() {
        assert_eq!(extranonce_split(4), (4, 0));
        assert_eq!(extranonce_split(8), (8, 0));
        assert_eq!(extranonce_split(12), (8, 4));
    }

    #[test]
    fn signal_bit_in_rolling_region_is_rolled_over() {
        // Regtest signals its test deployment on bit 28, inside the BIP320
        // rolling mask: the job must still be mineable.
        let tip = ChainTip {
            prev_hash: BlockHash::all_zeros(),
            nbits: CompactTarget::from_consensus(0x207fffff),
            min_ntime: 1,
        };
        let mut job = PoolJob {
            job_id: 1,
            version: 0x3000_0000,
            version_rolling_allowed: true,
            merkle_path: vec![],
            coinbase_prefix: blk::coinbase_prefix_bytes().to_vec(),
            coinbase_suffix: blk::coinbase_suffix_bytes().to_vec(),
            min_ntime: Some(1),
        };
        let t = build_template(
            &job,
            &tip,
            blk::extranonce_prefix_bytes(),
            blk::EXTRANONCE.width(),
            Target::MAX,
        )
        .expect("bit 28 in the base must not make the job unmineable");
        assert_eq!(t.version.base().to_consensus(), 0x2000_0000);

        // Without version rolling there is nothing to roll over it: refuse.
        job.version_rolling_allowed = false;
        assert!(
            build_template(
                &job,
                &tip,
                blk::extranonce_prefix_bytes(),
                blk::EXTRANONCE.width(),
                Target::MAX
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn wrong_authority_key_never_yields_work() {
        let pool = spawn_mock_pool().await;
        // Same endpoint, different (valid) authority key.
        let secp = Secp256k1::new();
        let other = Keypair::from_secret_key(&secp, &SecretKey::from_slice(&[0x07; 32]).unwrap());
        let (base, _) = pool.url.rsplit_once('/').unwrap();
        let url = format!(
            "{base}/{}",
            encode_authority_pubkey(&other.x_only_public_key().0.serialize())
        );
        let (cmd_tx, mut events, shutdown) = start_source(url, golden_identity());
        cmd_tx
            .send(SourceCommand::UpdateHashRate(HashRate::from(
                1_000_000_000_000u64,
            )))
            .await
            .unwrap();

        let got = time::timeout(Duration::from_secs(3), events.recv()).await;
        assert!(
            matches!(got, Err(_) | Ok(Some(SourceEvent::ClearJobs))),
            "no job may arrive from an unauthenticated pool"
        );
        shutdown.cancel();
    }

    /// Manual end-to-end check of the real daemon: a mock pool on
    /// 127.0.0.1:43399 that validates every share it receives exactly like
    /// pool_sv2 would (SRI merkle code + header hash vs share target).
    ///
    /// Run it, then start `mujina-minerd` with the CPU miner pointed at the
    /// printed URL. Not part of the normal test run.
    #[tokio::test]
    #[ignore]
    async fn manual_mock_pool_for_daemon() {
        let (public, secret) = authority();
        let listener = TcpListener::bind("127.0.0.1:43399").await.unwrap();
        println!(
            "MOCK_POOL_URL=stratum2+tcp://127.0.0.1:43399/{}",
            encode_authority_pubkey(&public)
        );
        // The sample job pays block 881,423's real payee; use this identity
        // so the payout guard passes.
        println!("MOCK_POOL_USER={}", golden_identity());
        let (tcp, _) = listener.accept().await.unwrap();
        let responder =
            Responder::from_authority_kp(&public, &secret, Duration::from_secs(3600)).unwrap();
        let (mut rx, mut tx) = noise::accept(tcp, responder, Duration::from_secs(5))
            .await
            .unwrap();

        let AnyMessageOwned::Common(CommonMessagesOwned::SetupConnection(_)) =
            rx.read_message().await.unwrap()
        else {
            panic!()
        };
        tx.send(AnyMessageOwned::Common(
            CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            }),
        ))
        .await
        .unwrap();
        let AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(open)) =
            rx.read_message().await.unwrap()
        else {
            panic!()
        };
        println!(
            "channel opened: identity={} nominal_hashrate={}",
            String::from_utf8_lossy(open.user_identity.as_bytes()),
            open.nominal_hash_rate
        );

        // Share target ~2^-14 so even a debug-build CPU miner finds shares
        // every second or so.
        let mut be = [0xffu8; 32];
        be[..2].copy_from_slice(&[0x00, 0x03]);
        let target = Target::from_be_bytes(be);
        let en1 = vec![0xde, 0xad, 0xbe, 0xef];
        tx.send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannelSuccess(OpenExtendedMiningChannelSuccessOwned {
                request_id: open.request_id,
                channel_id: 7,
                target: target.to_le_bytes().into(),
                extranonce_size: 4, // golden scriptSig holds 4 + 4 extranonce bytes
                extranonce_prefix: en1.clone().try_into().unwrap(),
                group_channel_id: 1,
            }),
        ))
        .await
        .unwrap();

        let (prefix, suffix) =
            try_strip_bip141(blk::coinbase_prefix_bytes(), blk::coinbase_suffix_bytes())
                .unwrap()
                .unwrap();
        let path: Vec<_> = blk::MERKLE_BRANCHES_BYTES
            .iter()
            .map(|b| (*b).into())
            .collect();
        let base_version = (blk::VERSION.to_consensus() as u32) & !GP_MASK;
        tx.send(AnyMessageOwned::Mining(MiningOwned::NewExtendedMiningJob(
            NewExtendedMiningJobOwned {
                channel_id: 7,
                job_id: 1,
                min_ntime: stratum_core::binary_sv2::Sv2OptionOwned::new(None),
                version: base_version,
                version_rolling_allowed: true,
                merkle_path: path.try_into().unwrap(),
                coinbase_tx_prefix: prefix.clone().try_into().unwrap(),
                coinbase_tx_suffix: suffix.clone().try_into().unwrap(),
            },
        )))
        .await
        .unwrap();
        tx.send(AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(
            MiningSetNewPrevHashOwned {
                channel_id: 7,
                job_id: 1,
                prev_hash: blk::PREV_BLOCKHASH.to_byte_array().into(),
                min_ntime: blk::TIME,
                nbits: blk::BITS.to_consensus(),
            },
        )))
        .await
        .unwrap();

        let (mut valid, mut invalid) = (0u32, 0u32);
        let deadline = Instant::now() + Duration::from_secs(40);
        while Instant::now() < deadline {
            let Ok(Ok(msg)) = time::timeout(deadline - Instant::now(), rx.read_message()).await
            else {
                break;
            };
            let AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(share)) = msg else {
                continue;
            };
            let mut extranonce = en1.clone();
            extranonce.extend_from_slice(share.extranonce.as_bytes());
            let root =
                merkle_root_from_path(&prefix, &suffix, &extranonce, &blk::MERKLE_BRANCHES_BYTES)
                    .unwrap();
            let header = Header {
                version: block::Version::from_consensus(share.version as i32),
                prev_blockhash: *blk::PREV_BLOCKHASH,
                merkle_root: TxMerkleNode::from_byte_array(root),
                time: share.ntime,
                bits: *blk::BITS,
                nonce: share.nonce,
            };
            let ok = target.is_met_by(header.block_hash())
                && (share.version & !GP_MASK) == base_version
                && share.ntime >= blk::TIME;
            if ok {
                valid += 1
            } else {
                invalid += 1
            }
            println!(
                "share seq={} job={} nonce={:08x} version={:08x} valid={ok}",
                share.sequence_number, share.job_id, share.nonce, share.version
            );
            tx.send(AnyMessageOwned::Mining(MiningOwned::SubmitSharesSuccess(
                SubmitSharesSuccess {
                    channel_id: 7,
                    last_sequence_number: share.sequence_number,
                    new_submits_accepted_count: 1,
                    new_shares_sum: 1,
                },
            )))
            .await
            .unwrap();
        }
        println!("RESULT valid={valid} invalid={invalid}");
        assert!(valid > 0 && invalid == 0);
    }
}
