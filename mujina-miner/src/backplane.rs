//! Backplane for board communication and lifecycle management.
//!
//! The Backplane acts as the communication substrate between mining boards and
//! the scheduler. Like a hardware backplane, it provides connection points for
//! boards to plug into, routes events between components, and manages board
//! lifecycle (hotplug, emergency shutdown, etc.).

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{StreamExt, StreamMap};
use tokio_util::sync::CancellationToken;

use futures::future::BoxFuture;

use crate::{
    api::BoardRegistration,
    board::{BackplaneConnector, BoardDescriptor, BoardInfo, VirtualBoardRegistry},
    scheduler::ThreadRegistration,
    tracing::prelude::*,
    transport::{
        TransportEvent, UsbDeviceInfo, cpu::TransportEvent as CpuTransportEvent,
        usb::TransportEvent as UsbTransportEvent,
    },
};

/// Requests from the web UI's Flash page.
#[derive(Debug)]
pub enum BackplaneCommand {
    /// Stop driving the board with this USB serial number (park it, close
    /// its ports) and leave it alone, even when it re-enumerates, until
    /// `Resume`. Replies once the board is down (or was not running).
    Release {
        serial: String,
        reply: oneshot::Sender<()>,
    },
    /// Take the board back; started again at once if it is still plugged
    /// in, else when it next appears.
    Resume { serial: String },
}

/// Board registry that uses inventory to find registered boards.
pub struct BoardRegistry;

impl BoardRegistry {
    /// Find the best matching board descriptor for this USB device.
    ///
    /// Uses pattern matching with specificity scoring to select the most
    /// appropriate board handler. When multiple patterns match, the one
    /// with the highest specificity score wins.
    ///
    /// Returns None if no registered boards match the device.
    pub fn find_descriptor(&self, device: &UsbDeviceInfo) -> Option<&'static BoardDescriptor> {
        inventory::iter::<BoardDescriptor>()
            .filter(|desc| desc.pattern.matches(device))
            .max_by_key(|desc| desc.pattern.specificity())
    }
}

/// Backplane that connects boards to the scheduler.
///
/// Acts as the communication substrate between mining boards and the work
/// scheduler. Boards plug into the backplane, which routes their events and
/// manages their lifecycle.
pub struct Backplane {
    registry: BoardRegistry,
    virtual_registry: VirtualBoardRegistry,
    /// Active boards managed by the backplane
    boards: HashMap<String, ActiveBoard>,
    /// One event receiver per transport; the count sets how many initial
    /// enumeration completions to wait for.
    event_rxs: Vec<mpsc::Receiver<TransportEvent>>,
    /// Channel to register hash threads with the scheduler
    scheduler_tx: mpsc::Sender<ThreadRegistration>,
    /// Channel to forward board registrations to the API server
    board_reg_tx: mpsc::Sender<BoardRegistration>,
    /// Requests from the web UI (Flash page).
    cmd_rx: Option<mpsc::Receiver<BackplaneCommand>>,
    /// USB serials released for flashing: not claimed while here.
    held: HashSet<String>,
    /// The last-seen USB device of each held serial, to restart it on resume.
    held_devices: HashMap<String, UsbDeviceInfo>,
    /// A board that failed to start is tried again while it stays plugged
    /// in: at boot its serial ports can appear (or get their permissions)
    /// after Mujina has already looked, and the device sends no second
    /// hotplug event. Failed attempts so far, by device path.
    start_failures: HashMap<String, u32>,
    retry_tx: mpsc::Sender<UsbDeviceInfo>,
    retry_rx: Option<mpsc::Receiver<UsbDeviceInfo>>,
}

/// Wait before trying a board again: 5 s, 10 s, 20 s, then every 30 s.
fn start_retry_delay(failures: u32) -> std::time::Duration {
    std::time::Duration::from_secs(match failures {
        0 | 1 => 5,
        2 => 10,
        3 => 20,
        _ => 30,
    })
}

impl Backplane {
    /// Create a new backplane.
    pub fn new(
        event_rxs: Vec<mpsc::Receiver<TransportEvent>>,
        scheduler_tx: mpsc::Sender<ThreadRegistration>,
        board_reg_tx: mpsc::Sender<BoardRegistration>,
    ) -> Self {
        let (retry_tx, retry_rx) = mpsc::channel(16);
        Self {
            registry: BoardRegistry,
            virtual_registry: VirtualBoardRegistry,
            boards: HashMap::new(),
            event_rxs,
            scheduler_tx,
            board_reg_tx,
            cmd_rx: None,
            held: HashSet::new(),
            held_devices: HashMap::new(),
            start_failures: HashMap::new(),
            retry_tx,
            retry_rx: Some(retry_rx),
        }
    }

    /// Accept release/resume requests (the web UI's Flash page).
    pub fn with_commands(mut self, rx: mpsc::Receiver<BackplaneCommand>) -> Self {
        self.cmd_rx = Some(rx);
        self
    }

    async fn handle_command(&mut self, cmd: BackplaneCommand) {
        match cmd {
            BackplaneCommand::Release { serial, reply } => {
                self.held.insert(serial.clone());
                if let Some(mut board) = self.boards.remove(&serial) {
                    if let Some(dev) = board.device.clone() {
                        self.held_devices.insert(serial.clone(), dev);
                    }
                    board.shutdown().await;
                    info!(board = %board.info.model, %serial, "Board released for flashing");
                } else {
                    info!(%serial, "Board held for flashing (it was not running)");
                }
                let _ = reply.send(());
            }
            BackplaneCommand::Resume { serial } => {
                if !self.held.remove(&serial) {
                    return;
                }
                info!(%serial, "Board no longer held for flashing");
                if let Some(dev) = self.held_devices.remove(&serial) {
                    let still_there = !dev.device_path.starts_with("/sys/")
                        || std::path::Path::new(&dev.device_path).exists();
                    if still_there && !self.boards.contains_key(&serial) {
                        let _ = Box::pin(
                            self.handle_usb_event(UsbTransportEvent::UsbDeviceConnected(dev)),
                        )
                        .await;
                    }
                }
            }
        }
    }

    /// Try a board that failed to start again, if it is still plugged in,
    /// not running and not held for flashing.
    async fn retry_board(&mut self, dev: UsbDeviceInfo) {
        let still_there = !dev.device_path.starts_with("/sys/")
            || std::path::Path::new(&dev.device_path).exists();
        if !still_there || !self.start_failures.contains_key(&dev.device_path) {
            self.start_failures.remove(&dev.device_path);
            return;
        }
        let running = self
            .boards
            .values()
            .any(|b| b.device_path.as_deref() == Some(dev.device_path.as_str()));
        let held = dev
            .serial_number
            .as_ref()
            .is_some_and(|s| self.held.contains(s));
        if running || held {
            self.start_failures.remove(&dev.device_path);
            return;
        }
        let _ = Box::pin(self.handle_usb_event(UsbTransportEvent::UsbDeviceConnected(dev))).await;
    }

    /// Runs the backplane until shutdown is requested, then stops all
    /// boards. (Upstream a6eb6d8, 5f63853: boards outlive their
    /// transports, e.g. the simulated board's closes once its board is up,
    /// so they are stopped only on shutdown.)
    pub async fn run(mut self, shutdown: CancellationToken) {
        tokio::select! {
            _ = self.route_events() => {}
            _ = shutdown.cancelled() => {}
        }
        shutdown.cancelled().await;
        self.shutdown_all_boards().await;
    }

    /// Routes transport events until every transport closes. An event that
    /// fails is logged, and routing goes on to the next (upstream e248a02).
    async fn route_events(&mut self) {
        // Multiplex the per-transport receivers. The number of transports is
        // how many initial-enumeration completions to wait for.
        let mut streams: StreamMap<usize, ReceiverStream<TransportEvent>> = StreamMap::new();
        for (i, rx) in std::mem::take(&mut self.event_rxs).into_iter().enumerate() {
            streams.insert(i, ReceiverStream::new(rx));
        }
        let transport_count = streams.len();
        let mut completed: HashSet<usize> = HashSet::new();
        let mut completion_sent = false;

        // No transports means nothing to enumerate; let the scheduler proceed.
        if transport_count == 0 {
            self.send_enumeration_complete().await;
            completion_sent = true;
        }

        let mut cmd_rx = self.cmd_rx.take();
        let mut retry_rx = self.retry_rx.take();
        loop {
            if streams.is_empty() && cmd_rx.is_none() {
                break;
            }
            let next = tokio::select! {
                // a transport whose sender is gone leaves the map; keep
                // serving release/resume requests regardless
                Some(ev) = streams.next(), if !streams.is_empty() => Some(ev),
                cmd = async { cmd_rx.as_mut()?.recv().await }, if cmd_rx.is_some() => {
                    match cmd {
                        Some(cmd) => self.handle_command(cmd).await,
                        None => cmd_rx = None,
                    }
                    continue;
                }
                dev = async { retry_rx.as_mut()?.recv().await }, if retry_rx.is_some() => {
                    if let Some(dev) = dev {
                        self.retry_board(dev).await;
                    }
                    continue;
                }
                else => break,
            };
            let Some((transport, event)) = next else {
                continue;
            };
            match event {
                TransportEvent::Usb(usb_event) => {
                    if let Err(e) = self.handle_usb_event(usb_event).await {
                        error!(error = %e, "Failed to handle USB event");
                    }
                }
                TransportEvent::Cpu(cpu_event) => {
                    if let Err(e) = self.handle_cpu_event(cpu_event).await {
                        error!(error = %e, "Failed to handle simulated-board event");
                    }
                }
                TransportEvent::InitialEnumerationComplete => {
                    completed.insert(transport);
                    if !completion_sent && completed.len() == transport_count {
                        self.send_enumeration_complete().await;
                        completion_sent = true;
                    }
                }
            }
        }
    }

    /// Shutdown all boards managed by this backplane.
    async fn shutdown_all_boards(&mut self) {
        let board_ids: Vec<String> = self.boards.keys().cloned().collect();

        for board_id in board_ids {
            if let Some(mut board) = self.boards.remove(&board_id) {
                board.shutdown().await;
                info!(
                    board = %board.info.model,
                    serial = %board_id,
                    "Board stopped"
                );
            }
        }
    }

    /// Route a board connection's parts to where they belong.
    async fn start_board(
        &mut self,
        board_id: String,
        device_path: Option<String>,
        conn: BackplaneConnector,
    ) {
        let BackplaneConnector {
            info,
            threads,
            telemetry_rx,
            command_tx,
            shutdown,
        } = conn;

        // Record which threads belong to this board before handing them to
        // the scheduler. This is the only point where the pairing is known:
        // afterwards the threads live in the scheduler and the telemetry in
        // the API, with nothing linking them. Recovering it later would mean
        // inferring the relationship from a naming convention.
        let thread_names: Vec<String> = threads.iter().map(|t| t.name().to_string()).collect();

        let registration = BoardRegistration {
            telemetry_rx,
            command_tx,
            thread_names,
        };
        if let Err(e) = self.board_reg_tx.send(registration).await {
            error!(
                board = %info.model,
                error = %e,
                "Failed to register board with API server"
            );
        }

        info!(
            board = %info.model,
            serial = %board_id,
            threads = threads.len(),
            "Board started."
        );

        for thread in threads {
            if let Err(e) = self
                .scheduler_tx
                .send(ThreadRegistration::Thread(thread))
                .await
            {
                error!(
                    board = %info.model,
                    error = %e,
                    "Failed to send thread to scheduler"
                );
                break;
            }
        }

        self.boards.insert(
            board_id,
            ActiveBoard {
                info,
                device_path,
                device: None,
                shutdown,
            },
        );
    }

    /// Tell the scheduler that startup enumeration across all transports is
    /// done. Sent on the thread channel, after every starting thread, so FIFO
    /// ordering guarantees the scheduler has registered them all first.
    async fn send_enumeration_complete(&mut self) {
        if self
            .scheduler_tx
            .send(ThreadRegistration::InitialEnumerationComplete)
            .await
            .is_err()
        {
            debug!("Scheduler dropped before initial enumeration completed");
        }
    }

    /// Handle USB transport events.
    async fn handle_usb_event(&mut self, event: UsbTransportEvent) -> Result<()> {
        match event {
            UsbTransportEvent::UsbDeviceConnected(device_info) => {
                let Some(descriptor) = self.registry.find_descriptor(&device_info) else {
                    return Ok(());
                };
                if let Some(serial) = device_info
                    .serial_number
                    .as_ref()
                    .filter(|s| self.held.contains(*s))
                {
                    info!(%serial, "Board held for flashing; not starting it");
                    self.held_devices
                        .insert(serial.clone(), device_info.clone());
                    return Ok(());
                }
                let device_for_resume = device_info.clone();

                info!(
                    board = descriptor.name,
                    vid = %format!("{:04x}", device_info.vid),
                    pid = %format!("{:04x}", device_info.pid),
                    manufacturer = ?device_info.manufacturer,
                    product = ?device_info.product,
                    serial = ?device_info.serial_number,
                    "Hash board connected via USB."
                );

                let device_path_clone = device_info.device_path.clone();
                let conn = match (descriptor.create_fn)(device_info).await {
                    Ok(conn) => {
                        if let Some(n) = self.start_failures.remove(&device_path_clone) {
                            info!(
                                board = descriptor.name,
                                attempts = n + 1,
                                "Board started after earlier failures"
                            );
                        }
                        conn
                    }
                    Err(e) => {
                        let n = self
                            .start_failures
                            .entry(device_path_clone.clone())
                            .or_insert(0);
                        *n += 1;
                        let wait = start_retry_delay(*n);
                        error!(
                            board = descriptor.name,
                            error = %e,
                            attempt = *n,
                            retry_in_s = wait.as_secs(),
                            "Failed to create board; trying again while it stays plugged in"
                        );
                        let tx = self.retry_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(wait).await;
                            let _ = tx.send(device_for_resume).await;
                        });
                        return Ok(());
                    }
                };

                let board_id = if let Some(ref serial) = conn.info.serial_number {
                    serial.clone()
                } else {
                    format!(
                        "unknown-{}",
                        device_path_clone.replace(['/', '\\', ':', '.'], "-")
                    )
                };

                self.start_board(board_id.clone(), Some(device_path_clone), conn)
                    .await;
                if let Some(b) = self.boards.get_mut(&board_id) {
                    b.device = Some(device_for_resume);
                }
            }
            UsbTransportEvent::UsbDeviceDisconnected { device_path } => {
                self.start_failures.remove(&device_path);
                // Find and shutdown the board matching this device_path
                let board_id = self.boards.iter().find_map(|(id, board)| {
                    if board.device_path.as_deref() == Some(device_path.as_str()) {
                        Some(id.clone())
                    } else {
                        None
                    }
                });

                if let Some(board_id) = board_id {
                    if let Some(mut board) = self.boards.remove(&board_id) {
                        board.shutdown().await;
                        info!(
                            board = %board.info.model,
                            serial = %board_id,
                            "Board disconnected"
                        );
                    }
                } else {
                    warn!(%device_path, "Disconnected device not found in active boards");
                }
            }
        }

        Ok(())
    }

    /// Handle virtual-device transport events (the simulated board).
    async fn handle_cpu_event(&mut self, event: CpuTransportEvent) -> Result<()> {
        match event {
            CpuTransportEvent::CpuDeviceConnected(device_info) => {
                let kind = if device_info.device_id.ends_with("-pp") {
                    "nerd_sim_pp"
                } else {
                    "nerd_sim"
                };
                let Some(descriptor) = self.virtual_registry.find(kind) else {
                    error!("No virtual board descriptor found for the simulated board");
                    return Ok(());
                };

                info!(
                    board = descriptor.name,
                    threads = device_info.thread_count,
                    duty = device_info.duty_percent,
                    "Simulated board connected."
                );

                let conn = match (descriptor.create_fn)().await {
                    Ok(conn) => conn,
                    Err(e) => {
                        error!(
                            board = descriptor.name,
                            error = %e,
                            "Failed to create the simulated board"
                        );
                        return Ok(());
                    }
                };

                let board_id = device_info.device_id.clone();
                self.start_board(board_id, None, conn).await;
            }
            CpuTransportEvent::CpuDeviceDisconnected { device_id } => {
                if let Some(mut board) = self.boards.remove(&device_id) {
                    board.shutdown().await;
                    info!(board = %board.info.model, serial = %device_id, "Board disconnected");
                }
            }
        }

        Ok(())
    }
}

/// Per-board state the backplane keeps for lifecycle management.
struct ActiveBoard {
    info: BoardInfo,
    device_path: Option<String>,
    /// The USB device, kept so a board released for flashing can be
    /// started again.
    device: Option<UsbDeviceInfo>,
    shutdown: Option<BoxFuture<'static, ()>>,
}

impl ActiveBoard {
    async fn shutdown(&mut self) {
        if let Some(fut) = self.shutdown.take() {
            fut.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::{sync::watch, time};

    use super::*;
    use crate::api_client::types::BoardTelemetry;

    /// Upstream 08462cf / 5f63853 (#137): a board outlives the transport
    /// that reported it, and stops only on shutdown.
    #[tokio::test(start_paused = true)]
    async fn boards_run_until_shutdown_after_transports_close() {
        let (transport_tx, transport_rx) = mpsc::channel(1);
        drop(transport_tx);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let (board_reg_tx, _board_reg_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, board_reg_tx);

        let stopped = Arc::new(AtomicBool::new(false));
        let (_telemetry_tx, telemetry_rx) = watch::channel(BoardTelemetry::default());
        let conn = BackplaneConnector {
            info: BoardInfo {
                model: "Test Board".into(),
                firmware_version: None,
                serial_number: None,
            },
            threads: Vec::new(),
            telemetry_rx,
            command_tx: None,
            shutdown: Some(Box::pin({
                let stopped = stopped.clone();
                async move { stopped.store(true, Ordering::SeqCst) }
            })),
        };
        backplane.start_board("test-board".into(), None, conn).await;

        let shutdown = CancellationToken::new();
        let mut run = tokio::spawn(backplane.run(shutdown.clone()));

        let finished_early = time::timeout(Duration::from_secs(3600), &mut run)
            .await
            .is_ok();
        assert!(!finished_early, "backplane exited before shutdown");
        assert!(
            !stopped.load(Ordering::SeqCst),
            "board stopped before shutdown"
        );

        shutdown.cancel();
        run.await.unwrap();
        assert!(
            stopped.load(Ordering::SeqCst),
            "board not stopped on shutdown"
        );
    }
}
