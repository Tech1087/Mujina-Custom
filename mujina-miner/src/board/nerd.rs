//! NerdQX and NerdQAxe++ Rev 6.1 hash boards.
//!
//! Four BM1370 ASICs on one 3-phase TPS53647 core rail, driven by an
//! ESP32-S3 running a USB bridge firmware (`nerdqx-raw` on the NerdQX,
//! `nerdqaxe-raw` on the NerdQAxe++). The host owns all chip, power and
//! thermal logic; the ESP32 only bridges I2C, GPIO and the ASIC UART, with
//! a deadman that drops the rails if the host goes quiet.
//!
//! The two boards differ in what [`BoardProfile`] says about them: the
//! bridge's USB PID, the regulator's over-current trip, the envelope, and
//! whether there is a thermal diode per chip. The NerdQX has one: a TMUX1109
//! routes each chip's diode to a TMP451 (I2C 0x4C), selected through the
//! bridge's TEMP_MUX GPIO, read the way IxTech's firmware reads it (TMP451
//! one-shot, 50 ms settle, first conversion discarded, 75 ms wait, then
//! `(t - 30) * 1.09 + 30 - 29.5`). The NerdQAxe++ has none; its chip
//! temperature is the board sensor + 10 C, the firmware's estimate. A NerdQX
//! whose diodes don't answer falls back to the firmware's safety limits
//! (495 MHz / 1150 mV) on that same estimate.
//!
//! Per-chip clocks ([`BoardCommand::SetChipFrequency`]) and per-chip
//! version rolling ([`BoardCommand::SetVersionRolling`]) are what the
//! auto-tuner uses to trim chips individually on the shared rail.
//!
//! The board is enumerated once and parked; the hash thread owns the power
//! sequence ([`NerdRegulator`]). The monitor here reads the sensors every
//! 2 s, runs the fans (the firmware's PID on max(chip, VR), or a fixed
//! duty), guards the commanded voltage against drift, and latches the board
//! off (reset, rails down, fans 100%) strictly above 70 C on the chips or the
//! VR until mujina restarts.

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::time::Duration;
use tokio::{
    sync::{Mutex, mpsc, watch},
    time::{self, Instant},
};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;

use super::{
    BackplaneConnector, BoardDescriptor, BoardInfo,
    pattern::{BoardPattern, Match},
    profile::{
        BoardProfile, NERDQAXE_PP, NERDQX, VR_FLOOR_HZ, version_rolling_hz, version_rolling_reg,
    },
    tracing_reader::TracingReader,
};
use crate::{
    api::BoardCommand,
    api_client::types::{AsicTelemetry, BoardTelemetry, PowerMeasurement, TemperatureSensor},
    asic::{
        bm13xx::{
            self, chip_config,
            peripherals::{BoardPeripherals, ResetLine},
            register::ChipModel,
            thread::{BM13xxThread, ChipReadings, FrequencyControl},
            topology::TopologySpec,
        },
        hash_thread::HashThread,
    },
    board::fan_control::{FanControl, FanPair},
    hw_trait::{
        gpio::{Gpio, GpioPin, PinValue},
        i2c::I2c as _,
    },
    mgmt_protocol::{
        ControlChannel,
        bitaxe_raw::{
            Packet, Page, ResponseFormat,
            gpio::{BitaxeRawGpioController, BitaxeRawGpioPin},
            i2c::BitaxeRawI2c,
        },
    },
    peripheral::{
        emc2302::{Emc2302, Percent},
        regulator::VoltageRegulator,
        tmp451::Tmp451,
        tmp1075::Tmp1075,
        tps53647::{Tps53647, Vid},
    },
    tracing::prelude::*,
    transport::{UsbDeviceInfo, serial::SerialStream},
    types::{Temperature, Voltage},
};

inventory::submit! {
    BoardDescriptor {
        // VID:PID only: string descriptors are not reliably readable on every
        // platform. Each bridge firmware has its own PID, so the NerdQX
        // driver never claims a NerdQAxe++ (which lacks the diode mux) or
        // the reverse.
        pattern: BoardPattern {
            vid: Match::Specific(0xc0de),
            pid: Match::Specific(NERDQX.usb_pid),
            bcd_device: Match::Any,
            manufacturer: Match::Any,
            product: Match::Any,
            serial_pattern: Match::Any,
        },
        name: "NerdQX",
        create_fn: |device| Box::pin(create_from_usb(device, &NERDQX)),
    }
}

inventory::submit! {
    BoardDescriptor {
        pattern: BoardPattern {
            vid: Match::Specific(0xc0de),
            pid: Match::Specific(NERDQAXE_PP.usb_pid),
            bcd_device: Match::Any,
            manufacturer: Match::Any,
            product: Match::Any,
            serial_pattern: Match::Any,
        },
        name: "NerdQAxe++",
        create_fn: |device| Box::pin(create_from_usb(device, &NERDQAXE_PP)),
    }
}

/// GPIO command indices exposed by the bridge firmware (`src/control/gpio.rs`).
mod gpio_cmd {
    pub const ASIC_RESETN: u8 = 0x00;
    pub const PWR_EN: u8 = 0x01;
    pub const LDO_EN: u8 = 0x02;
    pub const VR_RDY: u8 = 0x03;
    /// Both TMUX1109 select lines at once; the value is the channel 0-3.
    pub const TEMP_MUX: u8 = 0x06;
}

/// Chips on both boards.
const CHIPS: usize = 4;

/// Highest VCO the firmware's PLL search can pick (fb 0xEF, ref 1), MHz.
pub const PLL_VCO_MAX_MHZ: f32 = 6000.0;

/// The hash thread's chip configuration for this board.
///
/// The top of the range moves to the NerdQX ceiling; the bottom stays the
/// chip's frequency out of reset, where the bring-up ramp starts.
fn chip_config(profile: &BoardProfile) -> chip_config::ChipConfig {
    let mut config = chip_config::bm1370();
    config.hash_counting_number =
        bm13xx::register::HashCountingNumber::from(version_rolling_reg(profile.vr_default_hz));
    config.job_interval = Duration::from_millis(profile.job_interval_ms as u64);
    config.freq_range =
        *config.freq_range.start()..=crate::types::Frequency::from_mhz(profile.abs_max_freq_mhz);
    // The firmware's PLL search (`Asic::buildPllPayload`, "the same PLL
    // settings as the S21 dumps") takes any feedback divider 0xA0-0xEF with
    // reference divider 2 or 1, so VCOs up to 25 x 239 = 5975 MHz (the
    // high-VCO bit set above 2400). Without reference divider 1 every odd
    // 6.25 MHz step from 756.25 to 993.75 has no setting within 2 MHz, and
    // the auto-tuner's trims land on those.
    config.pll_params.vco_max_mhz = PLL_VCO_MAX_MHZ;
    if let Some(f) = config.nearest_achievable(
        crate::types::Frequency::from_mhz(profile.default_mhz),
        crate::types::Frequency::from_mhz(2.0),
    ) {
        config.default_freq = f;
    }
    config
}

const I2C_FREQUENCY_HZ: u32 = 100_000;

/// Sensor sweep interval (the firmware's power-management loop period).
const MONITOR_INTERVAL: Duration = Duration::from_secs(2);

const RAIL_UP_MIN_V: f32 = 0.3;

/// Fan duty at startup. Loud until the tuner applies the saved fan
/// settings (or the operator sets some).
const DEFAULT_FAN_PERCENT: u8 = 100;

mod i2c_addr {
    /// TMP1075 board sensor near the ASICs.
    pub const TMP1075_ASIC: u8 = 0x48;
    /// TMP1075 next to the regulator.
    pub const TMP1075_VR: u8 = 0x49;
    /// TMP451 behind the TMUX1109 (per-ASIC diodes).
    pub const TMP451: u8 = 0x4C;
}

/// The EMC2302's two outputs, as the firmware uses them
/// (`EMC2302_set_fan_speed`: its channel 0, the ASIC fan, is the chip's
/// Fan2 block; channel 1, the regulator fan, is Fan1). On the NerdQAxe++
/// these are headers M2 and M1. The NerdQX has a third fan header, but the
/// chip has only these two outputs and two tach inputs, so the third can't
/// be set or read on its own.
mod fan {
    use crate::peripheral::emc2302::Channel;
    pub const VR: Channel = Channel::Fan1;
    pub const ASIC: Channel = Channel::Fan2;
}

// =============================================================================
//  Per-ASIC temperature: TMP451 behind a TMUX1109
// =============================================================================

/// Calibration from IxTech's firmware (`Tmp451::temp_correct`).
const TMP451_CAL_SCALE: f32 = 1.09;
const TMP451_CAL_OFFSET_C: f32 = -29.5;
/// Settle after switching the mux, and before the kept conversion.
const MUX_SETTLE: Duration = Duration::from_millis(50);
const MUX_SECOND_READ_WAIT: Duration = Duration::from_millis(75);
/// Readings outside this band are treated as a diode fault, not a
/// temperature.
const DIODE_PLAUSIBLE_C: std::ops::RangeInclusive<f32> = 5.0..=125.0;

/// Calibrated chip temperature from a raw TMP451 remote reading.
pub fn calibrate_diode(raw_c: f32) -> f32 {
    ((raw_c - 30.0) * TMP451_CAL_SCALE + 30.0) + TMP451_CAL_OFFSET_C
}

struct DiodeMux {
    control: ControlChannel,
    tmp451: Tmp451<BitaxeRawI2c>,
}

impl DiodeMux {
    async fn select(&self, channel: u8) -> Result<()> {
        let packet = Packet::new(Page::GPIO, gpio_cmd::TEMP_MUX, vec![channel]);
        let reply = self
            .control
            .send_packet(packet)
            .await
            .context("TEMP_MUX write failed")?;
        if reply.data.first() != Some(&channel) {
            bail!(
                "TEMP_MUX did not take channel {channel} (reply {:?}); is nerdqx-raw flashed?",
                reply.data
            );
        }
        Ok(())
    }

    /// One chip's calibrated diode temperature.
    async fn read_chip(&mut self, channel: u8) -> Result<f32> {
        self.select(channel).await?;
        time::sleep(MUX_SETTLE).await;
        // First conversion after a switch is thrown away.
        let _ = self.tmp451.read_remote_one_shot().await;
        time::sleep(MUX_SECOND_READ_WAIT).await;
        let raw = self
            .tmp451
            .read_remote_one_shot()
            .await
            .map_err(|e| anyhow!("TMP451: {e}"))?
            .as_degrees_c();
        let c = calibrate_diode(raw);
        if !DIODE_PLAUSIBLE_C.contains(&c) {
            bail!("implausible diode reading {c:.1} C (raw {raw:.2})");
        }
        Ok(c)
    }
}

// =============================================================================
//  Construction
// =============================================================================

/// The bridge's ESP32-S3 reset reason codes (esp-hal `SocResetReason`).
fn reset_reason(code: u8) -> &'static str {
    match code {
        0x01 => "power-on",
        0x03 | 0x0C => "software restart",
        0x05 => "deep sleep",
        0x07 | 0x08 | 0x0B | 0x11 => "watchdog",
        0x09 | 0x0D | 0x10 => "RTC watchdog",
        0x0F => "brownout",
        0x12 => "super watchdog",
        0x13 => "clock glitch",
        0x14 => "eFuse CRC error",
        0x15 | 0x16 => "USB reset (after flashing)",
        0x17 => "power glitch",
        _ => "other",
    }
}

/// Reset reasons that point at a fault (firmware hang or power), logged as
/// a warning.
fn reset_is_fault(code: u8) -> bool {
    matches!(code, 0x07..=0x0B | 0x0D | 0x0F..=0x13 | 0x17)
}

/// Log the bridge firmware and, on nerdqx-raw / nerdqaxe-raw 0.1.1+, why it last
/// restarted: a board that keeps reconnecting says whether it is the
/// firmware (watchdog), the power (brownout) or the host.
async fn log_bridge_firmware(device: &UsbDeviceInfo, control: &ControlChannel) {
    use crate::console::flash::{raw_can_restart_to_bootloader, raw_version};
    use crate::mgmt_protocol::bitaxe_raw::{Packet, Page};
    let version = raw_version(device.bcd_device);
    if !raw_can_restart_to_bootloader(device.pid, Some(device.bcd_device)) {
        info!(firmware = %version, "Bridge firmware");
        return;
    }
    let packet = Packet::new(Page::System, 0x10, vec![]);
    match tokio::time::timeout(Duration::from_secs(2), control.send_packet(packet)).await {
        Ok(Ok(r)) if r.data.len() == 4 => {
            let code = r.data[3];
            let reason = reset_reason(code);
            if reset_is_fault(code) {
                warn!(firmware = %version, last_restart = reason, code, "Bridge firmware restarted by {reason}");
            } else {
                info!(firmware = %version, last_restart = reason, code, "Bridge firmware");
            }
        }
        other => {
            debug!(firmware = %version, reply = ?other.map(|r| r.map(|r| r.data)), "Bridge firmware info not available")
        }
    }
}

async fn create_from_usb(
    device: UsbDeviceInfo,
    profile: &'static BoardProfile,
) -> Result<BackplaneConnector> {
    let serial_ports = device.get_serial_ports(2).await?;

    debug!(
        serial = ?device.serial_number,
        control = %serial_ports[0],
        data = %serial_ports[1],
        model = profile.model,
        "Opening board serial ports"
    );

    let control_port =
        SerialStream::new(&serial_ports[0], 115200).context("failed to open control port")?;
    let control = ControlChannel::new(control_port, ResponseFormat::V0);
    log_bridge_firmware(&device, &control).await;

    let mut gpio = BitaxeRawGpioController::new(control.clone());
    let mut asic_resetn = gpio.pin(gpio_cmd::ASIC_RESETN).await?;
    let pwr_en = gpio.pin(gpio_cmd::PWR_EN).await?;
    let ldo_en = gpio.pin(gpio_cmd::LDO_EN).await?;
    let vr_rdy = gpio.pin(gpio_cmd::VR_RDY).await?;

    asic_resetn.write(PinValue::Low).await?;

    // Management peripherals before the core rail; see the NerdQAxe++
    // driver for why the regulator's CLEAR_FAULTS must come first.
    let mut i2c = BitaxeRawI2c::new(control.clone());
    i2c.set_frequency(I2C_FREQUENCY_HZ).await?;
    let sensors = Sensors::new(i2c.clone(), profile).await?;

    // The per-ASIC diodes (NerdQX). Missing = fall back to the stock
    // safety caps.
    let mut tmp451 = Tmp451::new(i2c, i2c_addr::TMP451);
    let mux = if !profile.diode_mux {
        None
    } else {
        match async {
            tmp451.init().await.map_err(|e| anyhow!("{e}"))?;
            tmp451
                .configure_one_shot()
                .await
                .map_err(|e| anyhow!("{e}"))?;
            anyhow::Ok(())
        }
        .await
        {
            Ok(()) => {
                let mux = DiodeMux {
                    control: control.clone(),
                    tmp451,
                };
                // A firmware without TEMP_MUX answers with an error frame.
                match mux.select(0).await {
                    Ok(()) => {
                        info!("NerdQX per-ASIC temperature sensing online (TMP451 + TMUX1109)");
                        Some(mux)
                    }
                    Err(e) => {
                        error!(error = %e,
                        "TMP451 found but the temperature mux is not controllable; \
                         applying stock safety limits (495 MHz / 1150 mV)");
                        None
                    }
                }
            }
            Err(e) => {
                error!(error = %e,
                "TMP451 (per-ASIC temperature) not found; applying stock safety limits \
                 (495 MHz / 1150 mV). Is this a NerdQX?");
                None
            }
        }
    };
    let caps = Caps::new(profile, !profile.diode_mux || mux.is_some());

    let data_stream =
        SerialStream::new(&serial_ports[1], 115200).context("failed to open data port")?;
    let (data_reader, data_writer, _data_control) = data_stream.split();
    let data_reader = FramedRead::new(
        TracingReader::new(data_reader, "Data"),
        bm13xx::FrameCodec::new(ChipModel::BM1370),
    );
    let data_writer = FramedWrite::new(data_writer, bm13xx::FrameCodec::new(ChipModel::BM1370));

    let trip_pins = TripPins {
        asic_resetn: asic_resetn.clone(),
        pwr_en: pwr_en.clone(),
        ldo_en: ldo_en.clone(),
    };
    let core_setpoint_mv = Arc::new(AtomicU16::new(profile.default_mv.min(caps.max_mv)));
    let overheat_tripped = Arc::new(AtomicBool::new(false));
    // The core rail is up (set by the regulator once VR_RDY answers, cleared
    // when it parks or trips). The chips' diodes read only while it is: with
    // the rails off they give errors or numbers that mean nothing.
    let rails_on = Arc::new(AtomicBool::new(false));

    let reset_line = NerdResetLine { asic_resetn };
    let voltage_regulator = NerdRegulator {
        model: profile.model,
        min_mv: profile.abs_min_mv,
        pwr_en,
        ldo_en,
        vr_rdy,
        regulator: Arc::clone(&sensors.regulator),
        core_setpoint_mv: Arc::clone(&core_setpoint_mv),
        overheat_tripped: Arc::clone(&overheat_tripped),
        rails_on: Arc::clone(&rails_on),
        max_mv: caps.max_mv,
    };

    let peripherals = BoardPeripherals {
        reset_line: Box::new(reset_line),
        voltage_regulator: Box::new(voltage_regulator),
    };

    let info = BoardInfo {
        model: profile.model.to_string(),
        firmware_version: Some(profile.firmware.to_string()),
        serial_number: device.serial_number.clone(),
    };

    let board_name = format!(
        "{}-{}",
        profile.name_prefix,
        info.serial_number.as_deref().unwrap_or("unknown")
    );

    let (thread_shutdown_tx, thread_shutdown_rx) = watch::channel(());
    let thread_name = match &device.serial_number {
        Some(serial) => format!(
            "{}-{}",
            profile.thread_prefix,
            &serial[..8.min(serial.len())]
        ),
        None => profile.thread_prefix.to_string(),
    };

    let mut config = chip_config(profile);
    if !caps.sensing
        && let Some(f) = config.nearest_achievable(
            crate::types::Frequency::from_mhz(profile.fallback_max_freq_mhz),
            crate::types::Frequency::from_mhz(2.0),
        )
    {
        config.default_freq = f;
    }
    let start_mhz = config.default_freq.mhz();
    let thread = BM13xxThread::new(
        thread_name,
        config,
        TopologySpec::single_domain(CHIPS),
        data_reader,
        data_writer,
        peripherals,
        thread_shutdown_rx,
    );
    let freq_control = thread.frequency_control();
    let chip_readings = thread.chip_readings();
    let threads: Vec<Box<dyn HashThread>> = vec![Box::new(thread)];

    let telemetry = BoardTelemetry {
        name: board_name.clone(),
        model: info.model.clone(),
        serial: info.serial_number.clone(),
        chip_model: Some("BM1370".into()),
        chip_count: Some(CHIPS as u32),
        frequency_mhz: Some(start_mhz),
        thread_count: threads.len() as u32,
        ..Default::default()
    };
    let (telemetry_tx, telemetry_rx) = watch::channel(telemetry);

    let (command_tx, command_rx) = mpsc::channel::<BoardCommand>(8);
    let cancel = CancellationToken::new();
    let monitor = NerdBoard {
        profile,
        sensors,
        mux,
        caps,
        board_name,
        board_serial: info.serial_number.clone(),
        fan: FanPair::new(
            FanControl::Manual {
                percent: DEFAULT_FAN_PERCENT,
            },
            DEFAULT_FAN_PERCENT,
        ),
        vr_c: None,
        core_setpoint_mv,
        freq_control,
        chip_readings,
        current_freq_mhz: Arc::new(AtomicU32::new(start_mhz.to_bits())),
        chip_temps: [None; CHIPS],
        diode_failures: [0; CHIPS],
        vout_smoothed: None,
        vr_faults: VrFaults::default(),
        rail_collapsed: false,
        thread_shutdown: thread_shutdown_tx,
        trip_pins,
        overheat_tripped,
        rails_on,
        over_limit_sweeps: 0,
        control: control.clone(),
    };
    let monitor_handle = tokio::spawn(monitor.run(telemetry_tx, command_rx, cancel.clone()));

    let shutdown = Box::pin(async move {
        cancel.cancel();
        let _ = monitor_handle.await;
    });

    Ok(BackplaneConnector {
        info,
        threads,
        telemetry_rx,
        command_tx: Some(command_tx),
        shutdown: Some(shutdown),
    })
}

/// The limits in force on this board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Caps {
    /// Per-ASIC diodes readable.
    pub sensing: bool,
    pub min_freq_mhz: f32,
    pub max_freq_mhz: f32,
    pub min_mv: u16,
    pub max_mv: u16,
}

impl Caps {
    /// `sensing`: the chip temperature this board is meant to have is
    /// readable (always, on a board without diodes).
    pub fn new(profile: &BoardProfile, sensing: bool) -> Self {
        if sensing {
            Self {
                sensing,
                min_freq_mhz: profile.min_freq_mhz,
                max_freq_mhz: profile.abs_max_freq_mhz,
                min_mv: profile.abs_min_mv,
                max_mv: profile.abs_max_mv,
            }
        } else {
            Self {
                sensing,
                min_freq_mhz: profile.min_freq_mhz,
                max_freq_mhz: profile.fallback_max_freq_mhz,
                min_mv: profile.abs_min_mv,
                max_mv: profile.fallback_max_mv,
            }
        }
    }

    pub fn clamp_mhz(&self, mhz: f32) -> f32 {
        mhz.clamp(self.min_freq_mhz, self.max_freq_mhz)
    }

    pub fn clamp_mv(&self, mv: u16) -> u16 {
        mv.clamp(self.min_mv, self.max_mv)
    }
}

struct Sensors {
    fans: Emc2302<BitaxeRawI2c>,
    temp_board: Tmp1075<BitaxeRawI2c>,
    temp_vr: Tmp1075<BitaxeRawI2c>,
    regulator: Arc<Mutex<Tps53647<BitaxeRawI2c>>>,
}

impl Sensors {
    /// Identify and configure the board peripherals. The regulator is
    /// configured with its output left **off**.
    async fn new(i2c: BitaxeRawI2c, profile: &BoardProfile) -> Result<Self> {
        let mut temp_board = Tmp1075::new(i2c.clone(), i2c_addr::TMP1075_ASIC);
        let board_c = temp_board
            .probe()
            .await
            .context("TMP1075 (board) not responding")?;

        let mut temp_vr = Tmp1075::new(i2c.clone(), i2c_addr::TMP1075_VR);
        let vr_c = temp_vr
            .probe()
            .await
            .context("TMP1075 (VR) not responding")?;

        debug!(
            board_c = board_c.as_degrees_c(),
            vr_c = vr_c.as_degrees_c(),
            model = profile.model,
            "Board temperature sensors online"
        );

        let mut fans = Emc2302::new(i2c.clone());
        fans.init(false).await.context("EMC2302 init failed")?;

        let mut regulator = Tps53647::new(i2c, profile.regulator);
        regulator.init().await.context("TPS53647 init failed")?;

        Ok(Self {
            fans,
            temp_board,
            temp_vr,
            regulator: Arc::new(Mutex::new(regulator)),
        })
    }
}

/// State owned by the board monitor task.
struct NerdBoard {
    profile: &'static BoardProfile,
    sensors: Sensors,
    mux: Option<DiodeMux>,
    caps: Caps,
    board_name: String,
    board_serial: Option<String>,
    /// The ASIC fan and the regulator fan.
    fan: FanPair,
    /// Last VR sensor reading (TMP1075 0x49), for the fan PID's input.
    vr_c: Option<f32>,
    freq_control: FrequencyControl,
    chip_readings: ChipReadings,
    /// Last chain-wide clock commanded (f32 bits); used until the chain
    /// reports per-chip clocks.
    current_freq_mhz: Arc<AtomicU32>,
    core_setpoint_mv: Arc<AtomicU16>,
    /// Latest diode reading per chip.
    chip_temps: [Option<f32>; CHIPS],
    /// Consecutive failed reads per chip; a reading is kept through one
    /// failure, dropped after two.
    diode_failures: [u8; CHIPS],
    /// Core rail over ~10 s (vr2 `m_voutSmoothed`): the raw reading moves
    /// in 1.95 mV steps.
    vout_smoothed: Option<f32>,
    thread_shutdown: watch::Sender<()>,
    trip_pins: TripPins,
    overheat_tripped: Arc<AtomicBool>,
    /// The core rail is up (the regulator sets it); the chips' diodes are
    /// read, and the chip limit applies, only then.
    rails_on: Arc<AtomicBool>,
    /// Sweeps in a row over a limit: the latch takes two (4 s), so a single
    /// bad reading can't shut the board down.
    over_limit_sweeps: u8,
    /// The bridge's control channel, for the restart into its bootloader
    /// the Flash page can ask for when it takes the board.
    control: ControlChannel,
    /// Regulator fault/warning events seen this session, and the last one.
    vr_faults: VrFaults,
    /// The core rail is collapsed under its command (logged once per episode).
    rail_collapsed: bool,
}

/// What the regulator's status registers have shown this session.
#[derive(Default)]
struct VrFaults {
    count: u64,
    last: Option<String>,
    last_unix: Option<u64>,
    /// When the bits were last cleared (they latch until then).
    cleared_at: Option<std::time::Instant>,
    /// The status last logged, so a bit that stays set is logged once.
    logged: Option<crate::peripheral::tps53647::Status>,
}

/// Status bits that say nothing about the rail: CML (the stock firmware
/// masks it as a spurious bus error) and NONE_OF_THE_ABOVE.
const STATUS_WORD_IGNORED: u16 = 0x0003;
/// OFF and POWER_GOOD#: set whenever the output is off, which it is by
/// design before the hash thread brings the rail up and after an overheat
/// latch. Only a fault while the rail is up counts (otherwise every start
/// logged "WORD: PGOOD, OFF" at 0 V as a fault).
const STATUS_WORD_RAIL_OFF: u16 = 0x0840;

/// The status bits that matter given whether the rail is up.
fn status_word_mask(rail_up: bool) -> u16 {
    if rail_up {
        STATUS_WORD_IGNORED
    } else {
        STATUS_WORD_IGNORED | STATUS_WORD_RAIL_OFF
    }
}
/// Latched bits are cleared at most this often, so a bit that is stuck on
/// does not mean a clear on every sweep.
const VR_CLEAR_INTERVAL: Duration = Duration::from_secs(30);
/// A rail this far under its command has collapsed rather than drooped.
const RAIL_COLLAPSE_V: f32 = 0.100;

/// One status read, decoded for the log: "IOUT: OC warning; VOUT: UV warning".
fn describe_status(s: &crate::peripheral::tps53647::Status) -> String {
    use crate::peripheral::pmbus::StatusDecoder as D;
    let fmt = |name: &str, flags: Vec<&'static str>| {
        (!flags.is_empty()).then(|| format!("{name}: {}", flags.join(", ")))
    };
    let mut parts: Vec<String> = [
        fmt("IOUT", D::decode_status_iout(s.iout)),
        fmt("VOUT", D::decode_status_vout(s.vout)),
        fmt("TEMP", D::decode_status_temp(s.temperature)),
        fmt("INPUT", D::decode_status_input(s.input)),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        parts.extend(fmt(
            "WORD",
            D::decode_status_word(s.word & !STATUS_WORD_IGNORED),
        ));
    }
    if parts.is_empty() {
        format!("{s}")
    } else {
        parts.join("; ")
    }
}

struct TripPins {
    asic_resetn: BitaxeRawGpioPin,
    pwr_en: BitaxeRawGpioPin,
    ldo_en: BitaxeRawGpioPin,
}

/// Whether a reading is past the hard overheat limits (strictly above).
fn overheated(profile: &BoardProfile, asic_c: Option<f32>, vr_c: Option<f32>) -> bool {
    asic_c.is_some_and(|t| t > profile.overheat_asic_c)
        || vr_c.is_some_and(|t| t > profile.overheat_vr_c)
}

/// vr2's core-rail smoothing: an EWMA with alpha 0.2 at the 2 s poll
/// (~10 s), reset on a move of 12 mV or more so it never lags a voltage step.
pub fn smooth_vout(prev: Option<f32>, vout: f32) -> f32 {
    match prev {
        Some(p) if vout > 0.1 && p > 0.1 && (vout - p).abs() < 0.012 => p + (vout - p) * 0.2,
        _ => vout,
    }
}

/// Hottest of the chip readings that exist.
fn hottest(temps: &[Option<f32>]) -> Option<f32> {
    temps.iter().flatten().copied().reduce(f32::max)
}

impl NerdBoard {
    async fn run(
        mut self,
        telemetry_tx: watch::Sender<BoardTelemetry>,
        mut command_rx: mpsc::Receiver<BoardCommand>,
        cancel: CancellationToken,
    ) {
        if let Err(e) = self.apply_fan_speed().await {
            warn!(error = %e, model = self.profile.model, "failed to apply initial fan speed");
        }

        let mut ticker = time::interval(MONITOR_INTERVAL);
        ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                Some(command) = command_rx.recv() => self.handle_command(command).await,
                _ = ticker.tick() => self.publish(&telemetry_tx).await,
            }
        }

        let _ = self.thread_shutdown.send(());
        const THREAD_EXIT_TIMEOUT: Duration = Duration::from_secs(2);
        if time::timeout(THREAD_EXIT_TIMEOUT, self.thread_shutdown.closed())
            .await
            .is_err()
        {
            warn!("Timed out waiting for thread to exit");
        }
        // Mujina is stopping (a restart, the machine shutting down): the
        // chips are parked with the rails off, and the fans go to 100% and
        // stay there until Mujina takes the board again, as the bridge's
        // deadman leaves them after a crash.
        self.fan.full();
        match self.apply_fan_speed().await {
            Ok(()) => {
                info!(board = %self.board_name, "Stopping: fans to 100% until Mujina takes the board again")
            }
            Err(e) => {
                warn!(board = %self.board_name, error = %e, "Stopping: could not set the fans to 100%")
            }
        }
        if let Some(serial) = self.board_serial.clone()
            && crate::console::flash::take_bootloader_request(&serial)
        {
            self.restart_to_bootloader(&serial).await;
        }
        debug!(model = self.profile.model, "Board monitor stopped");
    }

    /// For the Flash page: rails off, then System 0x02 on the control
    /// channel; the bridge leaves USB and comes back as the ESP32-S3 ROM
    /// bootloader (nerdqx-raw 0.1.1+).
    async fn restart_to_bootloader(&mut self, serial: &str) {
        let pins = &mut self.trip_pins;
        for (name, pin) in [
            ("ASIC_RESETN", &mut pins.asic_resetn),
            ("PWR_EN", &mut pins.pwr_en),
            ("LDO_EN", &mut pins.ldo_en),
        ] {
            if let Err(e) = pin.write(PinValue::Low).await {
                warn!(pin = name, error = %e, "Could not lower a pin before the bootloader restart");
            }
        }
        match crate::mgmt_protocol::bitaxe_raw::system::reboot_to_bootloader(&self.control).await {
            Ok(()) => {
                info!(
                    serial,
                    "Restarting the bridge into its bootloader (for flashing)"
                );
                // let the frame leave before the port closes
                time::sleep(Duration::from_millis(300)).await;
            }
            Err(e) => warn!(serial, error = %e, "Could not send the bootloader restart"),
        }
    }

    async fn handle_command(&mut self, command: BoardCommand) {
        match command {
            BoardCommand::SetCoreVoltage { reply, .. }
            | BoardCommand::SetFrequency { reply, .. }
            | BoardCommand::SetChipFrequency { reply, .. }
            | BoardCommand::SetVersionRolling { reply, .. }
            | BoardCommand::SetFanControl { reply, .. }
            | BoardCommand::SetVrFanControl { reply, .. }
                if self.overheat_tripped.load(Ordering::SeqCst) =>
            {
                let _ = reply.send(Err(anyhow!(
                    "{} is latched off after an overheat; restart mujina to recover",
                    self.profile.model
                )));
            }
            BoardCommand::SetFanControl { update, reply } => {
                self.fan.set_asic(update);
                info!(board = %self.board_name, policy = ?self.fan.asic.control(), "Fan control updated");
                let _ = reply.send(self.apply_fan_speed().await);
            }
            BoardCommand::SetVrFanControl { update, reply } => {
                self.fan.set_vr(update);
                info!(
                    board = %self.board_name,
                    policy = ?self.fan.vr.as_ref().map(|c| c.control()),
                    "Regulator fan control updated (None = linked to the ASIC fan)"
                );
                let _ = reply.send(self.apply_fan_speed().await);
            }
            BoardCommand::SetCoreVoltage { millivolts, reply } => {
                let clamped = self.caps.clamp_mv(millivolts);
                let result = self
                    .sensors
                    .regulator
                    .lock()
                    .await
                    .set_vout(clamped as f32 / 1000.0)
                    .await
                    .context("failed to set core voltage");
                match &result {
                    Ok(()) => {
                        self.core_setpoint_mv.store(clamped, Ordering::SeqCst);
                        info!(millivolts = clamped, "Core voltage set");
                    }
                    Err(e) => warn!(error = %e, "Failed to set core voltage"),
                }
                let _ = reply.send(result);
            }
            BoardCommand::SetFrequency { mhz, reply } => {
                let mhz = self.caps.clamp_mhz(mhz);
                let control = self.freq_control.clone();
                let reported = Arc::clone(&self.current_freq_mhz);
                tokio::spawn(async move {
                    let result = control.set(mhz).await;
                    if result.is_ok() {
                        reported.store(mhz.to_bits(), Ordering::SeqCst);
                    }
                    let _ = reply.send(result);
                });
            }
            BoardCommand::SetChipFrequency { chip, mhz, reply } => {
                let mhz = self.caps.clamp_mhz(mhz);
                let control = self.freq_control.clone();
                tokio::spawn(async move {
                    let _ = reply.send(control.set_chip(chip, mhz).await);
                });
            }
            BoardCommand::SetVersionRolling { chip, hz, reply } => {
                let range = VR_FLOOR_HZ..=self.profile.vr_cap_hz();
                if !range.contains(&hz) {
                    let _ = reply.send(Err(anyhow!(
                        "version-rolling frequency must be {}-{} Hz",
                        range.start(),
                        range.end()
                    )));
                    return;
                }
                let control = self.freq_control.clone();
                tokio::spawn(async move {
                    let result = control
                        .set_hash_counting_number(chip, version_rolling_reg(hz))
                        .await;
                    if result.is_ok() {
                        info!(chip = ?chip, hz, "Version-rolling frequency set");
                    }
                    let _ = reply.send(result);
                });
            }
        }
    }

    async fn apply_fan_speed(&mut self) -> Result<()> {
        for (channel, duty) in [
            (fan::VR, self.fan.vr_percent),
            (fan::ASIC, self.fan.asic_percent),
        ] {
            let percent = Percent::new_clamped(duty);
            self.sensors
                .fans
                .set_fan_speed(channel, percent)
                .await
                .with_context(|| format!("failed to set {channel:?} speed"))?;
        }
        Ok(())
    }

    /// Read every chip's diode. Each failure is logged and keeps the last
    /// reading for one sweep; a second failure in a row drops it.
    async fn read_chip_temps(&mut self) {
        // Rails off: the diodes have no power behind them (IxTech's firmware
        // zeroes the chip temperatures in that state too).
        if !self.rails_on.load(Ordering::SeqCst) {
            self.chip_temps = [None; CHIPS];
            self.diode_failures = [0; CHIPS];
            return;
        }
        let Some(mux) = self.mux.as_mut() else {
            return;
        };
        for chip in 0..CHIPS {
            match mux.read_chip(chip as u8).await {
                Ok(c) => {
                    self.chip_temps[chip] = Some(c);
                    self.diode_failures[chip] = 0;
                }
                Err(e) => {
                    self.diode_failures[chip] = self.diode_failures[chip].saturating_add(1);
                    if self.diode_failures[chip] >= 2 {
                        self.chip_temps[chip] = None;
                    }
                    warn!(chip, error = %e, "Chip temperature read failed");
                }
            }
        }
    }

    async fn publish(&mut self, tx: &watch::Sender<BoardTelemetry>) {
        self.read_chip_temps().await;
        let board_c = self.read_tmp1075(true).await;
        let vr_c = self.read_tmp1075(false).await;

        // The chip temperature the tuner, the fans and the overheat trip
        // act on: the hottest diode, or with no diodes the board sensor
        // estimate the NerdQAxe++ uses.
        let diode_max = hottest(&self.chip_temps);
        let asic_c = diode_max.or_else(|| board_c.map(|t| t + 10.0));

        // The chip limit only while the chips are powered: with the rails off
        // they make no heat, and the board-sensor estimate (board + 10 C)
        // of a board still warm from hashing would read as an overheat. The
        // regulator's own limit always applies. Two sweeps in a row latch.
        let rails = self.rails_on.load(Ordering::SeqCst);
        let over = overheated(self.profile, asic_c.filter(|_| rails), vr_c);
        self.over_limit_sweeps = if over {
            self.over_limit_sweeps.saturating_add(1)
        } else {
            0
        };
        if over && self.over_limit_sweeps == 1 {
            warn!(
                asic_c = asic_c,
                vr_c = vr_c,
                chip_c = ?self.chip_temps,
                "Over a temperature limit; shutting down if the next reading agrees"
            );
        }
        let newly_tripped =
            self.over_limit_sweeps >= 2 && !self.overheat_tripped.swap(true, Ordering::SeqCst);
        if self.overheat_tripped.load(Ordering::SeqCst) {
            self.trip_overheat(asic_c, vr_c, newly_tripped).await;
        }

        // The firmware's fan PID: on the hotter of the chips and the VR while
        // the regulator fan is linked to the ASIC fan (`Mode::LINKED`), the
        // regulator fan on its own VR reading when it isn't.
        self.vr_c = vr_c;
        if self.fan.tick(asic_c, vr_c, MONITOR_INTERVAL.as_secs_f32())
            && let Err(e) = self.apply_fan_speed().await
        {
            warn!(error = %e, "failed to apply fan speed");
        }

        // Fans in the profile's order: M1 / FAN1 is the regulator fan.
        let mut fans = Vec::with_capacity(2);
        let [n1, n2] = self.profile.fan_names;
        for (name, channel, vr) in [(n1, fan::VR, true), (n2, fan::ASIC, false)] {
            let rpm = match self.sensors.fans.get_rpm(channel).await {
                Ok(rpm) => rpm,
                Err(e) => {
                    warn!(fan = name, error = %e, "EMC2302 tach read failed");
                    None
                }
            };
            fans.push(self.fan.report(vr, name, rpm));
        }

        let (vin, iin, pin, vout, iout, vr_internal_c, commanded_v, status) = {
            let mut regulator = self.sensors.regulator.lock().await;
            let r = (
                regulator.vin().await.ok(),
                regulator.iin().await.ok(),
                regulator.pin().await.ok(),
                regulator.vout().await.ok(),
                regulator.iout().await.ok(),
                regulator.temperature().await.ok(),
                regulator.commanded_vout().await.ok(),
            );
            // The status word every sweep; the detail registers only when
            // it shows something.
            let ignored = status_word_mask(r.3.is_some_and(|v| v > RAIL_UP_MIN_V));
            let status = match regulator.status_word().await {
                Ok(word) if word & !ignored != 0 => {
                    regulator.status().await.ok().and_then(|mut s| {
                        s.word &= !(ignored & STATUS_WORD_RAIL_OFF);
                        (s.word & !STATUS_WORD_IGNORED != 0
                            || s.vout | s.iout | s.input | s.temperature != 0)
                            .then_some(s)
                    })
                }
                _ => None,
            };
            (r.0, r.1, r.2, r.3, r.4, r.5, r.6, status)
        };
        self.note_vr_status(status, vout, iout).await;

        // Voltage drift guard (see the NerdQAxe++ driver).
        if let (Some(cmd), Some(measured)) = (commanded_v, vout) {
            // A rail well under its command while it is up is a regulator
            // limit (most often over-current), not droop. The tuners act on
            // it; this says so in the log even with them off.
            let collapsed = measured > RAIL_UP_MIN_V && measured + RAIL_COLLAPSE_V < cmd.to_volts();
            if collapsed && !self.rail_collapsed {
                warn!(
                    model = self.profile.model,
                    commanded_v = cmd.to_volts(),
                    measured_v = measured,
                    iout_a = iout,
                    "Core rail collapsed under its command (regulator limit?)"
                );
            } else if !collapsed && self.rail_collapsed {
                info!(
                    measured_v = measured,
                    iout_a = iout,
                    "Core rail back at its command"
                );
            }
            self.rail_collapsed = collapsed;
            debug!(
                commanded_v = cmd.to_volts(),
                measured_v = measured,
                droop_mv = (cmd.to_volts() - measured) * 1000.0,
                iout_a = iout.unwrap_or(0.0),
                "Core rail"
            );
            let expected_v = self.core_setpoint_mv.load(Ordering::SeqCst) as f32 / 1000.0;
            let rail_up = measured > RAIL_UP_MIN_V;
            let drifted = (cmd.to_volts() - expected_v).abs() > Vid::STEP_V / 2.0;
            if rail_up && drifted && !self.overheat_tripped.load(Ordering::SeqCst) {
                warn!(
                    expected_v,
                    found_v = cmd.to_volts(),
                    "Core voltage drifted from what was commanded; re-applying"
                );
                if let Err(e) = self
                    .sensors
                    .regulator
                    .lock()
                    .await
                    .set_vout(expected_v)
                    .await
                {
                    warn!(error = %e, "failed to restore core voltage");
                }
            }
        }

        let powers = vec![
            PowerMeasurement {
                name: "input".into(),
                voltage_v: vin,
                current_a: iin,
                power_w: pin,
            },
            PowerMeasurement {
                name: "core".into(),
                voltage_v: vout,
                current_a: iout,
                power_w: vout.zip(iout).map(|(v, i)| v * i),
            },
        ];

        let mut temperatures = vec![
            TemperatureSensor {
                name: "asic".into(),
                temperature: asic_c.map(Temperature::from_celsius),
            },
            TemperatureSensor {
                name: "board".into(),
                temperature: board_c.map(Temperature::from_celsius),
            },
            TemperatureSensor {
                name: "vr".into(),
                temperature: vr_c.map(Temperature::from_celsius),
            },
        ];
        if let Some(c) = vr_internal_c {
            temperatures.push(TemperatureSensor {
                name: "vr-internal".into(),
                temperature: Some(Temperature::from_celsius(c)),
            });
        }
        for (i, t) in self.chip_temps.iter().enumerate() {
            if self.mux.is_some() {
                temperatures.push(TemperatureSensor {
                    name: format!("asic{i}"),
                    temperature: t.map(Temperature::from_celsius),
                });
            }
        }

        if let Some(v) = vout {
            self.vout_smoothed = Some(smooth_vout(self.vout_smoothed, v));
        }

        let readings = self.chip_readings.read().unwrap().clone();
        let profile = self.profile;
        let asics: Vec<AsicTelemetry> = (0..CHIPS)
            .map(|i| {
                let r = readings.get(i);
                let mhz = r.map(|r| r.frequency_mhz).unwrap_or_else(|| {
                    f32::from_bits(self.current_freq_mhz.load(Ordering::SeqCst))
                });
                AsicTelemetry {
                    index: i as u8,
                    address: r.map(|r| r.address).unwrap_or((i * 64) as u8),
                    frequency_mhz: mhz,
                    temperature_c: self.chip_temps[i],
                    hashrate_ghs: r.and_then(|r| r.counter_ghs),
                    expected_ghs: profile.expected_chip_ghs(mhz),
                    nonces: r.map(|r| r.nonces).unwrap_or(0),
                    hw_errors: r.map(|r| r.hw_errors).unwrap_or(0),
                    error_ghs: r.and_then(|r| r.error_ghs),
                    best_difficulty: r.map(|r| r.best_difficulty).unwrap_or(0.0),
                    version_rolling_hz: r
                        .map(|r| r.hash_counting_number)
                        .filter(|v| *v > 0)
                        .map(version_rolling_hz),
                }
            })
            .collect();
        let mean_mhz = asics.iter().map(|a| a.frequency_mhz).sum::<f32>() / asics.len() as f32;

        let _ = tx.send(BoardTelemetry {
            name: self.board_name.clone(),
            model: profile.model.into(),
            serial: self.board_serial.clone(),
            chip_model: Some("BM1370".into()),
            chip_count: Some(CHIPS as u32),
            core_voltage_smoothed_v: self.vout_smoothed,
            frequency_mhz: Some(mean_mhz),
            fans,
            temperatures,
            powers,
            threads: Vec::new(),
            thread_count: 1,
            asics,
            core_setpoint_mv: Some(self.core_setpoint_mv.load(Ordering::SeqCst)),
            regulator: Some(crate::api_client::types::RegulatorTelemetry {
                current_trip_a: Some(profile.regulator.ifault_a),
                current_rated_a: Some(profile.regulator.imax_a as f32),
                fault_count: self.vr_faults.count,
                last_fault: self.vr_faults.last.clone(),
                last_fault_unix: self.vr_faults.last_unix,
            }),
        });
    }

    /// Count, log (once per distinct status) and clear what the regulator
    /// reported this sweep.
    async fn note_vr_status(
        &mut self,
        status: Option<crate::peripheral::tps53647::Status>,
        vout: Option<f32>,
        iout: Option<f32>,
    ) {
        let Some(s) = status else {
            self.vr_faults.logged = None;
            return;
        };
        if self.vr_faults.logged != Some(s) {
            let what = describe_status(&s);
            warn!(model = self.profile.model, status = %s, faults = %what, vout_v = vout, iout_a = iout,
                trip_a = self.profile.regulator.ifault_a, "Core regulator reports a fault or warning");
            self.vr_faults.count += 1;
            self.vr_faults.last = Some(what);
            self.vr_faults.last_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs());
            self.vr_faults.logged = Some(s);
        }
        if self
            .vr_faults
            .cleared_at
            .is_none_or(|t| t.elapsed() >= VR_CLEAR_INTERVAL)
        {
            self.vr_faults.cleared_at = Some(std::time::Instant::now());
            if let Err(e) = self.sensors.regulator.lock().await.clear_faults().await {
                debug!(error = %e, "failed to clear the regulator's status");
            }
        }
    }

    async fn trip_overheat(&mut self, asic: Option<f32>, vr: Option<f32>, announce: bool) {
        if announce {
            error!(
                asic_c = asic,
                vr_c = vr,
                chip_c = ?self.chip_temps,
                asic_limit_c = self.profile.overheat_asic_c,
                vr_limit_c = self.profile.overheat_vr_c,
                model = self.profile.model,
                "OVERHEATED - shutting down ASIC voltage; restart mujina to recover"
            );
        }
        self.rails_on.store(false, Ordering::SeqCst);
        let pins = &mut self.trip_pins;
        if let Err(e) = pins.asic_resetn.write(PinValue::Low).await {
            error!(error = %e, "overheat: failed to assert ASIC reset");
        }
        if let Err(e) = pins.pwr_en.write(PinValue::Low).await {
            error!(error = %e, "overheat: failed to drop PWR_EN (core rail)");
        }
        if let Err(e) = pins.ldo_en.write(PinValue::Low).await {
            error!(error = %e, "overheat: failed to drop LDO_EN (IO rails)");
        }
        self.fan.full();
        if let Err(e) = self.apply_fan_speed().await {
            error!(error = %e, "overheat: failed to force fans to 100%");
        }
    }

    /// One TMP1075, in C (raw, no offset). `board` selects 0x48, else VR.
    async fn read_tmp1075(&mut self, board: bool) -> Option<f32> {
        let (label, sensor) = if board {
            ("board", &mut self.sensors.temp_board)
        } else {
            ("vr", &mut self.sensors.temp_vr)
        };
        match sensor.read().await {
            Ok(reading) => Some(reading.as_degrees_c()),
            Err(e) => {
                warn!(sensor = label, error = %e, "TMP1075 read failed");
                None
            }
        }
    }
}

struct NerdResetLine {
    asic_resetn: BitaxeRawGpioPin,
}

#[async_trait]
impl ResetLine for NerdResetLine {
    async fn assert(&mut self) -> Result<()> {
        self.asic_resetn
            .write(PinValue::Low)
            .await
            .map_err(|e| anyhow!("failed to assert ASIC reset: {}", e))
    }

    async fn release(&mut self) -> Result<()> {
        self.asic_resetn
            .write(PinValue::High)
            .await
            .map_err(|e| anyhow!("failed to release ASIC reset: {}", e))
    }
}

struct NerdRegulator {
    model: &'static str,
    min_mv: u16,
    pwr_en: BitaxeRawGpioPin,
    ldo_en: BitaxeRawGpioPin,
    vr_rdy: BitaxeRawGpioPin,
    regulator: Arc<Mutex<Tps53647<BitaxeRawI2c>>>,
    core_setpoint_mv: Arc<AtomicU16>,
    overheat_tripped: Arc<AtomicBool>,
    rails_on: Arc<AtomicBool>,
    max_mv: u16,
}

impl NerdRegulator {
    fn core_voltage_v(&self) -> f32 {
        self.core_setpoint_mv.load(Ordering::SeqCst) as f32 / 1000.0
    }

    async fn abort_if_tripped(&mut self) -> Result<()> {
        if !self.overheat_tripped.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.rails_on.store(false, Ordering::SeqCst);
        let _ = self.pwr_en.write(PinValue::Low).await;
        let _ = self.ldo_en.write(PinValue::Low).await;
        bail!(
            "{} is latched off after an overheat; restart mujina to recover",
            self.model
        )
    }
}

#[async_trait]
impl VoltageRegulator for NerdRegulator {
    async fn enable(&mut self) -> Result<()> {
        self.abort_if_tripped().await?;

        self.regulator
            .lock()
            .await
            .set_vout(self.core_voltage_v())
            .await
            .context("failed to command the core voltage")?;

        self.abort_if_tripped().await?;
        self.ldo_en.write(PinValue::High).await?;
        time::sleep(Duration::from_millis(5)).await;

        self.abort_if_tripped().await?;
        self.pwr_en.write(PinValue::High).await?;
        self.abort_if_tripped().await?;
        wait_for_vr_rdy(&mut self.vr_rdy).await?;
        self.abort_if_tripped().await?;
        self.rails_on.store(true, Ordering::SeqCst);

        self.regulator
            .lock()
            .await
            .set_vout(self.core_voltage_v())
            .await
            .context("failed to re-apply the core voltage after power-up")?;

        debug!(
            core_voltage_v = self.core_voltage_v(),
            model = self.model,
            "Core rail up"
        );
        Ok(())
    }

    async fn disable(&mut self) -> Result<()> {
        self.rails_on.store(false, Ordering::SeqCst);
        if let Err(e) = self.pwr_en.write(PinValue::Low).await {
            warn!(error = %e, "failed to disable the core rail while parking");
        }
        if let Err(e) = self.ldo_en.write(PinValue::Low).await {
            warn!(error = %e, "failed to disable the IO rails while parking");
        }
        Ok(())
    }

    async fn is_enabled(&mut self) -> Result<bool> {
        let rdy = self.vr_rdy.read().await?;
        Ok(rdy == PinValue::High)
    }

    async fn set_voltage(&mut self, voltage: Voltage) -> Result<()> {
        let mv = ((voltage.volts() * 1000.0).round() as u16).clamp(self.min_mv, self.max_mv);
        self.regulator
            .lock()
            .await
            .set_vout(mv as f32 / 1000.0)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        self.core_setpoint_mv.store(mv, Ordering::SeqCst);
        Ok(())
    }

    async fn get_voltage(&mut self) -> Result<Voltage> {
        Ok(Voltage::from_volts(self.core_voltage_v()))
    }
}

/// Wait for the TPS53647 to report power-good. Each poll is a plain read
/// with no outer timeout: the control channel already bounds every command
/// to 1 s, and a timeout around it would leave a reply in flight.
async fn wait_for_vr_rdy(pin: &mut impl GpioPin) -> Result<()> {
    const TIMEOUT: Duration = Duration::from_millis(250);
    const POLL: Duration = Duration::from_millis(2);

    let started = Instant::now();
    let deadline = started + TIMEOUT;
    while Instant::now() < deadline {
        if pin.read().await? == PinValue::High {
            debug!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Core regulator asserted VR_RDY"
            );
            return Ok(());
        }
        time::sleep(POLL).await;
    }
    bail!("core regulator did not assert VR_RDY within {TIMEOUT:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asic::bm13xx::register::HashCountingNumber;
    use crate::types::Frequency;

    #[test]
    fn frequency_range_reaches_each_ceiling_and_ramp_start_is_unchanged() {
        for p in [&NERDQX, &NERDQAXE_PP] {
            let ours = chip_config(p);
            let stock = chip_config::bm1370();
            assert_eq!(ours.freq_range.start(), stock.freq_range.start());
            assert_eq!(ours.freq_range.end().mhz(), p.abs_max_freq_mhz);
            assert!(
                (ours.default_freq.mhz() - p.default_mhz).abs() <= 2.0,
                "{}",
                p.model
            );
            assert_eq!(ours.job_interval, Duration::from_millis(500));
        }
    }

    #[test]
    fn every_whole_mhz_in_the_envelope_lands_on_a_pll_setting() {
        let config = chip_config(&NERDQX);
        // Above 1000 MHz the only settings are 6.25 MHz apart (fb/4), in the
        // firmware too, so whole MHz there can be 3 MHz off; the tuner's
        // own steps are checked below.
        for mhz in 400..=1000u32 {
            let snapped = config
                .nearest_achievable(Frequency::from_mhz(mhz as f32), Frequency::from_mhz(2.0))
                .unwrap_or_else(|| panic!("no PLL setting within 2 MHz of {mhz}"));
            assert!(config.calculate_pll(snapped).is_some());
        }
    }

    #[test]
    fn voltage_envelopes_sit_inside_the_regulator_window() {
        for p in [&NERDQX, &NERDQAXE_PP] {
            let cfg = p.regulator;
            assert!(p.abs_min_mv as f32 / 1000.0 >= cfg.vout_min_v);
            assert!(p.abs_max_mv as f32 / 1000.0 <= cfg.vout_max_v);
            assert_eq!(cfg.ifault_a, p.vr_trip_a, "{}", p.model);
            assert_eq!(cfg.phases, 3);
        }
        // firmware 1.1.1 boards/nerdqx.cpp: absMin 1050, absMax 1375 mV
        assert_eq!((NERDQX.abs_min_mv, NERDQX.abs_max_mv), (1050, 1375));
    }

    #[test]
    fn every_tuner_clock_has_a_pll_setting_like_the_firmware() {
        // the auto-tuner moves in 6.25 MHz steps (base 12.5, trims 6.25),
        // from multiples of 6.25 and from each board's default clock
        let two = Frequency::from_mhz(2.0);
        for p in [&NERDQX, &NERDQAXE_PP] {
            let config = chip_config(p);
            let mut want: Vec<f32> = (0..=140).map(|k| 400.0 + 6.25 * k as f32).collect();
            want.extend((-30..=40).map(|k| p.default_mhz + 12.5 * k as f32));
            for f in want
                .into_iter()
                .filter(|f| (p.min_freq_mhz..=p.abs_max_freq_mhz).contains(f))
            {
                let snapped = config
                    .nearest_achievable(Frequency::from_mhz(f), two)
                    .unwrap_or_else(|| panic!("no PLL setting within 2 MHz of {f}"));
                assert!(config.calculate_pll(snapped).is_some(), "{f}");
            }
        }
        // the firmware's picks for two of the odd steps (ref 1, high VCO)
        let config = chip_config(&NERDQX);
        for (f, got) in [(756.25, 757.142_9), (843.75, 842.857_1)] {
            let s = config
                .nearest_achievable(Frequency::from_mhz(f), two)
                .unwrap();
            assert!((s.mhz() - got).abs() < 0.01, "{f} -> {}", s.mhz());
        }
    }

    #[test]
    fn version_rolling_starts_at_each_boards_default() {
        assert_eq!(
            chip_config(&NERDQX).hash_counting_number,
            HashCountingNumber::from(0x15F1)
        );
        assert_eq!(
            chip_config(&NERDQAXE_PP).hash_counting_number,
            HashCountingNumber::from(0x1EB5)
        );
    }

    #[test]
    fn diode_calibration_matches_ixtech_firmware() {
        // ((t - 30) * 1.09 + 30) - 29.5
        assert!((calibrate_diode(30.0) - 0.5).abs() < 1e-4);
        assert!((calibrate_diode(90.0) - 65.9).abs() < 1e-3);
    }

    #[test]
    fn caps_follow_the_profile_and_fall_back_without_diodes() {
        let c = Caps::new(&NERDQX, false);
        assert_eq!((c.max_freq_mhz, c.max_mv), (495.0, 1150));
        assert_eq!(c.clamp_mhz(900.0), 495.0);
        let c = Caps::new(&NERDQX, true);
        assert_eq!(c.clamp_mhz(1300.0), 1250.0);
        assert_eq!(c.clamp_mhz(100.0), 495.0);
        assert_eq!(c.clamp_mv(1400), 1375);
        assert_eq!(c.clamp_mv(1000), 1050);
        let c = Caps::new(&NERDQAXE_PP, true);
        assert_eq!((c.clamp_mhz(900.0), c.clamp_mv(1300)), (800.0, 1250));
    }

    #[test]
    fn overheat_uses_hottest_chip() {
        assert_eq!(
            hottest(&[Some(60.0), None, Some(71.0), Some(50.0)]),
            Some(71.0)
        );
        assert_eq!(hottest(&[None, None]), None);
        assert!(overheated(
            &NERDQX,
            hottest(&[Some(60.0), Some(70.5)]),
            None
        ));
        assert!(!overheated(&NERDQX, Some(70.0), Some(70.0)));
        assert!(overheated(&NERDQAXE_PP, None, Some(70.1)));
    }

    #[test]
    fn core_rail_smoothing_follows_vr2() {
        let mut v = smooth_vout(None, 1.200);
        assert_eq!(v, 1.200);
        v = smooth_vout(Some(v), 1.2039);
        assert!((v - 1.20078).abs() < 1e-5);
        // a voltage step resets it
        assert_eq!(smooth_vout(Some(v), 1.215), 1.215);
    }

    #[test]
    fn expected_hashrate_matches_measured_nerdqx() {
        // 4 x 985 MHz -> ~8.04 TH/s, what the stock unit measured.
        let total: f64 = (0..4).map(|_| NERDQX.expected_chip_ghs(985.0)).sum();
        assert!((total - 8037.6).abs() < 1.0);
    }
}
