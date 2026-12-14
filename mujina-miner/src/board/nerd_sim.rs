//! A simulated NerdQX or NerdQAxe++, for exercising the tuners, API and
//! console without hardware. Development only: compiled with `--features
//! sim` and enabled with `MUJINA_SIM=1` (a NerdQX), `MUJINA_SIM=pp` (a
//! NerdQAxe++) or `MUJINA_SIM=both`. One CPU hash thread at a low duty
//! provides real shares (`MUJINA_SIM_DUTY`, default 10%).
//!
//! `MUJINA_SIM_SHOW=model` (demos, screenshots): the CPU gets an easy share
//! target (several shares a second), and each share is credited with the
//! modelled hashrate for the time since the board's last share, so the
//! hashrate and efficiency read as a real board's would. The shares stay
//! real and valid; those that meet the source's target are sent as usual.
//!
//! The model: chip power ~ f x V^2, die temperature follows ambient +
//! thermal resistance x power with a 20 s lag, fans lower the thermal
//! resistance. Each chip has a silicon limit that rises 9 MHz per 10 mV:
//! well inside it the chip is clean, close to it errors creep up (what the
//! auto-tuner calls marginal), past it errors jump and hashrate falls
//! (unstable). Chip 2 sits in worse airflow. Errors go through the same
//! counter (0x4C) path as the real board.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, watch};

use super::BackplaneConnector;
use super::BoardInfo;
use super::fan_control::{FanControl, FanPair};
use super::profile::{BoardProfile, NERDQAXE_PP, NERDQX, VR_FLOOR_HZ};

const CHIPS: usize = 4;

inventory::submit! {
    super::VirtualBoardDescriptor {
        device_type: "nerd_sim",
        name: "Simulated NerdQX",
        create_fn: || Box::pin(create(&NERDQX, "sim00001", "nerd-sim00001")),
    }
}

inventory::submit! {
    super::VirtualBoardDescriptor {
        device_type: "nerd_sim_pp",
        name: "Simulated NerdQAxe++",
        create_fn: || Box::pin(create(&NERDQAXE_PP, "simpp001", "nerdqaxe-pp-simpp001")),
    }
}
use crate::{
    api::BoardCommand,
    api_client::types::{AsicTelemetry, BoardTelemetry, PowerMeasurement, TemperatureSensor},
    asic::hash_thread::HashThread,
    cpu_miner::CpuHashThread,
    tracing::prelude::*,
    types::Temperature,
};

struct Model {
    p: &'static BoardProfile,
    freqs: [f32; CHIPS],
    vr_hz: [u32; CHIPS],
    mv: u16,
    temps: [f32; CHIPS],
    counters: [f64; CHIPS],
    fan: FanPair,
    nonces: [u64; CHIPS],
    err_counters: [f64; CHIPS],
    best: [f64; CHIPS],
    tick_n: u64,
}

const AMBIENT_C: f32 = 28.0;
const R_TH: [f32; CHIPS] = [0.80, 0.82, 0.98, 0.78];
const LIMIT_AT_1200: [f32; CHIPS] = [900.0, 880.0, 920.0, 870.0];

impl Model {
    fn chip_w(&self, i: usize) -> f32 {
        // the NerdQAxe++ draws about 50 A at 600 MHz / 1150 mV
        let k = if self.p.tuner == super::profile::TunerKind::Nerdqaxe {
            0.024
        } else {
            0.04
        };
        k * self.freqs[i] * (self.mv as f32 / 1200.0).powi(2)
    }
    fn r_eff(&self, i: usize) -> f32 {
        R_TH[i] * (1.6 - 0.6 * self.fan.asic_percent as f32 / 100.0)
    }
    fn limit(&self, i: usize) -> f32 {
        // the NerdQAxe++'s chips top out lower (its envelope ends at 800 MHz)
        let scale = if self.p.tuner == super::profile::TunerKind::Nerdqaxe {
            0.84
        } else {
            1.0
        };
        LIMIT_AT_1200[i] * scale + 0.9 * (self.mv as f32 - 1200.0)
    }
    /// (valid share of nameplate, error share of what the chip worked).
    fn quality(&self, i: usize) -> (f64, f64) {
        let margin = self.limit(i) - self.freqs[i];
        if margin > 25.0 {
            (0.995, 0.001)
        } else if margin > 0.0 {
            (0.990, 0.006)
        } else if margin > -15.0 {
            (0.975, 0.014)
        } else {
            (0.920, 0.040)
        }
    }
    fn ghs(&self, i: usize) -> f64 {
        self.p.expected_chip_ghs(self.freqs[i]) * self.quality(i).0
    }
    fn err_ghs(&self, i: usize) -> f64 {
        let (_, e) = self.quality(i);
        self.ghs(i) * e / (1.0 - e)
    }
    fn vr_c(&self) -> f32 {
        let watts: f32 = (0..CHIPS).map(|i| self.chip_w(i)).sum();
        AMBIENT_C + watts * 0.12 * (1.4 - 0.4 * self.fan.vr_percent as f32 / 100.0)
    }
    fn step(&mut self, dt: f32) {
        for i in 0..CHIPS {
            let eq = AMBIENT_C + self.r_eff(i) * self.chip_w(i);
            let k = (dt / 20.0).min(1.0);
            self.temps[i] += (eq - self.temps[i]) * k;
            // +-0.4% noise per sample, like a real counter over 5 s
            let n = ((self.tick_n * 7 + i as u64 * 13) % 9) as f64 / 8.0 - 0.5;
            self.counters[i] += self.ghs(i) * (1.0 + 0.008 * n) * 1e9 * dt as f64 / 4_294_967_296.0;
            self.err_counters[i] += self.err_ghs(i) * 1e9 * dt as f64 / 4_294_967_296.0;
            self.nonces[i] += (self.ghs(i) / 400.0).round().max(1.0) as u64;
            let d = 2048.0 * (1.0 + ((self.tick_n * 31 + i as u64 * 97) % 1000) as f64);
            if d > self.best[i] {
                self.best[i] = d;
            }
        }
        self.tick_n += 1;
        let hot = self.temps.iter().copied().fold(f32::MIN, f32::max);
        // Linked fans: the PID sees the hotter of chips and VR, as on the board.
        let vr = self.vr_c();
        self.fan.tick(Some(hot), Some(vr), dt);
    }
}

pub async fn create(
    p: &'static BoardProfile,
    serial: &str,
    name: &str,
) -> Result<BackplaneConnector> {
    let duty: u8 = std::env::var("MUJINA_SIM_DUTY")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|d| (1..=100).contains(d))
        .unwrap_or(10);
    warn!(
        model = p.model,
        "SIMULATED board (MUJINA_SIM) -- not real hardware"
    );
    let info = BoardInfo {
        model: p.model.into(),
        firmware_version: Some("simulation".into()),
        serial_number: Some(serial.into()),
    };
    let name = name.to_string();
    let thread_name = name.clone();
    let model = Arc::new(Mutex::new(Model {
        p,
        freqs: [p.default_mhz; CHIPS],
        vr_hz: [p.vr_default_hz; CHIPS],
        mv: p.default_mv,
        temps: [AMBIENT_C; CHIPS],
        counters: [0.0; CHIPS],
        fan: FanPair::new(FanControl::Manual { percent: 100 }, 100),
        nonces: [0; CHIPS],
        err_counters: [0.0; CHIPS],
        best: [0.0; CHIPS],
        tick_n: 0,
    }));
    let (tx, rx) = watch::channel(BoardTelemetry {
        name: name.clone(),
        model: info.model.clone(),
        serial: info.serial_number.clone(),
        thread_count: 1,
        ..Default::default()
    });
    let (command_tx, mut command_rx) = mpsc::channel::<BoardCommand>(8);

    let m = Arc::clone(&model);
    tokio::spawn(async move {
        while let Some(cmd) = command_rx.recv().await {
            let mut b = m.lock().unwrap();
            match cmd {
                BoardCommand::SetCoreVoltage { millivolts, reply } => {
                    b.mv = millivolts.clamp(p.abs_min_mv, p.abs_max_mv);
                    let _ = reply.send(Ok(()));
                }
                BoardCommand::SetFrequency { mhz, reply } => {
                    b.freqs = [mhz.clamp(p.min_freq_mhz, p.abs_max_freq_mhz); CHIPS];
                    let _ = reply.send(Ok(()));
                }
                BoardCommand::SetChipFrequency { chip, mhz, reply } => {
                    let r = if chip < CHIPS {
                        b.freqs[chip] = mhz.clamp(p.min_freq_mhz, p.abs_max_freq_mhz);
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("chip {chip} out of range"))
                    };
                    let _ = reply.send(r);
                }
                BoardCommand::SetVersionRolling { chip, hz, reply } => {
                    let r = if !(VR_FLOOR_HZ..=p.vr_cap_hz()).contains(&hz) {
                        Err(anyhow::anyhow!("version-rolling frequency out of range"))
                    } else {
                        match chip {
                            None => {
                                b.vr_hz = [hz; CHIPS];
                                Ok(())
                            }
                            Some(c) if c < CHIPS => {
                                b.vr_hz[c] = hz;
                                Ok(())
                            }
                            Some(c) => Err(anyhow::anyhow!("chip {c} out of range")),
                        }
                    };
                    info!(chip = ?chip, hz, "sim: version-rolling frequency set");
                    let _ = reply.send(r);
                }
                BoardCommand::SetFanControl { update, reply } => {
                    b.fan.set_asic(update);
                    info!(policy = ?b.fan.asic.control(), "sim: fan control updated");
                    let _ = reply.send(Ok(()));
                }
                BoardCommand::SetVrFanControl { update, reply } => {
                    b.fan.set_vr(update);
                    info!(policy = ?b.fan.vr.as_ref().map(|c| c.control()), "sim: regulator fan updated");
                    let _ = reply.send(Ok(()));
                }
            }
        }
    });

    let m = Arc::clone(&model);
    let serial = info.serial_number.clone();
    tokio::spawn(async move {
        let mut prev = [0.0f64; CHIPS];
        let mut prev_err = [0.0f64; CHIPS];
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tick.tick().await;
            let t = {
                let mut b = m.lock().unwrap();
                b.step(2.0);
                let watts: f32 = (0..CHIPS).map(|i| b.chip_w(i)).sum();
                let v = b.mv as f32 / 1000.0;
                let asics = (0..CHIPS)
                    .map(|i| {
                        let ghs = (b.counters[i] - prev[i]) * 4_294_967_296.0 / 2.0 / 1e9;
                        prev[i] = b.counters[i];
                        let err = (b.err_counters[i] - prev_err[i]) * 4_294_967_296.0 / 2.0 / 1e9;
                        prev_err[i] = b.err_counters[i];
                        AsicTelemetry {
                            index: i as u8,
                            address: (i * 64) as u8,
                            frequency_mhz: b.freqs[i],
                            // the NerdQAxe++ has no per-chip diodes
                            temperature_c: p.diode_mux.then_some(b.temps[i]),
                            hashrate_ghs: Some(ghs),
                            expected_ghs: p.expected_chip_ghs(b.freqs[i]),
                            nonces: b.nonces[i],
                            hw_errors: (b.nonces[i] as f64 * b.quality(i).1) as u64,
                            error_ghs: Some(err),
                            best_difficulty: b.best[i],
                            version_rolling_hz: Some(b.vr_hz[i]),
                        }
                    })
                    .collect::<Vec<_>>();
                let hot = b.temps.iter().copied().fold(f32::MIN, f32::max);
                let mut temperatures = vec![
                    TemperatureSensor {
                        name: "asic".into(),
                        temperature: Some(Temperature::from_celsius(hot)),
                    },
                    TemperatureSensor {
                        name: "board".into(),
                        temperature: Some(Temperature::from_celsius(hot - 12.0)),
                    },
                    TemperatureSensor {
                        name: "vr".into(),
                        temperature: Some(Temperature::from_celsius(b.vr_c())),
                    },
                ];
                for i in (0..CHIPS).filter(|_| p.diode_mux) {
                    temperatures.push(TemperatureSensor {
                        name: format!("asic{i}"),
                        temperature: Some(Temperature::from_celsius(b.temps[i])),
                    });
                }
                let [n1, n2] = p.fan_names;
                let fans = vec![
                    b.fan
                        .report(true, n1, Some(1200 + b.fan.vr_percent as u32 * 50)),
                    b.fan
                        .report(false, n2, Some(1200 + b.fan.asic_percent as u32 * 50)),
                ];
                BoardTelemetry {
                    name: name.clone(),
                    model: p.model.into(),
                    serial: serial.clone(),
                    chip_model: Some("BM1370".into()),
                    chip_count: Some(CHIPS as u32),
                    frequency_mhz: Some(b.freqs.iter().sum::<f32>() / CHIPS as f32),
                    fans,
                    temperatures,
                    powers: vec![
                        PowerMeasurement {
                            name: "input".into(),
                            voltage_v: Some(12.05),
                            current_a: Some((watts / 0.9 + 6.0) / 12.05),
                            power_w: Some(watts / 0.9 + 6.0),
                        },
                        PowerMeasurement {
                            name: "core".into(),
                            voltage_v: Some(v - 0.004),
                            current_a: Some(watts / v),
                            power_w: Some(watts),
                        },
                    ],
                    threads: Vec::new(),
                    thread_count: 1,
                    asics,
                    core_setpoint_mv: Some(b.mv),
                    core_voltage_smoothed_v: Some(b.mv as f32 / 1000.0 - 0.004),
                    regulator: Some(crate::api_client::types::RegulatorTelemetry {
                        current_trip_a: Some(p.regulator.ifault_a),
                        current_rated_a: Some(p.regulator.imax_a as f32),
                        ..Default::default()
                    }),
                }
            };
            if tx.send(t).is_err() {
                break;
            }
        }
    });

    // Named after the board, as a real board's thread is (the board's
    // page and the board-to-lane rules go by it).
    let cpu = CpuHashThread::new(thread_name, duty);
    let threads: Vec<Box<dyn HashThread>> =
        if std::env::var("MUJINA_SIM_SHOW").is_ok_and(|v| v == "model") {
            vec![Box::new(ShowModel {
                inner: cpu,
                model: model.clone(),
                last: Arc::new(Mutex::new(std::time::Instant::now())),
            })]
        } else {
            vec![Box::new(cpu)]
        };
    Ok(BackplaneConnector {
        info,
        threads,
        telemetry_rx: rx,
        command_tx: Some(command_tx),
        shutdown: None,
    })
}

/// The CPU thread, with each share credited with the modelled hashrate
/// (`MUJINA_SIM_SHOW=model`).
struct ShowModel {
    inner: CpuHashThread,
    model: Arc<Mutex<Model>>,
    last: Arc<Mutex<std::time::Instant>>,
}

impl ShowModel {
    fn wrap(
        &self,
        mut task: crate::asic::hash_thread::HashTask,
    ) -> crate::asic::hash_thread::HashTask {
        // Easy enough for the CPU to find shares every fraction of a second,
        // whatever target the scheduler sized for the modelled hashrate.
        let easy = crate::types::Difficulty::from_f64(1e-5).to_target();
        if easy > task.share_target {
            task.share_target = easy;
        }
        let (tx, mut rx) = mpsc::channel(256);
        let out = std::mem::replace(&mut task.share_tx, tx);
        let (model, last) = (self.model.clone(), self.last.clone());
        tokio::spawn(async move {
            while let Some(mut share) = rx.recv().await {
                let hs: f64 = {
                    let m = model.lock().unwrap_or_else(|e| e.into_inner());
                    (0..CHIPS).map(|i| m.ghs(i)).sum::<f64>() * 1e9
                };
                let secs = {
                    let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
                    let now = std::time::Instant::now();
                    let d = now.duration_since(*l).as_secs_f64();
                    *l = now;
                    d.min(600.0)
                };
                share.expected_work =
                    crate::types::Difficulty::from_f64((hs * secs / 4_294_967_296.0).max(1e-9))
                        .to_target()
                        .to_work();
                if out.send(share).await.is_err() {
                    break;
                }
            }
        });
        task
    }
}

#[async_trait::async_trait]
impl HashThread for ShowModel {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn capabilities(&self) -> &crate::asic::hash_thread::HashThreadCapabilities {
        self.inner.capabilities()
    }
    async fn configure(&mut self) -> Result<()> {
        self.inner.configure().await
    }
    async fn update_task(
        &mut self,
        task: crate::asic::hash_thread::HashTask,
    ) -> Result<Option<crate::asic::hash_thread::HashTask>> {
        let task = self.wrap(task);
        self.inner.update_task(task).await
    }
    async fn replace_task(
        &mut self,
        task: crate::asic::hash_thread::HashTask,
    ) -> Result<Option<crate::asic::hash_thread::HashTask>> {
        let task = self.wrap(task);
        self.inner.replace_task(task).await
    }
    async fn go_idle(&mut self) -> Result<Option<crate::asic::hash_thread::HashTask>> {
        self.inner.go_idle().await
    }
    fn take_event_receiver(
        &mut self,
    ) -> Option<mpsc::Receiver<crate::asic::hash_thread::HashThreadEvent>> {
        self.inner.take_event_receiver()
    }
    fn status(&self) -> crate::asic::hash_thread::HashThreadStatus {
        self.inner.status()
    }
}
