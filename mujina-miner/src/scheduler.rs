//! The scheduler module manages the distribution of mining jobs to hash boards
//! and ASIC chips.
//!
//! # Share Filtering (Three-Layer Architecture)
//!
//! Share filtering happens at three independent levels:
//!
//! **Layer 1 - Chip TicketMask (hardware pre-filter):**
//! - Configured by thread during initialization
//! - Chip only reports nonces meeting this threshold
//! - Set for frequent health signals (~1/sec at current hashrate)
//!
//! **Layer 2 - HashTask.share_target (scheduler target, per-thread):**
//! - Computed per thread from that thread's hashrate
//! - Clamps source difficulty between a measurement floor (1
//!   share/sec) and a flood ceiling (10 shares/sec)
//! - Feeds per-thread hashrate estimators with frequent samples
//! - Decoupled from pool difficulty so measurement works even
//!   when pool difficulty is very high
//!
//! **Layer 3 - JobTemplate.share_target (scheduler-to-source filter):**
//! - Set by pool via Stratum mining.set_difficulty
//! - Scheduler validates before forwarding to source
//! - Only pool-worthy shares submitted
//!
//! The scheduler receives shares meeting HashTask.share_target, uses them for
//! statistics and monitoring, then filters again before pool submission. This
//! provides accurate per-thread metrics while controlling network traffic.
//!
//! This is a work-in-progress. It's currently the main and initial place where
//! functionality is added, after which the functionality is refactored out to
//! where it belongs.

use slotmap::SlotMap;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{StreamExt, StreamMap};
use tokio_util::sync::CancellationToken;

use crate::api::commands::SchedulerCommand;
use crate::api_client::types::{
    ChipTelemetry, MinerTelemetry, SharePath, SourceTelemetry, ThreadTelemetry,
};
use crate::asic::hash_thread::{HashTask, HashThread, HashThreadEvent, Share};
use crate::job_source::{
    JobTemplate, MerkleRootKind, Share as SourceShare, SourceCommand, SourceEvent,
};
use crate::tracing::prelude::*;
use crate::types::{
    AlarmStatus, DebouncedAlarm, Difficulty, HashRate, HashrateEstimator, ShareRate, Target,
    expected_time_to_share_from_target,
};

/// Unique identifier for a job source, assigned by the scheduler.
type SourceId = slotmap::DefaultKey;

/// Unique identifier for a hash thread, assigned by the scheduler.
type ThreadId = slotmap::DefaultKey;

/// Unique identifier for a task, assigned by the scheduler.
type TaskId = slotmap::DefaultKey;

// StreamMap type aliases for cleaner function signatures.
// These are kept as locals in run() rather than struct fields to avoid
// borrow conflicts with tokio::select!.
type SourceEventStream = StreamMap<SourceId, ReceiverStream<SourceEvent>>;
type ThreadEventStream = StreamMap<ThreadId, ReceiverStream<HashThreadEvent>>;
type ShareStream = StreamMap<TaskId, ReceiverStream<Share>>;

/// Window duration for per-thread hashrate estimation.
const HASHRATE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Per-task share channel depth. See where the channel is created.
const SHARE_CHANNEL_CAPACITY: usize = 4096;

/// Fallback timeout for the startup gate, armed when the enumeration-complete
/// signal arrives. Keeps a board that never reports its hashrate from blocking
/// the first source broadcast forever.
const STARTUP_GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-thread measurement floor: minimum share rate for hashrate
/// estimation (8 shares/sec).
///
/// When pool difficulty is high relative to a thread's hashrate,
/// shares arrive too infrequently for the estimator to settle. The
/// scheduler overrides with an easier target so each thread produces
/// at least this many samples per second.
///
/// Was 1/sec. At that rate a 5-minute window holds ~300 shares, so a
/// board's measured hashrate wanders by ~6% (1 sigma) window to window
/// -- measured 13% and 22% swings between consecutive 5-minute reads on
/// a NerdQAxe++ -- which is enough to trip a 20% "hashrate dropped"
/// guard on noise alone. 8/sec puts the target below a BM13xx chain's
/// own ticket mask (~1 nonce/sec/chip at nameplate), so every nonce the
/// chips report is counted (expected work is taken at the stricter of
/// the two), roughly 4x the samples and half the noise. Still under the
/// flood cap, and only shares meeting the pool's target leave the miner.
const MEASUREMENT_SHARE_RATE: ShareRate = ShareRate::from_interval(Duration::from_millis(125));

/// Per-thread flood ceiling: maximum share rate to bound scheduler
/// processing and network traffic to the source (10 shares/sec).
///
/// This is deliberately much higher than a typical pool's target
/// share rate (~0.3/sec for ckpool). Capping closer to the pool's
/// target would mask the natural share flood that vardiff algorithms
/// use to raise difficulty---the pool would see a well-behaved rate
/// and never adjust. At 10/sec the pool sees a ~33x overshoot,
/// giving vardiff a clear signal to converge quickly.
const FLOOD_CAP_RATE: ShareRate = ShareRate::from_interval(Duration::from_millis(100));

/// Scheduler-side bookkeeping for an active task.
///
/// Each HashTask sent to a thread has a corresponding TaskEntry in the
/// scheduler. When a share arrives on the task's channel, this provides
/// routing: which source to submit to and the job template for validation.
#[derive(Debug)]
struct TaskEntry {
    /// Source that provided this job
    source_id: SourceId,

    /// Job template (shared with the HashTask sent to thread)
    template: Arc<JobTemplate>,

    /// Thread this task was assigned to
    thread_id: ThreadId,
}

/// Registration message for adding a job source to the scheduler.
///
/// The daemon creates sources and sends this message to register them.
/// The scheduler inserts the source into its SlotMap and begins listening
/// for events.
pub struct SourceRegistration {
    /// Source name for logging
    pub name: String,

    /// Connection URL for this source (e.g. "stratum+tcp://pool:3333").
    pub url: Option<String>,

    /// Event receiver for this source (UpdateJob, ReplaceJob, ClearJobs)
    pub event_rx: mpsc::Receiver<SourceEvent>,

    /// Command sender for this source (SubmitShare, etc.)
    pub command_tx: mpsc::Sender<SourceCommand>,

    /// Lane label ("pool", "btc", "bch") boards are routed by when more
    /// than one source runs. See [`RoutingConfig`].
    pub chain: Option<String>,

    /// Cancelled to stop the source when the scheduler retires it (replaced
    /// by a newer source for the same lane, or removed).
    pub stop: Option<CancellationToken>,
}

/// How boards are split across job sources when more than one runs (e.g.
/// Bitcoin Core for BTC and Bitcoin Cash Node for BCH).
///
/// Each hash thread has a *preferred* source and an *assigned* one. The
/// preferred source comes from a rule (`MUJINA_BOARD_CHAINS`) or, for
/// boards no rule names, from balancing: each new board goes to the source
/// with the fewest boards, and keeps it. The assigned source is the
/// preferred one, unless that source has had no work (node down, syncing)
/// for `failover_after`; then the board mines the up source with the fewest
/// boards until its own comes back. A board only ever gets work from its
/// assigned source, so two chains never fight over one board.
///
/// With a single source none of this applies: every board mines it, as
/// before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingConfig {
    /// `(pattern, chain)`, lower case: a thread whose name contains
    /// `pattern` prefers the source labelled `chain`.
    pub rules: Vec<(String, String)>,
    /// `None` = never fail over.
    pub failover_after: Option<Duration>,
    /// Lane for boards no rule names (`MUJINA_DEFAULT_LANE`), when that
    /// lane runs; otherwise they are balanced.
    pub default_lane: Option<String>,
    /// Fallback lanes, best first: sources that only take boards whose own
    /// lane (and every other lane in use) has had no work for
    /// `failover_after`. Set by the mining-source manager. The backup pool
    /// ([`BACKUP_POOL`]) is always one, and comes first for pool boards.
    pub fallback: Vec<String>,
}

/// Lane label of the backup pool (pool 2).
pub const BACKUP_POOL: &str = "pool2";

/// What one running source is doing, published every route tick for the
/// mining-source manager (it starts and stops the fallback lanes) and the
/// web page.
#[derive(Debug, Clone, Default, serde::Serialize, utoipa::ToSchema)]
pub struct SourceUse {
    /// Lane label ("pool", "pool2", "btc", "bch").
    pub lane: String,
    pub name: String,
    /// Has work now.
    pub up: bool,
    /// Seconds without work (since it started, or since its work stopped).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub down_secs: Option<u64>,
    /// Boards mining it now.
    pub boards: usize,
    /// Boards that belong to it (their own lane), wherever they mine now.
    pub own_boards: usize,
    /// A replacement still waiting for its first job.
    pub pending: bool,
    /// Only takes boards whose own lane has no work.
    pub fallback: bool,
}

static USAGE: std::sync::Mutex<Vec<SourceUse>> = std::sync::Mutex::new(Vec::new());

/// The sources as of the last route tick.
pub fn usage() -> Vec<SourceUse> {
    USAGE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Lanes a board can be put on.
pub const LANES: [&str; 3] = ["pool", "btc", "bch"];

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            failover_after: Some(DEFAULT_FAILOVER_AFTER),
            default_lane: None,
            fallback: Vec::new(),
        }
    }
}

/// How long a board's own node may be without work before the board is
/// lent to the other chain. Long enough to ride out a node restart.
const DEFAULT_FAILOVER_AFTER: Duration = Duration::from_secs(120);

/// How often routes are re-evaluated (failover and fail-back timing).
const ROUTE_INTERVAL: Duration = Duration::from_secs(5);

impl RoutingConfig {
    /// `MUJINA_BOARD_CHAINS="NerdQX-1a2b3c4d=btc, NerdQX-5e6f7a8b=bch"` and
    /// `MUJINA_CHAIN_FAILOVER_SECS` (default 120; `0` or `off` disables).
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(&crate::config::process_env)
    }

    /// The same, from any settings lookup (the env file on a reload).
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let rules = Self::parse_rules(&get("MUJINA_BOARD_CHAINS").unwrap_or_default())?;
        if let Some((_, lane)) = rules.iter().find(|(_, l)| !LANES.contains(&l.as_str())) {
            return Err(format!(
                "MUJINA_BOARD_CHAINS: unknown lane '{lane}' (pool, btc or bch)"
            ));
        }
        let default_lane = match get("MUJINA_DEFAULT_LANE").map(|v| v.to_ascii_lowercase()) {
            None => None,
            Some(v) if v == "auto" => None,
            Some(v) if LANES.contains(&v.as_str()) => Some(v),
            Some(v) => {
                return Err(format!(
                    "MUJINA_DEFAULT_LANE='{v}' should be pool, btc, bch or auto"
                ));
            }
        };
        let failover_after = match get("MUJINA_CHAIN_FAILOVER_SECS").unwrap_or_default().trim() {
            "" => Some(DEFAULT_FAILOVER_AFTER),
            "0" | "off" | "never" => None,
            v => Some(Duration::from_secs(v.parse().map_err(|_| {
                format!("MUJINA_CHAIN_FAILOVER_SECS='{v}' is not a number of seconds")
            })?)),
        };
        Ok(Self {
            rules,
            failover_after,
            default_lane,
            fallback: Vec::new(),
        })
    }

    pub(crate) fn parse_rules(raw: &str) -> Result<Vec<(String, String)>, String> {
        let mut rules = Vec::new();
        for item in raw
            .split([',', ';', '\n'])
            .map(str::trim)
            .filter(|i| !i.is_empty())
        {
            let (pattern, chain) = item.split_once('=').ok_or_else(|| {
                format!("MUJINA_BOARD_CHAINS entry '{item}' should be <board>=<chain>, e.g. NerdQX-1a2b3c4d=bch")
            })?;
            let (pattern, chain) = (pattern.trim(), chain.trim());
            if pattern.is_empty() || chain.is_empty() {
                return Err(format!("MUJINA_BOARD_CHAINS entry '{item}' is incomplete"));
            }
            rules.push((pattern.to_ascii_lowercase(), chain.to_ascii_lowercase()));
        }
        Ok(rules)
    }
}

/// Item the backplane sends to the scheduler on the thread-registration channel.
pub enum ThreadRegistration {
    /// A new hash thread to schedule.
    Thread(Box<dyn HashThread>),

    /// Initial enumeration across all transports is complete.
    ///
    /// Sent once, after every starting thread, so the scheduler knows its
    /// initial board set is fully registered.
    InitialEnumerationComplete,
}

impl SourceEntry {
    /// The chain this source mines, for the per-chain share path.
    fn chain_key(&self) -> String {
        self.chain.clone().unwrap_or_else(|| {
            if self.url.as_deref().is_some_and(|u| u.starts_with("bch+")) {
                "bch".into()
            } else {
                "btc".into()
            }
        })
    }
}

/// Internal scheduler tracking for a registered source.
#[derive(Debug)]
struct SourceEntry {
    /// Source name for logging
    name: String,

    /// Connection URL for this source.
    url: Option<String>,

    /// Command channel for sending to this source
    command_tx: mpsc::Sender<SourceCommand>,

    /// Last job received from this source (for assigning to newly-arriving threads)
    last_job: Option<Arc<JobTemplate>>,

    /// Debounced alarm for high-difficulty warnings.
    difficulty_alarm: DebouncedAlarm,

    /// Chain label for routing.
    chain: Option<String>,

    /// Since when this source has had no work (`None` while it has some).
    /// A source starts out down: it has no work until its first job.
    down_since: Option<Instant>,

    /// Stops the source when it is retired.
    stop: Option<CancellationToken>,

    /// Registered to replace the running source of the same lane. Gets no
    /// boards until its first job; then the old one is retired and its
    /// boards move here (see [`Scheduler::promote`]).
    pending: bool,
}

/// Whether to update alongside existing work or replace it.
#[derive(Debug)]
enum AssignMode {
    /// Add new task alongside existing (UpdateJob behavior)
    Update,
    /// Invalidate old tasks, replace current work (ReplaceJob behavior)
    Replace,
}

/// Scheduler-side bookkeeping for a hash thread.
struct ThreadEntry {
    thread: Box<dyn HashThread>,
    hashrate: HashrateEstimator,

    /// Per-chip estimators, for chains whose shares identify the chip that
    /// found them. Keyed by chip index and created on first share from
    /// that chip, so a chip that never reports simply never appears --
    /// which is itself the signal that it is dead.
    chip_hashrates: BTreeMap<u8, HashrateEstimator>,

    /// Hashrate the thread declared via `ExpectedHashRate`, `None` until its
    /// first report.
    expected: Option<HashRate>,

    /// Source this thread belongs to (multi-source routing).
    preferred: Option<SourceId>,

    /// Source this thread is mining right now (multi-source routing).
    assigned: Option<SourceId>,
}

/// Core scheduler state.
///
/// StreamMaps are kept separate (in `run()`) to avoid borrow conflicts with
/// `tokio::select!`. This struct holds the business state that methods operate
/// on.
struct Scheduler {
    /// Source storage and command channels
    sources: SlotMap<SourceId, SourceEntry>,

    /// Thread storage
    threads: SlotMap<ThreadId, ThreadEntry>,

    /// Task bookkeeping (maps tasks to sources/threads)
    tasks: SlotMap<TaskId, TaskEntry>,

    /// Mining statistics
    stats: MiningStats,

    /// Track thread count for disconnect detection
    last_thread_count: usize,

    /// Holds the first source broadcast until startup enumeration completes
    startup_gate: StartupGate,

    /// Mining paused
    paused: bool,

    /// How threads are split across sources.
    routing: RoutingConfig,

    /// Since when boards (threads with an expected hashrate) have been
    /// here. A source's time without work counts only from then: pools
    /// connect only once there is hashrate to declare, so at startup every
    /// source is "down" until the boards come up, and that is no outage.
    boards_since: Option<Instant>,
}

impl Scheduler {
    fn with_routing(routing: RoutingConfig) -> Self {
        Self {
            sources: SlotMap::new(),
            threads: SlotMap::new(),
            tasks: SlotMap::new(),
            stats: MiningStats::default(),
            last_thread_count: 0,
            startup_gate: StartupGate::new(),
            paused: false,
            routing,
            boards_since: None,
        }
    }

    /// Keep [`Self::boards_since`] up to date.
    fn note_boards(&mut self, now: Instant) {
        if self.eligible_thread_ids().next().is_some() {
            self.boards_since.get_or_insert(now);
        } else {
            self.boards_since = None;
        }
    }

    /// How long a source has been without work while boards were here.
    fn down_for(&self, id: SourceId, now: Instant) -> Option<Duration> {
        let since = self.sources.get(id)?.down_since?;
        let from = self.boards_since.map_or(now, |b| b.max(since));
        Some(now.saturating_duration_since(from))
    }

    /// More than one source: threads are routed (see [`RoutingConfig`]).
    fn multi_source(&self) -> bool {
        self.sources.len() > 1
    }

    fn source_label(&self, id: SourceId) -> String {
        self.sources
            .get(id)
            .map(|s| s.chain.clone().unwrap_or_else(|| s.name.clone()))
            .unwrap_or_else(|| "none".into())
    }

    fn source_is_up(&self, id: SourceId) -> bool {
        self.sources.get(id).is_some_and(|s| s.last_job.is_some())
    }

    /// A lane that only takes boards when theirs has no work.
    fn is_fallback_lane(&self, lane: Option<&str>) -> bool {
        lane.is_some_and(|l| l == BACKUP_POOL || self.routing.fallback.iter().any(|f| f == l))
    }

    fn is_fallback(&self, id: SourceId) -> bool {
        self.sources
            .get(id)
            .is_some_and(|s| self.is_fallback_lane(s.chain.as_deref()))
    }

    /// Sources boards may be routed to (not a replacement still waiting
    /// for its first job).
    fn routable(&self) -> impl Iterator<Item = SourceId> + '_ {
        self.sources
            .iter()
            .filter(|(_, s)| !s.pending)
            .map(|(id, _)| id)
    }

    /// Sources a board can belong to: routable, and not a fallback.
    fn primaries(&self) -> impl Iterator<Item = SourceId> + '_ {
        self.routable().filter(|id| !self.is_fallback(*id))
    }

    /// Where a board whose own source `preferred` has no work goes, best
    /// first: the backup pool (for pool boards), the other lanes in use,
    /// then the fallback lanes in their order.
    fn fallback_order(&self, thread_id: ThreadId, preferred: SourceId) -> Vec<SourceId> {
        let mut order = Vec::new();
        let own = self.sources.get(preferred).and_then(|s| s.chain.clone());
        if own.as_deref() == Some("pool")
            && let Some(b) = self.lane_source(BACKUP_POOL)
        {
            order.push(b);
        }
        let mut others: Vec<SourceId> = self.primaries().filter(|id| *id != preferred).collect();
        others.sort_by_key(|sid| {
            self.threads
                .iter()
                .filter(|(tid, t)| *tid != thread_id && t.assigned == Some(*sid))
                .count()
        });
        order.extend(others);
        for lane in &self.routing.fallback {
            if let Some(id) = self.lane_source(lane)
                && !order.contains(&id)
                && id != preferred
            {
                order.push(id);
            }
            // The backup pool follows the pool when the pool is a fallback.
            if lane == "pool"
                && let Some(b) = self.lane_source(BACKUP_POOL)
                && !order.contains(&b)
            {
                order.push(b);
            }
        }
        order
    }

    /// The source a thread is mining now: its route, or (before routing
    /// began, with a single source) the source of its tasks.
    fn current_source(&self, thread_id: ThreadId) -> Option<SourceId> {
        self.threads
            .get(thread_id)
            .and_then(|t| t.assigned)
            .or_else(|| {
                self.tasks
                    .values()
                    .find(|t| t.thread_id == thread_id)
                    .map(|t| t.source_id)
            })
    }

    fn lane_source(&self, lane: &str) -> Option<SourceId> {
        self.sources
            .iter()
            .find(|(_, s)| !s.pending && s.chain.as_deref() == Some(lane))
            .map(|(id, _)| id)
    }

    /// A lane's source, when boards can belong to it (not a fallback).
    fn primary_lane_source(&self, lane: &str) -> Option<SourceId> {
        self.lane_source(lane).filter(|id| !self.is_fallback(*id))
    }

    /// The source a thread should belong to: a matching rule, else the one
    /// it already has, else the source with the fewest threads.
    fn preferred_source(&self, thread_id: ThreadId) -> Option<SourceId> {
        let entry = self.threads.get(thread_id)?;
        let name = entry.thread.name().to_ascii_lowercase();
        for (pattern, chain) in &self.routing.rules {
            if name.contains(pattern.as_str())
                && let Some(id) = self.primary_lane_source(chain)
            {
                return Some(id);
            }
        }
        if let Some(p) = entry
            .preferred
            .filter(|p| self.sources.get(*p).is_some_and(|s| !s.pending) && !self.is_fallback(*p))
        {
            return Some(p);
        }
        if let Some(id) = self
            .routing
            .default_lane
            .as_deref()
            .and_then(|l| self.primary_lane_source(l))
        {
            return Some(id);
        }
        // Balance: fewest threads already preferring it; ties go to the
        // earliest-registered source (the primary).
        self.primaries().min_by_key(|sid| {
            self.threads
                .iter()
                .filter(|(tid, t)| *tid != thread_id && t.preferred == Some(*sid))
                .count()
        })
    }

    /// Where a thread should mine now, given its preferred source.
    fn actual_source(&self, thread_id: ThreadId, preferred: SourceId, now: Instant) -> SourceId {
        if self.source_is_up(preferred) {
            return preferred;
        }
        // Never move a board off work onto a source that has none: a board
        // routed somewhere new (a lane switch, a new pool) keeps mining what
        // it has until the new source sends its first job.
        let current = self.current_source(thread_id).filter(|c| {
            *c != preferred
                && self.source_is_up(*c)
                && self.sources.get(*c).is_some_and(|s| !s.pending)
        });
        let down_long_enough = self
            .routing
            .failover_after
            .is_some_and(|after| self.down_for(preferred, now).is_some_and(|d| d >= after));
        if !down_long_enough {
            return current.unwrap_or(preferred);
        }
        // Lend the thread to the best source that has work: the backup
        // pool, another lane in use (fewest threads), then the fallback
        // lanes. Re-checked every tick, so a board moves back up the chain
        // as soon as something better has work again.
        self.fallback_order(thread_id, preferred)
            .into_iter()
            .find(|sid| self.source_is_up(*sid))
            .or(current)
            .unwrap_or(preferred)
    }

    /// Publish what each source is doing (see [`usage`]).
    fn publish_usage(&mut self) {
        let now = Instant::now();
        self.note_boards(now);
        let multi = self.multi_source();
        let eligible = self.eligible_thread_ids().count();
        let list: Vec<SourceUse> = self
            .sources
            .iter()
            .map(|(id, s)| SourceUse {
                lane: s.chain.clone().unwrap_or_default(),
                name: s.name.clone(),
                up: s.last_job.is_some(),
                down_secs: self.down_for(id, now).map(|d| d.as_secs()),
                boards: if multi {
                    self.threads
                        .values()
                        .filter(|t| t.assigned == Some(id))
                        .count()
                } else if s.last_job.is_some() {
                    eligible
                } else {
                    0
                },
                own_boards: if multi {
                    self.threads
                        .values()
                        .filter(|t| t.preferred == Some(id))
                        .count()
                } else {
                    eligible
                },
                pending: s.pending,
                fallback: self.is_fallback(id),
            })
            .collect();
        let in_use = |lane: &str| list.iter().any(|u| u.lane == lane && u.boards > 0);
        crate::job_source::pool_stats::set_in_use(in_use("pool"), in_use(BACKUP_POOL));
        *USAGE.lock().unwrap_or_else(|e| e.into_inner()) = list;
    }

    /// Re-evaluate every thread's preferred and assigned source and move
    /// the ones that changed. Sources that gained or lost threads re-issue
    /// their current job so the extranonce space is re-split.
    async fn reroute(&mut self, share_channels: &mut ShareStream) {
        let now = Instant::now();
        self.note_boards(now);
        if !self.multi_source() {
            return;
        }
        let mut changes = Vec::new();
        let mut allocation_changed = false;
        let ids: Vec<ThreadId> = self.eligible_thread_ids().collect();
        for tid in ids {
            let Some(preferred) = self.preferred_source(tid) else {
                continue;
            };
            let actual = self.actual_source(tid, preferred, now);
            let entry = &mut self.threads[tid];
            if entry.preferred != Some(preferred) {
                allocation_changed = true;
            }
            if entry.preferred != Some(preferred) || entry.assigned != Some(actual) {
                changes.push((tid, preferred, entry.assigned, actual));
            }
            // Record the choice now, so the next board is balanced against
            // it (a second lane added: boards spread over both, not all
            // onto the first).
            entry.preferred = Some(preferred);
        }
        if changes.is_empty() {
            return;
        }

        let mut affected: Vec<SourceId> = Vec::new();
        for (tid, preferred, old, new) in changes {
            if old != Some(new) {
                let name = self.threads[tid].thread.name().to_string();
                let reason = if new == preferred {
                    "its lane"
                } else {
                    "failover: its own source has had no work"
                };
                info!(
                    thread = %name,
                    from = %old.map(|o| self.source_label(o)).unwrap_or_else(|| "-".into()),
                    to = %self.source_label(new),
                    reason,
                    "Board routed"
                );
                self.remove_tasks_where(share_channels, |e| e.thread_id == tid);
                affected.extend(old);
                affected.push(new);
            }
            let entry = &mut self.threads[tid];
            entry.preferred = Some(preferred);
            entry.assigned = Some(new);
        }
        affected.sort();
        affected.dedup();
        for sid in affected {
            if let Some(job) = self.sources.get(sid).and_then(|s| s.last_job.clone()) {
                self.assign_job_to_threads(
                    AssignMode::Replace,
                    sid,
                    (*job).clone(),
                    share_channels,
                )
                .await;
            }
        }
        if allocation_changed && !self.startup_gate.is_holding() {
            self.broadcast_hashrate_change().await;
        }
        // The page and the fallback supervisor see the move at once.
        self.publish_usage();
    }

    /// Aggregate measured hashrate from per-thread estimators.
    ///
    /// Returns the truth: zero if no shares have been recorded yet.
    fn measured_hashrate(&mut self) -> HashRate {
        self.threads
            .values_mut()
            .map(|entry| entry.hashrate.hashrate())
            .sum()
    }

    /// Aggregate of the hashrates threads declared they expect to deliver.
    ///
    /// Feed-forward, summed across threads that have reported; a thread that
    /// has not yet reported contributes nothing. Drives source difficulty and
    /// the difficulty-too-high warning, where a zero at startup is unhelpful.
    fn expected_hashrate(&self) -> HashRate {
        self.threads
            .values()
            .filter_map(|entry| entry.expected)
            .sum()
    }

    /// Expected hashrate allocated to one source.
    ///
    /// Degenerate today: the source gets the full aggregate. The signature
    /// takes a source so a proportional split across sources is a localized
    /// change here.
    fn allocated_hashrate(&self, source_id: SourceId) -> HashRate {
        // A replacement waiting for its first job is sized for the boards it
        // will take over: a pool connects only once it has hashrate, so with
        // none it would never get work and never take over.
        if let Some(lane) = self
            .sources
            .get(source_id)
            .filter(|s| s.pending)
            .and_then(|s| s.chain.clone())
        {
            return match self.lane_source(&lane) {
                Some(current) => self.allocated_hashrate(current),
                None => self.expected_hashrate(),
            };
        }
        // A fallback is sized for the boards lent to it, or for every board
        // while it waits (a pool connects only once it has hashrate).
        if self.is_fallback(source_id) {
            let lent: HashRate = self
                .threads
                .values()
                .filter(|t| t.assigned == Some(source_id))
                .filter_map(|t| t.expected)
                .sum();
            return if lent.is_zero() {
                self.expected_hashrate()
            } else {
                lent
            };
        }
        // One source boards belong to (plus replacements and fallbacks): it
        // gets every board.
        if self.primaries().count() <= 1 {
            return self.expected_hashrate();
        }
        // A thread counts for its own source even while lent to another, so
        // a down source still sees hashrate to connect and size work for.
        self.threads
            .values()
            .filter(|t| t.preferred == Some(source_id) || t.assigned == Some(source_id))
            .filter_map(|t| t.expected)
            .sum()
    }

    /// Threads eligible for work: those that have reported an expected hashrate.
    fn eligible_thread_ids(&self) -> impl Iterator<Item = ThreadId> + '_ {
        self.threads
            .iter()
            .filter(|(_, entry)| entry.expected.is_some())
            .map(|(id, _)| id)
    }

    /// Eligible threads that take work from `source_id`: all of them with a
    /// single source, otherwise those routed to it.
    fn eligible_thread_ids_for(&self, source_id: SourceId) -> Vec<ThreadId> {
        let multi = self.multi_source();
        self.eligible_thread_ids()
            .filter(|id| !multi || self.threads[*id].assigned == Some(source_id))
            .collect()
    }

    /// Build a [`MinerTelemetry`] snapshot from current scheduler state.
    ///
    /// The scheduler contributes aggregate stats and source info. Board
    /// and thread details come from the backplane, not the scheduler, so
    /// `boards` is left empty here.
    fn compute_miner_telemetry(&mut self) -> MinerTelemetry {
        let multi = self.multi_source();
        MinerTelemetry {
            // Config, not measurement: the API layer fills this in.
            name: None,
            uptime_secs: self.stats.start_time.elapsed().as_secs(),
            hashrate: u64::from(self.measured_hashrate()),
            shares_submitted: self.stats.shares_submitted,
            best_share: self.stats.best_share,
            share_path: Some(self.stats.share_path.clone()),
            paused: self.paused,
            boards: vec![],
            // The scheduler is the only place that measures per-thread
            // hashrate. Publishing it lets the API attach each thread to
            // the board that owns it; without this a multi-board miner can
            // report an aggregate and nothing else, and has to guess at the
            // split.
            threads: self
                .threads
                .values_mut()
                .map(|entry| {
                    let status = entry.thread.status();
                    ThreadTelemetry {
                        chain: entry
                            .assigned
                            .filter(|_| multi)
                            .and_then(|a| self.sources.get(a).and_then(|s| s.chain.clone())),
                        home_chain: entry
                            .preferred
                            .filter(|_| multi)
                            .and_then(|p| self.sources.get(p).and_then(|s| s.chain.clone())),
                        name: entry.thread.name().to_string(),
                        hashrate: u64::from(entry.hashrate.hashrate()),
                        is_active: status.is_active,
                        nonces: status.chip_shares_found,
                        hw_errors: status.hardware_errors,
                        chips: entry
                            .chip_hashrates
                            .iter_mut()
                            .map(|(index, estimator)| ChipTelemetry {
                                index: *index,
                                hashrate: u64::from(estimator.hashrate()),
                            })
                            .collect(),
                    }
                })
                .collect(),
            sources: self
                .sources
                .values()
                .map(|s| SourceTelemetry {
                    chain: s.chain.clone(),
                    name: s.name.clone(),
                    url: s.url.clone(),
                    pending: s.pending,
                    has_work: s.last_job.is_some(),
                    difficulty: s.last_job.as_ref().map(|j| {
                        let d = Difficulty::from_target(j.share_target).as_f64();
                        if d >= 10.0 { d.round() } else { d }
                    }),
                })
                .collect(),
        }
    }

    /// Compute the per-thread scheduler target for HashTask.
    ///
    /// Clamps the source's pool difficulty between a measurement floor
    /// (1 share/sec) and a flood ceiling (10 shares/sec). When pool
    /// difficulty falls outside this range, the scheduler target
    /// overrides it; when inside, the source target passes through.
    fn compute_scheduler_target(hashrate: HashRate, source_target: Target) -> Target {
        if hashrate.is_zero() {
            return source_target;
        }

        let measurement_target = MEASUREMENT_SHARE_RATE.to_target(hashrate);
        let flood_cap_target = FLOOD_CAP_RATE.to_target(hashrate);

        source_target.clamp(measurement_target, flood_cap_target)
    }

    /// Pairs every source's command sender with its current hashrate allocation.
    ///
    /// Collected up front so the caller can send without holding `&self`
    /// across await points (Scheduler contains Box<dyn HashThread>, not Sync).
    fn collect_hashrate_updates(&self) -> Vec<(mpsc::Sender<SourceCommand>, HashRate)> {
        self.sources
            .iter()
            .map(|(id, s)| (s.command_tx.clone(), self.allocated_hashrate(id)))
            .collect()
    }

    /// React to a change in aggregate hashrate: reset the high-difficulty
    /// warning debounce and resend every source its current allocation.
    async fn broadcast_hashrate_change(&mut self) {
        for source in self.sources.values_mut() {
            source.difficulty_alarm.reset();
        }
        let updates = self.collect_hashrate_updates();
        send_hashrate_updates(updates).await;
    }

    /// Remove tasks matching a predicate, closing their share channels.
    fn remove_tasks_where(
        &mut self,
        share_channels: &mut ShareStream,
        predicate: impl Fn(&TaskEntry) -> bool,
    ) {
        let task_ids: Vec<TaskId> = self
            .tasks
            .iter()
            .filter(|(_, entry)| predicate(entry))
            .map(|(id, _)| id)
            .collect();

        for task_id in task_ids {
            self.tasks.remove(task_id);
            share_channels.remove(&task_id);
        }
    }

    /// Handle registration of a new job source.
    async fn handle_source_registration(
        &mut self,
        registration: SourceRegistration,
        source_events: &mut SourceEventStream,
    ) {
        // A second source for a lane that already runs one replaces it, but
        // only once it has work: until then the boards stay where they are.
        let lane = registration.chain.clone();
        let mut pending = false;
        if let Some(lane) = lane.as_deref() {
            // An older replacement that never got work is dropped for this one.
            let stale: Vec<SourceId> = self
                .sources
                .iter()
                .filter(|(_, s)| s.pending && s.chain.as_deref() == Some(lane))
                .map(|(id, _)| id)
                .collect();
            for id in stale {
                info!(lane, "Dropping a replacement source that never got work");
                self.retire(id, source_events);
            }
            pending = self.lane_source(lane).is_some();
        }
        let source_id = self.sources.insert(SourceEntry {
            name: registration.name.clone(),
            url: registration.url,
            command_tx: registration.command_tx,
            last_job: None,
            difficulty_alarm: DebouncedAlarm::new(HIGH_DIFFICULTY_DEBOUNCE),
            chain: registration.chain.clone(),
            down_since: Some(Instant::now()),
            stop: registration.stop,
            pending,
        });
        source_events.insert(source_id, ReceiverStream::new(registration.event_rx));
        debug!(source_id = ?source_id, name = %registration.name, "Source registered");
        if pending {
            info!(
                lane = %lane.as_deref().unwrap_or("-"),
                name = %registration.name,
                "New source for a running lane: boards keep mining the current one until it has work"
            );
        }

        if self.multi_source() {
            info!(
                sources = self.sources.len(),
                chain = %registration.chain.as_deref().unwrap_or("-"),
                "Multiple sources: boards are routed per chain (MUJINA_BOARD_CHAINS)"
            );
        }

        // A new source changes how the total is divided, so re-send every
        // source its allocation. While the startup gate holds, skip it; the
        // broadcast when the gate opens covers every source.
        if !self.startup_gate.is_holding() {
            self.broadcast_hashrate_change().await;
        }
    }

    /// Stop a source and forget it. Threads that were on it lose their
    /// route (the next reroute gives them one); its tasks are dropped.
    fn retire(&mut self, id: SourceId, source_events: &mut SourceEventStream) {
        let Some(entry) = self.sources.remove(id) else {
            return;
        };
        source_events.remove(&id);
        if let Some(stop) = &entry.stop {
            stop.cancel();
        }
        self.tasks.retain(|_, t| t.source_id != id);
        for t in self.threads.values_mut() {
            if t.preferred == Some(id) {
                t.preferred = None;
            }
            if t.assigned == Some(id) {
                t.assigned = None;
            }
        }
        debug!(name = %entry.name, "Source retired");
    }

    /// A replacement got its first job: move the old source's boards to it
    /// and retire the old one.
    async fn promote(
        &mut self,
        new: SourceId,
        source_events: &mut SourceEventStream,
        share_channels: &mut ShareStream,
    ) {
        let Some(lane) = self.sources.get(new).and_then(|s| s.chain.clone()) else {
            return;
        };
        let old = self.lane_source(&lane);
        if let Some(entry) = self.sources.get_mut(new) {
            entry.pending = false;
        }
        if let Some(old) = old {
            let old_name = self.sources[old].name.clone();
            for t in self.threads.values_mut() {
                if t.preferred == Some(old) {
                    t.preferred = Some(new);
                }
                if t.assigned == Some(old) {
                    t.assigned = Some(new);
                }
            }
            self.remove_tasks_where(share_channels, |e| e.source_id == old);
            self.retire(old, source_events);
            info!(
                lane = %lane,
                from = %old_name,
                to = %self.sources[new].name,
                "Switched source: the new one has work, the old one is stopped"
            );
        }
        if let Some(job) = self.sources.get(new).and_then(|s| s.last_job.clone()) {
            self.assign_job_to_threads(AssignMode::Replace, new, (*job).clone(), share_channels)
                .await;
        }
        self.reroute(share_channels).await;
        if !self.startup_gate.is_holding() {
            self.broadcast_hashrate_change().await;
        }
    }

    /// Remove every source of a lane (it was turned off).
    async fn remove_lane(
        &mut self,
        lane: &str,
        source_events: &mut SourceEventStream,
        share_channels: &mut ShareStream,
    ) {
        let ids: Vec<SourceId> = self
            .sources
            .iter()
            .filter(|(_, s)| s.chain.as_deref() == Some(lane))
            .map(|(id, _)| id)
            .collect();
        for id in ids {
            self.remove_tasks_where(share_channels, |e| e.source_id == id);
            self.retire(id, source_events);
        }
        info!(lane, "Lane turned off; its boards move to what still runs");
        // With one source left there is no routing: give everyone its job.
        if !self.multi_source()
            && let Some((id, job)) = self
                .sources
                .iter()
                .next()
                .and_then(|(id, s)| s.last_job.clone().map(|j| (id, j)))
        {
            self.assign_job_to_threads(AssignMode::Replace, id, (*job).clone(), share_channels)
                .await;
        }
        self.reroute(share_channels).await;
        if !self.startup_gate.is_holding() {
            self.broadcast_hashrate_change().await;
        }
    }

    /// New work from `source_id` reached every thread: the share path's
    /// first stage, overall and for that source's chain.
    fn record_job_time(&mut self, source_id: SourceId, received: std::time::Instant) {
        self.stats.share_path.job.add_since(received);
        if let Some(source) = self.sources.get(source_id) {
            self.stats
                .share_path
                .chains
                .entry(source.chain_key())
                .or_default()
                .job
                .add_since(received);
        }
    }

    /// Assign or replace work on all threads from a job template.
    async fn assign_job_to_threads(
        &mut self,
        mode: AssignMode,
        source_id: SourceId,
        job_template: JobTemplate,
        share_channels: &mut ShareStream,
    ) {
        let source_name = self
            .sources
            .get(source_id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "unknown".to_string());

        // Extract extranonce range (only supported for computed merkle roots)
        let full_extranonce_range = match &job_template.merkle_root {
            MerkleRootKind::Computed(template) => template.extranonce_range,
            MerkleRootKind::Fixed(_) => {
                error!(job_id = %job_template.id, "Header-only jobs not supported");
                return;
            }
        };

        let template = Arc::new(job_template);

        // Reset debounce when difficulty changes so the alarm doesn't
        // fire during the transient after a pool adjustment.
        if let Some(source) = self.sources.get_mut(source_id) {
            let prev_target = source.last_job.as_ref().map(|j| j.share_target);
            if prev_target != Some(template.share_target) {
                source.difficulty_alarm.reset();
            }
            source.last_job = Some(template.clone());
            source.down_since = None;
        }

        // Skip assignment if no threads registered yet
        if self.threads.is_empty() {
            debug!(source = %source_name, "No threads yet, job cached for later");
            return;
        }

        // Debounced difficulty warning
        let hashrate = self.expected_hashrate();
        if let Some(source) = self.sources.get_mut(source_id) {
            let too_high = is_difficulty_too_high(&template, hashrate);
            match source.difficulty_alarm.check(too_high) {
                AlarmStatus::Triggered => {
                    let difficulty = Difficulty::from_target(template.share_target);
                    warn!(
                        source = %source_name,
                        job_id = %template.id,
                        difficulty = %difficulty,
                        hashrate = %hashrate.to_human_readable(),
                        expected_share_interval =
                            %format_duration(expected_time_to_share_from_target(
                                template.share_target, hashrate).as_secs()),
                        "Share difficulty too high for hashrate \
                         (expected > 5 min between shares)"
                    );
                }
                AlarmStatus::Resolved => {
                    info!(
                        source = %source_name,
                        "Share difficulty now acceptable for hashrate"
                    );
                }
                _ => {}
            }
        }

        // If replacing, invalidate old tasks for this source first
        if matches!(mode, AssignMode::Replace) {
            self.remove_tasks_where(share_channels, |e| e.source_id == source_id);
        }

        // Split the extranonce range evenly across the currently-eligible threads.
        //
        // TODO: A thread that becomes eligible later is handed the full extranonce
        // range on its first report, overlapping these slices until the next
        // job re-splits.
        let eligible: Vec<ThreadId> = self.eligible_thread_ids_for(source_id);
        if eligible.is_empty() {
            debug!(source = %source_name, "No eligible threads yet, job cached for later");
            return;
        }
        let extranonce_slices = full_extranonce_range
            .split(eligible.len())
            .expect("Failed to split extranonce range among threads");

        for (thread_id, extranonce_range) in eligible.into_iter().zip(extranonce_slices) {
            let starting_extranonce = Some(extranonce_range.start());
            let entry = self
                .threads
                .get_mut(thread_id)
                .expect("eligible thread present");

            let hashrate = entry
                .hashrate
                .settled_hashrate()
                .or(entry.expected)
                .unwrap_or_default();
            let share_target = Self::compute_scheduler_target(hashrate, template.share_target);

            // Create share channel for this task. Deep enough to absorb
            // the scheduler being busy elsewhere for minutes (another
            // board's chain bring-up takes ~9 s; a chip-target share
            // rate is a few per second), since a thread that finds it
            // full drops the share rather than block. tokio allocates
            // the buffer as it fills, not up front.
            let (share_tx, share_rx) = mpsc::channel(SHARE_CHANNEL_CAPACITY);

            let hash_task = HashTask {
                template: template.clone(),
                extranonce_range: Some(extranonce_range),
                extranonce: starting_extranonce,
                share_target,
                ntime: template.time,
                share_tx,
            };

            let result = match mode {
                AssignMode::Update => entry.thread.update_task(hash_task).await,
                AssignMode::Replace => entry.thread.replace_task(hash_task).await,
            };

            if let Err(e) = result {
                error!(thread = %entry.thread.name(), error = %e, "Failed to assign task");
            } else {
                let task_id = self.tasks.insert(TaskEntry {
                    source_id,
                    template: template.clone(),
                    thread_id,
                });
                share_channels.insert(task_id, ReceiverStream::new(share_rx));
            }
        }
    }

    /// Handle ClearJobs event from a source.
    fn handle_clear_jobs(&mut self, source_id: SourceId, share_channels: &mut ShareStream) {
        let source_name = self
            .sources
            .get(source_id)
            .map(|s| s.name.as_str())
            .unwrap_or("unknown");
        debug!(source = %source_name, "ClearJobs received");

        // Clear cached job so newly-arriving threads don't get stale work
        if let Some(source) = self.sources.get_mut(source_id) {
            source.last_job = None;
            source.down_since.get_or_insert_with(Instant::now);
        }

        // Remove tasks for this source (channels close, stale shares fail)
        self.remove_tasks_where(share_channels, |e| e.source_id == source_id);
    }

    /// Handle a share arriving from a task's channel.
    async fn handle_share(&mut self, task_id: TaskId, share: Share) {
        // Look up task context for routing
        let Some(task_entry) = self.tasks.get(task_id) else {
            // Task was removed (ReplaceJob/ClearJobs) but share arrived
            // before channel closed. This is normal; just drop the share.
            trace!(task_id = ?task_id, "Share for removed task (dropped)");
            return;
        };

        // Extract fields for logging (share may be consumed on submission)
        let nonce = share.nonce;
        let hash = share.hash;
        let share_difficulty = Difficulty::from_hash(&hash);
        let threshold = Difficulty::from_target(task_entry.template.share_target);

        debug!(
            source = %self.sources.get(task_entry.source_id).map(|s| s.name.as_str()).unwrap_or("unknown"),
            job_id = %task_entry.template.id,
            nonce = format!("{:#x}", nonce),
            hash = %hash,
            share_difficulty = %share_difficulty,
            threshold = %threshold,
            "Share found"
        );

        // Feed share work to per-thread hashrate estimator
        if let Some(entry) = self.threads.get_mut(task_entry.thread_id) {
            entry.hashrate.record(share.expected_work);

            // Same work, attributed to the chip that produced it. Chains
            // that do not identify the chip leave this None and get no
            // per-ASIC breakdown.
            if let Some(chip) = share.chip {
                entry
                    .chip_hashrates
                    .entry(chip)
                    .or_insert_with(|| HashrateEstimator::new(HASHRATE_WINDOW))
                    .record(share.expected_work);
            }
        }

        // Check if share meets source threshold
        if task_entry.template.share_target.is_met_by(hash) {
            self.stats.shares_submitted += 1;
            let diff = share_difficulty.as_f64();
            self.stats.best_share = Some(match self.stats.best_share {
                Some(prev) => prev.max(diff),
                None => diff,
            });

            // Submit share to originating source
            if let Some(source) = self.sources.get(task_entry.source_id) {
                self.stats.share_path.nonce.add_since(share.found_at);
                self.stats
                    .share_path
                    .chains
                    .entry(source.chain_key())
                    .or_default()
                    .nonce
                    .add_since(share.found_at);
                let source_share = SourceShare::from((share, task_entry.template.id.clone()));

                if let Err(e) = source
                    .command_tx
                    .send(SourceCommand::SubmitShare(source_share))
                    .await
                {
                    error!(
                        source_id = ?task_entry.source_id,
                        error = %e,
                        "Failed to submit share to source"
                    );
                } else if matches!(source.chain.as_deref(), Some("btc" | "bch"))
                    || source
                        .url
                        .as_deref()
                        .is_some_and(|u| u.starts_with("ipc://") || u.starts_with("bch+http://"))
                {
                    // Mining straight to a node: the source checks the share
                    // itself and hands the node only a share that solves a
                    // block, so "submitting" would overstate what happens.
                    info!(
                        chain = %source.chain.as_deref().unwrap_or("-"),
                        nonce = format!("{:#010x}", nonce),
                        diff = format!("{:.1}", diff),
                        shares = self.stats.shares_submitted,
                        "Share found -> checking for a block"
                    );
                } else {
                    info!(
                        source = %source.name,
                        nonce = format!("{:#010x}", nonce),
                        diff = format!("{:.1}", diff),
                        shares = self.stats.shares_submitted,
                        "Share found -> submitting to pool"
                    );
                }
            } else {
                error!(source_id = ?task_entry.source_id, "Share for unknown source");
            }
        } else {
            trace!(
                source = %self.sources.get(task_entry.source_id).map(|s| s.name.as_str()).unwrap_or("unknown"),
                job_id = %task_entry.template.id,
                nonce = format!("{:#x}", nonce),
                share_difficulty = %share_difficulty,
                threshold = %threshold,
                "Share below source threshold (not submitted)"
            );
        }
    }

    /// Handle an event from a hash thread.
    async fn handle_thread_event(
        &mut self,
        thread_id: ThreadId,
        event: HashThreadEvent,
        share_channels: &mut ShareStream,
    ) {
        let thread_name = self
            .threads
            .get(thread_id)
            .map(|entry| entry.thread.name())
            .unwrap_or("unknown");

        match event {
            HashThreadEvent::WorkExhausted {
                extranonce_searched,
            } => {
                info!(thread = %thread_name, extranonce_searched, "Work exhausted");
                // TODO: Assign new work to this thread
            }

            HashThreadEvent::WorkDepletionWarning {
                estimated_remaining_ms,
            } => {
                debug!(thread = %thread_name, remaining_ms = estimated_remaining_ms, "Work depletion warning");
                // TODO: Prepare next work assignment
            }

            HashThreadEvent::StatusUpdate(status) => {
                trace!(
                    thread = %thread_name,
                    hashrate = %status.hashrate.to_human_readable(),
                    active = status.is_active,
                    "Thread status"
                );
            }

            HashThreadEvent::ExpectedHashRate(rate) => {
                let Some(entry) = self.threads.get_mut(thread_id) else {
                    return;
                };
                let first_report = entry.expected.is_none();
                entry.expected = Some(rate);
                let name = entry.thread.name().to_string();
                trace!(
                    thread = %name,
                    expected = %rate.to_human_readable(),
                    "Thread declared expected hashrate"
                );

                // First report is the thread's connect: hand it any cached
                // jobs (one source), or route it to its chain (several).
                if first_report {
                    if self.multi_source() {
                        self.reroute(share_channels).await;
                    } else {
                        self.assign_cached_jobs_to_thread(thread_id, &name, share_channels)
                            .await;
                    }
                }

                // Count the first report toward the startup gate, then
                // broadcast only once the gate is open. While it holds, the
                // report is recorded but the broadcast is suppressed; the
                // report that opens the gate sends the first one.
                if first_report && self.startup_gate.is_holding() {
                    self.startup_gate.record_reported();
                }
                if !self.startup_gate.is_holding() {
                    self.broadcast_hashrate_change().await;
                }
            }
        }
    }

    /// Handle a new thread arriving from the backplane.
    ///
    /// Registers and configures the thread only. Work assignment and the source
    /// broadcast happen when the thread makes its first ExpectedHashRate report,
    /// not on arrival.
    async fn handle_new_thread(
        &mut self,
        mut thread: Box<dyn HashThread>,
        thread_events: &mut ThreadEventStream,
    ) {
        let event_rx = thread
            .take_event_receiver()
            .expect("Thread missing event receiver");

        let thread_name = thread.name().to_string();
        let thread_id = self.threads.insert(ThreadEntry {
            thread,
            hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            chip_hashrates: BTreeMap::new(),
            expected: None,
            preferred: None,
            assigned: None,
        });
        self.startup_gate.record_registered();
        thread_events.insert(thread_id, ReceiverStream::new(event_rx));
        debug!(thread = %thread_name, "Thread registered");

        // Configure the thread; it replies with ExpectedHashRate on its event
        // channel, handled in handle_thread_event.
        let entry = self
            .threads
            .get_mut(thread_id)
            .expect("Just inserted thread");
        if let Err(e) = entry.thread.configure().await {
            error!(thread = %thread_name, error = %e, "Failed to configure thread");
        }

        self.last_thread_count = thread_events.len();
    }

    /// Assign each source's cached job to a newly-eligible thread.
    ///
    /// Called from the thread's first ExpectedHashRate report. The thread takes
    /// the full extranonce range for each source, overlapping the other threads until
    /// the next job resplits the range.
    async fn assign_cached_jobs_to_thread(
        &mut self,
        thread_id: ThreadId,
        thread_name: &str,
        share_channels: &mut ShareStream,
    ) {
        let thread_hashrate = {
            let entry = self
                .threads
                .get_mut(thread_id)
                .expect("thread present for cached-job assignment");
            entry
                .hashrate
                .settled_hashrate()
                .or(entry.expected)
                .unwrap_or_default()
        };

        for (source_id, source) in self.sources.iter() {
            let Some(template) = &source.last_job else {
                continue;
            };

            // Extract full extranonce range (new thread overlaps with others)
            let full_extranonce_range = match &template.merkle_root {
                MerkleRootKind::Computed(t) => t.extranonce_range,
                MerkleRootKind::Fixed(_) => continue,
            };

            let share_target =
                Self::compute_scheduler_target(thread_hashrate, template.share_target);

            // Same room as every other task: this one is handed to a board
            // that has just connected, often while the scheduler is about
            // to wait on another board's chip bring-up (10+ s). With 32
            // slots it overflowed in testing (49 shares dropped).
            let (share_tx, share_rx) = mpsc::channel(SHARE_CHANNEL_CAPACITY);
            let hash_task = HashTask {
                template: template.clone(),
                extranonce_range: Some(full_extranonce_range),
                extranonce: Some(full_extranonce_range.start()),
                share_target,
                ntime: template.time,
                share_tx,
            };

            let entry = self
                .threads
                .get_mut(thread_id)
                .expect("Just inserted thread");
            if let Err(e) = entry.thread.update_task(hash_task).await {
                // A restart that lands while the board is still coming up
                // cancels its bring-up; that is a shutdown, not an error.
                if e.to_string().contains("shut down during bring-up") {
                    info!(thread = %thread_name, "Board shut down before its first job (restart during bring-up)");
                } else {
                    error!(thread = %thread_name, error = %e, "Failed to assign cached job");
                }
            } else {
                let task_id = self.tasks.insert(TaskEntry {
                    source_id,
                    template: template.clone(),
                    thread_id,
                });
                share_channels.insert(task_id, ReceiverStream::new(share_rx));
                debug!(
                    thread = %thread_name,
                    source = %source.name,
                    job_id = %template.id,
                    "Assigned cached job to new thread"
                );
            }
        }
    }

    /// Detect and handle thread disconnections.
    async fn handle_thread_disconnections(
        &mut self,
        thread_events: &ThreadEventStream,
        share_channels: &mut ShareStream,
    ) {
        let current_count = thread_events.len();
        // Compare by id, not by count: a board that drops off USB and comes
        // straight back ends one stream and adds another in the same pass,
        // which leaves the count unchanged and kept the dead thread
        // registered (every job then failed on it: "command channel closed").
        if self
            .threads
            .keys()
            .all(|id| thread_events.contains_key(&id))
        {
            self.last_thread_count = current_count;
            return;
        }

        debug!(
            previous = self.last_thread_count,
            current = current_count,
            "Thread count changed"
        );

        // Remove threads that no longer have active event streams
        let active_thread_ids: HashSet<_> = thread_events.keys().collect();
        self.threads.retain(|id, _| active_thread_ids.contains(&id));

        // Remove tasks for disconnected threads
        self.remove_tasks_where(share_channels, |e| {
            !active_thread_ids.contains(&e.thread_id)
        });

        self.last_thread_count = current_count;

        self.broadcast_hashrate_change().await;
        self.reroute(share_channels).await;
    }

    /// Handle an API command, sending the result back on the reply channel.
    ///
    /// Publishes an updated state snapshot before replying so the API
    /// handler's subsequent `borrow()` sees the new value.
    /// True when routes changed and the boards should be moved now.
    fn handle_api_command(
        &mut self,
        cmd: SchedulerCommand,
        miner_telemetry_tx: &watch::Sender<MinerTelemetry>,
    ) -> bool {
        match cmd {
            SchedulerCommand::SetBoardChains { rules, reply } => {
                let parsed = RoutingConfig::parse_rules(&rules).and_then(|r| {
                    match r.iter().find(|(_, c)| !LANES.contains(&c.as_str())) {
                        Some((_, c)) => Err(format!("unknown lane '{c}' (pool, btc or bch)")),
                        None => Ok(r),
                    }
                });
                match parsed {
                    Ok(rules) => {
                        info!(rules = ?rules, "Board lanes changed: moving boards now (no restart)");
                        self.routing.rules = rules;
                        let _ = reply.send(Ok(()));
                        return true;
                    }
                    Err(e) => {
                        let _ = reply.send(Err(anyhow::anyhow!(e)));
                    }
                }
            }
            SchedulerCommand::SetRouting { routing } => {
                self.routing = routing;
                return true;
            }
            // Handled in the run loop (needs the event streams).
            SchedulerCommand::RemoveLane { .. } => {}
            SchedulerCommand::PauseMining { reply } => {
                self.paused = true;
                warn!("Mining paused via API (not yet implemented)");
                let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                let _ = reply.send(Ok(()));
            }
            SchedulerCommand::ResumeMining { reply } => {
                self.paused = false;
                warn!("Mining resumed via API (not yet implemented)");
                let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                let _ = reply.send(Ok(()));
            }
        }
        false
    }

    /// Main scheduler loop.
    async fn run(
        &mut self,
        running: CancellationToken,
        mut thread_rx: mpsc::Receiver<ThreadRegistration>,
        mut source_reg_rx: mpsc::Receiver<SourceRegistration>,
        miner_telemetry_tx: watch::Sender<MinerTelemetry>,
        mut cmd_rx: mpsc::Receiver<SchedulerCommand>,
    ) {
        // StreamMaps as locals (not in self) to avoid borrow conflicts in select!
        let mut source_events: SourceEventStream = StreamMap::new();
        let mut thread_events: ThreadEventStream = StreamMap::new();
        let mut share_channels: ShareStream = StreamMap::new();

        // Create interval for periodic status logging
        let mut status_interval = tokio::time::interval(Duration::from_secs(30));
        status_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut first_status_tick = true;

        // Create interval for periodic API telemetry publishing
        let mut telemetry_interval = tokio::time::interval(Duration::from_secs(10));
        telemetry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Deadline for the startup-gate fallback, set when the enumeration-
        // complete signal arrives without immediately opening the gate.
        let mut gate_deadline: Option<tokio::time::Instant> = None;

        // Route re-evaluation (failover / fail-back) with several sources.
        let mut route_interval = tokio::time::interval(ROUTE_INTERVAL);
        route_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        while !running.is_cancelled() {
            tokio::select! {
                // Source registration
                Some(registration) = source_reg_rx.recv() => {
                    self.handle_source_registration(registration, &mut source_events).await;
                }

                // Source events
                Some((source_id, event)) = source_events.next() => {
                    let was_down = self.sources.get(source_id)
                        .is_some_and(|s| s.last_job.is_none());
                    let source_name = self.sources.get(source_id)
                        .map(|s| s.name.as_str())
                        .unwrap_or("unknown");

                    match event {
                        SourceEvent::UpdateJob(job_template) => {
                            debug!(
                                source = %source_name,
                                job_id = %job_template.id,
                                "UpdateJob received"
                            );
                            let received = std::time::Instant::now();
                            self.assign_job_to_threads(
                                AssignMode::Update,
                                source_id,
                                job_template,
                                &mut share_channels,
                            ).await;
                            self.record_job_time(source_id, received);
                        }

                        SourceEvent::ReplaceJob(job_template) => {
                            debug!(
                                source = %source_name,
                                job_id = %job_template.id,
                                "ReplaceJob received"
                            );
                            let received = std::time::Instant::now();
                            self.assign_job_to_threads(
                                AssignMode::Replace,
                                source_id,
                                job_template,
                                &mut share_channels,
                            ).await;
                            self.record_job_time(source_id, received);
                        }

                        SourceEvent::ClearJobs => {
                            self.handle_clear_jobs(source_id, &mut share_channels);
                        }
                    }
                    // A replacement with its first job takes over its lane.
                    if self.sources.get(source_id).is_some_and(|s| s.pending && s.last_job.is_some()) {
                        self.promote(source_id, &mut source_events, &mut share_channels).await;
                    } else if was_down && self.source_is_up(source_id) {
                        // A source that just got work back takes its boards back.
                        self.reroute(&mut share_channels).await;
                    }
                }

                // Failover / fail-back timing
                _ = route_interval.tick() => {
                    if self.multi_source() {
                        self.reroute(&mut share_channels).await;
                    }
                    self.publish_usage();
                }

                // Share channels (from tasks)
                Some((task_id, share)) = share_channels.next() => {
                    self.handle_share(task_id, share).await;
                }

                // Thread events
                Some((thread_id, event)) = thread_events.next() => {
                    self.handle_thread_event(thread_id, event, &mut share_channels).await;
                }

                // Thread registration from backplane
                Some(registration) = thread_rx.recv() => {
                    match registration {
                        ThreadRegistration::Thread(thread) => {
                            self.handle_new_thread(thread, &mut thread_events).await;
                        }
                        ThreadRegistration::InitialEnumerationComplete => {
                            self.startup_gate.record_enumeration_complete();
                            if self.startup_gate.is_holding() {
                                gate_deadline =
                                    Some(tokio::time::Instant::now() + STARTUP_GATE_TIMEOUT);
                            } else {
                                self.broadcast_hashrate_change().await;
                            }
                        }
                    }
                }

                // Startup-gate fallback: open after the timeout even if some
                // thread never reported.
                _ = async {
                    match gate_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                }, if self.startup_gate.is_holding() => {
                    self.startup_gate.record_timeout();
                    debug!("Startup gate opened by fallback timeout; not every thread reported");
                    self.broadcast_hashrate_change().await;
                    gate_deadline = None;
                }

                // Periodic status logging
                _ = status_interval.tick() => {
                    if first_status_tick {
                        first_status_tick = false;
                    } else {
                        let hashrate = self.measured_hashrate();
                        self.stats.log_summary(hashrate);
                    }
                }

                // API commands
                Some(cmd) = cmd_rx.recv() => {
                    if let SchedulerCommand::RemoveLane { lane, reply } = cmd {
                        self.remove_lane(&lane, &mut source_events, &mut share_channels).await;
                        let _ = reply.send(Ok(()));
                        let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                        continue;
                    }
                    if self.handle_api_command(cmd, &miner_telemetry_tx) {
                        self.reroute(&mut share_channels).await;
                        let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                    }
                }

                // Periodic state publishing
                _ = telemetry_interval.tick() => {
                    let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                }

                // Shutdown
                _ = running.cancelled() => {
                    debug!("Scheduler shutdown requested");
                    break;
                }
            }

            // Detect thread disconnections (StreamMap silently removes ended streams)
            self.handle_thread_disconnections(&thread_events, &mut share_channels)
                .await;
        }

        // Log final statistics
        let hashrate = self.measured_hashrate();
        self.stats.log_summary(hashrate);

        debug!("Scheduler shutdown complete");
    }
}

/// Sends each source its hashrate allocation.
///
/// Takes pre-collected (sender, hashrate) pairs to avoid capturing Scheduler
/// across await points (it contains Box<dyn HashThread> which isn't Sync).
async fn send_hashrate_updates(updates: Vec<(mpsc::Sender<SourceCommand>, HashRate)>) {
    for (sender, hashrate) in updates {
        let _ = sender.send(SourceCommand::UpdateHashRate(hashrate)).await;
    }
}

/// Threshold for warning about high share difficulty.
///
/// If expected time to find a share exceeds this, warn the operator that the
/// pool difficulty may be misconfigured for this hashrate.
const HIGH_DIFFICULTY_THRESHOLD: Duration = Duration::from_secs(300); // 5 minutes

/// How long difficulty must remain too high before warning.
///
/// Absorbs transients like pool connections starting with a default
/// difficulty before `suggest_difficulty` takes effect, and brief
/// hashrate changes from board hotplug.
const HIGH_DIFFICULTY_DEBOUNCE: Duration = Duration::from_secs(30);

/// Check whether job difficulty is unreasonably high for our hashrate.
fn is_difficulty_too_high(job: &JobTemplate, hashrate: HashRate) -> bool {
    if hashrate.is_zero() {
        return false;
    }

    let time_to_share = expected_time_to_share_from_target(job.share_target, hashrate);
    time_to_share > HIGH_DIFFICULTY_THRESHOLD
}

/// Run the scheduler task, receiving hash threads and job sources.
pub async fn task(
    running: CancellationToken,
    thread_rx: mpsc::Receiver<ThreadRegistration>,
    source_reg_rx: mpsc::Receiver<SourceRegistration>,
    miner_telemetry_tx: watch::Sender<MinerTelemetry>,
    cmd_rx: mpsc::Receiver<SchedulerCommand>,
    routing: RoutingConfig,
) {
    let mut scheduler = Scheduler::with_routing(routing);
    scheduler
        .run(
            running,
            thread_rx,
            source_reg_rx,
            miner_telemetry_tx,
            cmd_rx,
        )
        .await;
}

/// Format seconds as human-readable duration.
///
/// Scales format based on duration to keep output compact:
/// - Under 1 minute: "45s"
/// - Under 1 hour: "12m 30s"
/// - Under 1 day: "12h 38m"
/// - 1 day or more: "1d 12h"
fn format_duration(secs: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;

    if secs >= DAY {
        let days = secs / DAY;
        let hours = (secs % DAY) / HOUR;
        format!("{}d {}h", days, hours)
    } else if secs >= HOUR {
        let hours = secs / HOUR;
        let mins = (secs % HOUR) / MINUTE;
        format!("{}h {}m", hours, mins)
    } else if secs >= MINUTE {
        let mins = secs / MINUTE;
        let s = secs % MINUTE;
        format!("{}m {}s", mins, s)
    } else {
        format!("{}s", secs)
    }
}

/// One-shot gate that holds the first source broadcast until startup
/// enumeration is provably complete.
///
/// Held until the enumeration-complete signal has been seen (so every starting
/// thread is registered) and every registered thread has reported its expected
/// hashrate, or until a fallback timeout forces it. Once open it stays open.
#[derive(Debug)]
struct StartupGate {
    registered: usize,
    reported: usize,
    enumeration_complete: bool,
    open: bool,
}

impl StartupGate {
    fn new() -> Self {
        Self {
            registered: 0,
            reported: 0,
            enumeration_complete: false,
            open: false,
        }
    }

    fn is_holding(&self) -> bool {
        !self.open
    }

    /// Count a newly-registered thread.
    fn record_registered(&mut self) {
        if !self.open {
            self.registered += 1;
        }
    }

    /// Count a thread's first report.
    fn record_reported(&mut self) {
        if !self.open {
            self.reported += 1;
            self.try_open();
        }
    }

    /// Record the enumeration-complete signal.
    fn record_enumeration_complete(&mut self) {
        if !self.open {
            self.enumeration_complete = true;
            self.try_open();
        }
    }

    /// Force the gate open via fallback timeout.
    fn record_timeout(&mut self) {
        self.open = true;
    }

    fn try_open(&mut self) {
        if self.enumeration_complete && self.reported >= self.registered {
            self.open = true;
        }
    }
}

/// Mining statistics tracker.
#[derive(Debug)]
struct MiningStats {
    start_time: std::time::Instant,
    shares_submitted: u64,
    best_share: Option<f64>,
    /// Share-path timing (the NerdQAxePlus firmware's ShareMetrics).
    share_path: SharePath,
}

impl Default for MiningStats {
    fn default() -> Self {
        Self {
            start_time: std::time::Instant::now(),
            shares_submitted: 0,
            best_share: None,
            share_path: SharePath::default(),
        }
    }
}

impl MiningStats {
    fn log_summary(&self, hashrate: HashRate) {
        let elapsed = self.start_time.elapsed();

        let hashrate_str = if hashrate.is_zero() {
            "--".to_string()
        } else {
            hashrate.to_human_readable()
        };

        let best_diff_str = self
            .best_share
            .map(|d| format!("{:.1}", d))
            .unwrap_or_else(|| "--".to_string());

        info!(
            uptime = %format_duration(elapsed.as_secs()),
            hashrate = %hashrate_str,
            shares = self.shares_submitted,
            best_diff = %best_diff_str,
            "Mining status."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Difficulty;

    #[test]
    fn scheduler_target_zero_hashrate_passthrough() {
        let source_target = Difficulty::from(1024).to_target();
        let result = Scheduler::compute_scheduler_target(HashRate::from(0), source_target);
        assert_eq!(result, source_target);
    }

    #[test]
    fn scheduler_target_passthrough_when_in_range() {
        // Pick a source target that falls between the two bounds.
        // At 1 TH/s the bounds span roughly difficulty 23 (10/sec,
        // easiest) to difficulty 29 (8/sec, hardest). Difficulty 26 sits
        // in between.
        let hashrate = HashRate::from_terahashes(1.0);
        let source_target = Difficulty::from(26).to_target();
        let result = Scheduler::compute_scheduler_target(hashrate, source_target);
        assert_eq!(result, source_target);
    }

    #[test]
    fn scheduler_target_clamps_hard_source_to_easier() {
        // Pool difficulty much higher than what our hashrate warrants.
        // The scheduler should ease it to the measurement floor so the
        // estimator gets samples.
        let hashrate = HashRate::from_terahashes(1.0);
        let very_hard = Difficulty::from(1_000_000).to_target();
        let result = Scheduler::compute_scheduler_target(hashrate, very_hard);

        let measurement_target = MEASUREMENT_SHARE_RATE.to_target(hashrate);
        assert_eq!(
            result, measurement_target,
            "should clamp to measurement floor"
        );
        assert!(result > very_hard, "clamped target should be easier");
    }

    #[test]
    fn scheduler_target_clamps_easy_source_to_harder() {
        // Pool difficulty absurdly low -- would flood the scheduler.
        // The scheduler should harden it to the flood ceiling.
        let hashrate = HashRate::from_terahashes(1.0);
        let very_easy = Target::MAX;
        let result = Scheduler::compute_scheduler_target(hashrate, very_easy);

        let flood_cap_target = FLOOD_CAP_RATE.to_target(hashrate);
        assert_eq!(result, flood_cap_target, "should clamp to flood ceiling");
        assert!(result < very_easy, "clamped target should be harder");
    }

    /// Regression test: compute_scheduler_target produces a result
    /// without panicking across a wide range of hashrates.
    #[test]
    fn scheduler_target_across_hashrates() {
        let source_target = Difficulty::from(1).to_target();
        for hashrate in [
            HashRate::from(5),
            HashRate::from(5_000),
            HashRate::from_megahashes(5.0),
            HashRate::from_gigahashes(500.0),
            HashRate::from_terahashes(1.0),
            HashRate::from_terahashes(100.0),
        ] {
            let _result = Scheduler::compute_scheduler_target(hashrate, source_target);
        }
    }

    #[test]
    fn measurement_floor_passes_every_chip_nonce_on_a_bm1370_board() {
        // A NerdQAxe++ (4x BM1370) runs ~4-6 TH/s; its chips report at
        // the ticket-mask difficulty (~279 for BM1370). With a hard pool
        // target the scheduler target must come in below that, so the
        // hashrate estimate sees every reported nonce.
        let pool = Difficulty::from(1862).to_target();
        for ths in [4.0, 4.6, 6.5] {
            let t = Scheduler::compute_scheduler_target(HashRate::from_terahashes(ths), pool);
            let d = Difficulty::from_target(t).as_f64();
            assert!(d < 279.0, "{ths} TH/s -> scheduler difficulty {d}");
        }
    }

    #[test]
    fn startup_gate_opens_on_completion_when_all_reported() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_registered();
        gate.record_reported();
        gate.record_reported();
        assert!(gate.is_holding());
        gate.record_enumeration_complete();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_opens_on_last_report_after_completion() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_registered();
        gate.record_enumeration_complete();
        assert!(gate.is_holding());
        gate.record_reported();
        assert!(gate.is_holding());
        gate.record_reported();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_holds_for_completion_even_after_all_reported() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_reported();
        assert!(gate.is_holding());
        gate.record_enumeration_complete();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_opens_on_completion_with_no_threads() {
        let mut gate = StartupGate::new();
        gate.record_enumeration_complete();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_timeout_forces_open() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_enumeration_complete();
        assert!(gate.is_holding());
        gate.record_timeout();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_stays_open_after_opening() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_enumeration_complete();
        gate.record_reported();
        assert!(!gate.is_holding());
        // Later events leave it open.
        gate.record_reported();
        gate.record_enumeration_complete();
        gate.record_timeout();
        assert!(!gate.is_holding());
    }
}

#[cfg(test)]
mod routing_tests {
    //! Two sources (BTC and BCH) and mock boards: which board gets which
    //! chain's work, and what happens when one node goes away.

    use super::*;
    use crate::asic::hash_thread::{HashThreadCapabilities, HashThreadStatus};
    use crate::job_source::{
        ExtranonceRange, GeneralPurposeBits, MerkleRootTemplate, VersionTemplate,
    };
    use bitcoin::hashes::Hash;
    use std::sync::Mutex;

    type Got = Arc<Mutex<Vec<String>>>;

    struct MockThread {
        name: String,
        caps: HashThreadCapabilities,
        events: Option<mpsc::Receiver<HashThreadEvent>>,
        _events_tx: mpsc::Sender<HashThreadEvent>,
        got: Got,
    }

    #[async_trait::async_trait]
    impl HashThread for MockThread {
        fn name(&self) -> &str {
            &self.name
        }
        fn capabilities(&self) -> &HashThreadCapabilities {
            &self.caps
        }
        async fn configure(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_task(&mut self, t: HashTask) -> anyhow::Result<Option<HashTask>> {
            self.got.lock().unwrap().push(t.template.id.clone());
            Ok(None)
        }
        async fn replace_task(&mut self, t: HashTask) -> anyhow::Result<Option<HashTask>> {
            self.got.lock().unwrap().push(t.template.id.clone());
            Ok(None)
        }
        async fn go_idle(&mut self) -> anyhow::Result<Option<HashTask>> {
            Ok(None)
        }
        fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
            self.events.take()
        }
        fn status(&self) -> HashThreadStatus {
            HashThreadStatus::default()
        }
    }

    fn job(id: &str) -> JobTemplate {
        JobTemplate {
            id: id.to_string(),
            prev_blockhash: bitcoin::BlockHash::all_zeros(),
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

    struct Harness {
        s: Scheduler,
        sources: SourceEventStream,
        threads: ThreadEventStream,
        shares: ShareStream,
        // Keep source command receivers open (hashrate broadcasts land here).
        _cmd_rxs: Vec<mpsc::Receiver<SourceCommand>>,
    }

    impl Harness {
        fn new(routing: RoutingConfig) -> Self {
            Self {
                s: Scheduler::with_routing(routing),
                sources: StreamMap::new(),
                threads: StreamMap::new(),
                shares: StreamMap::new(),
                _cmd_rxs: Vec::new(),
            }
        }

        async fn source(&mut self, chain: &str) -> SourceId {
            self.source_with_stop(chain, None).await
        }

        async fn source_with_stop(
            &mut self,
            chain: &str,
            stop: Option<CancellationToken>,
        ) -> SourceId {
            let (_etx, erx) = mpsc::channel(10);
            let (ctx, crx) = mpsc::channel(10_000);
            self._cmd_rxs.push(crx);
            let before: HashSet<SourceId> = self.s.sources.keys().collect();
            self.s
                .handle_source_registration(
                    SourceRegistration {
                        name: format!("{chain}-node"),
                        url: None,
                        event_rx: erx,
                        command_tx: ctx,
                        chain: Some(chain.into()),
                        stop,
                    },
                    &mut self.sources,
                )
                .await;
            self.s
                .sources
                .keys()
                .find(|id| !before.contains(id))
                .unwrap()
        }

        async fn board(&mut self, name: &str) -> (ThreadId, Got) {
            let (tx, rx) = mpsc::channel(10);
            let got: Got = Default::default();
            let before: HashSet<ThreadId> = self.s.threads.keys().collect();
            self.s
                .handle_new_thread(
                    Box::new(MockThread {
                        name: name.into(),
                        caps: HashThreadCapabilities {},
                        events: Some(rx),
                        _events_tx: tx,
                        got: got.clone(),
                    }),
                    &mut self.threads,
                )
                .await;
            let id = self
                .s
                .threads
                .keys()
                .find(|id| !before.contains(id))
                .unwrap();
            self.s
                .handle_thread_event(
                    id,
                    HashThreadEvent::ExpectedHashRate(HashRate::from_megahashes(5_000_000.0)),
                    &mut self.shares,
                )
                .await;
            (id, got)
        }

        async fn job(&mut self, source: SourceId, id: &str) {
            let was_down = !self.s.source_is_up(source);
            self.s
                .assign_job_to_threads(AssignMode::Replace, source, job(id), &mut self.shares)
                .await;
            if self.s.sources.get(source).is_some_and(|s| s.pending) {
                self.s
                    .promote(source, &mut self.sources, &mut self.shares)
                    .await;
            } else if was_down {
                self.s.reroute(&mut self.shares).await;
            }
        }

        fn chain_of(&self, t: ThreadId) -> String {
            self.s.source_label(self.s.threads[t].assigned.unwrap())
        }
    }

    fn rules(r: &[(&str, &str)]) -> RoutingConfig {
        RoutingConfig {
            rules: r
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            failover_after: Some(DEFAULT_FAILOVER_AFTER),
            default_lane: None,
            fallback: Vec::new(),
        }
    }

    /// Same, failing over at once (tests of failover itself).
    fn rules_instant_failover(r: &[(&str, &str)]) -> RoutingConfig {
        RoutingConfig {
            failover_after: Some(Duration::ZERO),
            ..rules(r)
        }
    }

    fn last(g: &Got) -> Option<String> {
        g.lock().unwrap().last().cloned()
    }

    fn all(g: &Got) -> Vec<String> {
        g.lock().unwrap().clone()
    }

    /// A board that drops off USB and is back before the scheduler next
    /// looks: the old thread's stream ends and the new one's starts in the
    /// same pass, so the thread count never changes. The dead thread must
    /// still go (it kept failing every job with "command channel closed").
    #[tokio::test]
    async fn a_board_that_reconnects_at_once_leaves_no_dead_thread() {
        let mut h = Harness::new(rules(&[("aaaa", "btc")]));
        let btc = h.source("btc").await;
        let (old, _) = h.board("NerdQX-aaaa1111").await;
        h.job(btc, "btc-1").await;

        // its event stream ends (StreamMap drops it silently) ...
        h.threads.remove(&old);
        // ... and the board is back in the same pass
        let (new, got) = h.board("NerdQX-aaaa1111").await;
        assert_eq!(h.threads.len(), 1);
        h.s.handle_thread_disconnections(&h.threads, &mut h.shares)
            .await;

        assert!(
            !h.s.threads.contains_key(old),
            "dead thread still registered"
        );
        assert!(h.s.threads.contains_key(new));
        assert!(h.s.tasks.values().all(|t| t.thread_id != old));
        h.job(btc, "btc-2").await;
        assert_eq!(last(&got).as_deref(), Some("btc-2"));
    }

    #[tokio::test]
    async fn rules_put_each_board_on_its_chain() {
        let mut h = Harness::new(rules(&[("aaaa", "btc"), ("bbbb", "bch")]));
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        // Registered BCH-first on purpose: the rule decides, not the order.
        let (b, got_b) = h.board("NerdQX-bbbb2222").await;
        let (a, got_a) = h.board("NerdQX-aaaa1111").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;

        assert_eq!(all(&got_a), vec!["btc-1"]);
        assert_eq!(all(&got_b), vec!["bch-1"]);
        assert_eq!(h.chain_of(a), "btc");
        assert_eq!(h.chain_of(b), "bch");
        let five_th = HashRate::from_megahashes(5_000_000.0);
        assert_eq!(h.s.allocated_hashrate(btc), five_th);
        assert_eq!(h.s.allocated_hashrate(bch), five_th);

        // New work only reaches the boards on that chain.
        h.job(btc, "btc-2").await;
        assert_eq!(last(&got_a).as_deref(), Some("btc-2"));
        assert_eq!(last(&got_b).as_deref(), Some("bch-1"));

        // Telemetry says which chain each board mines.
        let t = h.s.compute_miner_telemetry();
        let chain = |n: &str| {
            t.threads
                .iter()
                .find(|x| x.name == n)
                .unwrap()
                .chain
                .clone()
        };
        assert_eq!(chain("NerdQX-aaaa1111").as_deref(), Some("btc"));
        assert_eq!(chain("NerdQX-bbbb2222").as_deref(), Some("bch"));
    }

    #[tokio::test]
    async fn boards_without_rules_are_balanced_and_sticky() {
        let mut h = Harness::new(rules(&[]));
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;
        let (a, got_a) = h.board("NerdQX-zzzz").await;
        let (b, got_b) = h.board("NerdQX-aaaa").await;
        assert_eq!(h.chain_of(a), "btc", "first board: primary source");
        assert_eq!(h.chain_of(b), "bch", "second board: the other one");
        assert_eq!(all(&got_a), vec!["btc-1"]);
        assert_eq!(all(&got_b), vec!["bch-1"]);
        // Nothing moves on later re-evaluation (name order doesn't matter).
        h.s.reroute(&mut h.shares).await;
        assert_eq!(
            (h.chain_of(a).as_str(), h.chain_of(b).as_str()),
            ("btc", "bch")
        );
    }

    #[tokio::test]
    async fn boards_spread_when_a_second_lane_arrives() {
        // Boards already mining one lane; a second lane is added. Without
        // rules they are balanced over both, not all kept on the first.
        let mut h = Harness::new(rules(&[]));
        let bch = h.source("bch").await;
        h.job(bch, "bch-1").await;
        let (a, _got_a) = h.board("NerdQX-aaaa").await;
        let (b, _got_b) = h.board("NerdQX-bbbb").await;
        let btc = h.source("btc").await;
        h.job(btc, "btc-1").await;
        h.s.reroute(&mut h.shares).await;
        let mut lanes = vec![h.chain_of(a), h.chain_of(b)];
        lanes.sort();
        assert_eq!(lanes, vec!["bch".to_string(), "btc".to_string()]);
    }

    #[tokio::test]
    async fn board_chains_change_live() {
        let mut h = Harness::new(rules(&[("aaaa", "btc")]));
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;
        let (a, got_a) = h.board("NerdQX-aaaa").await;
        assert_eq!(h.chain_of(a), "btc");
        let (tx, _rx) = watch::channel(MinerTelemetry::default());
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        let moved = h.s.handle_api_command(
            SchedulerCommand::SetBoardChains {
                rules: "NerdQX-aaaa=bch".into(),
                reply: rtx,
            },
            &tx,
        );
        assert!(moved);
        assert!(rrx.await.unwrap().is_ok());
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(a), "bch");
        assert_eq!(last(&got_a).as_deref(), Some("bch-1"));
        // a bad rule is refused and changes nothing
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        let moved = h.s.handle_api_command(
            SchedulerCommand::SetBoardChains {
                rules: "NerdQX-aaaa=ltc".into(),
                reply: rtx,
            },
            &tx,
        );
        assert!(!moved);
        assert!(rrx.await.unwrap().is_err());
        assert_eq!(h.chain_of(a), "bch");
    }

    #[tokio::test]
    async fn failover_to_the_other_chain_and_back() {
        let mut h = Harness::new(rules_instant_failover(&[("aaaa", "btc"), ("bbbb", "bch")]));
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        let (a, got_a) = h.board("NerdQX-aaaa").await;
        let (b, got_b) = h.board("NerdQX-bbbb").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;

        // BCHN goes away: the BCH board is lent to BTC and gets BTC work,
        // and both BTC boards get the job re-split between them.
        h.s.handle_clear_jobs(bch, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(b), "btc");
        assert_eq!(last(&got_b).as_deref(), Some("btc-1"));
        assert_eq!(h.chain_of(a), "btc");
        assert_eq!(h.s.eligible_thread_ids_for(btc).len(), 2);
        // BCH still counts the board as its own, so it reconnects with a
        // real hashrate.
        assert!(!h.s.allocated_hashrate(bch).is_zero());

        // BCHN is back: the board returns to BCH with its new work.
        h.job(bch, "bch-2").await;
        assert_eq!(h.chain_of(b), "bch");
        assert_eq!(last(&got_b).as_deref(), Some("bch-2"));
        assert_eq!(h.s.eligible_thread_ids_for(btc), vec![a]);
        assert!(!all(&got_a).contains(&"bch-2".to_string()));
    }

    #[tokio::test]
    async fn pool_boards_walk_the_fallback_chain_and_come_back_up_it() {
        // Mining to a pool, with a backup pool and Bitcoin Core then
        // Bitcoin Cash Node as fallbacks.
        let mut cfg = rules_instant_failover(&[]);
        cfg.fallback = vec!["btc".into(), "bch".into()];
        let mut h = Harness::new(cfg);
        let pool = h.source("pool").await;
        let (a, got_a) = h.board("NerdQX-aaaa").await;
        let (b, _) = h.board("NerdQX-bbbb").await;
        h.job(pool, "pool-1").await;
        let pool2 = h.source(BACKUP_POOL).await;
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;
        h.s.reroute(&mut h.shares).await;
        // With work everywhere, every board mines the pool: fallbacks are
        // never a board's own lane.
        assert_eq!(
            (h.chain_of(a), h.chain_of(b)),
            ("pool".into(), "pool".into())
        );

        // The pool goes quiet, the backup pool has nothing yet: the nodes,
        // Bitcoin Core first.
        h.s.handle_clear_jobs(pool, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!((h.chain_of(a), h.chain_of(b)), ("btc".into(), "btc".into()));
        assert_eq!(last(&got_a).as_deref(), Some("btc-1"));

        // The backup pool connects: it comes before the nodes.
        h.job(pool2, "pool2-1").await;
        h.s.reroute(&mut h.shares).await;
        assert_eq!(
            (h.chain_of(a), h.chain_of(b)),
            ("pool2".into(), "pool2".into())
        );

        // Bitcoin Core and the backup pool go too: Bitcoin Cash Node.
        h.s.handle_clear_jobs(pool2, &mut h.shares);
        h.s.handle_clear_jobs(btc, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(a), "bch");

        // Pool 1 is back: straight home, past everything else.
        h.job(pool, "pool-2").await;
        assert_eq!(
            (h.chain_of(a), h.chain_of(b)),
            ("pool".into(), "pool".into())
        );
        assert_eq!(last(&got_a).as_deref(), Some("pool-2"));
        // A waiting fallback is sized for every board, so a pool would
        // connect with a real hashrate.
        assert!(!h.s.allocated_hashrate(pool2).is_zero());
    }

    #[tokio::test]
    async fn node_boards_fall_back_to_the_other_node_then_the_pools() {
        let mut cfg = rules_instant_failover(&[("aaaa", "btc"), ("bbbb", "bch")]);
        cfg.fallback = vec!["pool".into()];
        let mut h = Harness::new(cfg);
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        let (a, _) = h.board("NerdQX-aaaa").await;
        let (b, _) = h.board("NerdQX-bbbb").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;
        let pool = h.source("pool").await;
        let pool2 = h.source(BACKUP_POOL).await;
        h.job(pool, "pool-1").await;
        h.job(pool2, "pool2-1").await;
        h.s.reroute(&mut h.shares).await;
        assert_eq!((h.chain_of(a), h.chain_of(b)), ("btc".into(), "bch".into()));

        // Bitcoin Core down: the other node, not the pool.
        h.s.handle_clear_jobs(btc, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(a), "bch");

        // Both nodes down: the pool, then the backup pool.
        h.s.handle_clear_jobs(bch, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(
            (h.chain_of(a), h.chain_of(b)),
            ("pool".into(), "pool".into())
        );
        h.s.handle_clear_jobs(pool, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(a), "pool2");

        // Each node takes its own boards back as soon as it has work.
        h.job(bch, "bch-2").await;
        assert_eq!(h.chain_of(b), "bch");
        assert_eq!(h.chain_of(a), "bch");
        h.job(btc, "btc-2").await;
        assert_eq!((h.chain_of(a), h.chain_of(b)), ("btc".into(), "bch".into()));
    }

    #[test]
    fn time_without_work_counts_only_while_boards_are_here() {
        let mut s = Scheduler::with_routing(RoutingConfig::default());
        let (_etx, erx) = mpsc::channel::<SourceEvent>(1);
        let (ctx, _crx) = mpsc::channel(1);
        drop(erx);
        let long_ago = Instant::now() - Duration::from_secs(600);
        let id = s.sources.insert(SourceEntry {
            name: "pool".into(),
            url: None,
            command_tx: ctx,
            last_job: None,
            difficulty_alarm: DebouncedAlarm::new(HIGH_DIFFICULTY_DEBOUNCE),
            chain: Some("pool".into()),
            down_since: Some(long_ago),
            stop: None,
            pending: false,
        });
        let now = Instant::now();
        // No boards yet: no outage, however long the source has waited.
        assert_eq!(s.down_for(id, now), Some(Duration::ZERO));
        // Boards came 30 s ago: 30 s.
        s.boards_since = Some(now - Duration::from_secs(30));
        assert_eq!(s.down_for(id, now).unwrap().as_secs(), 30);
        // A source that lost its work after the boards came: since then.
        s.sources[id].down_since = Some(now - Duration::from_secs(5));
        assert_eq!(s.down_for(id, now).unwrap().as_secs(), 5);
    }

    #[tokio::test]
    async fn a_rule_naming_a_fallback_lane_does_not_make_it_a_boards_lane() {
        let mut cfg = rules_instant_failover(&[("aaaa", "btc")]);
        cfg.fallback = vec!["btc".into()];
        let mut h = Harness::new(cfg);
        let pool = h.source("pool").await;
        let btc = h.source("btc").await;
        let (a, _) = h.board("NerdQX-aaaa").await;
        h.job(pool, "pool-1").await;
        h.job(btc, "btc-1").await;
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(a), "pool");
    }

    #[tokio::test]
    async fn failover_waits_out_the_grace_period() {
        let mut cfg = rules(&[("aaaa", "btc"), ("bbbb", "bch")]);
        cfg.failover_after = Some(Duration::from_secs(3600));
        let mut h = Harness::new(cfg);
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        let (_a, _) = h.board("NerdQX-aaaa").await;
        let (b, got_b) = h.board("NerdQX-bbbb").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;
        h.s.handle_clear_jobs(bch, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(b), "bch", "a node restart is waited out");
        assert_eq!(all(&got_b), vec!["bch-1"]);
    }

    #[tokio::test]
    async fn failover_can_be_turned_off() {
        let mut cfg = rules(&[("aaaa", "btc"), ("bbbb", "bch")]);
        cfg.failover_after = None;
        let mut h = Harness::new(cfg);
        let btc = h.source("btc").await;
        let bch = h.source("bch").await;
        let (_a, _) = h.board("NerdQX-aaaa").await;
        let (b, _) = h.board("NerdQX-bbbb").await;
        h.job(btc, "btc-1").await;
        h.job(bch, "bch-1").await;
        h.s.handle_clear_jobs(bch, &mut h.shares);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(b), "bch");
    }

    #[tokio::test]
    async fn a_board_whose_node_never_came_up_mines_the_other_chain() {
        // BCHN still in its initial sync: the BCH board mines BTC meanwhile.
        let mut h = Harness::new(rules_instant_failover(&[("bbbb", "bch")]));
        let btc = h.source("btc").await;
        let _bch = h.source("bch").await;
        h.job(btc, "btc-1").await;
        let (b, got_b) = h.board("NerdQX-bbbb").await;
        assert_eq!(h.chain_of(b), "btc");
        assert_eq!(all(&got_b), vec!["btc-1"]);
    }

    #[tokio::test]
    async fn single_source_is_unchanged() {
        let mut h = Harness::new(RoutingConfig::default());
        let btc = h.source("btc").await;
        let (_a, got_a) = h.board("NerdQX-aaaa").await;
        let (_b, got_b) = h.board("NerdQX-bbbb").await;
        h.job(btc, "btc-1").await;
        assert_eq!(last(&got_a).as_deref(), Some("btc-1"));
        assert_eq!(last(&got_b).as_deref(), Some("btc-1"));
        assert!(h.s.threads.values().all(|t| t.assigned.is_none()));
        let t = h.s.compute_miner_telemetry();
        assert!(t.threads.iter().all(|x| x.chain.is_none()));
    }

    #[tokio::test]
    async fn a_new_pool_takes_over_only_once_it_has_work() {
        let mut h = Harness::new(RoutingConfig::default());
        let old_stop = CancellationToken::new();
        let old = h.source_with_stop("pool", Some(old_stop.clone())).await;
        let (a, got) = h.board("NerdQX-aaaa1111").await;
        h.job(old, "old-1").await;
        assert_eq!(last(&got).as_deref(), Some("old-1"));

        // The user saves a different pool: it registers as a replacement.
        let new = h.source("pool").await;
        assert!(h.s.sources[new].pending);
        h.s.reroute(&mut h.shares).await;
        assert_eq!(
            h.s.threads[a].assigned,
            Some(old),
            "boards stay on the old pool"
        );
        assert!(!old_stop.is_cancelled());

        // The replacement is told the hashrate it will take over (a pool
        // connects only then), and the old pool keeps its own.
        assert!(
            !h.s.allocated_hashrate(new).is_zero(),
            "the new pool gets hashrate to connect with"
        );
        assert!(
            !h.s.allocated_hashrate(old).is_zero(),
            "the old pool keeps its hashrate"
        );

        // Its first job: the board moves, the old pool is stopped.
        h.job(new, "new-1").await;
        assert_eq!(h.s.threads[a].assigned, Some(new));
        assert_eq!(last(&got).as_deref(), Some("new-1"));
        assert!(old_stop.is_cancelled(), "old source stopped");
        assert!(!h.s.sources.contains_key(old));
        assert!(!h.s.sources[new].pending);
    }

    #[tokio::test]
    async fn a_board_switched_to_a_lane_without_work_keeps_mining() {
        let mut h = Harness::new(RoutingConfig::default());
        let pool = h.source("pool").await;
        let (a, got) = h.board("NerdQX-aaaa1111").await;
        h.job(pool, "pool-1").await;
        let btc = h.source("btc").await;
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(a), "pool");

        // Moved to BTC while Core has sent nothing yet: keeps the pool's work.
        h.s.routing.rules = vec![("aaaa".into(), "btc".into())];
        h.s.reroute(&mut h.shares).await;
        assert_eq!(h.chain_of(a), "pool");
        assert_eq!(last(&got).as_deref(), Some("pool-1"));

        // Core's first template: now it moves.
        h.job(btc, "btc-1").await;
        assert_eq!(h.chain_of(a), "btc");
        assert_eq!(last(&got).as_deref(), Some("btc-1"));
    }

    #[tokio::test]
    async fn turning_a_lane_off_moves_its_boards() {
        let mut h = Harness::new(rules(&[("aaaa", "bch")]));
        let stop = CancellationToken::new();
        let pool = h.source("pool").await;
        let bch = h.source_with_stop("bch", Some(stop.clone())).await;
        let (a, got) = h.board("NerdQX-aaaa1111").await;
        h.job(pool, "pool-1").await;
        h.job(bch, "bch-1").await;
        assert_eq!(h.chain_of(a), "bch");

        let (mut ev, mut sh) = (
            std::mem::take(&mut h.sources),
            std::mem::take(&mut h.shares),
        );
        h.s.remove_lane("bch", &mut ev, &mut sh).await;
        (h.sources, h.shares) = (ev, sh);
        assert!(stop.is_cancelled());
        assert!(!h.s.sources.contains_key(bch));
        // One source left: no routing, every board mines it.
        assert!(h.s.threads[a].assigned.is_none_or(|x| x == pool));
        assert_eq!(last(&got).as_deref(), Some("pool-1"));
    }

    #[test]
    fn lanes_parse() {
        let get = |k: &str| match k {
            "MUJINA_BOARD_CHAINS" => Some("NerdQX-1=pool, NerdQAxe-2=bch".to_string()),
            "MUJINA_DEFAULT_LANE" => Some("BTC".to_string()),
            _ => None,
        };
        let r = RoutingConfig::from_lookup(&get).unwrap();
        assert_eq!(r.rules[0], ("nerdqx-1".into(), "pool".into()));
        assert_eq!(r.default_lane.as_deref(), Some("btc"));
        let bad = |k: &str| (k == "MUJINA_BOARD_CHAINS").then(|| "x=doge".to_string());
        assert!(RoutingConfig::from_lookup(&bad).is_err());
    }

    #[test]
    fn routing_config_parses() {
        assert_eq!(
            RoutingConfig::parse_rules("NerdQX-1A2B=btc, NerdQX-5e6f=BCH").unwrap(),
            vec![
                ("nerdqx-1a2b".to_string(), "btc".to_string()),
                ("nerdqx-5e6f".to_string(), "bch".to_string())
            ]
        );
        assert!(RoutingConfig::parse_rules("").unwrap().is_empty());
        assert!(RoutingConfig::parse_rules("NerdQX-1a2b").is_err());
        assert!(RoutingConfig::parse_rules("=bch").is_err());
    }
}
