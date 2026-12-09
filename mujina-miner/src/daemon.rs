//! Daemon lifecycle management for mujina-miner.
//!
//! This module handles the core daemon functionality including initialization,
//! task management, signal handling, and graceful shutdown.

use std::env;

#[cfg(unix)]
use tokio::signal::unix::{self, SignalKind};
use tokio::sync::{mpsc, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::api_client::types::MinerTelemetry;
use crate::tracing::prelude::*;
use crate::{
    api::{self, ApiConfig, commands::SchedulerCommand},
    backplane::Backplane,
    config::MinerSettings,
    scheduler::{self, SourceRegistration, ThreadRegistration},
    sources::{SourceManager, SourcesSpec},
    transport::{TransportEvent, UsbTransport},
};

/// The main daemon.
pub struct Daemon {
    shutdown: CancellationToken,
    tracker: TaskTracker,
}

impl Daemon {
    /// Create a new daemon instance.
    pub fn new() -> Self {
        Self {
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
        }
    }

    /// Run the daemon until shutdown is requested.
    pub async fn run(self) -> anyhow::Result<()> {
        // User-editable settings (miner name, pool) and the mining lanes.
        // The lanes are re-read and applied live when they change (see
        // `sources`); a malformed routing setting stops the daemon here.
        let settings = MinerSettings::load();
        let spec = SourcesSpec::read(&crate::config::Settings::now(), &settings)?;
        let routing = spec.routing.clone();
        if let Some(name) = settings.name.as_deref() {
            info!(name, "Miner name");
        }

        // Create channels for component communication. Each transport gets its
        // own event channel; the backplane waits for one enumeration completion
        // per channel.
        let (thread_tx, thread_rx) = mpsc::channel::<ThreadRegistration>(10);
        let (source_reg_tx, source_reg_rx) = mpsc::channel::<SourceRegistration>(10);
        let mut transport_rxs: Vec<mpsc::Receiver<TransportEvent>> = Vec::new();

        // Create and start USB transport discovery
        if std::env::var("MUJINA_USB_DISABLE").is_err() {
            let (usb_tx, usb_rx) = mpsc::channel::<TransportEvent>(100);
            let usb_transport = UsbTransport::new(usb_tx);
            if let Err(e) = usb_transport.start_discovery(self.shutdown.clone()).await {
                error!("Failed to start USB discovery: {}", e);
            }
            transport_rxs.push(usb_rx);
        } else {
            info!("USB discovery disabled (MUJINA_USB_DISABLE set)");
        }

        // Development builds: simulated boards stand in for hardware
        // (MUJINA_SIM=1 a NerdQX, pp a NerdQAxe++, both).
        #[cfg(feature = "sim")]
        if let Some(ids) = match std::env::var("MUJINA_SIM").as_deref() {
            Ok("1") => Some(vec!["nerd-sim"]),
            Ok("pp") => Some(vec!["nerd-sim-pp"]),
            Ok("both") => Some(vec!["nerd-sim", "nerd-sim-pp"]),
            _ => None,
        } {
            use crate::transport::{CpuDeviceInfo, cpu as cpu_transport};
            let (sim_tx, sim_rx) = mpsc::channel::<TransportEvent>(4);
            for id in ids {
                let device = TransportEvent::Cpu(
                    cpu_transport::TransportEvent::CpuDeviceConnected(CpuDeviceInfo {
                        device_id: id.into(),
                        thread_count: 1,
                        duty_percent: 10,
                    }),
                );
                let _ = sim_tx.send(device).await;
            }
            let _ = sim_tx
                .send(TransportEvent::InitialEnumerationComplete)
                .await;
            transport_rxs.push(sim_rx);
        }

        // Board registration channel: backplane forwards board
        // registrations here, the API server collects and serves them.
        let (board_reg_tx, board_reg_rx) = mpsc::channel(10);

        // Create and start backplane
        // The web UI's Flash page releases boards through this.
        let (backplane_cmd_tx, backplane_cmd_rx) = mpsc::channel(4);
        let backplane =
            Backplane::new(transport_rxs, thread_tx, board_reg_tx).with_commands(backplane_cmd_rx);
        // A restart asked for from the web UI (systemd starts us again).
        let restart = std::sync::Arc::new(tokio::sync::Notify::new());
        self.tracker.spawn({
            let shutdown = self.shutdown.clone();
            async move { backplane.run(shutdown).await }
        });

        // Miner state channel: scheduler publishes snapshots, API serves them.
        let (miner_telemetry_tx, miner_telemetry_rx) = watch::channel(MinerTelemetry::default());

        // Command channel: API sends commands, scheduler processes them.
        let (scheduler_cmd_tx, scheduler_cmd_rx) = mpsc::channel::<SchedulerCommand>(16);

        // The mining lanes (pool, Bitcoin Core, Bitcoin Cash Node), started
        // now and swapped live when the settings change.
        let mut manager = SourceManager::new(
            self.shutdown.clone(),
            source_reg_tx.clone(),
            scheduler_cmd_tx.clone(),
        );

        // Start the scheduler
        self.tracker.spawn(scheduler::task(
            self.shutdown.clone(),
            thread_rx,
            source_reg_rx,
            miner_telemetry_tx,
            scheduler_cmd_rx,
            routing,
        ));

        let report = manager.apply(spec).await?;
        info!(
            lanes = ?report.started,
            not_started = ?report.problems.keys().collect::<Vec<_>>(),
            "Mining lanes"
        );
        crate::sources::install(manager);

        // Start the API server (and the web UI)
        let restart_for_ui = restart.clone();
        self.tracker.spawn({
            let shutdown = self.shutdown.clone();
            async move {
                // ASCII 'M' (77) + 'U' (85) = 7785
                const API_PORT: u16 = 7785;

                let bind_addr = match env::var("MUJINA_API_LISTEN") {
                    Ok(addr) if addr.contains(':') => addr,
                    Ok(addr) => format!("{addr}:{API_PORT}"),
                    Err(_) => format!("127.0.0.1:{API_PORT}"),
                };
                let config = ApiConfig { bind_addr };
                let console = crate::console::ConsoleConfig::from_env()
                    .map(|c| (c, Some(backplane_cmd_tx), restart_for_ui));
                if let Err(e) = api::serve(
                    config,
                    shutdown,
                    miner_telemetry_rx,
                    board_reg_rx,
                    scheduler_cmd_tx,
                    settings,
                    console,
                )
                .await
                {
                    error!("API server error: {}", e);
                }
            }
        });

        self.tracker.close();

        info!("Started.");
        info!("For debugging, set MUJINA_LOG=debug or trace.");

        // Wait for shutdown signal (platform-specific).
        #[cfg(unix)]
        {
            // Install Unix signal handlers.
            let mut sigint = unix::signal(SignalKind::interrupt())?;
            let mut sigterm = unix::signal(SignalKind::terminate())?;

            tokio::select! {
                _ = sigint.recv() => {
                    info!("Received SIGINT.");
                },
                _ = sigterm.recv() => {
                    info!("Received SIGTERM.");
                },
                _ = restart.notified() => {
                    info!("Restarting (asked for in the web UI); systemd starts Mujina again.");
                },
            }
        }

        // Windows has no SIGTERM; Ctrl-C is the graceful-shutdown signal.
        #[cfg(windows)]
        {
            use tokio::signal::windows;
            match windows::ctrl_c() {
                Ok(mut ctrl_c) => {
                    if let Some(()) = ctrl_c.recv().await {
                        info!("Received Ctrl-C.");
                    } else {
                        warn!("Ctrl-C stream closed (console detached); holding daemon open");
                        std::future::pending::<()>().await;
                    }
                }
                Err(e) => {
                    warn!("Ctrl-C stream unavailable ({e}); holding daemon open");
                    std::future::pending::<()>().await;
                }
            }
        }

        // Initiate shutdown
        self.shutdown.cancel();

        // Wait for all tasks to complete
        self.tracker.wait().await;
        info!("Exiting.");

        Ok(())
    }
}

impl Default for Daemon {
    fn default() -> Self {
        Self::new()
    }
}
