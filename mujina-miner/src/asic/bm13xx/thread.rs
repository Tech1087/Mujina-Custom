//! BM13xx HashThread implementation.
//!
//! This module provides the HashThread implementation for BM13xx family ASIC
//! chips (BM1362, BM1366, BM1370, etc.). A BM13xxThread represents a chain of
//! BM13xx chips connected via a shared serial bus.
//!
//! The thread is implemented as an actor task that monitors the serial bus for
//! chip responses, filters shares, and manages work assignment.

use std::cmp::max;
use std::ops::{ControlFlow, RangeInclusive};
use std::sync::{Arc, RwLock};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use bitcoin::block::Header as BlockHeader;
use futures::{SinkExt, stream::Stream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{self, Duration, MissedTickBehavior};

use super::chain::Chain;
use super::chip_config::ChipConfig;
use super::command::ReadRegister;
use super::command::{
    ChainInactive, ChipCommandSink, Destination, JobCommand, JobFullFormat, RegisterCommand,
    SetChipAddress, SinkError, WriteRegister,
};
use super::peripherals::BoardPeripherals;
use super::reader::{Reader, ReaderChannels};
use super::register::{
    AdcCtrl1, ChipModel, CoreCommand, CoreRegister, HashCountingNumber, IoDriverStrength,
    Log2Difficulty, MidstateConfig, PllDivider, Register, RegisterAddress, TicketMask,
};
use super::register_client::RegisterClient;
use super::response::{NonceResponse, RegisterResponse, Response};
use super::topology::TopologySpec;
use crate::{
    asic::hash_thread::{
        HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus, Share,
    },
    tracing::prelude::*,
    types::{Difficulty, Frequency, ShareRate},
};

/// How far a requested hash clock may be moved to reach one the PLL can
/// produce. Same tolerance as the reference firmware's PLL search.
const PLL_SNAP_TOLERANCE: Frequency = Frequency::from_mhz(2.0);

/// Cloneable handle for adjusting a running thread's hash clock.
///
/// Lets the board monitor retune frequency without owning the boxed
/// [`HashThread`], keeping [`ThreadCommand`] private to this module.
#[derive(Clone)]
pub struct FrequencyControl {
    command_tx: mpsc::Sender<ThreadCommand>,
}

impl FrequencyControl {
    /// Request a new hash clock, in MHz. The actor clamps and ramps.
    pub async fn set(&self, mhz: f32) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(ThreadCommand::SetFrequency { mhz, response_tx })
            .await
            .map_err(|_| anyhow!("thread command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    /// Request a new hash clock for one chip, by chain index (0 = first
    /// chip on the chain), in MHz. The actor clamps, snaps to a PLL
    /// setting and ramps that chip alone; the others keep their clocks.
    ///
    /// Before the chain is up the request is remembered and applied right
    /// after bring-up, so a saved per-chip operating point survives a
    /// chain restart.
    pub async fn set_chip(&self, chip: usize, mhz: f32) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(ThreadCommand::SetChipFrequency {
                chip,
                mhz,
                response_tx,
            })
            .await
            .map_err(|_| anyhow!("thread command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    /// Write the hash counting number (register 0x10, what the NerdQX
    /// firmware calls the version-rolling frequency) to every chip
    /// (`chip = None`, which also drops any per-chip values) or to one
    /// chip by chain index. Takes effect at once, without re-init; kept
    /// and written again after every chain bring-up.
    pub async fn set_hash_counting_number(&self, chip: Option<usize>, value: u32) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(ThreadCommand::SetHashCountingNumber {
                chip,
                value,
                response_tx,
            })
            .await
            .map_err(|_| anyhow!("thread command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }
}

/// What the thread knows about one chip, for the board to publish.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChipReading {
    /// Chain address assigned at enumeration.
    pub address: u8,
    /// Hash clock this chip was last given, MHz.
    pub frequency_mhz: f32,
    /// Hash counting number (register 0x10) this chip was last given.
    pub hash_counting_number: u32,
    /// Hashrate measured by the chip's own nonce counter (register 0x90),
    /// GH/s. `None` until two counter reads have landed.
    pub counter_ghs: Option<f64>,
    /// Hashrate lost to hardware errors, from the chip's error counter
    /// (register 0x4C, same unit as 0x90), GH/s. `None` until two reads.
    pub error_ghs: Option<f64>,
    /// Best share difficulty this chip produced since the thread started.
    pub best_difficulty: f64,
    /// Valid nonces attributed to this chip (passed the ticket mask).
    pub nonces: u64,
    /// Nonces attributed to this chip that failed the hash check.
    pub hw_errors: u64,
}

/// Per-chip readings shared between the hash thread (writer) and the
/// board monitor (reader). Indexed by chain position.
pub type ChipReadings = Arc<RwLock<Vec<ChipReading>>>;

/// How often each chip's nonce counter (0x90) and error counter (0x4C)
/// are read. One chip and one register per read, spread evenly over the
/// period (on a 4-chip board, a read every 1.25 s), so a single 11-byte
/// reply comes back at a time.
///
/// Never broadcast these reads: four chips answering at once, with a nonce
/// or two beside them, is a burst over the 64 bytes the USB bridge firmware
/// (nerdqx-raw / nerdqaxe-raw 0.1, from stock bitaxe-raw) can relay, and it
/// restarts the board. On NerdQAxe++ boards 5-second broadcast reads gave
/// 8 reboots in 7.5 hours and one-chip reads none in 33; a NerdQX
/// rebooted 4 times in 6 hours with broadcast reads.
const COUNTER_POLL: Duration = Duration::from_secs(10);

/// The register read on a given tick of the counter schedule: every chip's
/// nonce counter, then every chip's error counter. `(chip index, register)`.
fn counter_read(tick: usize, chips: usize) -> (usize, RegisterAddress) {
    let i = tick % (2 * chips);
    let register = if i < chips {
        RegisterAddress::NonceTotalCount
    } else {
        RegisterAddress::HwErrorCount
    };
    (i % chips, register)
}

/// BM13xx HashThread implementation.
///
/// Represents a chain of BM13xx chips as a schedulable worker. The thread
/// manages serial communication with chips, filters shares, and reports events.
/// Chain initialization happens lazily when first work is assigned.
pub struct BM13xxThread {
    /// Human-readable name for logging
    name: String,

    /// Channel for sending commands to the actor
    command_tx: mpsc::Sender<ThreadCommand>,

    /// Event receiver (taken by scheduler)
    event_rx: Option<mpsc::Receiver<HashThreadEvent>>,

    /// Cached capabilities
    capabilities: HashThreadCapabilities,

    /// Shared status (updated by actor task)
    status: Arc<RwLock<HashThreadStatus>>,

    /// Per-chip readings (updated by actor task)
    chip_readings: ChipReadings,
}

impl BM13xxThread {
    /// Create a new BM13xx thread with Stream/Sink for chip communication
    ///
    /// Thread starts with the chips held in reset. The chain will be
    /// initialized when first work is assigned.
    ///
    /// # Arguments
    /// * `name` - Human-readable name for logging (e.g., "Bitaxe Gamma (e2f56f9b)")
    /// * `config` - Chip model configuration (identity, PLL parameters)
    /// * `topology` - The board's declared chip wiring
    /// * `chip_responses` - Stream of decoded responses from chips
    /// * `chip_commands` - Sink for sending encoded commands to chips
    /// * `peripherals` - Hardware interfaces from board (reset line, regulator, etc.)
    /// * `shutdown_rx` - Shutdown signal from the board; a send or a
    ///   dropped sender requests shutdown
    pub fn new<R, W>(
        name: String,
        config: ChipConfig,
        topology: TopologySpec,
        chip_responses: R,
        chip_commands: W,
        peripherals: BoardPeripherals,
        shutdown_rx: watch::Receiver<()>,
    ) -> Self
    where
        R: Stream<Item = Result<Response, std::io::Error>> + Unpin + Send + 'static,
        W: ChipCommandSink + Unpin + Send + 'static,
        SinkError<W>: std::error::Error + Send + Sync + 'static,
    {
        let (command_tx, command_rx) = mpsc::channel(10);
        let (event_tx, event_rx) = mpsc::channel(100);

        let status = Arc::new(RwLock::new(HashThreadStatus::default()));
        let chip_readings: ChipReadings = Arc::new(RwLock::new(Vec::new()));

        let (reader, channels) = Reader::spawn(chip_responses);
        let mut actor = Actor::new(
            config,
            topology,
            event_tx,
            Arc::clone(&status),
            chip_commands,
            peripherals,
            reader,
        );
        actor.chip_readings = Arc::clone(&chip_readings);
        tokio::spawn(actor.run(command_rx, shutdown_rx, channels));

        Self {
            name,
            command_tx,
            event_rx: Some(event_rx),
            capabilities: HashThreadCapabilities::default(),
            status,
            chip_readings,
        }
    }

    /// A cloneable handle for retuning this thread's hash clock at runtime.
    pub fn frequency_control(&self) -> FrequencyControl {
        FrequencyControl {
            command_tx: self.command_tx.clone(),
        }
    }

    /// Per-chip readings: clock, counter hashrate, nonces, hardware
    /// errors. Empty until the chain has been brought up.
    pub fn chip_readings(&self) -> ChipReadings {
        Arc::clone(&self.chip_readings)
    }
}

#[async_trait]
impl HashThread for BM13xxThread {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        self.command_tx
            .send(ThreadCommand::Configure)
            .await
            .map_err(|_| anyhow!("command channel closed"))
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(ThreadCommand::UpdateTask {
                new_task,
                response_tx,
            })
            .await
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(ThreadCommand::ReplaceTask {
                new_task,
                response_tx,
            })
            .await
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(ThreadCommand::GoIdle { response_tx })
            .await
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.read().unwrap().clone()
    }
}

/// Command messages sent from scheduler to thread
#[derive(Debug)]
enum ThreadCommand {
    /// Declare expected hashrate and ready the thread for work
    Configure,

    /// Update task (old shares still valid)
    UpdateTask {
        new_task: HashTask,
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Replace task (old shares invalid)
    ReplaceTask {
        new_task: HashTask,
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Go idle (stop hashing, low power)
    GoIdle {
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Retune hash frequency at runtime
    SetFrequency {
        mhz: f32,
        response_tx: oneshot::Sender<Result<()>>,
    },

    /// Retune one chip's hash frequency at runtime
    SetChipFrequency {
        chip: usize,
        mhz: f32,
        response_tx: oneshot::Sender<Result<()>>,
    },

    /// Write the hash counting number, chain-wide or to one chip
    SetHashCountingNumber {
        chip: Option<usize>,
        value: u32,
        response_tx: oneshot::Sender<Result<()>>,
    },
}

/// Internal actor for BM13xxThread.
///
/// The channels the select loop awaits are `run` parameters rather
/// than fields, so the loop can borrow them independently of the
/// actor state.
struct Actor<W> {
    /// Chip model configuration (identity, PLL parameters).
    config: ChipConfig,

    /// Live model of the chip chain, built from the board's declared
    /// topology.
    chain: Chain,

    /// Event channel to the scheduler.
    event_tx: mpsc::Sender<HashThreadEvent>,

    /// Shared status, read by the handle.
    status: Arc<RwLock<HashThreadStatus>>,

    /// Sink for sending encoded commands to chips.
    chip_commands: W,

    /// Hardware interfaces from the board (reset line, regulator, etc.).
    peripherals: BoardPeripherals,

    /// Owner of the response demux task. Held only so the task is
    /// aborted, releasing the serial stream, when the actor exits.
    _reader: Reader,

    /// ASIC ticket mask difficulty.
    asic_difficulty: Log2Difficulty,

    /// Whether lazy chain initialization has run.
    chain_initialized: bool,

    /// The task currently being hashed.
    current_task: Option<HashTask>,

    /// The extranonces after the current one in the task's range, for the
    /// jobs between ntime rolls when the job interval is under a second.
    extranonce_iter: Option<crate::job_source::ExtranonceIter>,

    /// When ntime last moved; it moves once a second whatever the job
    /// interval.
    last_ntime_roll: time::Instant,

    /// The last extranonce sent to the chips for a block (previous block
    /// hash). A new task on the same block carries on
    /// after it instead of starting the range again: a source re-issues
    /// work on the same template (a fee refresh),
    /// and when the commitment flips back to one already used, starting
    /// again would send the chips headers they already hashed, and every
    /// share they found the first time comes back as a duplicate.
    last_sent: Option<(bitcoin::BlockHash, crate::job_source::Extranonce)>,

    /// Tasks sent to the chip, by chip job id.
    chip_jobs: ChipJobTracker,

    /// Currently tracked frequency: the chain-wide (broadcast) clock.
    current_freq: Frequency,

    /// Clock each chip is running, by chain index. Equal to
    /// `current_freq` until a per-chip request moves one.
    chip_freqs: Vec<Frequency>,

    /// Per-chip clocks requested through `SetChipFrequency`, re-applied
    /// after every bring-up. `None` = follow the chain-wide clock.
    chip_targets: Vec<Option<Frequency>>,

    /// Per-chip hash counting numbers requested through
    /// `SetHashCountingNumber`, written again after every bring-up.
    /// `None` = the chain-wide value in `config`.
    hcn_targets: Vec<Option<HashCountingNumber>>,

    /// Published per-chip readings.
    chip_readings: ChipReadings,

    /// Last nonce-counter value per chip, with when it was read.
    counter_prev: Vec<Option<(time::Instant, u32)>>,
    /// Last hardware-error counter value per chip (0x4C), with when.
    error_prev: Vec<Option<(time::Instant, u32)>>,
}

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    fn new(
        config: ChipConfig,
        topology: TopologySpec,
        event_tx: mpsc::Sender<HashThreadEvent>,
        status: Arc<RwLock<HashThreadStatus>>,
        chip_commands: W,
        peripherals: BoardPeripherals,
        reader: Reader,
    ) -> Self {
        // ASIC ticket mask difficulty: ~1 nonce/sec at nameplate rate
        let asic_difficulty = Log2Difficulty::from_difficulty(
            ShareRate::per_second(1.0).to_difficulty(config.nameplate),
        );
        let default_freq = config.default_freq;
        let chain = Chain::from_topology(&topology);
        let chips = chain.chip_count();

        Self {
            config,
            chain,
            event_tx,
            status,
            chip_commands,
            peripherals,
            _reader: reader,
            asic_difficulty,
            chain_initialized: false,
            current_task: None,
            extranonce_iter: None,
            last_ntime_roll: time::Instant::now(),
            last_sent: None,
            chip_jobs: ChipJobTracker::new(),
            current_freq: default_freq,
            chip_freqs: vec![default_freq; chips],
            chip_targets: vec![None; chips],
            hcn_targets: vec![None; chips],
            chip_readings: Arc::new(RwLock::new(Vec::new())),
            counter_prev: vec![None; chips],
            error_prev: vec![None; chips],
        }
    }

    /// Runs the actor loop until shutdown or channel closure.
    ///
    /// Handles commands from the scheduler (update/replace work, go
    /// idle), the shutdown signal from the board (USB unplug,
    /// fault, etc.), and the demuxed chip responses from the reader.
    /// Reset is asserted on startup to establish known state; the
    /// chain is initialized lazily when the scheduler assigns first
    /// work.
    async fn run(
        mut self,
        mut command_rx: mpsc::Receiver<ThreadCommand>,
        mut shutdown_rx: watch::Receiver<()>,
        channels: ReaderChannels,
    ) {
        let ReaderChannels {
            mut nonces,
            mut register_responses,
        } = channels;

        // Assert reset on startup to establish known state
        if let Err(e) = self.peripherals.reset_line.assert().await {
            warn!(error = %e, "Failed to assert chip reset on startup");
        }

        // A new job every `job_interval`: ntime rolls once a second, and
        // jobs in between take the next extranonce of the task's range
        // (the firmware's 500 ms job interval on the NerdQX).
        let mut job_ticker = time::interval(self.config.job_interval);
        job_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        // Nonce-counter reads, for per-chip hashrate. Only models known
        // to carry the counter at 0x90 are polled.
        let counters = matches!(self.config.model, ChipModel::BM1370);
        // One chip, one register per tick (see COUNTER_POLL).
        let reads_per_poll = 2 * self.counter_prev.len().max(1) as u32;
        let mut counter_ticker = time::interval(COUNTER_POLL / reads_per_poll);
        counter_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut counter_tick = 0usize;

        loop {
            tokio::select! {
                // Shutdown signal (highest priority); an error means
                // the board dropped the sender, which requests
                // shutdown too
                _ = shutdown_rx.changed() => {
                    self.set_active(false);

                    // Exit actor loop (channel closure signals exit to the scheduler)
                    break;
                }

                // Commands from scheduler
                cmd = command_rx.recv() => {
                    let Some(cmd) = cmd else {
                        debug!("Thread handle dropped");
                        break;
                    };
                    match cmd {
                        ThreadCommand::Configure => self.configure().await,

                        ThreadCommand::UpdateTask { new_task, response_tx } => {
                            let flow = self
                                .assign_task(new_task, response_tx, false, &mut shutdown_rx, &mut register_responses)
                                .await;
                            if flow.is_break() {
                                break;
                            }
                        }

                        ThreadCommand::ReplaceTask { new_task, response_tx } => {
                            let flow = self
                                .assign_task(new_task, response_tx, true, &mut shutdown_rx, &mut register_responses)
                                .await;
                            if flow.is_break() {
                                break;
                            }
                        }

                        ThreadCommand::GoIdle { response_tx } => {
                            debug!("Going idle");

                            let old_task = self.current_task.take();
                            self.set_active(false);
                            response_tx.send(Ok(old_task)).ok();
                        }

                        ThreadCommand::SetFrequency { mhz, response_tx } => {
                            let min_freq = *self.config.freq_range.start();
                            let max_freq = *self.config.freq_range.end();
                            let requested = Frequency::from_mhz(mhz).clamp(min_freq, max_freq);
                            // Land on a clock the PLL can produce. Without
                            // this a request like 549 MHz (no divider
                            // setting within 1 MHz) used to be skipped by
                            // the ramp while reporting success, and as a
                            // bring-up target it failed chain verification.
                            let Some(target) = self
                                .config
                                .nearest_achievable(requested, PLL_SNAP_TOLERANCE)
                            else {
                                let _ = response_tx.send(Err(anyhow!(
                                    "no PLL setting within {} MHz of {} MHz",
                                    PLL_SNAP_TOLERANCE.mhz(),
                                    requested.mhz()
                                )));
                                continue;
                            };
                            self.config.default_freq = target;
                            // A chain-wide clock replaces any per-chip ones.
                            self.chip_targets.iter_mut().for_each(|t| *t = None);
                            if self.chain_initialized {
                                let from = self.current_freq;
                                // Chips moved individually first walk back
                                // to the chain clock one by one, so the
                                // broadcast ramp below never makes a chip
                                // jump from its own clock to the ramp's
                                // first step.
                                let result = match self.converge_chips().await {
                                    Ok(()) => self.ramp_frequency(target).await,
                                    Err(e) => Err(e),
                                };
                                match result {
                                    Ok(()) => {
                                        info!(
                                            from_mhz = from.mhz(),
                                            to_mhz = self.current_freq.mhz(),
                                            "Retuned hash clock"
                                        );
                                        let _ = response_tx.send(Ok(()));
                                    }
                                    Err(e) => {
                                        error!(
                                            error = %e,
                                            stopped_at_mhz = self.current_freq.mhz(),
                                            "Live frequency retune failed"
                                        );
                                        let _ = response_tx.send(Err(e));
                                    }
                                }
                            } else {
                                self.chip_freqs.iter_mut().for_each(|f| *f = target);
                                let _ = response_tx.send(Ok(()));
                            }
                            self.publish_chip_clocks();
                        }

                        ThreadCommand::SetChipFrequency { chip, mhz, response_tx } => {
                            let result = self.set_chip_frequency(chip, mhz).await;
                            let _ = response_tx.send(result);
                        }

                        ThreadCommand::SetHashCountingNumber { chip, value, response_tx } => {
                            let result = self.set_hash_counting_number(chip, value).await;
                            let _ = response_tx.send(result);
                        }
                    }
                }

                // Nonce reports from the chips
                nonce = nonces.recv() => {
                    let Some(nonce) = nonce else {
                        warn!("Chip response stream ended");
                        break;
                    };
                    self.handle_nonce(nonce).await;
                }

                // Replies to register conversations; nothing asks
                // yet, so log and discard
                response = register_responses.recv() => {
                    let Some(response) = response else {
                        warn!("Chip response stream ended");
                        break;
                    };
                    match response.register {
                        Register::NonceTotalCount(count) => {
                            self.record_counter(response.chip_address, count.0);
                        }
                        Register::HwErrorCount(count) => {
                            self.record_error_counter(response.chip_address, count.0);
                        }
                        ref register => trace!(
                            chip_address = %format!("0x{:02x}", response.chip_address),
                            register = ?register,
                            "Register read response"
                        ),
                    }
                }

                // Per-chip nonce counters
                _ = counter_ticker.tick(), if counters && self.chain_initialized => {
                    self.request_counter(counter_tick).await;
                    counter_tick = counter_tick.wrapping_add(1);
                }

                // next job: an ntime roll each second, the next extranonce
                // in between
                _ = job_ticker.tick(), if self.current_task.is_some() => {
                    self.next_job().await;
                }
            }
        }

        self.disable_chain().await;
        debug!("BM13xx thread actor exiting");
    }

    /// Asserts the chips' reset, then disables the core rail.
    /// Idempotent, and safe before bring-up. On an unplugged
    /// board both writes fail; the warnings are all that can be
    /// done.
    async fn disable_chain(&mut self) {
        if let Err(e) = self.peripherals.reset_line.assert().await {
            warn!(error = %e, "Failed to assert chip reset on exit");
        }
        if let Err(e) = self.peripherals.voltage_regulator.disable().await {
            warn!(error = %e, "Failed to disable core voltage on exit");
        }
    }

    /// Declares the thread's expected hashrate to the scheduler.
    async fn configure(&mut self) {
        // Nameplate rate for one chip; a rough stand-in for a real
        // frequency-derived estimate.
        let expected = self.config.nameplate;
        if self
            .event_tx
            .send(HashThreadEvent::ExpectedHashRate(expected))
            .await
            .is_err()
        {
            debug!("Event channel closed during configure");
        }
    }

    /// Takes a new task and sends its first job to the chip,
    /// initializing the chain on the first assignment. `replace`
    /// forgets prior jobs, invalidating their shares. Returns
    /// `Break` when the actor must exit because the board's
    /// shutdown signal cut bring-up short.
    async fn assign_task(
        &mut self,
        new_task: HashTask,
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
        replace: bool,
        shutdown_rx: &mut watch::Receiver<()>,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> ControlFlow<()> {
        let verb = if replace { "Replacing" } else { "Updating" };
        if let Some(ref old) = self.current_task {
            debug!(
                old_job = %old.template.id,
                new_job = %new_task.template.id,
                "{verb} work"
            );
        } else {
            debug!(new_job = %new_task.template.id, "{verb} work from idle");
        }

        // The select watches for shutdown while bring-up runs, so
        // every await point in bring-up is an abort point.
        // Dropping the half-done future is safe because the actor
        // disables the chain on exit whatever the bring-up
        // progress.
        tokio::select! {
            result = self.ensure_chain_initialized(register_responses) => {
                if let Err(e) = result {
                    error!(error = %e, "Chain initialization failed");
                    response_tx.send(Err(e)).ok();
                    return ControlFlow::Continue(());
                }
            }

            _ = shutdown_rx.changed() => {
                debug!("Shutdown requested during bring-up");
                response_tx.send(Err(anyhow!("shut down during bring-up"))).ok();
                return ControlFlow::Break(());
            }
        }

        if replace {
            // Clear old jobs (old shares invalid)
            self.chip_jobs.clear();
        }

        // Same block as work already sent: carry on after the extranonces
        // already used, never repeat them (see `last_sent`).
        let mut new_task = new_task;
        if let Some(next) = self.next_unused_extranonce(&new_task) {
            new_task.extranonce = Some(next);
        }

        // Send the task's first job; the ntime roller sends the rest
        let chip_job_id = self.chip_jobs.insert(new_task.clone());
        self.note_sent(&new_task);
        self.extranonce_iter = extranonces_after(&new_task);
        self.last_ntime_roll = time::Instant::now();
        let old_task = self.current_task.replace(new_task.clone());
        match task_to_job_full(&new_task, chip_job_id) {
            Ok(job_data) => {
                if let Err(e) = self.chip_commands.send(JobCommand::JobFull(job_data)).await {
                    error!(error = ?e, "Failed to send first JobFull to chip");
                    let err = anyhow!("failed to send job to chip: {e:?}");
                    response_tx.send(Err(err)).ok();
                    return ControlFlow::Continue(());
                } else if replace {
                    debug!("Sent first job to chip (old work invalidated)");
                } else {
                    debug!("Sent first job to chip");
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to convert task to JobFull");
                response_tx.send(Err(e)).ok();
                return ControlFlow::Continue(());
            }
        }

        self.set_active(true);
        response_tx.send(Ok(old_task)).ok();
        ControlFlow::Continue(())
    }

    /// Initializes the chain on the first call; later calls are
    /// no-ops.
    async fn ensure_chain_initialized(
        &mut self,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> Result<()> {
        if self.chain_initialized {
            return Ok(());
        }

        trace!("Initializing chain on first assignment.");
        self.initialize_chain(register_responses).await?;
        self.chain_initialized = true;
        self.after_bring_up().await;
        Ok(())
    }

    /// Bookkeeping after a successful bring-up: every chip runs the
    /// chain clock, the readings list the assigned addresses, and any
    /// per-chip clocks requested earlier are applied chip by chip.
    async fn after_bring_up(&mut self) {
        let n = self.chain.chip_count();
        self.chip_freqs = vec![self.current_freq; n];
        self.counter_prev = vec![None; n];
        self.error_prev = vec![None; n];
        {
            let addresses: Vec<u8> = self.chain.chips().map(|(_, c)| c.address).collect();
            let mut readings = self.chip_readings.write().unwrap();
            *readings = addresses
                .into_iter()
                .map(|address| ChipReading {
                    address,
                    frequency_mhz: self.current_freq.mhz(),
                    hash_counting_number: self.config.hash_counting_number.into(),
                    ..Default::default()
                })
                .collect();
        }
        if self.hcn_targets.len() != n {
            self.hcn_targets.resize(n, None);
        }
        for chip in 0..n {
            let Some(value) = self.hcn_targets[chip] else {
                continue;
            };
            match self.write_chip_hcn(chip, value).await {
                Ok(()) => debug!(
                    chip,
                    value = u32::from(value),
                    "Applied saved per-chip hash counting number after bring-up"
                ),
                Err(e) => warn!(chip, error = %e, "Failed to apply per-chip hash counting number"),
            }
        }
        for chip in 0..n {
            let Some(target) = self.chip_targets.get(chip).copied().flatten() else {
                continue;
            };
            if target == self.chip_freqs[chip] {
                continue;
            }
            match self.ramp_chip(chip, target).await {
                Ok(()) => info!(
                    chip,
                    mhz = target.mhz(),
                    "Applied saved per-chip clock after bring-up"
                ),
                Err(e) => warn!(chip, error = %e, "Failed to apply per-chip clock after bring-up"),
            }
        }
        self.publish_chip_clocks();
    }

    /// Handle a per-chip clock request.
    async fn set_chip_frequency(&mut self, chip: usize, mhz: f32) -> Result<()> {
        if chip >= self.chain.chip_count() {
            bail!(
                "chip index {chip} out of range (chain has {})",
                self.chain.chip_count()
            );
        }
        let min_freq = *self.config.freq_range.start();
        let max_freq = *self.config.freq_range.end();
        let requested = Frequency::from_mhz(mhz).clamp(min_freq, max_freq);
        let Some(target) = self
            .config
            .nearest_achievable(requested, PLL_SNAP_TOLERANCE)
        else {
            bail!(
                "no PLL setting within {} MHz of {} MHz",
                PLL_SNAP_TOLERANCE.mhz(),
                requested.mhz()
            );
        };
        self.chip_targets[chip] = Some(target);
        if !self.chain_initialized {
            // Applied by `after_bring_up`.
            self.chip_freqs[chip] = target;
            return Ok(());
        }
        let from = self.chip_freqs[chip];
        let result = self.ramp_chip(chip, target).await;
        match &result {
            Ok(()) => info!(
                chip,
                from_mhz = from.mhz(),
                to_mhz = self.chip_freqs[chip].mhz(),
                "Retuned chip clock"
            ),
            Err(e) => error!(
                chip,
                error = %e,
                stopped_at_mhz = self.chip_freqs[chip].mhz(),
                "Per-chip frequency retune failed"
            ),
        }
        self.publish_chip_clocks();
        result
    }

    /// Handle a hash counting number request (register 0x10).
    async fn set_hash_counting_number(&mut self, chip: Option<usize>, value: u32) -> Result<()> {
        if value == 0 {
            bail!("a hash counting number of 0 stops hashing");
        }
        let hcn = HashCountingNumber::from(value);
        match chip {
            None => {
                self.config.hash_counting_number = hcn;
                self.hcn_targets.iter_mut().for_each(|t| *t = None);
                if self.chain_initialized {
                    self.chip_commands
                        .send(RegisterCommand::WriteRegister(WriteRegister {
                            destination: Destination::Broadcast,
                            register: Register::HashCountingNumber(hcn),
                        }))
                        .await
                        .map_err(|e| anyhow!("{e:?}"))
                        .context("hash counting number write failed")?;
                }
                let mut readings = self.chip_readings.write().unwrap();
                readings
                    .iter_mut()
                    .for_each(|r| r.hash_counting_number = value);
                debug!(value, "Hash counting number set chain-wide");
            }
            Some(chip) => {
                if chip >= self.chain.chip_count() {
                    bail!(
                        "chip index {chip} out of range (chain has {})",
                        self.chain.chip_count()
                    );
                }
                if self.hcn_targets.len() <= chip {
                    self.hcn_targets.resize(self.chain.chip_count(), None);
                }
                self.hcn_targets[chip] = Some(hcn);
                if self.chain_initialized {
                    self.write_chip_hcn(chip, hcn).await?;
                }
                debug!(chip, value, "Hash counting number set for one chip");
            }
        }
        Ok(())
    }

    /// Directed write of register 0x10 to one chip.
    async fn write_chip_hcn(&mut self, chip: usize, hcn: HashCountingNumber) -> Result<()> {
        let address = self
            .chain
            .chips()
            .nth(chip)
            .map(|(_, c)| c.address)
            .ok_or_else(|| anyhow!("no chip at index {chip}"))?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Chip(address),
                register: Register::HashCountingNumber(hcn),
            }))
            .await
            .map_err(|e| anyhow!("{e:?}"))
            .context("hash counting number write failed")?;
        if let Some(r) = self.chip_readings.write().unwrap().get_mut(chip) {
            r.hash_counting_number = hcn.into();
        }
        Ok(())
    }

    /// Ramp one chip to `target` with directed PLL writes, in the same
    /// steps and pacing as the chain-wide live retune.
    async fn ramp_chip(&mut self, chip: usize, target: Frequency) -> Result<()> {
        let address = self
            .chain
            .chips()
            .nth(chip)
            .map(|(_, c)| c.address)
            .ok_or_else(|| anyhow!("no chip at index {chip}"))?;
        let steps = ramp_steps(self.chip_freqs[chip], target, self.config.ramp_step);
        for f in steps {
            if let Some(cfg) = self.config.calculate_pll(f) {
                self.chip_commands
                    .send(RegisterCommand::WriteRegister(WriteRegister {
                        destination: Destination::Chip(address),
                        register: Register::PllDivider(cfg),
                    }))
                    .await
                    .map_err(|e| anyhow!("{e:?}"))
                    .context("per-chip PLL retune failed")?;
                self.chip_freqs[chip] = f;
                time::sleep(Duration::from_millis(50)).await;
            }
        }
        Ok(())
    }

    /// Walk every chip that was moved on its own back to the chain clock,
    /// one chip at a time, ahead of a broadcast retune.
    async fn converge_chips(&mut self) -> Result<()> {
        for chip in 0..self.chip_freqs.len() {
            if self.chip_freqs[chip] != self.current_freq {
                self.ramp_chip(chip, self.current_freq).await?;
            }
        }
        Ok(())
    }

    /// Copy the per-chip clocks into the published readings.
    fn publish_chip_clocks(&self) {
        let mut readings = self.chip_readings.write().unwrap();
        for (reading, f) in readings.iter_mut().zip(&self.chip_freqs) {
            reading.frequency_mhz = f.mhz();
        }
    }

    /// Read one chip's counter, the one for this tick of the schedule
    /// ([`counter_read`]). The reply arrives on the register channel and
    /// lands in [`Self::record_counter`] or [`Self::record_error_counter`].
    async fn request_counter(&mut self, tick: usize) {
        let chips: Vec<u8> = self.chain.chips().map(|(_, c)| c.address).collect();
        if chips.is_empty() {
            return;
        }
        let (chip, register_address) = counter_read(tick, chips.len());
        if let Err(e) = self
            .chip_commands
            .send(RegisterCommand::ReadRegister(ReadRegister {
                destination: Destination::Chip(chips[chip]),
                register_address,
            }))
            .await
        {
            debug!(error = ?e, register = ?register_address, "Failed to request chip counters");
        }
    }

    /// Turn an error-counter reply (0x4C) into a per-chip error hashrate.
    fn record_error_counter(&mut self, chip_address: u8, value: u32) {
        let Some(chip) = self
            .chain
            .chips()
            .position(|(_, c)| c.address == chip_address)
        else {
            trace!(chip_address, "Error counter reply from unknown address");
            return;
        };
        let now = time::Instant::now();
        let Some(slot) = self.error_prev.get_mut(chip) else {
            return;
        };
        let prev = slot.replace((now, value));
        let Some((then, before)) = prev else {
            return;
        };
        let secs = now.duration_since(then).as_secs_f64();
        if secs < 0.5 {
            return;
        }
        let delta = value.wrapping_sub(before) as f64;
        let ghs = delta * 4_294_967_296.0 / secs / 1e9;
        if let Some(reading) = self.chip_readings.write().unwrap().get_mut(chip) {
            reading.error_ghs = Some(ghs);
        }
    }

    /// Turn a counter reply into a per-chip hashrate.
    fn record_counter(&mut self, chip_address: u8, value: u32) {
        let Some(chip) = self
            .chain
            .chips()
            .position(|(_, c)| c.address == chip_address)
        else {
            trace!(chip_address, "Nonce counter reply from unknown address");
            return;
        };
        let now = time::Instant::now();
        let prev = self.counter_prev[chip].replace((now, value));
        let Some((then, before)) = prev else {
            return;
        };
        let secs = now.duration_since(then).as_secs_f64();
        if secs < 0.5 {
            return;
        }
        let delta = value.wrapping_sub(before) as f64;
        let ghs = delta * 4_294_967_296.0 / secs / 1e9;
        if let Some(reading) = self.chip_readings.write().unwrap().get_mut(chip) {
            reading.counter_ghs = Some(ghs);
        }
    }

    /// Which chip a nonce came from, by chain index.
    ///
    /// The chips divide the nonce space by address: with the addresses
    /// spread `interval` apart, bits 24..17 of the chip-order nonce carry
    /// the finding chip's address range. Same arithmetic as ESP-Miner's
    /// `nonceToAsic`, which the NerdQAxe+ family uses for its per-ASIC
    /// nonce statistics.
    fn chip_for_nonce(&self, nonce: u32) -> Option<usize> {
        let bits = ((nonce.swap_bytes() >> 17) & 0xff) as u8;
        self.chain
            .chips()
            .filter(|(_, c)| c.address <= bits)
            .map(|(id, _)| id.index())
            .last()
    }

    /// Initializes the chip chain for mining.
    ///
    /// Powers the core rail, releases the chips from reset,
    /// enumerates them against the declared topology, assigns
    /// addresses, configures all registers, and ramps the frequency
    /// to target.
    async fn initialize_chain(
        &mut self,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> Result<()> {
        // Power the core rail before releasing reset
        debug!("Enabling core voltage");
        self.peripherals
            .voltage_regulator
            .enable()
            .await
            .context("failed to enable core voltage")?;
        time::sleep(Duration::from_millis(500)).await;

        // Release the chips from reset
        debug!("Releasing chip reset");
        self.peripherals
            .reset_line
            .release()
            .await
            .context("failed to release chip reset")?;

        time::sleep(Duration::from_millis(200)).await;

        // Send version mask configuration (3 times)
        debug!("Configuring version mask");
        for _ in 1..=3 {
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination: Destination::Broadcast,
                    register: Register::MidstateConfig(MidstateConfig::full_rolling()),
                }))
                .await
                .context("failed to send version mask")?;
            time::sleep(Duration::from_millis(5)).await;
        }

        time::sleep(Duration::from_millis(10)).await;

        // Enumerate the chips and check them against the declared
        // topology. The version mask above switched the chips to the
        // 11-byte response format the codec parses.
        debug!("Enumerating chips");
        let replies = RegisterClient::new(&mut self.chip_commands, register_responses)
            .broadcast_read(RegisterAddress::ChipId)
            .await
            .context("chip enumeration failed")?;
        if replies.len() != self.chain.chip_count() {
            bail!(
                "found {} chips, declared topology has {}",
                replies.len(),
                self.chain.chip_count()
            );
        }
        debug!(chips = replies.len(), "Chip enumeration complete");

        // Pre-configuration registers
        debug!("Sending pre-configuration registers");

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::SoftResetControl(self.config.soft_reset_defaults),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::MiscControl(self.config.misc_control),
            }))
            .await?;

        self.chip_commands
            .send(RegisterCommand::ChainInactive(ChainInactive))
            .await
            .context("failed to send ChainInactive")?;

        // Address the chips in chain order. After ChainInactive, the
        // first unaddressed chip adopts each SetChipAddress and
        // forwards later ones downstream, so one command per chip
        // addresses the whole chain.
        self.chain
            .assign_addresses()
            .context("chip address assignment failed")?;
        for (_, chip) in self.chain.chips() {
            self.chip_commands
                .send(RegisterCommand::SetChipAddress(SetChipAddress {
                    chip_address: chip.address,
                }))
                .await
                .context("failed to send SetChipAddress")?;
        }

        // Core configuration (broadcast)
        debug!("Sending broadcast core configuration");

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::CoreMailbox(self.config.clock_select),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::CoreMailbox(CoreCommand::write_all(
                    CoreRegister::ClockDelay,
                    0x0C,
                )),
            }))
            .await?;

        // Ticket mask
        let ticket_mask = TicketMask::new(self.asic_difficulty);

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::TicketMask(ticket_mask),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::IoDriverStrength(IoDriverStrength::normal()),
            }))
            .await?;

        // Chip-specific configuration
        debug!("Sending chip-specific configuration");

        for (_, chip) in self.chain.chips() {
            let destination = Destination::Chip(chip.address);
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::SoftResetControl(self.config.core_reset),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::MiscControl(self.config.misc_control),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::CoreMailbox(self.config.clock_select),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::CoreMailbox(CoreCommand::write_all(
                        CoreRegister::ClockDelay,
                        0x0C,
                    )),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::CoreMailbox(CoreCommand::write_all(
                        CoreRegister::CoreEnable,
                        0xAA,
                    )),
                }))
                .await?;
        }

        // Additional settings
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::AdcCtrl1(AdcCtrl1::bring_up()),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::AnalogMux(self.config.analog_mux),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::AdcCtrl1(AdcCtrl1::bring_up()),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::CoreMailbox(CoreCommand::nonce_bin_overflow(true)),
            }))
            .await?;

        // Frequency ramping from the reset frequency to the
        // configured target
        let ramp = *self.config.freq_range.start()..=self.config.default_freq;
        debug!(
            "Ramping frequency from {} MHz to {} MHz",
            ramp.start().mhz(),
            ramp.end().mhz()
        );
        let frequency_steps =
            generate_frequency_ramp_steps(&self.config, ramp, self.config.ramp_step);

        for (i, pll_config) in frequency_steps.iter().enumerate() {
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination: Destination::Broadcast,
                    register: Register::PllDivider(*pll_config),
                }))
                .await
                .context("PLL ramp failed")?;

            time::sleep(Duration::from_millis(100)).await;

            if i % 10 == 0 || i == frequency_steps.len() - 1 {
                trace!("Frequency ramp step {}/{}", i + 1, frequency_steps.len());
            }
        }

        debug!("Frequency ramping complete");
        self.current_freq = self.config.default_freq;

        // Final configuration
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::HashCountingNumber(self.config.hash_counting_number),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::MidstateConfig(MidstateConfig::full_rolling()),
            }))
            .await?;

        time::sleep(Duration::from_millis(150)).await;

        // Verify bring-up by reading configuration back from every
        // chip at its assigned address; a directed read answered at
        // that address also proves the chip took it.
        debug!("Verifying chain configuration");
        let target_pll = self
            .config
            .calculate_pll(self.config.default_freq)
            .context("no PLL solution for the target frequency")?;
        // What each chip should answer. The registers answer as
        // written, except PLL_DIVIDER bit 31, the lock report
        // (LOCKED), which a healthy chip answers set after the ramp.
        let expected = [
            Register::MiscControl(self.config.misc_control),
            Register::TicketMask(ticket_mask),
            Register::PllDivider(PllDivider {
                locked: true,
                ..target_pll
            }),
        ];
        let addresses: Vec<u8> = self.chain.chips().map(|(_, chip)| chip.address).collect();
        let mut client = RegisterClient::new(&mut self.chip_commands, register_responses);
        for address in addresses {
            for register in &expected {
                let actual = client
                    .read(address, register.address())
                    .await
                    .context("bring-up verification read failed")?;
                if actual != *register {
                    bail!(
                        "chip 0x{address:02x} readback mismatch: \
                         expected {register:?}, read {actual:?}"
                    );
                }
            }
        }
        debug!("Chain configuration verified");

        Ok(())
    }

    /// Handles one nonce report from the chips.
    async fn handle_nonce(&mut self, nonce_response: NonceResponse) {
        let NonceResponse {
            nonce,
            job_id,
            version,
            excess_difficulty,
            subcore_id,
        } = nonce_response;

        // Look up the task for this job_id
        if let Some(task) = self.chip_jobs.get(job_id) {
            let template = task.template.as_ref();

            // Reconstruct full version from rolling field
            let full_version = version.apply_to_version(template.version.base());

            // Compute merkle root for this task's extranonce
            match task
                .extranonce
                .as_ref()
                .and_then(|extranonce| template.compute_merkle_root(extranonce).ok())
            {
                Some(merkle_root) => {
                    // Build block header
                    let header = BlockHeader {
                        version: full_version,
                        prev_blockhash: template.prev_blockhash,
                        merkle_root,
                        time: task.ntime,
                        bits: template.bits,
                        nonce,
                    };

                    // Compute hash
                    let hash = header.block_hash();

                    // A chip reports only nonces that pass its ticket
                    // mask, so a correct result is always at least the
                    // ASIC difficulty. Anything below it is a hardware
                    // error (a core computed the wrong hash), the same
                    // test ESP-Miner's error rate is built on. Counted
                    // per thread for the tuner and the web UI.
                    let chip = self.chip_for_nonce(nonce);
                    {
                        let floor = (1u64 << self.asic_difficulty.exponent()) as f64 * 0.999;
                        let valid = Difficulty::from_hash(&hash).as_f64() >= floor;
                        let mut status = self.status.write().unwrap();
                        if valid {
                            status.chip_shares_found += 1;
                        } else {
                            status.hardware_errors += 1;
                        }
                        drop(status);
                        if let Some(c) = chip
                            && let Some(r) = self.chip_readings.write().unwrap().get_mut(c)
                        {
                            if valid {
                                r.nonces += 1;
                                let d = Difficulty::from_hash(&hash).as_f64();
                                if d > r.best_difficulty {
                                    r.best_difficulty = d;
                                }
                            } else {
                                r.hw_errors += 1;
                            }
                        }
                    }

                    // Validate against task share target
                    if task.share_target.is_met_by(hash) {
                        // Attribute work at the harder of the
                        // ASIC ticket mask and the scheduler
                        // target, since the actual filter is
                        // whichever is stricter.
                        let expected_work =
                            max(self.asic_difficulty.to_work(), task.share_target.to_work());

                        let share = Share {
                            chip: chip.map(|c| c as u8),
                            nonce,
                            hash,
                            version: full_version,
                            ntime: task.ntime,
                            extranonce: task.extranonce,
                            expected_work,
                            found_at: std::time::Instant::now(),
                        };

                        // Send via task's dedicated channel, never
                        // waiting on it. The scheduler drains these
                        // channels from the same loop that awaits this
                        // actor's command replies; an actor parked on a
                        // full channel cannot reply, and the two wait on
                        // each other forever. Observed on a two-board
                        // NerdQAxe++ start: board 1 filled its channel
                        // while the scheduler waited ~9 s on board 2's
                        // chain bring-up, then the scheduler's next
                        // update_task to board 1 never returned and the
                        // whole miner stopped submitting.
                        match task.share_tx.try_send(share) {
                            Ok(()) => debug!(
                                chip_job_id = job_id,
                                nonce = format!("{:#x}", nonce),
                                hash = %hash,
                                hash_diff = %Difficulty::from_hash(&hash),
                                target_diff = %Difficulty::from_target(task.share_target),
                                "Share found and sent"
                            ),
                            // Closed = task replaced, share is stale
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                debug!("Share channel closed (task replaced)")
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // Say what was lost, so a dropped block
                                // can't go unnoticed.
                                let block = bitcoin::Target::from_compact(task.template.bits)
                                    .is_met_by(hash);
                                if block {
                                    error!(
                                        chip_job_id = job_id,
                                        hash = %hash,
                                        "Share channel full (scheduler not draining); a BLOCK-WINNING share was dropped"
                                    );
                                } else {
                                    warn!(
                                        chip_job_id = job_id,
                                        hash_diff = %Difficulty::from_hash(&hash),
                                        "Share channel full (scheduler not draining); share dropped"
                                    );
                                }
                            }
                        }
                    } else {
                        trace!(
                            chip_job_id = job_id,
                            nonce = format!("{:#x}", nonce),
                            hash = %hash,
                            hash_diff = %Difficulty::from_hash(&hash),
                            target_diff = %Difficulty::from_target(task.share_target),
                            "Nonce does not meet target (filtered)"
                        );
                    }
                }
                None => {
                    error!(
                        chip_job_id = job_id,
                        "Failed to compute merkle root for nonce"
                    );
                }
            }
        } else {
            trace!(
                chip_job_id = job_id,
                nonce = format!("{:#x}", nonce),
                "Nonce for unknown job_id (possibly stale)"
            );
        }

        let _ = (excess_difficulty, subcore_id); // Unused for now
    }

    /// Send the next job: ntime + 1 once a second has passed since the
    /// last roll, otherwise the next extranonce of the task's range (none
    /// left: wait for the next roll).
    async fn next_job(&mut self) {
        // ticks land a hair early or late; a roll is due within 50 ms. At
        // a job interval of a second or more every job is an ntime roll.
        let roll_due =
            self.last_ntime_roll.elapsed() + Duration::from_millis(50) >= Duration::from_secs(1);
        if roll_due || self.config.job_interval >= Duration::from_millis(950) {
            self.last_ntime_roll = time::Instant::now();
            self.roll_ntime().await;
            return;
        }
        let Some(next) = self.extranonce_iter.as_mut().and_then(|it| it.next()) else {
            return;
        };
        let task = self.current_task.as_mut().unwrap();
        task.extranonce = Some(next);
        let task = task.clone();
        self.note_sent(&task);
        self.send_current_job("extranonce step").await;
    }

    /// Where a new task on the same block should start: after the
    /// last extranonce sent. `None`: start where the task says.
    fn next_unused_extranonce(&self, task: &HashTask) -> Option<crate::job_source::Extranonce> {
        let (prev, last) = self.last_sent.as_ref()?;
        let task_range = task.extranonce_range.as_ref()?;
        if *prev != task.template.prev_blockhash {
            return None;
        }
        // Same block: carry on after the last extranonce sent, as long as
        // the new range still holds it (the same range, or a re-split one
        // after a board came or went). If the range ran out, start over.
        task_range.after(last)
    }

    /// Remember the extranonce of a job just sent.
    fn note_sent(&mut self, task: &HashTask) {
        self.last_sent = task.extranonce.map(|e| (task.template.prev_blockhash, e));
    }

    async fn roll_ntime(&mut self) {
        let task = self.current_task.as_mut().unwrap();

        // Increment ntime
        task.ntime += 1;
        self.send_current_job("ntime roll").await;
    }

    /// Send the current task to the chips as a new job.
    async fn send_current_job(&mut self, why: &'static str) {
        let task = self.current_task.as_mut().unwrap();

        // Convert to chip format and send
        match task_to_job_full(task, self.chip_jobs.insert(task.clone())) {
            Ok(job_data) => {
                if let Err(e) = self.chip_commands.send(JobCommand::JobFull(job_data)).await {
                    error!(error = ?e, "Failed to send JobFull to chip");
                } else {
                    trace!(ntime = task.ntime, why, "Sent job to chip");
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to convert task to JobFull");
            }
        }
    }

    /// Updates the shared active flag.
    fn set_active(&self, is_active: bool) {
        self.status.write().unwrap().is_active = is_active;
    }

    /// Steps the PLL between `current_freq` and `target` in increments of `self.config.ramp_step`.
    async fn ramp_frequency(&mut self, target: Frequency) -> Result<()> {
        let steps = ramp_steps(self.current_freq, target, self.config.ramp_step);

        for (i, f) in steps.iter().enumerate() {
            if let Some(cfg) = self.config.calculate_pll(*f) {
                self.chip_commands
                    .send(RegisterCommand::WriteRegister(WriteRegister {
                        destination: Destination::Broadcast,
                        register: Register::PllDivider(cfg),
                    }))
                    .await
                    .map_err(|e| anyhow!("{e:?}"))
                    .context("live PLL retune failed")?;
                self.current_freq = *f;
                self.chip_freqs.iter_mut().for_each(|c| *c = *f);
                time::sleep(Duration::from_millis(50)).await;
                if i % 10 == 0 || i == steps.len() - 1 {
                    trace!(
                        "Retune ramp step {}/{} -> {:.2} MHz",
                        i + 1,
                        steps.len(),
                        f.mhz()
                    );
                }
            }
        }
        Ok(())
    }
}

/// The clocks a live retune passes through from `from` to `target`,
/// `step` apart, ending exactly on `target`.
fn ramp_steps(from: Frequency, target: Frequency, step: Frequency) -> Vec<Frequency> {
    let mut steps = Vec::new();
    if target >= from {
        let mut c = Frequency::from_hz(from.hz() + step.hz());
        while c < target {
            steps.push(c);
            c = Frequency::from_hz(c.hz() + step.hz());
        }
    } else {
        let mut c_hz = from.hz().saturating_sub(step.hz());
        let target_hz = target.hz();
        while c_hz > target_hz {
            steps.push(Frequency::from_hz(c_hz));
            c_hz = c_hz.saturating_sub(step.hz());
        }
    }
    steps.push(target);
    steps
}

/// Tracks tasks sent to chip hardware, indexed by chip_job_id.
///
/// BM13xx chips use 4-bit job IDs. This tracker maintains snapshots of
/// HashTasks sent to the chip so we can match nonce responses back to the
/// correct task context (extranonce, ntime, etc.).
struct ChipJobTracker {
    tasks: [Option<HashTask>; 16],
    next_id: u8,
}

impl ChipJobTracker {
    fn new() -> Self {
        Self {
            tasks: Default::default(),
            next_id: 0,
        }
    }

    fn insert(&mut self, task: HashTask) -> u8 {
        let chip_job_id = self.next_id;
        self.tasks[chip_job_id as usize] = Some(task);
        self.next_id = (self.next_id + 1) % (self.tasks.len() as u8);
        chip_job_id
    }

    fn get(&self, chip_job_id: u8) -> Option<&HashTask> {
        self.tasks
            .get(chip_job_id as usize)
            .and_then(|t| t.as_ref())
    }

    fn clear(&mut self) {
        self.tasks = Default::default();
    }
}

/// Convert HashTask to JobFullFormat for chip hardware.
///
/// Extracts or computes the merkle root, then builds a JobFullFormat with all
/// block header fields. For computed merkle roots, requires extranonce. For fixed merkle
/// roots (Stratum v2 header-only), uses the template's fixed value directly.
fn task_to_job_full(task: &HashTask, chip_job_id: u8) -> Result<JobFullFormat> {
    use crate::job_source::MerkleRootKind;

    let template = task.template.as_ref();

    // Get merkle root (computed or fixed)
    let merkle_root = match &template.merkle_root {
        MerkleRootKind::Computed(_) => {
            // Extract extranonce (required for computed merkle roots)
            let extranonce = task
                .extranonce
                .as_ref()
                .ok_or_else(|| anyhow!("extranonce required for computed merkle root"))?;

            // Compute merkle root for this extranonce
            template
                .compute_merkle_root(extranonce)
                .context("merkle root computation failed")?
        }
        MerkleRootKind::Fixed(merkle_root) => *merkle_root,
    };

    Ok(JobFullFormat {
        job_id: chip_job_id,
        num_midstates: 1,
        starting_nonce: 0,
        nbits: template.bits,
        ntime: task.ntime,
        merkle_root,
        prev_block_hash: template.prev_blockhash,
        version: template.version.base(),
    })
}

/// The extranonces after the task's own in its range, when the task has a
/// range starting at its extranonce (the scheduler hands out ranges that
/// way). `None` otherwise, which leaves the chips on ntime rolls alone.
fn extranonces_after(task: &HashTask) -> Option<crate::job_source::ExtranonceIter> {
    let range = task.extranonce_range.as_ref()?;
    range.iter_after(&task.extranonce?)
}

/// Generate frequency ramp steps for smooth PLL transitions
fn generate_frequency_ramp_steps(
    config: &ChipConfig,
    range: RangeInclusive<Frequency>,
    step: Frequency,
) -> Vec<PllDivider> {
    let target = *range.end();
    let mut configs = Vec::new();
    let mut current = *range.start();

    while current <= target {
        if let Some(pll) = config.calculate_pll(current) {
            configs.push(pll);
        }
        let next = Frequency::from_hz(current.hz() + step.hz());
        // A final short step ends the ramp exactly on the target
        current = if next > target && current < target {
            target
        } else {
            next
        };
    }

    configs
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};

    use futures::{Sink, stream};

    use super::*;
    use crate::asic::bm13xx::chip_config;
    use crate::asic::bm13xx::peripherals::ResetLine;
    use crate::peripheral::regulator::VoltageRegulator;
    use crate::types::Voltage;

    #[test]
    fn ramp_covers_range_in_steps() {
        let config = chip_config::bm1370();
        let steps = generate_frequency_ramp_steps(
            &config,
            Frequency::from_mhz(56.25)..=Frequency::from_mhz(525.0),
            Frequency::from_mhz(6.25),
        );

        // 75 steps of 6.25 MHz above the starting frequency
        assert_eq!(steps.len(), 76);

        // Each step is the solver's answer for the next stepped
        // frequency
        for (i, step) in steps.iter().enumerate() {
            let freq = Frequency::from_hz(56_250_000 + i as u64 * 6_250_000);
            assert_eq!(*step, config.calculate_pll(freq).unwrap(), "step {i}");
        }
    }

    #[test]
    fn ramp_ends_on_target_when_step_overshoots() {
        let config = chip_config::bm1370();
        let steps = generate_frequency_ramp_steps(
            &config,
            Frequency::from_mhz(56.25)..=Frequency::from_mhz(60.0),
            Frequency::from_mhz(6.25),
        );

        let expected = [
            config.calculate_pll(Frequency::from_mhz(56.25)).unwrap(),
            config.calculate_pll(Frequency::from_mhz(60.0)).unwrap(),
        ];
        assert_eq!(steps, expected);
    }

    #[test]
    fn test_task_to_job_full_converts_high_level_types() {
        use crate::asic::bm13xx::test_data::esp_miner_job;
        use crate::job_source::{GeneralPurposeBits, JobTemplate, MerkleRootKind, VersionTemplate};

        // Create a JobTemplate with test data values
        // Use MerkleRootKind::Fixed with the exact merkle_root from capture
        let template = Arc::new(JobTemplate {
            id: "test".into(),
            prev_blockhash: *esp_miner_job::wire_tx::PREV_BLOCKHASH,
            version: VersionTemplate::new(
                *esp_miner_job::wire_tx::VERSION,
                GeneralPurposeBits::full(),
            )
            .expect("Valid version template"),
            bits: *esp_miner_job::wire_tx::NBITS,
            share_target: crate::types::Difficulty::from(100_u64).to_target(),
            time: *esp_miner_job::wire_tx::NTIME,
            merkle_root: MerkleRootKind::Fixed(*esp_miner_job::wire_tx::MERKLE_ROOT),
        });

        // Create dummy channel (not used in this test, just for struct construction)
        let (share_tx, _share_rx) = mpsc::channel(1);

        let task = HashTask {
            template,
            extranonce_range: None,
            extranonce: None,
            share_target: crate::types::Difficulty::from(100_u64).to_target(),
            ntime: *esp_miner_job::wire_tx::NTIME,
            share_tx,
        };

        // Convert to JobFullFormat
        let result = task_to_job_full(&task, *esp_miner_job::wire_tx::JOB_ID).unwrap();

        // Verify all fields match expected Bitcoin types
        assert_eq!(result.job_id, *esp_miner_job::wire_tx::JOB_ID);
        assert_eq!(result.num_midstates, 1);
        assert_eq!(result.starting_nonce, 0);
        assert_eq!(result.nbits, *esp_miner_job::wire_tx::NBITS);
        assert_eq!(result.ntime, *esp_miner_job::wire_tx::NTIME);
        assert_eq!(result.version, *esp_miner_job::wire_tx::VERSION);
        assert_eq!(
            result.prev_block_hash,
            *esp_miner_job::wire_tx::PREV_BLOCKHASH
        );
        assert_eq!(result.merkle_root, *esp_miner_job::wire_tx::MERKLE_ROOT);
    }

    /// Sink that accepts and discards every command.
    struct NullSink;

    impl Sink<RegisterCommand> for NullSink {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _: RegisterCommand) -> Result<(), io::Error> {
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Sink<JobCommand> for NullSink {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _: JobCommand) -> Result<(), io::Error> {
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Sink that is never ready, parking the first send forever.
    struct StallSink;

    impl Sink<RegisterCommand> for StallSink {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _: RegisterCommand) -> Result<(), io::Error> {
            unreachable!("poll_ready never succeeds")
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Pending
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Pending
        }
    }

    impl Sink<JobCommand> for StallSink {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _: JobCommand) -> Result<(), io::Error> {
            unreachable!("poll_ready never succeeds")
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Pending
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Pending
        }
    }

    /// Peripheral states observed by the tests.
    #[derive(Clone, Default)]
    struct PeripheralFlags {
        reset_asserted: Arc<AtomicBool>,
        rail_disabled: Arc<AtomicBool>,
    }

    struct MockResetLine(PeripheralFlags);

    #[async_trait]
    impl ResetLine for MockResetLine {
        async fn assert(&mut self) -> Result<()> {
            self.0.reset_asserted.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn release(&mut self) -> Result<()> {
            self.0.reset_asserted.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    struct MockRegulator(PeripheralFlags);

    #[async_trait]
    impl VoltageRegulator for MockRegulator {
        async fn enable(&mut self) -> Result<()> {
            self.0.rail_disabled.store(false, Ordering::SeqCst);
            Ok(())
        }

        async fn disable(&mut self) -> Result<()> {
            self.0.rail_disabled.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn is_enabled(&mut self) -> Result<bool> {
            Ok(!self.0.rail_disabled.load(Ordering::SeqCst))
        }

        async fn set_voltage(&mut self, _voltage: Voltage) -> Result<()> {
            Ok(())
        }

        async fn get_voltage(&mut self) -> Result<Voltage> {
            Ok(Voltage::from_volts(1.15))
        }
    }

    fn spawn_thread<R, W>(
        chip_responses: R,
        chip_commands: W,
    ) -> (BM13xxThread, watch::Sender<()>, PeripheralFlags)
    where
        R: Stream<Item = Result<Response, std::io::Error>> + Unpin + Send + 'static,
        W: ChipCommandSink + Unpin + Send + 'static,
        SinkError<W>: std::error::Error + Send + Sync + 'static,
    {
        let flags = PeripheralFlags::default();
        let peripherals = BoardPeripherals {
            reset_line: Box::new(MockResetLine(flags.clone())),
            voltage_regulator: Box::new(MockRegulator(flags.clone())),
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(());

        let thread = BM13xxThread::new(
            "test".into(),
            chip_config::bm1370(),
            TopologySpec::single_domain(1),
            chip_responses,
            chip_commands,
            peripherals,
            shutdown_rx,
        );

        (thread, shutdown_tx, flags)
    }

    /// Builds a minimal task for driving the actor.
    fn test_task() -> HashTask {
        use crate::asic::bm13xx::test_data::esp_miner_job;
        use crate::job_source::{GeneralPurposeBits, JobTemplate, MerkleRootKind, VersionTemplate};

        let template = Arc::new(JobTemplate {
            id: "test".into(),
            prev_blockhash: *esp_miner_job::wire_tx::PREV_BLOCKHASH,
            version: VersionTemplate::new(
                *esp_miner_job::wire_tx::VERSION,
                GeneralPurposeBits::full(),
            )
            .expect("Valid version template"),
            bits: *esp_miner_job::wire_tx::NBITS,
            share_target: crate::types::Difficulty::from(100_u64).to_target(),
            time: *esp_miner_job::wire_tx::NTIME,
            merkle_root: MerkleRootKind::Fixed(*esp_miner_job::wire_tx::MERKLE_ROOT),
        });
        let (share_tx, _share_rx) = mpsc::channel(1);

        HashTask {
            template,
            extranonce_range: None,
            extranonce: None,
            share_target: crate::types::Difficulty::from(100_u64).to_target(),
            ntime: *esp_miner_job::wire_tx::NTIME,
            share_tx,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn exits_when_response_stream_ends() {
        let (mut thread, _shutdown_tx, flags) = spawn_thread(stream::iter(Vec::new()), NullSink);
        let mut events = thread.take_event_receiver().unwrap();

        // The actor disables the chain before it drops its event
        // sender, so a closed event channel implies the cleanup ran
        let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
        assert!(closed.expect("actor should exit").is_none());

        assert!(flags.reset_asserted.load(Ordering::SeqCst));
        assert!(flags.rail_disabled.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn exits_when_shutdown_sender_drops() {
        let (mut thread, shutdown_tx, flags) = spawn_thread(
            stream::pending::<Result<Response, std::io::Error>>(),
            NullSink,
        );
        let mut events = thread.take_event_receiver().unwrap();

        // Drop the sender without a signal, as a dying board task
        // would
        drop(shutdown_tx);

        let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
        assert!(closed.expect("actor should exit").is_none());

        assert!(flags.reset_asserted.load(Ordering::SeqCst));
        assert!(flags.rail_disabled.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn exits_on_shutdown_signal() {
        let (_thread, shutdown_tx, flags) = spawn_thread(
            stream::pending::<Result<Response, std::io::Error>>(),
            NullSink,
        );

        shutdown_tx.send(()).unwrap();

        // The actor drops its shutdown receiver only after disabling
        // the chain, so a closed sender implies the cleanup ran
        time::timeout(Duration::from_secs(5), shutdown_tx.closed())
            .await
            .expect("actor should drop its shutdown receiver");

        assert!(flags.reset_asserted.load(Ordering::SeqCst));
        assert!(flags.rail_disabled.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn exits_when_handle_dropped() {
        let (mut thread, _shutdown_tx, flags) = spawn_thread(
            stream::pending::<Result<Response, std::io::Error>>(),
            NullSink,
        );
        let mut events = thread.take_event_receiver().unwrap();

        drop(thread);

        let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
        assert!(closed.expect("actor should exit").is_none());

        assert!(flags.reset_asserted.load(Ordering::SeqCst));
        assert!(flags.rail_disabled.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_aborts_bring_up() {
        // The stalling sink parks bring-up at its first chip
        // command, holding it in progress until the signal arrives
        let (mut thread, shutdown_tx, flags) = spawn_thread(
            stream::pending::<Result<Response, std::io::Error>>(),
            StallSink,
        );

        let assign = thread.update_task(test_task());
        let signal = async {
            // Bring-up has begun once the startup reset assertion
            // is released
            while !flags.reset_asserted.load(Ordering::SeqCst) {
                time::sleep(Duration::from_millis(1)).await;
            }
            while flags.reset_asserted.load(Ordering::SeqCst) {
                time::sleep(Duration::from_millis(1)).await;
            }
            shutdown_tx.send(()).unwrap();
        };
        let (result, _) = time::timeout(Duration::from_secs(60), async {
            tokio::join!(assign, signal)
        })
        .await
        .expect("bring-up should abort");

        assert!(result.is_err());

        // The actor exits, disabling the chain on the way out
        time::timeout(Duration::from_secs(5), shutdown_tx.closed())
            .await
            .expect("actor should drop its shutdown receiver");
        assert!(flags.reset_asserted.load(Ordering::SeqCst));
        assert!(flags.rail_disabled.load(Ordering::SeqCst));
    }

    // ---------------------------------------------------------------
    //  Per-chip clocks and counters, against an emulated 4-chip chain
    // ---------------------------------------------------------------

    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    use super::super::register::{ChipId, NonceTotalCount};

    #[derive(Default)]
    struct FakeChip {
        address: Option<u8>,
        regs: HashMap<u8, Register>,
        counter: u32,
        /// Counter increment per read.
        rate: u32,
        /// Counter reads (0x90 / 0x4C) this chip got through a broadcast.
        broadcast_counter_reads: u32,
    }

    /// A chain of BM1370 that keeps the registers it is written and
    /// answers reads the way the silicon does (PLL reports LOCKED, the
    /// nonce counter advances).
    struct FakeChain {
        chips: Arc<StdMutex<Vec<FakeChip>>>,
        /// Every job sent: (ntime, merkle root).
        jobs: Arc<StdMutex<Vec<(u32, bitcoin::hash_types::TxMerkleNode)>>>,
        replies: mpsc::UnboundedSender<Result<Response, io::Error>>,
    }

    type FakeReplies = tokio_stream::wrappers::UnboundedReceiverStream<Result<Response, io::Error>>;

    impl FakeChain {
        fn new(rates: &[u32]) -> (Self, Arc<StdMutex<Vec<FakeChip>>>, FakeReplies) {
            let chips = Arc::new(StdMutex::new(
                rates
                    .iter()
                    .map(|&rate| FakeChip {
                        rate,
                        ..Default::default()
                    })
                    .collect(),
            ));
            let (tx, rx) = mpsc::unbounded_channel();
            (
                Self {
                    chips: Arc::clone(&chips),
                    jobs: Arc::default(),
                    replies: tx,
                },
                chips,
                tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
            )
        }

        fn handle(&self, cmd: RegisterCommand) {
            let mut chips = self.chips.lock().unwrap();
            match cmd {
                RegisterCommand::ChainInactive(_) => {}
                RegisterCommand::SetChipAddress(SetChipAddress { chip_address }) => {
                    if let Some(c) = chips.iter_mut().find(|c| c.address.is_none()) {
                        c.address = Some(chip_address);
                    }
                }
                RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register,
                }) => {
                    for c in chips.iter_mut() {
                        let hit = match destination {
                            Destination::Broadcast => true,
                            Destination::Chip(a) => c.address == Some(a),
                        };
                        if hit {
                            c.regs.insert(register.address() as u8, register.clone());
                        }
                    }
                }
                RegisterCommand::ReadRegister(ReadRegister {
                    destination,
                    register_address,
                }) => {
                    for c in chips.iter_mut() {
                        let address = c.address.unwrap_or(0);
                        let hit = match destination {
                            Destination::Broadcast => true,
                            Destination::Chip(a) => c.address == Some(a),
                        };
                        if !hit {
                            continue;
                        }
                        if matches!(destination, Destination::Broadcast)
                            && matches!(
                                register_address,
                                RegisterAddress::NonceTotalCount | RegisterAddress::HwErrorCount
                            )
                        {
                            c.broadcast_counter_reads += 1;
                        }
                        let register = match register_address {
                            RegisterAddress::ChipId => Register::ChipId(ChipId {
                                model: ChipModel::BM1370,
                                unknown: 0,
                                address,
                            }),
                            RegisterAddress::NonceTotalCount => {
                                c.counter = c.counter.wrapping_add(c.rate);
                                Register::NonceTotalCount(NonceTotalCount(c.counter))
                            }
                            RegisterAddress::HwErrorCount => {
                                Register::HwErrorCount(super::super::register::HwErrorCount(0))
                            }
                            RegisterAddress::PllDivider => match c.regs.get(&0x08) {
                                Some(Register::PllDivider(p)) => {
                                    Register::PllDivider(PllDivider { locked: true, ..*p })
                                }
                                _ => continue,
                            },
                            other => match c.regs.get(&(other as u8)) {
                                Some(r) => r.clone(),
                                None => continue,
                            },
                        };
                        let _ = self
                            .replies
                            .send(Ok(Response::ReadRegister(RegisterResponse {
                                chip_address: address,
                                register,
                            })));
                    }
                }
            }
        }
    }

    impl Sink<RegisterCommand> for FakeChain {
        type Error = io::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, cmd: RegisterCommand) -> Result<(), io::Error> {
            self.handle(cmd);
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Sink<JobCommand> for FakeChain {
        type Error = io::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, cmd: JobCommand) -> Result<(), io::Error> {
            if let JobCommand::JobFull(job) = cmd {
                self.jobs.lock().unwrap().push((job.ntime, job.merkle_root));
            }
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn nerdqx_like_config() -> ChipConfig {
        let mut c = chip_config::bm1370();
        c.freq_range = *c.freq_range.start()..=Frequency::from_mhz(1000.0);
        c.default_freq = c
            .nearest_achievable(Frequency::from_mhz(777.0), Frequency::from_mhz(2.0))
            .unwrap();
        c
    }

    type SentJobs = Arc<StdMutex<Vec<(u32, bitcoin::hash_types::TxMerkleNode)>>>;

    fn spawn_chain(
        rates: &[u32],
    ) -> (
        BM13xxThread,
        watch::Sender<()>,
        Arc<StdMutex<Vec<FakeChip>>>,
    ) {
        let (thread, shutdown, chips, _) = spawn_chain_with(nerdqx_like_config(), rates);
        (thread, shutdown, chips)
    }

    fn spawn_chain_with(
        config: ChipConfig,
        rates: &[u32],
    ) -> (
        BM13xxThread,
        watch::Sender<()>,
        Arc<StdMutex<Vec<FakeChip>>>,
        SentJobs,
    ) {
        let (fake, chips, responses) = FakeChain::new(rates);
        let jobs = Arc::clone(&fake.jobs);
        let flags = PeripheralFlags::default();
        let peripherals = BoardPeripherals {
            reset_line: Box::new(MockResetLine(flags.clone())),
            voltage_regulator: Box::new(MockRegulator(flags)),
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(());
        let thread = BM13xxThread::new(
            "fake".into(),
            config,
            TopologySpec::single_domain(rates.len()),
            responses,
            fake,
            peripherals,
            shutdown_rx,
        );
        (thread, shutdown_tx, chips, jobs)
    }

    /// A task whose merkle root comes from the coinbase, with an
    /// extranonce range the way the scheduler hands one out.
    fn rolling_task() -> HashTask {
        use crate::job_source::test_blocks::block_881423;
        use crate::job_source::{ExtranonceRange, MerkleRootKind, MerkleRootTemplate};
        let mut task = test_task();
        let range = ExtranonceRange::full(4).unwrap().split(4).unwrap()[1];
        let mut template = (*task.template).clone();
        template.merkle_root = MerkleRootKind::Computed(MerkleRootTemplate {
            coinbase_prefix: block_881423::coinbase_prefix_bytes().to_vec(),
            extranonce_prefix: block_881423::extranonce_prefix_bytes().to_vec(),
            extranonce_range: ExtranonceRange::full(4).unwrap(),
            coinbase_suffix: block_881423::coinbase_suffix_bytes().to_vec(),
            merkle_branches: block_881423::MERKLE_BRANCHES.clone(),
        });
        task.template = Arc::new(template);
        task.extranonce_range = Some(range);
        task.extranonce = Some(range.start());
        task
    }

    #[tokio::test(start_paused = true)]
    async fn half_second_jobs_step_the_extranonce_between_ntime_rolls() {
        let mut config = nerdqx_like_config();
        config.job_interval = Duration::from_millis(500);
        let (mut thread, _shutdown, _chips, jobs) = spawn_chain_with(config, &[1, 1, 1, 1]);
        let task = rolling_task();
        let ntime0 = task.ntime;
        thread.update_task(task).await.unwrap();
        let before = jobs.lock().unwrap().len();
        time::sleep(Duration::from_millis(10_200)).await;
        let sent = jobs.lock().unwrap()[before - 1..].to_vec();

        // about two jobs a second, the first being the task's own
        assert!((20..=23).contains(&sent.len()), "{} jobs", sent.len());
        assert_eq!(sent[0].0, ntime0);
        // ntime rolls once a second, never faster
        let last_ntime = sent.last().unwrap().0;
        assert!(
            (ntime0 + 9..=ntime0 + 11).contains(&last_ntime),
            "{last_ntime}"
        );
        assert!(
            sent.windows(2)
                .all(|w| w[1].0 == w[0].0 || w[1].0 == w[0].0 + 1)
        );
        // jobs in between carry a new merkle root (the next extranonce)
        let roots: std::collections::HashSet<_> = sent.iter().map(|j| j.1).collect();
        assert!(roots.len() >= sent.len() / 2, "{} roots", roots.len());
        // no header is ever sent twice
        let headers: std::collections::HashSet<_> = sent.iter().collect();
        assert_eq!(headers.len(), sent.len());
    }

    /// A source re-issuing the same work (a template flipping
    /// back, a refresh of the same template) must not send the chips headers
    /// they already hashed: that is where duplicate shares came from.
    #[tokio::test(start_paused = true)]
    async fn reissued_work_never_repeats_a_header() {
        let mut config = nerdqx_like_config();
        config.job_interval = Duration::from_millis(500);
        let (mut thread, _shutdown, _chips, jobs) = spawn_chain_with(config, &[1, 1, 1, 1]);
        let before = jobs.lock().unwrap().len();
        for _ in 0..4 {
            thread.update_task(rolling_task()).await.unwrap();
            time::sleep(Duration::from_millis(2_300)).await;
        }
        let sent = jobs.lock().unwrap()[before..].to_vec();
        assert!(sent.len() >= 16, "{} jobs", sent.len());
        let unique: std::collections::HashSet<_> = sent.iter().collect();
        assert_eq!(unique.len(), sent.len(), "a header was sent twice");
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_block_starts_the_range_again() {
        let mut config = nerdqx_like_config();
        config.job_interval = Duration::from_millis(500);
        let (mut thread, _shutdown, _chips, jobs) = spawn_chain_with(config, &[1, 1, 1, 1]);
        let first = rolling_task();
        thread.update_task(first.clone()).await.unwrap();
        time::sleep(Duration::from_millis(1_200)).await;
        let n = jobs.lock().unwrap().len();
        // the same work again carries on
        thread.update_task(first.clone()).await.unwrap();
        let carried = jobs.lock().unwrap()[n];
        // a new block: back to the range's start, so the very first job of
        // the first task comes back (on a new block that is fine)
        let mut next_block = rolling_task();
        let mut t = (*next_block.template).clone();
        t.prev_blockhash = {
            use bitcoin::hashes::Hash as _;
            bitcoin::BlockHash::from_byte_array([7; 32])
        };
        next_block.template = Arc::new(t);
        let n2 = jobs.lock().unwrap().len();
        thread.update_task(next_block).await.unwrap();
        let restarted = jobs.lock().unwrap()[n2];
        let sent = jobs.lock().unwrap().clone();
        let first_job = sent.iter().find(|j| j.0 == first.ntime).copied().unwrap();
        assert_ne!(carried.1, first_job.1, "re-issued work restarted the range");
        assert_eq!(
            restarted.1, first_job.1,
            "a new block should start the range again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_second_jobs_only_roll_ntime() {
        let (mut thread, _shutdown, _chips, jobs) =
            spawn_chain_with(nerdqx_like_config(), &[1, 1, 1, 1]);
        let task = rolling_task();
        let ntime0 = task.ntime;
        thread.update_task(task).await.unwrap();
        let before = jobs.lock().unwrap().len();
        time::sleep(Duration::from_millis(5_200)).await;
        let sent = jobs.lock().unwrap()[before - 1..].to_vec();
        assert!(sent.iter().all(|j| j.1 == sent[0].1), "one merkle root");
        assert!(sent.windows(2).all(|w| w[1].0 == w[0].0 + 1));
        assert!(sent.last().unwrap().0 >= ntime0 + 4);
    }

    fn pll_of(chips: &Arc<StdMutex<Vec<FakeChip>>>, i: usize) -> Option<PllDivider> {
        match chips.lock().unwrap()[i].regs.get(&0x08) {
            Some(Register::PllDivider(p)) => Some(*p),
            _ => None,
        }
    }

    fn pll_for(mhz: f32) -> PllDivider {
        let c = nerdqx_like_config();
        let f = c
            .nearest_achievable(Frequency::from_mhz(mhz), Frequency::from_mhz(2.0))
            .unwrap();
        c.calculate_pll(f).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn per_chip_clocks_counters_and_converge_on_an_emulated_chain() {
        let (mut thread, _shutdown, chips) = spawn_chain(&[2000, 2000, 1000, 2000]);
        let control = thread.frequency_control();
        let readings = thread.chip_readings();

        thread.update_task(test_task()).await.unwrap();
        for i in 0..4 {
            assert_eq!(
                pll_of(&chips, i),
                Some(pll_for(777.0)),
                "chip {i} at bring-up"
            );
        }
        {
            let r = readings.read().unwrap();
            assert_eq!(
                r.iter().map(|c| c.address).collect::<Vec<_>>(),
                [0x00, 0x40, 0x80, 0xC0]
            );
        }

        // One chip retuned on its own; the others untouched.
        control.set_chip(2, 900.0).await.unwrap();
        assert_eq!(pll_of(&chips, 2), Some(pll_for(900.0)));
        for i in [0, 1, 3] {
            assert_eq!(pll_of(&chips, i), Some(pll_for(777.0)));
        }
        assert!((readings.read().unwrap()[2].frequency_mhz - 900.0).abs() < 2.0);

        // Counters: two reads a poll (10 s) apart give each chip its own
        // rate, each chip read on its own, never by broadcast.
        time::sleep(Duration::from_secs(21)).await;
        assert!(
            chips
                .lock()
                .unwrap()
                .iter()
                .all(|c| c.broadcast_counter_reads == 0),
            "a counter read was broadcast"
        );
        {
            let r = readings.read().unwrap();
            let expect = |rate: f64| rate * 4_294_967_296.0 / 10.0 / 1e9;
            let g0 = r[0].counter_ghs.expect("chip 0 counter");
            let g2 = r[2].counter_ghs.expect("chip 2 counter");
            assert!((g0 - expect(2000.0)).abs() / expect(2000.0) < 0.05, "{g0}");
            assert!((g2 - expect(1000.0)).abs() / expect(1000.0) < 0.05, "{g2}");
        }

        // A chain-wide retune first walks chip 2 back, then ramps all.
        control.set(800.0).await.unwrap();
        for i in 0..4 {
            assert_eq!(
                pll_of(&chips, i),
                Some(pll_for(800.0)),
                "chip {i} after set"
            );
        }
        assert!(
            readings
                .read()
                .unwrap()
                .iter()
                .all(|c| (c.frequency_mhz - 800.0).abs() < 2.0)
        );
    }

    #[test]
    fn counter_reads_take_one_chip_and_register_at_a_time() {
        let order: Vec<_> = (0..9).map(|t| counter_read(t, 4)).collect();
        assert_eq!(
            order,
            [
                (0, RegisterAddress::NonceTotalCount),
                (1, RegisterAddress::NonceTotalCount),
                (2, RegisterAddress::NonceTotalCount),
                (3, RegisterAddress::NonceTotalCount),
                (0, RegisterAddress::HwErrorCount),
                (1, RegisterAddress::HwErrorCount),
                (2, RegisterAddress::HwErrorCount),
                (3, RegisterAddress::HwErrorCount),
                (0, RegisterAddress::NonceTotalCount),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn per_chip_clock_requested_before_bring_up_is_applied_after_it() {
        let (mut thread, _shutdown, chips) = spawn_chain(&[1, 1, 1, 1]);
        let control = thread.frequency_control();
        control.set_chip(1, 850.0).await.unwrap();
        thread.update_task(test_task()).await.unwrap();
        assert_eq!(pll_of(&chips, 1), Some(pll_for(850.0)));
        assert_eq!(pll_of(&chips, 0), Some(pll_for(777.0)));
        assert!(
            control.set_chip(7, 800.0).await.is_err(),
            "out-of-range chip"
        );
    }

    fn hcn_of(chips: &Arc<StdMutex<Vec<FakeChip>>>, i: usize) -> Option<u32> {
        match chips.lock().unwrap()[i].regs.get(&0x10) {
            Some(Register::HashCountingNumber(h)) => Some((*h).into()),
            _ => None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hash_counting_number_is_written_live_chain_wide_and_per_chip() {
        let (mut thread, _shutdown, chips) = spawn_chain(&[1, 1, 1, 1]);
        let control = thread.frequency_control();
        let readings = thread.chip_readings();
        // requested before bring-up: kept and written after it
        control
            .set_hash_counting_number(Some(2), 0x1234)
            .await
            .unwrap();
        thread.update_task(test_task()).await.unwrap();
        let chain = u32::from(nerdqx_like_config().hash_counting_number);
        assert_eq!(hcn_of(&chips, 0), Some(chain));
        assert_eq!(hcn_of(&chips, 2), Some(0x1234));
        assert_eq!(readings.read().unwrap()[2].hash_counting_number, 0x1234);
        // chain-wide while hashing: every chip, per-chip value dropped
        control
            .set_hash_counting_number(None, 0x15F1)
            .await
            .unwrap();
        for i in 0..4 {
            assert_eq!(hcn_of(&chips, i), Some(0x15F1), "chip {i}");
            assert_eq!(readings.read().unwrap()[i].hash_counting_number, 0x15F1);
        }
        // one chip while hashing
        control
            .set_hash_counting_number(Some(1), 0x1000)
            .await
            .unwrap();
        assert_eq!(hcn_of(&chips, 1), Some(0x1000));
        assert_eq!(hcn_of(&chips, 3), Some(0x15F1));
        assert!(
            control
                .set_hash_counting_number(Some(9), 0x1000)
                .await
                .is_err()
        );
        assert!(control.set_hash_counting_number(None, 0).await.is_err());
    }

    #[tokio::test]
    async fn nonces_are_attributed_by_address_range() {
        let (reader, _channels) =
            Reader::spawn(stream::pending::<Result<Response, std::io::Error>>());
        let flags = PeripheralFlags::default();
        let (event_tx, _event_rx) = mpsc::channel(1);
        let mut actor = Actor::new(
            nerdqx_like_config(),
            TopologySpec::single_domain(4),
            event_tx,
            Arc::new(RwLock::new(HashThreadStatus::default())),
            NullSink,
            BoardPeripherals {
                reset_line: Box::new(MockResetLine(flags.clone())),
                voltage_regulator: Box::new(MockRegulator(flags)),
            },
            reader,
        );
        actor.chain.assign_addresses().unwrap();
        // Bits 24..17 of the chip-order nonce carry the address range.
        let nonce_for = |bits: u32| (bits << 17).swap_bytes();
        assert_eq!(actor.chip_for_nonce(nonce_for(0x00)), Some(0));
        assert_eq!(actor.chip_for_nonce(nonce_for(0x3F)), Some(0));
        assert_eq!(actor.chip_for_nonce(nonce_for(0x40)), Some(1));
        assert_eq!(actor.chip_for_nonce(nonce_for(0x95)), Some(2));
        assert_eq!(actor.chip_for_nonce(nonce_for(0xFF)), Some(3));
    }
}
