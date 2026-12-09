//! The tuners' glue, ported from the NerdQX firmware's
//! `main/tuner/auto_tuner.cpp` (ESP-Miner-NerdQAxePlus 1.1.1-console) and
//! run on the host for every board with a [`BoardProfile`] (NerdQX,
//! NerdQAxe++ Rev 6.1).
//!
//! Each board runs its own model's tuner and no other
//! ([`BoardProfile::tuner`]): a NerdQX the NerdQX tuner ([`Core`]), a
//! NerdQAxe++ the NerdQAxe++ tuner ([`ThermalTuner`]). Fans, the manual
//! point and version rolling work the same for both. What follows describes
//! the NerdQX path; the NerdQAxe++ path hands the tuner its readings every
//! tick and carries out the whole-board clock and voltage writes it asks
//! for (see [`super::thermal`]).
//!
//! Every 2 s it builds a [`Sample`] from the board's telemetry (per-chip
//! valid and hardware-error rates from ASIC registers 0x90/0x4C, hottest
//! chip, VR temperature, fan duty, input power from the TPS53647, regulator
//! current and measured core rail), hands it to the core, and applies the
//! point the core asks for in the firmware's order:
//!
//! 1. voltage up first (or re-asserted when nothing else changes),
//! 2. the chip clocks, one chip at a time,
//! 3. voltage down last, and only when every clock write landed.
//!
//! Version rolling follows each chip's clock (vr2): written in the same
//! tick as any clock change, only when it moves by more than 0.5%.
//!
//! Disabling the tuner (or the tuner turning itself off after repeated
//! emergencies) restores the board's manual point, ordered the same way.
//!
//! Persisted per board in `<MUJINA_STATE_DIR>/mujina-tuner.json`: the
//! enabled flag, the tuner settings, the fan settings (firmware PID or
//! manual duty), the manual point, version rolling, and the last proven
//! point (written at most every 10 minutes, like the firmware's NVS write).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{self, Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use super::core::{Config, Core, MAX_CHIPS, Mode, Point, Sample};
use super::thermal::{
    self, PersistEvent, ThermalMode, ThermalTuneConfig, ThermalTunePatch, ThermalTuneStatus,
    ThermalTuner, TickInput, TuneBoard, TuneLimits,
};
use crate::api::commands::{BoardCommand, FanControlUpdate};
use crate::api::registry::BoardRegistry;
use crate::api_client::types::{BoardTelemetry, MinerTelemetry};
use crate::board::fan_control::FanPid;
use crate::board::profile::{self, BoardProfile, TunerKind, VR_FLOOR_HZ};
use crate::tracing::prelude::*;

/// Firmware tick (`POLL_RATE`).
pub const TICK: Duration = Duration::from_secs(2);
/// Last proven point: written at most this often (the firmware's NVS rate).
const PERSIST_EVERY: Duration = Duration::from_secs(600);
/// Measured core rail above which the board counts as powered.
const RAIL_UP_MIN_V: f32 = 0.3;

// =============================================================================
//  Settings
// =============================================================================

/// Validate tuner settings with the firmware's ranges
/// (`handler_v2_settings.cpp`): clocks inside the board's range, voltages
/// inside its envelope, fan cap 25-100 %, chip limit 50 C to 3 C under the
/// overheat latch (the firmware page's rule), power cap 30 W to the board's
/// `maxPin`. The firmware clamps; the API refuses instead and says why.
pub fn validate_config(p: &BoardProfile, c: &Config) -> Result<(), String> {
    let lim = p.limits();
    let min = p.min_freq_mhz as u16;
    let f = min..=lim.abs_max_freq;
    if !f.contains(&c.freq_min) || !f.contains(&c.freq_max) {
        return Err(format!(
            "clock range must be inside {min}-{} MHz",
            lim.abs_max_freq
        ));
    }
    if c.freq_min > c.freq_max {
        return Err("minimum clock is above the maximum".into());
    }
    let v = lim.abs_min_mv..=lim.abs_max_mv;
    if !v.contains(&c.volt_min) || !v.contains(&c.volt_max) {
        return Err(format!(
            "voltage range must be inside {}-{} mV",
            lim.abs_min_mv, lim.abs_max_mv
        ));
    }
    if c.volt_min > c.volt_max {
        return Err("minimum voltage is above the maximum".into());
    }
    if !(25..=100).contains(&c.fan_cap) {
        return Err("fan cap must be 25-100%".into());
    }
    let max_t = p.max_temp_limit_c();
    if !(50..=max_t).contains(&c.temp_limit) {
        return Err(format!(
            "chip limit must be 50-{max_t} C (at least 3 C under the {} C shutdown)",
            p.overheat_asic_c
        ));
    }
    if !(30..=p.max_pin_w).contains(&c.power_cap) {
        return Err(format!("power cap must be 30-{} W", p.max_pin_w));
    }
    Ok(())
}

/// Tuner settings for a board seen for the first time.
pub fn default_config(p: &BoardProfile) -> Config {
    Config {
        enabled: p.tuner_enabled,
        mode: Mode::Hashrate,
        freq_min: p.tuner_freq.0,
        freq_max: p.tuner_freq.1,
        volt_min: p.tuner_volt.0,
        volt_max: p.tuner_volt.1,
        fan_cap: p.tuner_fan_cap,
        temp_limit: p.tuner_temp_limit,
        power_cap: p.tuner_power_cap,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum FanMode {
    /// The firmware's fan PID, holding `target_c` on max(hottest chip, VR).
    #[default]
    Pid,
    /// Fixed duty.
    Manual,
}

/// How the regulator fan runs (the firmware's channel-1 fan mode).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VrFanMode {
    /// At the ASIC fan's duty; the ASIC PID then holds its target on
    /// max(hottest chip, VR). The firmware's default.
    #[default]
    Linked,
    /// Its own PID on the regulator's temperature.
    Pid,
    /// Fixed duty.
    Manual,
}

/// The regulator fan's settings (the firmware's `fans[1]`). Defaults: the
/// firmware's channel-1 PID, 65 C, P 6.00, I 0.10, D 10.00.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct VrFanSettings {
    pub mode: VrFanMode,
    /// PID: regulator temperature the fan holds, C.
    pub target_c: f32,
    pub p: f32,
    pub i: f32,
    pub d: f32,
    /// Manual duty, %.
    pub manual_percent: u8,
}

impl Default for VrFanSettings {
    fn default() -> Self {
        Self {
            mode: VrFanMode::Linked,
            target_c: 65.0,
            p: 6.0,
            i: 0.1,
            d: 10.0,
            manual_percent: 100,
        }
    }
}

impl VrFanSettings {
    pub fn validate(&self) -> Result<(), String> {
        if !(40.0..=75.0).contains(&self.target_c) {
            return Err("regulator fan target must be 40-75 C".into());
        }
        for (name, g) in [("P", self.p), ("I", self.i), ("D", self.d)] {
            if !(0.0..=100.0).contains(&g) {
                return Err(format!("regulator fan PID {name} must be 0-100"));
            }
        }
        if !(10..=100).contains(&self.manual_percent) {
            return Err("regulator fan manual duty must be 10-100%".into());
        }
        Ok(())
    }

    /// `None` = linked.
    pub fn to_update(&self) -> Option<FanControlUpdate> {
        match self.mode {
            VrFanMode::Linked => None,
            VrFanMode::Pid => Some(FanControlUpdate {
                auto: true,
                pid: Some(FanPid {
                    target_c: self.target_c,
                    p: (self.p * 100.0).round() as u16,
                    i: (self.i * 100.0).round() as u16,
                    d: (self.d * 100.0).round() as u16,
                }),
                ..Default::default()
            }),
            VrFanMode::Manual => Some(FanControlUpdate {
                auto: false,
                percent: Some(self.manual_percent),
                ..Default::default()
            }),
        }
    }
}

/// Fan settings, saved with the tuner (the firmware's `fans[]` settings):
/// the ASIC fan, and the regulator fan (linked to it unless set otherwise).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct FanSettings {
    pub mode: FanMode,
    /// PID: temperature the fans hold, C.
    pub target_c: f32,
    /// PID gains in the firmware's displayed units (P 6.00 = 600 stored).
    pub p: f32,
    pub i: f32,
    pub d: f32,
    /// Manual duty, %.
    pub manual_percent: u8,
    /// The regulator fan (saved files from before it existed read as
    /// linked).
    #[serde(default)]
    pub vr: VrFanSettings,
}

impl FanSettings {
    /// The board's PID defaults, with the target from the environment if
    /// one is set.
    pub fn for_profile(p: &BoardProfile, target_c: Option<f32>) -> Self {
        let pid = p.fan_pid;
        let target_c = target_c.unwrap_or(pid.target_c);
        Self {
            mode: FanMode::Pid,
            target_c,
            p: pid.p as f32 / 100.0,
            i: pid.i as f32 / 100.0,
            d: pid.d as f32 / 100.0,
            manual_percent: 100,
            vr: VrFanSettings::default(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        self.vr.validate()?;
        if !(40.0..=75.0).contains(&self.target_c) {
            return Err("fan target must be 40-75 C".into());
        }
        for (name, g) in [("P", self.p), ("I", self.i), ("D", self.d)] {
            if !(0.0..=100.0).contains(&g) {
                return Err(format!("PID {name} must be 0-100"));
            }
        }
        if !(10..=100).contains(&self.manual_percent) {
            return Err("manual fan duty must be 10-100%".into());
        }
        Ok(())
    }

    pub fn to_update(&self) -> FanControlUpdate {
        match self.mode {
            FanMode::Pid => FanControlUpdate {
                auto: true,
                pid: Some(FanPid {
                    target_c: self.target_c,
                    p: (self.p * 100.0).round() as u16,
                    i: (self.i * 100.0).round() as u16,
                    d: (self.d * 100.0).round() as u16,
                }),
                ..Default::default()
            },
            FanMode::Manual => FanControlUpdate {
                auto: false,
                percent: Some(self.manual_percent),
                ..Default::default()
            },
        }
    }
}

/// The point the board runs while the tuner is off (the firmware's manual
/// frequency and core voltage).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ManualPoint {
    pub frequency_mhz: f32,
    pub core_voltage_mv: u16,
}

impl ManualPoint {
    /// The firmware's default point for the board.
    pub fn default_for(p: &BoardProfile) -> Self {
        Self {
            frequency_mhz: p.default_mhz,
            core_voltage_mv: p.default_mv,
        }
    }

    pub fn validate(&self, p: &BoardProfile) -> Result<(), String> {
        let lim = p.limits();
        if !(p.min_freq_mhz..=lim.abs_max_freq as f32).contains(&self.frequency_mhz) {
            return Err(format!(
                "manual clock must be {}-{} MHz",
                p.min_freq_mhz, lim.abs_max_freq
            ));
        }
        if !(lim.abs_min_mv..=lim.abs_max_mv).contains(&self.core_voltage_mv) {
            return Err(format!(
                "manual voltage must be {}-{} mV",
                lim.abs_min_mv, lim.abs_max_mv
            ));
        }
        Ok(())
    }
}

/// Version-rolling setting (the firmware's "VR frequency": hash counting
/// number, register 0x10), saved per board. As in vr2: with `auto` on, each
/// chip runs `hz` scaled by its own clock against the board's default
/// clock; either way the value stays between 1 kHz and the job-interval
/// cap (the 16-bit version field must not wrap inside two jobs).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct VersionRolling {
    /// Follow each chip's clock (vr2 `vrFrequencyAuto`, default on).
    pub auto: bool,
    /// Hz: the value at the board's default clock (auto), or for every
    /// chip (fixed).
    pub hz: u32,
}

impl VersionRolling {
    /// The firmware's default for the board: auto, at its default value.
    pub fn default_for(p: &BoardProfile) -> Self {
        Self {
            auto: true,
            hz: p.vr_default_hz,
        }
    }

    pub fn validate(&self, p: &BoardProfile) -> Result<(), String> {
        let range = VR_FLOOR_HZ..=p.vr_cap_hz();
        if !range.contains(&self.hz) {
            return Err(format!(
                "version-rolling frequency must be {}-{} Hz",
                range.start(),
                range.end()
            ));
        }
        Ok(())
    }

    /// What a chip at `mhz` should get, Hz.
    pub fn hz_at(&self, p: &BoardProfile, mhz: f32) -> u32 {
        p.vr_hz_for(self.hz, self.auto, mhz)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct VrPatch {
    pub auto: Option<bool>,
    pub hz: Option<u32>,
}

/// Request body for `PATCH /boards/{name}/tuner`. Every field optional; the
/// result is validated as a whole and refused (400) if any part is out of
/// range, leaving everything unchanged.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct TunerPatch {
    pub enabled: Option<bool>,
    pub mode: Option<Mode>,
    pub freq_min: Option<u16>,
    pub freq_max: Option<u16>,
    pub volt_min: Option<u16>,
    pub volt_max: Option<u16>,
    pub fan_cap: Option<u8>,
    pub temp_limit: Option<u8>,
    pub power_cap: Option<u16>,
    pub fan: Option<FanPatch>,
    pub manual: Option<ManualPatch>,
    pub version_rolling: Option<VrPatch>,
    /// NerdQAxe++ tuner settings (NerdQAxe++ boards only; the fields above
    /// from `mode` to `power_cap` are the NerdQX tuner's, NerdQX only).
    /// Its `enabled` is the same switch as the top-level one.
    pub thermal: Option<ThermalTunePatch>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct FanPatch {
    pub mode: Option<FanMode>,
    pub target_c: Option<f32>,
    pub p: Option<f32>,
    pub i: Option<f32>,
    pub d: Option<f32>,
    pub manual_percent: Option<u8>,
    /// The regulator fan.
    pub vr: Option<VrFanPatch>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct VrFanPatch {
    pub mode: Option<VrFanMode>,
    pub target_c: Option<f32>,
    pub p: Option<f32>,
    pub i: Option<f32>,
    pub d: Option<f32>,
    pub manual_percent: Option<u8>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct ManualPatch {
    pub frequency_mhz: Option<f32>,
    pub core_voltage_mv: Option<u16>,
}

impl TunerPatch {
    fn touches_config(&self) -> bool {
        self.mode.is_some()
            || self.freq_min.is_some()
            || self.freq_max.is_some()
            || self.volt_min.is_some()
            || self.volt_max.is_some()
            || self.fan_cap.is_some()
            || self.temp_limit.is_some()
            || self.power_cap.is_some()
    }

    /// `cfg` with this patch applied (enabled untouched), validated.
    pub fn config(&self, p: &BoardProfile, cfg: &Config) -> Result<Config, String> {
        let mut c = *cfg;
        if let Some(v) = self.mode {
            c.mode = v;
        }
        if let Some(v) = self.freq_min {
            c.freq_min = v;
        }
        if let Some(v) = self.freq_max {
            c.freq_max = v;
        }
        if let Some(v) = self.volt_min {
            c.volt_min = v;
        }
        if let Some(v) = self.volt_max {
            c.volt_max = v;
        }
        if let Some(v) = self.fan_cap {
            c.fan_cap = v;
        }
        if let Some(v) = self.temp_limit {
            c.temp_limit = v;
        }
        if let Some(v) = self.power_cap {
            c.power_cap = v;
        }
        validate_config(p, &c)?;
        Ok(c)
    }

    pub fn fan(&self, fan: &FanSettings) -> Result<FanSettings, String> {
        let mut f = *fan;
        if let Some(p) = &self.fan {
            if let Some(v) = p.mode {
                f.mode = v;
            }
            if let Some(v) = p.target_c {
                f.target_c = v;
            }
            if let Some(v) = p.p {
                f.p = v;
            }
            if let Some(v) = p.i {
                f.i = v;
            }
            if let Some(v) = p.d {
                f.d = v;
            }
            if let Some(v) = p.manual_percent {
                f.manual_percent = v;
            }
            if let Some(q) = &p.vr {
                let r = &mut f.vr;
                if let Some(v) = q.mode {
                    r.mode = v;
                }
                if let Some(v) = q.target_c {
                    r.target_c = v;
                }
                if let Some(v) = q.p {
                    r.p = v;
                }
                if let Some(v) = q.i {
                    r.i = v;
                }
                if let Some(v) = q.d {
                    r.d = v;
                }
                if let Some(v) = q.manual_percent {
                    r.manual_percent = v;
                }
            }
        }
        f.validate()?;
        Ok(f)
    }

    pub fn version_rolling(
        &self,
        p: &BoardProfile,
        v: &VersionRolling,
    ) -> Result<VersionRolling, String> {
        let mut out = *v;
        if let Some(patch) = &self.version_rolling {
            if let Some(a) = patch.auto {
                out.auto = a;
            }
            if let Some(hz) = patch.hz {
                out.hz = hz;
            }
        }
        out.validate(p)?;
        Ok(out)
    }

    pub fn manual(&self, p: &BoardProfile, m: &ManualPoint) -> Result<ManualPoint, String> {
        let mut out = *m;
        if let Some(patch) = &self.manual {
            if let Some(v) = patch.frequency_mhz {
                out.frequency_mhz = v;
            }
            if let Some(v) = patch.core_voltage_mv {
                out.core_voltage_mv = v;
            }
        }
        out.validate(p)?;
        Ok(out)
    }
}

// =============================================================================
//  Environment
// =============================================================================

/// Environment defaults. They only seed a board the tuner hasn't seen;
/// after that the board's saved settings win.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TunerEnv {
    /// `MUJINA_TUNER_MODE`: hashrate | efficiency | off. `None` = the
    /// board's default (on in hashrate mode for the NerdQX, off for the
    /// NerdQAxe++).
    pub mode: Option<Mode>,
    pub start_enabled: Option<bool>,
    /// `MUJINA_FAN_TARGET_C`; `None` = the board's PID default.
    pub fan_target_c: Option<f32>,
    /// `MUJINA_THERMAL_TUNE` / `MUJINA_THERMAL_TARGET_C`: the NerdQAxe++
    /// tuner's mode and target for a board it hasn't seen. `None` (unset
    /// or `off`) = off until switched on.
    pub thermal: Option<ThermalTuneConfig>,
}

impl TunerEnv {
    pub fn from_env() -> Self {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
        Self {
            thermal: ThermalTuneConfig::from_env(),
            ..Self::from_values(
                var("MUJINA_TUNER_MODE").as_deref(),
                var("MUJINA_FAN_TARGET_C").as_deref(),
            )
        }
    }

    pub fn from_values(mode: Option<&str>, fan_target: Option<&str>) -> Self {
        let (mode, start_enabled) = match mode.map(|m| m.trim().to_ascii_lowercase()) {
            None => (None, None),
            Some(m) => match m.as_str() {
                "off" | "0" | "false" | "no" | "disabled" => (None, Some(false)),
                "hashrate" | "max" => (Some(Mode::Hashrate), Some(true)),
                "efficiency" | "eff" => (Some(Mode::Efficiency), Some(true)),
                other => {
                    warn!(
                        value = other,
                        "MUJINA_TUNER_MODE not recognized; using each board's default"
                    );
                    (None, None)
                }
            },
        };
        let fan_target_c = fan_target
            .map(str::trim)
            .and_then(|t| match t.parse::<f32>() {
                Ok(c) if (40.0..=75.0).contains(&c) => Some(c),
                _ => {
                    warn!(
                        value = t,
                        "MUJINA_FAN_TARGET_C must be 40-75; using each board's default"
                    );
                    None
                }
            });
        Self {
            mode,
            start_enabled,
            fan_target_c,
            thermal: None,
        }
    }

    fn config(&self, p: &BoardProfile) -> Config {
        let mut c = default_config(p);
        if let Some(m) = self.mode {
            c.mode = m;
        }
        if let Some(e) = self.start_enabled {
            c.enabled = e;
        }
        c
    }
}

// =============================================================================
//  Persistence
// =============================================================================

/// What survives a restart, per board serial.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedBoard {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Tuner settings saved from the dashboard (`enabled` inside is ignored).
    #[serde(default)]
    pub settings: Option<Config>,
    #[serde(default)]
    pub fan: Option<FanSettings>,
    #[serde(default)]
    pub manual: Option<ManualPoint>,
    /// Kept as raw JSON so a value saved by an older build (a different
    /// shape) is skipped rather than making the whole file unreadable.
    #[serde(default)]
    pub version_rolling: Option<serde_json::Value>,
    #[serde(default)]
    pub last_good: Option<SavedPoint>,
}

impl SavedBoard {
    /// The saved version-rolling setting, if it is one this build reads.
    pub fn version_rolling(&self) -> Option<VersionRolling> {
        self.version_rolling
            .clone()
            .and_then(|v| serde_json::from_value(v).ok())
    }
}

/// A point as saved: base, voltage and per-chip trims.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SavedPoint {
    pub base_mhz: f32,
    pub voltage_mv: u16,
    pub trims_mhz: Vec<f32>,
}

impl SavedPoint {
    fn from_point(p: &Point, n: usize) -> Self {
        Self {
            base_mhz: p.base,
            voltage_mv: p.mv,
            trims_mhz: p.trim[..n.min(MAX_CHIPS)].to_vec(),
        }
    }
    fn to_point(&self) -> Point {
        let mut p = Point {
            base: self.base_mhz,
            mv: self.voltage_mv,
            ..Default::default()
        };
        for (i, t) in self.trims_mhz.iter().take(MAX_CHIPS).enumerate() {
            p.trim[i] = *t;
        }
        p
    }
}

/// `<MUJINA_STATE_DIR>/mujina-tuner.json`. The first time, the file the
/// NerdQX-only builds kept (`mujina-nerdqx-tuner.json`) is copied over, so
/// learned points and settings carry across.
pub fn default_state_path() -> PathBuf {
    let dir = crate::config::state_dir();
    let path = dir.join("mujina-tuner.json");
    let old = dir.join("mujina-nerdqx-tuner.json");
    if !path.exists() && old.exists() {
        match std::fs::copy(&old, &path) {
            Ok(_) => info!(from = %old.display(), to = %path.display(), "Tuner state carried over"),
            Err(e) => warn!(error = %e, "Could not carry the old tuner state over"),
        }
    }
    path
}

fn load_saved(path: &std::path::Path) -> Result<HashMap<String, SavedBoard>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn save_board(path: &std::path::Path, key: &str, update: impl FnOnce(&mut SavedBoard)) {
    let mut all = match load_saved(path) {
        Ok(all) => all,
        Err(e) => {
            error!(error = %e, "Tuner state file unreadable; not overwriting it. Fix or remove it.");
            return;
        }
    };
    update(all.entry(key.to_string()).or_default());
    let Ok(bytes) = serde_json::to_vec_pretty(&all) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    let written = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()
    })();
    if let Err(e) = written {
        warn!(error = %e, path = %tmp.display(), "Failed to write tuner state");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        warn!(error = %e, path = %path.display(), "Failed to commit tuner state");
    }
}

// =============================================================================
//  Status (the firmware's statusJson / settingsJson / boardLimitsJson)
// =============================================================================

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TunerChip {
    pub index: usize,
    pub freq_mhz: f32,
    pub trim_mhz: f32,
    /// Valid hashrate / expected at this chip's clock (last window).
    pub ratio: f32,
    /// Hardware errors / (valid + errors) x 100 (last window).
    pub err_pct: f32,
    /// 0 stable, 1 marginal, 2 unstable.
    pub status: u8,
    /// Version-rolling frequency the chip reports running, Hz.
    pub vr_hz: Option<u32>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TunerWindow {
    pub fan_pct: f32,
    pub power_w: f32,
    pub temp_c: f32,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TunerEvent {
    pub ago_s: u32,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TunerThresholds {
    pub settle_s: u32,
    pub measure_s: u32,
    pub warmup_s: u32,
    pub unstable_ratio: f32,
    pub unstable_err_pct: f32,
    pub marginal_ratio: f32,
    pub marginal_err_pct: f32,
    pub trim_min_mhz: f32,
    pub trim_max_mhz: f32,
    pub step_base_mhz: f32,
    pub step_trim_mhz: f32,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TunerBoardLimits {
    pub model: String,
    pub abs_max_frequency_mhz: u16,
    pub min_frequency_mhz: u16,
    pub abs_min_core_voltage_mv: u16,
    pub abs_max_core_voltage_mv: u16,
    pub vr_trip_a: f32,
    pub vr_temp_limit_c: u8,
    pub max_power_w: u16,
    pub max_temp_limit_c: u8,
    pub overheat_asic_c: f32,
    pub overheat_vr_c: f32,
    pub asic_count: usize,
    pub small_core_count: u16,
}

/// `GET /boards/{name}/tuner`: the parts every board has, plus its own
/// tuner's view (`kind` says which).
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TunerStatus {
    pub board: String,
    /// The tuner this board runs: `nerdqx` (the NerdQX fields, flattened
    /// in) or `nerdqaxe` (`thermal`).
    pub kind: TunerKind,
    pub enabled: bool,
    #[serde(flatten)]
    pub nerdqx: Option<NerdqxTunerStatus>,
    /// The NerdQAxe++ tuner (NerdQAxe++ boards only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thermal: Option<ThermalTuneStatus>,
    pub fan: FanSettings,
    pub manual: ManualPoint,
    pub version_rolling: VersionRollingStatus,
    pub presets: TunerPresets,
    pub limits: TunerBoardLimits,
}

/// The NerdQX tuner's view (NerdQX boards only).
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct NerdqxTunerStatus {
    pub mode: Mode,
    /// off, waiting, warmup, settling, measuring, paused.
    pub state: String,
    pub phase_remaining_s: u32,
    pub base_mhz: f32,
    pub voltage_mv: u16,
    pub voltage_measured_mv: Option<u16>,
    pub holds: i32,
    pub plateau_mhz: f32,
    pub rail_limited: bool,
    /// What stopped the last step, in the firmware's words.
    pub blocker: String,
    pub auto_disabled: bool,
    pub window: TunerWindow,
    pub chips: Vec<TunerChip>,
    pub last_good: Option<SavedPoint>,
    /// Newest first.
    pub events: Vec<TunerEvent>,
    pub thresholds: TunerThresholds,
    pub settings: Config,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct VersionRollingStatus {
    /// Follows each chip's clock.
    pub auto: bool,
    /// The value at `reference_mhz` (auto), or for every chip (fixed).
    pub hz: u32,
    /// The board's default clock.
    pub reference_mhz: f32,
    /// The firmware's default for the board.
    pub default_hz: u32,
    pub min_hz: u32,
    /// The job-interval cap.
    pub max_hz: u32,
    pub job_interval_ms: u32,
}

/// The firmware's manual presets for the board.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct TunerPresets {
    pub default: ManualPoint,
    pub eco: ManualPoint,
}

// =============================================================================
//  Board access
// =============================================================================

/// Board writes over the board's command channel.
struct CommandBoard<'a> {
    name: &'a str,
    sender: &'a mpsc::Sender<BoardCommand>,
}

impl CommandBoard<'_> {
    async fn dispatch(
        &self,
        what: &str,
        make: impl FnOnce(oneshot::Sender<anyhow::Result<()>>) -> BoardCommand,
    ) -> bool {
        let (tx, rx) = oneshot::channel();
        match time::timeout(Duration::from_secs(5), self.sender.send(make(tx))).await {
            Ok(Ok(())) => {}
            _ => {
                warn!(board = %self.name, what, "tuner: board command channel unavailable");
                return false;
            }
        }
        // A request during chain bring-up waits for all of it; give it room.
        match time::timeout(Duration::from_secs(45), rx).await {
            Ok(Ok(Ok(()))) => true,
            Ok(Ok(Err(e))) => {
                warn!(board = %self.name, what, error = %e, "tuner: board rejected write");
                false
            }
            _ => {
                warn!(board = %self.name, what, "tuner: no reply from board");
                false
            }
        }
    }

    async fn set_voltage(&self, millivolts: u16) -> bool {
        self.dispatch("core voltage", |reply| BoardCommand::SetCoreVoltage {
            millivolts,
            reply,
        })
        .await
    }

    async fn set_frequency(&self, mhz: f32) -> bool {
        self.dispatch("frequency", |reply| BoardCommand::SetFrequency {
            mhz,
            reply,
        })
        .await
    }

    async fn set_chip_frequency(&self, chip: usize, mhz: f32) -> bool {
        self.dispatch("chip frequency", |reply| BoardCommand::SetChipFrequency {
            chip,
            mhz,
            reply,
        })
        .await
    }

    async fn set_version_rolling(&self, chip: Option<usize>, hz: u32) -> bool {
        self.dispatch("version rolling", |reply| BoardCommand::SetVersionRolling {
            chip,
            hz,
            reply,
        })
        .await
    }

    async fn apply_fan(&self, fan: &FanSettings) -> bool {
        let update = fan.to_update();
        let asic = self
            .dispatch("fan", |reply| BoardCommand::SetFanControl { update, reply })
            .await;
        let update = fan.vr.to_update();
        let vr = self
            .dispatch("regulator fan", |reply| BoardCommand::SetVrFanControl {
                update,
                reply,
            })
            .await;
        asic && vr
    }
}

fn clamp_chip_mhz(p: &BoardProfile, f: f32) -> f32 {
    f.clamp(p.min_freq_mhz, p.abs_max_freq_mhz)
}

/// Clocks each chip runs now as the board reports them (the PLL setting
/// nearest the request), falling back to `fallback`.
fn reported_freqs(board: Option<&BoardTelemetry>, fallback: &[f32; MAX_CHIPS]) -> [f32; MAX_CHIPS] {
    let mut f = *fallback;
    if let Some(b) = board {
        for a in &b.asics {
            if let Some(v) = f.get_mut(a.index as usize) {
                *v = a.frequency_mhz;
            }
        }
    }
    f
}

/// `AutoTuner::apply`: voltage up first, clocks one chip at a time, voltage
/// down last (only once every clock landed). `freqs` holds each chip's
/// commanded clock (the firmware's `m_chipFreq`) and is updated. Returns
/// what is running and whether every write landed.
#[allow(clippy::needless_range_loop)] // the firmware's per-chip loops
async fn apply(
    p: &BoardProfile,
    hw: &CommandBoard<'_>,
    cur: &Point,
    target: &Point,
    freqs: &mut [f32; MAX_CHIPS],
    n: usize,
) -> (Point, bool) {
    let mut actual = *cur;
    let clocks_change =
        (0..n).any(|i| (clamp_chip_mhz(p, target.base + target.trim[i]) - freqs[i]).abs() > 0.01);

    // 1. voltage up before any clock goes up (also a re-assert when nothing else changes)
    if target.mv > cur.mv || (target.mv == cur.mv && !clocks_change) {
        if !hw.set_voltage(target.mv).await {
            error!(
                board = hw.name,
                mv = target.mv,
                "tuner: voltage write failed, clocks left unchanged"
            );
            return (actual, false);
        }
        actual.mv = target.mv;
    }

    // 2. clocks, one chip at a time (each ramps in 6.25 MHz steps)
    let mut clocks_ok = true;
    for i in 0..n {
        let f = clamp_chip_mhz(p, target.base + target.trim[i]);
        if (f - freqs[i]).abs() > 0.01 {
            if hw.set_chip_frequency(i, f).await {
                freqs[i] = f;
            } else {
                error!(
                    board = hw.name,
                    chip = i,
                    mhz = f,
                    "tuner: chip clock write failed"
                );
                clocks_ok = false;
            }
        }
    }
    actual.base = target.base;
    for i in 0..n {
        actual.trim[i] = freqs[i] - target.base;
    }

    // 3. voltage down only after every clock came down
    let mut ok = clocks_ok;
    if target.mv < cur.mv {
        if !clocks_ok {
            error!(
                board = hw.name,
                mv = cur.mv,
                "tuner: keeping voltage, not every clock write landed"
            );
        } else if hw.set_voltage(target.mv).await {
            actual.mv = target.mv;
        } else {
            error!(
                board = hw.name,
                mv = target.mv,
                "tuner: voltage write failed"
            );
            ok = false;
        }
    }
    (actual, ok)
}

/// `AutoTuner::release` / the manual settings at start: one clock for every
/// chip (broadcast, so the board's reported clock follows), voltage ordered
/// around it.
async fn apply_manual(hw: &CommandBoard<'_>, manual: &ManualPoint, cur_mv: Option<u16>) -> bool {
    let up = cur_mv.is_none_or(|mv| manual.core_voltage_mv >= mv);
    let mut ok = true;
    if up {
        ok &= hw.set_voltage(manual.core_voltage_mv).await;
    }
    if ok {
        ok &= hw.set_frequency(manual.frequency_mhz).await;
    }
    if !up && ok {
        ok &= hw.set_voltage(manual.core_voltage_mv).await;
    }
    ok
}

/// The board's broadcast clock (what the last chain-wide write asked for).
fn board_clock(p: &BoardProfile, board: &BoardTelemetry) -> f32 {
    board
        .frequency_mhz
        .or_else(|| board.asics.first().map(|a| a.frequency_mhz))
        .unwrap_or(p.default_mhz)
}

/// `AutoTuner::running`: base = the board clock, trims = each chip's
/// commanded offset from it.
fn running(p: &BoardProfile, board: &BoardTelemetry, chip_req: &[f32; MAX_CHIPS]) -> Point {
    let mut p = Point {
        base: board_clock(p, board),
        mv: board.core_setpoint_mv.unwrap_or(p.default_mv),
        ..Default::default()
    };
    for (t, f) in p.trim.iter_mut().zip(chip_req) {
        *t = f - p.base;
    }
    p
}

/// The core's input for one board this tick (`AutoTuner::tick`).
pub fn sample(board: &BoardTelemetry, telemetry: &MinerTelemetry, t: f32) -> Sample {
    let temp = |name: &str| {
        board
            .temperatures
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.temperature)
            .map(|c| c.as_degrees_c())
    };
    let power = |name: &str| board.powers.iter().find(|p| p.name == name);
    let core = power("core");
    let vout = core.and_then(|p| p.voltage_v).unwrap_or(0.0);
    let mut s = Sample {
        t,
        n_chips: board.asics.len().min(MAX_CHIPS),
        vr_temp: temp("vr").unwrap_or(0.0),
        pin: power("input").and_then(|p| p.power_w).unwrap_or(0.0),
        iout: core.and_then(|p| p.current_a).unwrap_or(0.0),
        vout,
        ..Default::default()
    };
    let mut hottest = temp("asic").unwrap_or(0.0);
    let mut total = 0.0;
    for a in &board.asics {
        let i = a.index as usize;
        if i >= MAX_CHIPS {
            continue;
        }
        s.hash[i] = a.hashrate_ghs.unwrap_or(0.0) as f32;
        s.err[i] = a.error_ghs.unwrap_or(0.0) as f32;
        total += s.hash[i];
        if let Some(c) = a.temperature_c {
            hottest = hottest.max(c);
        }
    }
    s.chip_temp_max = hottest;
    // The fan cap is on the ASIC fan: the regulator fan, when it runs on
    // its own, answers to the regulator's heat (the VR limit covers that).
    let duty = |f: &crate::api_client::types::Fan| f.target_percent.or(f.percent);
    s.fan_pct = board
        .fans
        .iter()
        .find(|f| f.role.as_deref() == Some("asic"))
        .and_then(duty)
        .or_else(|| board.fans.iter().filter_map(duty).max())
        .unwrap_or(0) as f32;
    // Any fault means hands off: paused, no work, a thread down, the rail
    // dropped (overheat or regulator fault), or no hashrate yet.
    let pool_has_work = telemetry.sources.iter().any(|s| s.difficulty.is_some());
    s.hashing = !telemetry.paused
        && pool_has_work
        && !board.threads.is_empty()
        && board.threads.iter().all(|t| t.is_active)
        && vout > RAIL_UP_MIN_V
        && total > 0.0;
    s
}

// =============================================================================
//  Driver
// =============================================================================

/// A PATCH or reset from the API, answered by the driver.
pub enum TunerRequest {
    Patch {
        board: String,
        patch: TunerPatch,
        /// `None` = no such board; `Err` = refused (the reason).
        reply: oneshot::Sender<Option<Result<TunerStatus, String>>>,
    },
    Reset {
        board: String,
        reply: oneshot::Sender<Option<Result<TunerStatus, String>>>,
    },
}

/// What the API sees of the tuner.
pub struct TunerShared {
    pub env: TunerEnv,
    pub state_file: PathBuf,
    /// The NerdQAxe++ tuner's state (`mujina-thermal-tune.json`).
    pub thermal_state_file: PathBuf,
    /// Latest status per board name, refreshed every tick.
    pub status: Mutex<HashMap<String, TunerStatus>>,
    pub requests: mpsc::Sender<TunerRequest>,
}

impl TunerShared {
    /// Whether this tuner drives boards of `model`.
    pub fn owns(&self, model: &str) -> bool {
        profile::for_model(model).is_some()
    }

    /// Whether the tuner is enabled for board `name` (manual tuning through
    /// `/tuning` is refused while it is).
    pub fn enabled_for(&self, name: &str) -> bool {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_some_and(|s| s.enabled)
    }
}

pub type SharedTuner = Arc<TunerShared>;

pub fn shared(env: TunerEnv) -> (SharedTuner, mpsc::Receiver<TunerRequest>) {
    shared_with_state(env, default_state_path())
}

/// With `state_file` for the NerdQX tuner and its `mujina-thermal-tune.json`
/// sibling for the NerdQAxe++ tuner.
pub fn shared_with_state(
    env: TunerEnv,
    state_file: PathBuf,
) -> (SharedTuner, mpsc::Receiver<TunerRequest>) {
    let (tx, rx) = mpsc::channel(8);
    let thermal_state_file = state_file.with_file_name("mujina-thermal-tune.json");
    (
        Arc::new(TunerShared {
            env,
            state_file,
            thermal_state_file,
            status: Mutex::new(HashMap::new()),
            requests: tx,
        }),
        rx,
    )
}

/// One board under the tuner (`AutoTuner`'s members).
struct Driven {
    profile: &'static BoardProfile,
    name: String,
    key: String,
    sender: mpsc::Sender<BoardCommand>,
    core: Core,
    fan: FanSettings,
    manual: ManualPoint,
    /// The tuner holds the clocks (enabled, or a release still pending).
    owns: bool,
    /// `begin()` done for this enable.
    begun: bool,
    last_persist: Option<Instant>,
    /// Latest telemetry, for status and writes.
    board: Option<BoardTelemetry>,
    /// Each chip's commanded clock (the firmware's `m_chipFreq`): the
    /// request, not the PLL setting nearest it that the board reports.
    chip_req: [f32; MAX_CHIPS],
    version_rolling: VersionRolling,
    /// Version-rolling frequency last written to each chip (`None` =
    /// not written since adoption).
    vr_sent: [Option<u32>; MAX_CHIPS],
    /// After a refused write, don't retry before this.
    vr_retry_at: Option<Instant>,
    /// The NerdQAxe++ tuner (NerdQAxe++ boards only; `core` is idle then).
    thermal: Option<ThermalTuner>,
    /// Its state file (`mujina-thermal-tune.json`).
    thermal_file: PathBuf,
    /// Each chip's clock trim on the board now, MHz under the board clock
    /// (the NerdQAxe++ tuner's weak-chip trim). A board-wide clock write
    /// resets every chip, so these are written again after one.
    trims_hw: [u8; MAX_CHIPS],
    /// When the NerdQAxe++ tuner's point table was last saved.
    table_saved: Option<Instant>,
}

/// The NerdQAxe++ tuner's point table, beside its state file.
fn table_file(thermal_file: &Path) -> PathBuf {
    thermal_file.with_file_name("mujina-tune-table.json")
}

/// How often a changed point table is written.
const TABLE_SAVE_EVERY: Duration = Duration::from_secs(600);
/// A trimmed chip reported this far off its trimmed clock is written again
/// (the PLL lands within a few MHz of a request).
const TRIM_DRIFT_MHZ: f32 = 8.0;

/// Milliseconds on the NerdQAxe++ tuner's clock for driver time `t`.
fn ms(t: f32) -> u64 {
    (t.max(0.0) as f64 * 1000.0) as u64
}

/// The NerdQAxe++ tuner's writes: whole-board clock and core voltage. A
/// clock write sets every chip's commanded clock, so version rolling
/// follows it.
struct ThermalHw<'a> {
    hw: CommandBoard<'a>,
    chip_req: &'a mut [f32; MAX_CHIPS],
    trims: &'a mut [u8; MAX_CHIPS],
    /// Chips on the board (a trim names one of them).
    chips: usize,
}

impl ThermalHw<'_> {
    /// The board clock: a chip's request plus its trim.
    fn board_mhz(&self) -> f32 {
        self.chip_req[0] + self.trims[0] as f32
    }

    /// Write a trimmed chip's clock (board clock minus its trim).
    async fn write_trim(&mut self, chip: usize, board_mhz: f32) -> bool {
        let mhz = board_mhz - self.trims[chip] as f32;
        let ok = self.hw.set_chip_frequency(chip, mhz).await;
        if ok {
            self.chip_req[chip] = mhz;
        }
        ok
    }
}

#[async_trait::async_trait]
impl TuneBoard for ThermalHw<'_> {
    async fn set_voltage(&mut self, millivolts: u16) -> bool {
        self.hw.set_voltage(millivolts).await
    }
    async fn set_frequency(&mut self, mhz: u16) -> bool {
        let ok = self.hw.set_frequency(mhz as f32).await;
        if ok {
            *self.chip_req = [mhz as f32; MAX_CHIPS];
            // the board write put every chip on the new clock: the trims
            // go back on (as the chip thread does)
            for c in 0..self.chips.min(MAX_CHIPS) {
                if self.trims[c] > 0 && !self.write_trim(c, mhz as f32).await {
                    warn!(board = %self.hw.name, chip = c, trim = self.trims[c],
                        "chip clock trim not re-applied after a clock change; the chip runs the board clock");
                    self.trims[c] = 0;
                }
            }
        }
        ok
    }
    async fn set_chip_trim(&mut self, chip: u8, below_mhz: u16) -> bool {
        let c = chip as usize;
        if c >= self.chips.min(MAX_CHIPS) || below_mhz > u8::MAX as u16 {
            return false;
        }
        let board = self.board_mhz();
        let old = self.trims[c];
        self.trims[c] = below_mhz as u8;
        if self.write_trim(c, board).await {
            true
        } else {
            self.trims[c] = old;
            false
        }
    }
}

/// Chips on the board: its chip count, else the chips it reports.
fn board_chips(board: &BoardTelemetry) -> usize {
    board
        .chip_count
        .map(|n| n as usize)
        .filter(|n| *n > 0)
        .unwrap_or(board.asics.len())
}

/// The NerdQAxe++ tuner's readings for one tick.
pub fn thermal_input(board: &BoardTelemetry, telemetry: &MinerTelemetry, now_ms: u64) -> TickInput {
    let temp = |name: &str| {
        board
            .temperatures
            .iter()
            .find(|t| t.name == name)
            .and_then(|t| t.temperature)
            .map(|t| t.as_degrees_c())
    };
    // the hottest chip: per-chip readings where the board has them
    let chip_temp_c = board
        .asics
        .iter()
        .filter_map(|a| a.temperature_c)
        .reduce(f32::max)
        .or_else(|| temp("asic"));
    let core = board.powers.iter().find(|p| p.name == "core");
    let vout_mv = core.and_then(|p| p.voltage_v).map(|v| v * 1000.0);
    let hashrate_ghs = (!board.threads.is_empty())
        .then(|| board.threads.iter().map(|t| t.hashrate).sum::<u64>() as f64 / 1e9);
    // pool work exists only while some source holds a job (the scheduler
    // reports a difficulty exactly then)
    let pool_has_work = telemetry.sources.iter().any(|s| s.difficulty.is_some());
    let hashing = !telemetry.paused
        && pool_has_work
        && !board.threads.is_empty()
        && board.threads.iter().all(|t| t.is_active)
        && vout_mv.is_some_and(|v| v > RAIL_UP_MIN_V * 1000.0);
    // weakest chip over the median chip, with at least three hashing
    let chip_balance = {
        let mut hs: Vec<f64> = board.asics.iter().filter_map(|a| a.hashrate_ghs).collect();
        (hs.len() >= 3)
            .then(|| {
                hs.sort_by(|a, b| a.total_cmp(b));
                let n = hs.len();
                let median = if n.is_multiple_of(2) {
                    (hs[n / 2 - 1] + hs[n / 2]) / 2.0
                } else {
                    hs[n / 2]
                };
                (median > 0.0).then(|| hs[0] / median)
            })
            .flatten()
    };
    // each chip's own counter, GH/s, by chain index: only when every chip
    // of the board reports one (`chip_counters`)
    let counters = board
        .chip_count
        .filter(|n| (3..=thermal::MAX_CHIPS as u32).contains(n))
        .and_then(|want| {
            let want = want as usize;
            let mut g = [0.0; thermal::MAX_CHIPS];
            let mut seen = 0;
            for a in &board.asics {
                let i = a.index as usize;
                let h = a.hashrate_ghs.filter(|h| *h > 0.0)?;
                if i >= want || g[i] > 0.0 {
                    return None;
                }
                g[i] = h;
                seen += 1;
            }
            (seen == want).then_some((want as u8, g))
        });
    let (nonces, hw_errors) = if board.threads.is_empty() {
        (None, None)
    } else {
        (
            Some(board.threads.iter().map(|t| t.nonces).sum()),
            Some(board.threads.iter().map(|t| t.hw_errors).sum()),
        )
    };
    TickInput {
        now_ms,
        chip_temp_c,
        vr_temp_c: temp("vr"),
        vout_mv,
        power_w: core.and_then(|p| p.power_w),
        core_current_a: core.and_then(|p| p.current_a),
        hashrate_ghs,
        board_freq_mhz: board.frequency_mhz.map(|f| f.round() as u16),
        hashing,
        expected_ghs_per_mhz: board
            .chip_model
            .as_deref()
            .and_then(thermal::small_cores)
            .zip(board.chip_count.filter(|n| *n > 0))
            .map(|(cores, chips)| cores as f64 * chips as f64 / 1000.0),
        chip_balance,
        chip_counter_ghs: counters.map(|(_, g)| g.iter().sum()),
        chip_n: counters.map_or(0, |(n, _)| n),
        chip_ghs: counters.map_or([0.0; thermal::MAX_CHIPS], |(_, g)| g),
        nonces,
        hw_errors,
    }
}

impl Driven {
    fn hw(&self) -> CommandBoard<'_> {
        CommandBoard {
            name: &self.name,
            sender: &self.sender,
        }
    }

    fn n(&self) -> usize {
        self.board
            .as_ref()
            .map_or(self.profile.chips, |b| b.asics.len().clamp(1, MAX_CHIPS))
    }

    fn is_thermal(&self) -> bool {
        self.profile.tuner == TunerKind::Nerdqaxe
    }

    /// The point the board runs now: its clock and commanded voltage.
    fn running_point(&self) -> (u16, u16) {
        let freq = self
            .board
            .as_ref()
            .map_or(self.profile.default_mhz, |b| board_clock(self.profile, b));
        let mv = self
            .board
            .as_ref()
            .and_then(|b| b.core_setpoint_mv)
            .unwrap_or(self.manual.core_voltage_mv);
        (freq.round() as u16, mv)
    }

    /// A NerdQAxe++ tuner starting from where the board runs now, keeping
    /// the mode, target and limits of `like` (or the given ones).
    fn new_thermal(
        &self,
        enabled: bool,
        mode: ThermalMode,
        target_c: i32,
        limits: Option<TuneLimits>,
        now: u64,
    ) -> ThermalTuner {
        let (freq, mv) = self.running_point();
        let mut t = ThermalTuner::new(self.name.clone(), freq, mv, enabled, mode, target_c, now);
        if let Some(l) = limits {
            t.set_limits(l);
        }
        // what this board has learned, loaded at adoption
        if let Some(rows) = thermal::load_tables(&table_file(&self.thermal_file)).get(&self.key) {
            t.set_table(rows);
        }
        if let Ok(all) = thermal::load_saved(&self.thermal_file)
            && let Some(saved) = all.get(&self.key)
        {
            if let Some(m) = saved.rth_milli_c_per_w {
                t.set_rth(m as f32 / 1000.0);
            }
            if enabled && let Some(trims) = saved.chip_trim_mhz {
                t.set_chip_trims(trims, now);
            }
        }
        t
    }

    /// One tick of the NerdQAxe++ tuner. Off, it does nothing: the manual
    /// point runs.
    async fn tick_thermal(&mut self, telemetry: &MinerTelemetry, t: f32) {
        let Some(board) = self.board.clone() else {
            return;
        };
        let now = ms(t);
        let Some(tuner) = self.thermal.as_mut() else {
            return;
        };
        if !tuner.is_enabled() {
            return;
        }
        let input = thermal_input(&board, telemetry, now);
        let chips = board_chips(&board);
        // a chain reset puts every chip back on the chain clock: a trimmed
        // chip reported off its trim gets it written again
        let drifted: Vec<usize> = (0..chips.min(MAX_CHIPS))
            .filter(|c| self.trims_hw[*c] > 0)
            .filter(|c| {
                board
                    .asics
                    .iter()
                    .find(|a| a.index as usize == *c)
                    .is_some_and(|a| (a.frequency_mhz - self.chip_req[*c]).abs() > TRIM_DRIFT_MHZ)
            })
            .collect();
        let mut hw = ThermalHw {
            hw: CommandBoard {
                name: &self.name,
                sender: &self.sender,
            },
            chip_req: &mut self.chip_req,
            trims: &mut self.trims_hw,
            chips,
        };
        if !drifted.is_empty() {
            let board_mhz = hw.board_mhz();
            for c in drifted {
                info!(board = %self.name, chip = c, trim = hw.trims[c], "chip clock trim lost (chain reset?); writing it again");
                hw.write_trim(c, board_mhz).await;
            }
        }
        tuner.tick(input, &mut hw).await;
        self.persist_thermal();
    }

    /// Save what the NerdQAxe++ tuner asks to keep: its converged (or
    /// reverted-to) point, its learned heat per watt and chip trims, and
    /// its point table (at most every 10 minutes).
    fn persist_thermal(&mut self) {
        let Some(tuner) = self.thermal.as_mut() else {
            return;
        };
        for event in tuner.take_persist() {
            match event {
                // the converged point, or the one a revert went back to
                // (the tuner stays on)
                PersistEvent::Converged {
                    frequency_mhz,
                    core_voltage_mv,
                }
                | PersistEvent::Reverted {
                    frequency_mhz,
                    core_voltage_mv,
                } => thermal::save_board(&self.thermal_file, &self.key, |s| {
                    s.frequency_mhz = Some(frequency_mhz);
                    s.core_voltage_mv = Some(core_voltage_mv);
                }),
                PersistEvent::Rth { milli_c_per_w } => {
                    thermal::save_board(&self.thermal_file, &self.key, |s| {
                        s.rth_milli_c_per_w = Some(milli_c_per_w)
                    })
                }
                PersistEvent::ChipTrims { mhz } => {
                    thermal::save_board(&self.thermal_file, &self.key, |s| {
                        s.chip_trim_mhz = mhz.iter().any(|t| *t > 0).then_some(mhz);
                    })
                }
            }
        }
        if self
            .table_saved
            .is_none_or(|t| t.elapsed() >= TABLE_SAVE_EVERY)
            && let Some(rows) = tuner.take_table()
        {
            thermal::save_table(&table_file(&self.thermal_file), &self.key, rows);
            self.table_saved = Some(Instant::now());
        }
    }

    /// The whole board on one clock (a manual point): no chip trimmed.
    fn set_uniform_clock(&mut self, mhz: f32) {
        self.chip_req = [mhz; MAX_CHIPS];
        self.trims_hw = [0; MAX_CHIPS];
    }

    /// Switch the NerdQAxe++ tuner on (from where the board runs now) or
    /// off (the manual point is applied).
    async fn set_thermal_enabled(&mut self, enable: bool, t: f32) -> Result<(), String> {
        let now = ms(t);
        let Some(cur) = self.thermal.as_ref() else {
            return Ok(());
        };
        let st = cur.status(now);
        if enable {
            if !st.enabled || st.stopped {
                let fresh = self.new_thermal(true, st.mode, st.target_c, Some(st.limits), now);
                self.thermal = Some(fresh);
            }
            Ok(())
        } else {
            if st.enabled {
                if let Some(tn) = self.thermal.as_mut() {
                    tn.set_enabled(false, now);
                }
                let manual = self.manual;
                let cur_mv = self.board.as_ref().and_then(|b| b.core_setpoint_mv);
                if !apply_manual(&self.hw(), &manual, cur_mv).await {
                    return Err("tuner off, but the manual point did not fully land".into());
                }
                self.set_uniform_clock(manual.frequency_mhz);
                info!(board = %self.name, mhz = manual.frequency_mhz, mv = manual.core_voltage_mv,
                    "NerdQAxe++ tuner off: manual point applied");
            }
            Ok(())
        }
    }

    /// `AutoTuner::loadConfig` for a new config.
    fn configure(&mut self, cfg: Config, t: f32) {
        let was_enabled = self.core.config().enabled;
        self.core.set_clock(t);
        self.core.configure(&cfg, &self.profile.limits());
        if cfg.enabled && !was_enabled {
            self.owns = true;
            self.begun = false;
            self.core.rearm();
            info!(board = %self.name, mode = ?cfg.mode, freq_min = cfg.freq_min, freq_max = cfg.freq_max,
                volt_min = cfg.volt_min, volt_max = cfg.volt_max, fan_cap = cfg.fan_cap,
                temp_limit = cfg.temp_limit, power_cap = cfg.power_cap, "Auto-tuner enabled");
        }
        if !cfg.enabled && !self.core.wants_release() {
            self.owns = false;
        }
    }

    async fn release(&mut self, state_file: &std::path::Path) {
        let manual = self.manual;
        let cur_mv = Some(self.core.current().mv).filter(|mv| *mv > 0);
        if !apply_manual(&self.hw(), &manual, cur_mv).await {
            warn!(board = %self.name, "tuner: restoring the manual point did not fully land");
        }
        self.set_uniform_clock(manual.frequency_mhz);
        self.owns = false;
        self.begun = false;
        info!(board = %self.name, mhz = manual.frequency_mhz, mv = manual.core_voltage_mv,
            "Auto-tuner released: manual point restored");
        self.core.released();
        if self.core.auto_disabled() {
            save_board(state_file, &self.key, |s| s.enabled = Some(false));
        }
    }

    async fn tick(&mut self, telemetry: &MinerTelemetry, t: f32, state_file: &std::path::Path) {
        if self.is_thermal() {
            self.tick_thermal(telemetry, t).await;
        } else {
            self.tick_tuner(telemetry, t, state_file).await;
        }
        // every chip's version rolling follows its current clock (or the
        // fixed value), in the same tick as any clock change
        self.sync_version_rolling().await;
    }

    /// Write the version-rolling frequency each chip should have where it
    /// moved more than 0.5% from what was last written (vr2: clock steps
    /// are 6.25 MHz). One broadcast when every chip wants the same value,
    /// per chip otherwise.
    async fn sync_version_rolling(&mut self) -> bool {
        if self.vr_retry_at.is_some_and(|t| Instant::now() < t) {
            return false;
        }
        let Some(board) = &self.board else {
            return true;
        };
        let n = board.asics.len().min(MAX_CHIPS);
        if n == 0 {
            return true; // chips not up yet
        }
        let p = self.profile;
        let want: Vec<u32> = (0..n)
            .map(|i| self.version_rolling.hz_at(p, self.chip_req[i]))
            .collect();
        let stale = |sent: Option<u32>, want: u32| {
            sent.is_none_or(|have| (want as i64 - have as i64).abs() * 200 > have as i64)
        };
        if (0..n).all(|i| !stale(self.vr_sent[i], want[i])) {
            return true;
        }
        let mut ok = true;
        if want.iter().all(|w| *w == want[0]) {
            if self.hw().set_version_rolling(None, want[0]).await {
                self.vr_sent = [Some(want[0]); MAX_CHIPS];
                info!(board = %self.name, hz = want[0], "Version rolling set on every chip");
            } else {
                ok = false;
            }
        } else {
            for (i, &w) in want.iter().enumerate() {
                if !stale(self.vr_sent[i], w) {
                    continue;
                }
                if self.hw().set_version_rolling(Some(i), w).await {
                    self.vr_sent[i] = Some(w);
                } else {
                    ok = false;
                }
            }
            if ok {
                info!(board = %self.name, hz = ?want, "Version rolling set per chip");
            }
        }
        if !ok {
            warn!(board = %self.name, "Version-rolling write refused; retrying in a minute");
            self.vr_retry_at = Some(Instant::now() + Duration::from_secs(60));
        } else {
            self.vr_retry_at = None;
        }
        ok
    }

    async fn tick_tuner(
        &mut self,
        telemetry: &MinerTelemetry,
        t: f32,
        state_file: &std::path::Path,
    ) {
        if self.core.wants_release() {
            self.release(state_file).await;
            return;
        }
        if !self.owns {
            return;
        }
        let Some(board) = self.board.clone() else {
            return;
        };
        if board.asics.is_empty() {
            return; // chips not up yet
        }
        if !self.begun {
            let cfg = *self.core.config();
            self.core.configure(&cfg, &self.profile.limits());
            let good = load_saved(state_file)
                .ok()
                .and_then(|all| all.get(&self.key).and_then(|s| s.last_good.clone()))
                .map(|p| p.to_point())
                .unwrap_or_default();
            self.core
                .begin(&running(self.profile, &board, &self.chip_req), &good);
            self.begun = true;
        }

        let s = sample(&board, telemetry, t);
        let seq_before = self.core.event_seq();
        let mut target = Point::default();
        if self.core.tick(&s, &mut target) {
            let cur = *self.core.current();
            let n = s.n_chips;
            let mut req = self.chip_req;
            let (actual, ok) = apply(self.profile, &self.hw(), &cur, &target, &mut req, n).await;
            self.chip_req = req;
            self.core.applied(&actual, ok, t);
        }
        let new = self.core.event_seq().wrapping_sub(seq_before) as usize;
        for k in (0..new.min(self.core.event_count())).rev() {
            info!(board = %self.name, "tuner: {}", self.core.event(k).text);
        }
        if self.core.wants_release() {
            return; // handled next tick
        }
        // persist the last proven point, at most every 10 minutes
        if self.core.last_good_dirty()
            && self
                .last_persist
                .is_none_or(|p| p.elapsed() > PERSIST_EVERY)
        {
            self.persist_good(state_file);
        }
    }

    fn persist_good(&mut self, state_file: &std::path::Path) {
        let good = *self.core.last_good();
        let n = self.n();
        let saved = good.valid().then(|| SavedPoint::from_point(&good, n));
        save_board(state_file, &self.key, |s| s.last_good = saved);
        self.core.clear_last_good_dirty();
        self.last_persist = Some(Instant::now());
        if good.valid() {
            info!(board = %self.name, base = good.base, mv = good.mv, trims = ?&good.trim[..n], "tuner: saved proven point");
        }
    }

    fn status(&self, t: f32) -> TunerStatus {
        let p = self.profile;
        let lim = p.limits();
        let thermal = self.thermal.as_ref().map(|tn| tn.status(ms(t)));
        let nerdqx = (!self.is_thermal()).then(|| self.nerdqx_status(t));
        TunerStatus {
            board: self.name.clone(),
            kind: p.tuner,
            enabled: match (&nerdqx, &thermal) {
                (Some(n), _) => n.settings.enabled,
                (None, Some(th)) => th.enabled,
                _ => false,
            },
            nerdqx,
            thermal,
            fan: self.fan,
            manual: self.manual,
            version_rolling: VersionRollingStatus {
                auto: self.version_rolling.auto,
                hz: self.version_rolling.hz,
                reference_mhz: p.default_mhz,
                default_hz: p.vr_default_hz,
                min_hz: VR_FLOOR_HZ,
                max_hz: p.vr_cap_hz(),
                job_interval_ms: p.job_interval_ms,
            },
            presets: TunerPresets {
                default: ManualPoint::default_for(p),
                eco: ManualPoint {
                    frequency_mhz: p.eco_mhz,
                    core_voltage_mv: p.eco_mv,
                },
            },
            limits: TunerBoardLimits {
                model: p.model.into(),
                abs_max_frequency_mhz: lim.abs_max_freq,
                min_frequency_mhz: p.min_freq_mhz as u16,
                abs_min_core_voltage_mv: lim.abs_min_mv,
                abs_max_core_voltage_mv: lim.abs_max_mv,
                vr_trip_a: lim.vr_trip_a,
                vr_temp_limit_c: lim.vr_temp_limit,
                max_power_w: p.max_pin_w,
                max_temp_limit_c: p.max_temp_limit_c(),
                overheat_asic_c: p.overheat_asic_c,
                overheat_vr_c: p.overheat_vr_c,
                asic_count: self.n(),
                small_core_count: lim.small_cores,
            },
        }
    }

    fn nerdqx_status(&self, t: f32) -> NerdqxTunerStatus {
        let c = self.core.config();
        let cur = self.core.current();
        let n = if self.core.n_chips() > 0 {
            self.core.n_chips()
        } else {
            self.n()
        };
        let freqs = reported_freqs(self.board.as_ref(), &self.chip_req);
        let good = self.core.last_good();
        let measured = self
            .board
            .as_ref()
            .and_then(|b| b.powers.iter().find(|p| p.name == "core"))
            .and_then(|p| p.voltage_v)
            .map(|v| (v * 1000.0).round() as u16);
        NerdqxTunerStatus {
            mode: c.mode,
            state: self.core.state().name().into(),
            phase_remaining_s: self.core.phase_remaining(t) as u32,
            base_mhz: cur.base,
            voltage_mv: cur.mv,
            voltage_measured_mv: measured,
            holds: self.core.holds(),
            plateau_mhz: self.core.plateau(),
            rail_limited: self.core.rail_limited(),
            blocker: self.core.blocker().into(),
            auto_disabled: self.core.auto_disabled(),
            window: TunerWindow {
                fan_pct: self.core.last_window_fan(),
                power_w: self.core.last_window_pin(),
                temp_c: self.core.last_window_temp(),
            },
            chips: (0..n)
                .map(|i| {
                    let cs = self.core.chip(i);
                    TunerChip {
                        index: i,
                        freq_mhz: freqs[i],
                        trim_mhz: cur.trim[i],
                        ratio: cs.ratio,
                        err_pct: cs.err_pct,
                        status: cs.status,
                        vr_hz: self.board.as_ref().and_then(|b| {
                            b.asics
                                .iter()
                                .find(|a| a.index as usize == i)
                                .and_then(|a| a.version_rolling_hz)
                        }),
                    }
                })
                .collect(),
            last_good: good.valid().then(|| SavedPoint::from_point(good, n)),
            events: (0..self.core.event_count())
                .map(|k| {
                    let e = self.core.event(k);
                    TunerEvent {
                        ago_s: (t.max(0.0) as u32).saturating_sub(e.t),
                        text: e.text.clone(),
                    }
                })
                .collect(),
            thresholds: TunerThresholds {
                settle_s: Core::SETTLE_S as u32,
                measure_s: Core::MEASURE_S as u32,
                warmup_s: Core::WARMUP_S as u32,
                unstable_ratio: Core::UNSTABLE_RATIO,
                unstable_err_pct: Core::UNSTABLE_ERR,
                marginal_ratio: Core::MARGINAL_RATIO,
                marginal_err_pct: Core::MARGINAL_ERR,
                trim_min_mhz: Core::TRIM_MIN,
                trim_max_mhz: Core::TRIM_MAX,
                step_base_mhz: Core::STEP_BASE,
                step_trim_mhz: Core::STEP_TRIM,
            },
            settings: *c,
        }
    }
}

/// Run the auto-tuner for every board with a profile until cancelled.
pub async fn run(
    shared: SharedTuner,
    mut requests: mpsc::Receiver<TunerRequest>,
    board_registry: Arc<Mutex<BoardRegistry>>,
    miner_telemetry_rx: watch::Receiver<MinerTelemetry>,
    cancel: CancellationToken,
) {
    let env = shared.env;
    info!(
        nerdqx_mode = ?env.mode,
        nerdqx_start_enabled = env.start_enabled,
        nerdqaxe = ?env.thermal,
        fan_target_c = env.fan_target_c,
        "Tuners active: NerdQX boards run the NerdQX tuner, NerdQAxe++ boards the NerdQAxe++ tuner"
    );
    let clock = Instant::now();
    let now = || clock.elapsed().as_secs_f32();
    let mut tick = time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut boards_driven: HashMap<String, Driven> = HashMap::new();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            Some(req) = requests.recv() => {
                let t = now();
                let (board, reply, result) = match req {
                    TunerRequest::Patch { board, patch, reply } => {
                        let r = match boards_driven.get_mut(&board) {
                            None => None,
                            Some(d) => Some(handle_patch(d, &patch, &shared.state_file, t).await),
                        };
                        (board, reply, r)
                    }
                    TunerRequest::Reset { board, reply } => {
                        let r = boards_driven.get_mut(&board).map(|d| {
                            if d.is_thermal() {
                                if let Some(tn) = d.thermal.as_mut() {
                                    tn.forget_learned(ms(t));
                                }
                                d.table_saved = None;
                                d.persist_thermal();
                                thermal::save_board(&d.thermal_file, &d.key, |s| {
                                    s.frequency_mhz = None;
                                    s.core_voltage_mv = None;
                                    s.rth_milli_c_per_w = None;
                                });
                            } else {
                                d.core.forget_learned();
                                d.core.set_clock(t);
                                d.core.log(t, "learned point cleared");
                                d.persist_good(&shared.state_file);
                            }
                            Ok(d.status(t))
                        });
                        (board, reply, r)
                    }
                };
                if let Some(Ok(s)) = &result {
                    shared.status.lock().unwrap_or_else(|e| e.into_inner()).insert(board, s.clone());
                }
                let _ = reply.send(result);
                continue;
            }
            _ = tick.tick() => {}
        }

        let telemetry = miner_telemetry_rx.borrow().clone();
        type Found = (
            &'static BoardProfile,
            BoardTelemetry,
            mpsc::Sender<BoardCommand>,
        );
        let boards: Vec<Found> = {
            let mut reg = board_registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.boards(&telemetry.threads)
                .into_iter()
                .filter_map(|b| profile::for_model(&b.model).map(|p| (p, b)))
                .filter_map(|(p, b)| reg.command_sender(&b.name).map(|s| (p, b, s)))
                .collect()
        };
        boards_driven.retain(|name, d| {
            boards
                .iter()
                .any(|(_, b, s)| &b.name == name && s.same_channel(&d.sender))
        });

        for (profile, board, sender) in boards {
            let name = board.name.clone();
            if !boards_driven.contains_key(&name) {
                let d = adopt(
                    profile,
                    &board,
                    &sender,
                    &env,
                    (&shared.state_file, &shared.thermal_state_file),
                    now(),
                )
                .await;
                boards_driven.insert(name.clone(), d);
            }
            let Some(d) = boards_driven.get_mut(&name) else {
                continue;
            };
            d.board = Some(board);
            d.tick(&telemetry, now(), &shared.state_file).await;
        }

        let t = now();
        let snapshot: HashMap<String, TunerStatus> = boards_driven
            .iter()
            .map(|(name, d)| (name.clone(), d.status(t)))
            .collect();
        *shared.status.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
    }
}

/// Take over a newly seen board: load its saved settings, apply the fan
/// settings, then start its own tuner, or apply the manual point when the
/// tuner is off.
async fn adopt(
    p: &'static BoardProfile,
    board: &BoardTelemetry,
    sender: &mpsc::Sender<BoardCommand>,
    env: &TunerEnv,
    (state_file, thermal_file): (&std::path::Path, &std::path::Path),
    t: f32,
) -> Driven {
    let key = board.serial.clone().unwrap_or_else(|| board.name.clone());
    let saved = match load_saved(state_file) {
        Ok(all) => all.get(&key).cloned().unwrap_or_default(),
        Err(e) => {
            error!(board = %board.name, error = %e,
                "Tuner state file unreadable; tuner left OFF for this board. Fix or remove the file and restart.");
            SavedBoard {
                enabled: Some(false),
                ..Default::default()
            }
        }
    };
    let fan = saved
        .fan
        .filter(|f| f.validate().is_ok())
        .unwrap_or_else(|| FanSettings::for_profile(p, env.fan_target_c));
    let manual = saved
        .manual
        .filter(|m| m.validate(p).is_ok())
        .unwrap_or_else(|| ManualPoint::default_for(p));
    let version_rolling = saved
        .version_rolling()
        .filter(|v| v.validate(p).is_ok())
        .unwrap_or_else(|| VersionRolling::default_for(p));

    let mut d = Driven {
        profile: p,
        name: board.name.clone(),
        key,
        sender: sender.clone(),
        core: Core::default(),
        fan,
        manual,
        owns: false,
        begun: false,
        last_persist: None,
        board: Some(board.clone()),
        chip_req: [board_clock(p, board); MAX_CHIPS],
        version_rolling,
        vr_sent: [None; MAX_CHIPS],
        vr_retry_at: None,
        thermal: None,
        thermal_file: thermal_file.to_path_buf(),
        trims_hw: [0; MAX_CHIPS],
        table_saved: None,
    };
    if !d.hw().apply_fan(&fan).await {
        warn!(board = %board.name, "Could not apply the fan settings; fans stay where the board put them");
    } else if saved.fan.is_some() {
        info!(board = %board.name, fan = ?fan, "Saved fan settings applied");
    }
    match p.tuner {
        TunerKind::Nerdqx => adopt_nerdqx(&mut d, &saved, env, t).await,
        TunerKind::Nerdqaxe => adopt_thermal(&mut d, env, t).await,
    }
    d
}

async fn apply_manual_at_start(d: &mut Driven) {
    let manual = d.manual;
    info!(board = %d.name, mhz = manual.frequency_mhz, mv = manual.core_voltage_mv,
        "Tuner off for this board: applying the manual point");
    let cur_mv = d.board.as_ref().and_then(|b| b.core_setpoint_mv);
    if apply_manual(&d.hw(), &manual, cur_mv).await {
        d.set_uniform_clock(manual.frequency_mhz);
    } else {
        warn!(board = %d.name, "Manual point did not fully land");
    }
}

/// A NerdQX: the NerdQX tuner with its saved settings.
async fn adopt_nerdqx(d: &mut Driven, saved: &SavedBoard, env: &TunerEnv, t: f32) {
    let p = d.profile;
    let mut cfg = saved
        .settings
        .filter(|c| match validate_config(p, c) {
            Ok(()) => true,
            Err(e) => {
                warn!(board = %d.name, error = %e, "Saved tuner settings invalid; using defaults");
                false
            }
        })
        .unwrap_or_else(|| env.config(p));
    cfg.enabled = saved.enabled.unwrap_or(env.config(p).enabled);
    if cfg.enabled {
        d.configure(cfg, t);
    } else {
        d.core.configure(&cfg, &p.limits());
        apply_manual_at_start(d).await;
    }
}

/// A NerdQAxe++: the NerdQAxe++ tuner with its saved state
/// (`mujina-thermal-tune.json`).
async fn adopt_thermal(d: &mut Driven, env: &TunerEnv, t: f32) {
    let now = ms(t);
    let saved = match thermal::load_saved(&d.thermal_file) {
        Ok(all) => all.get(&d.key).copied().unwrap_or(thermal::SavedBoard {
            enabled: env.thermal.is_some(),
            ..Default::default()
        }),
        Err(e) => {
            // it may hold a revert; don't guess
            error!(board = %d.name, error = %e,
                "NerdQAxe++ tuner state file unreadable; tuner left OFF for this board. Fix or remove the file and restart.");
            thermal::SavedBoard {
                enabled: false,
                ..Default::default()
            }
        }
    };
    let saved = match thermal::migrate_undervolt_cut(saved) {
        Some(migrated) => {
            warn!(board = %d.name, from_mv = saved.core_voltage_mv, to_mv = migrated.core_voltage_mv,
                "Giving back a voltage cut saved by the removed undervolt extension");
            thermal::save_board(&d.thermal_file, &d.key, |s| *s = migrated);
            migrated
        }
        None => saved,
    };
    let mode = saved
        .mode
        .or(env.thermal.map(|c| c.mode))
        .unwrap_or_default();
    let target = saved
        .target_c
        .or(env.thermal.map(|c| c.target_c))
        .unwrap_or(thermal::TEMP_TARGET_C);
    if !saved.enabled {
        apply_manual_at_start(d).await;
    }
    let mut tuner = d.new_thermal(saved.enabled, mode, target, saved.limits, now);
    if saved.enabled
        && let (Some(f), Some(mv)) = (saved.frequency_mhz, saved.core_voltage_mv)
    {
        info!(board = %d.name, frequency_mhz = f, core_voltage_mv = mv, "Restoring the NerdQAxe++ tuner's saved point");
        let chips = d.board.as_ref().map_or(0, board_chips);
        let mut hw = ThermalHw {
            hw: CommandBoard {
                name: &d.name,
                sender: &d.sender,
            },
            chip_req: &mut d.chip_req,
            trims: &mut d.trims_hw,
            chips,
        };
        tuner.restore_point(f, mv, now, &mut hw).await;
    }
    d.thermal = Some(tuner);
}

/// Apply an API patch to one board.
async fn handle_patch(
    d: &mut Driven,
    patch: &TunerPatch,
    state_file: &std::path::Path,
    t: f32,
) -> Result<TunerStatus, String> {
    // each board takes only its own tuner's settings
    if d.is_thermal() && patch.touches_config() {
        return Err(format!(
            "{} runs the NerdQAxe++ tuner: its settings go under \"thermal\"",
            d.name
        ));
    }
    if !d.is_thermal() && patch.thermal.is_some() {
        return Err(format!(
            "{} runs the NerdQX tuner: \"thermal\" is the NerdQAxe++ tuner's",
            d.name
        ));
    }
    // validate everything before changing anything
    let cfg = if patch.touches_config() {
        Some(patch.config(d.profile, d.core.config())?)
    } else {
        None
    };
    let fan = patch.fan.as_ref().map(|_| patch.fan(&d.fan)).transpose()?;
    let manual = patch
        .manual
        .as_ref()
        .map(|_| patch.manual(d.profile, &d.manual))
        .transpose()?;
    let vr = patch
        .version_rolling
        .as_ref()
        .map(|_| patch.version_rolling(d.profile, &d.version_rolling))
        .transpose()?;

    if let Some(f) = fan {
        let changed = f != d.fan;
        d.fan = f;
        save_board(state_file, &d.key, |s| s.fan = Some(f));
        if changed && !d.hw().apply_fan(&f).await {
            return Err("fan settings saved, but the board refused them".into());
        }
    }
    if let Some(m) = manual {
        d.manual = m;
        save_board(state_file, &d.key, |s| s.manual = Some(m));
        let tuner_on = if d.is_thermal() {
            d.thermal.as_ref().is_some_and(|tn| tn.is_enabled())
        } else {
            d.owns
        };
        if !tuner_on {
            if !apply_manual(
                &d.hw(),
                &m,
                d.board.as_ref().and_then(|b| b.core_setpoint_mv),
            )
            .await
            {
                return Err("manual point saved, but the board did not take all of it".into());
            }
            d.set_uniform_clock(m.frequency_mhz);
        }
    }
    if let Some(v) = vr {
        let changed = v != d.version_rolling;
        d.version_rolling = v;
        save_board(state_file, &d.key, |s| {
            s.version_rolling = serde_json::to_value(v).ok()
        });
        if changed {
            d.vr_retry_at = None;
            let ok = d.sync_version_rolling().await;
            // the tuner's current window mixed the old and new value
            if !d.is_thermal() {
                d.core.restart_window(t, "version rolling changed");
            }
            if !ok {
                return Err("version rolling saved, but the board refused it".into());
            }
        }
    }
    if d.is_thermal() {
        apply_thermal_patch(d, patch, t).await?;
        return Ok(d.status(t));
    }
    let mut new_cfg = cfg.unwrap_or(*d.core.config());
    if let Some(e) = patch.enabled {
        new_cfg.enabled = e;
    }
    if cfg.is_some() || patch.enabled.is_some() {
        if let Some(c) = cfg {
            save_board(state_file, &d.key, |s| {
                s.settings = Some(Config {
                    enabled: false,
                    ..c
                })
            });
        }
        if let Some(e) = patch.enabled {
            save_board(state_file, &d.key, |s| s.enabled = Some(e));
        }
        d.configure(new_cfg, t);
        info!(board = %d.name, settings = ?new_cfg, "Tuner settings saved");
        // a disable releases on the next tick; do it now so the reply shows it
        if d.core.wants_release() {
            d.release(state_file).await;
        }
    }
    Ok(d.status(t))
}

/// The NerdQAxe++ tuner's part of a patch (its PATCH handler).
async fn apply_thermal_patch(d: &mut Driven, patch: &TunerPatch, t: f32) -> Result<(), String> {
    let now = ms(t);
    let file = d.thermal_file.clone();
    let key = d.key.clone();
    if let (Some(p), Some(tn)) = (patch.thermal.as_ref(), d.thermal.as_mut()) {
        if let Some(mode) = p.mode {
            tn.set_mode(mode, now);
            thermal::save_board(&file, &key, |s| s.mode = Some(mode));
        }
        if let Some(target) = p.target_c {
            tn.set_target(target);
            let tc = tn.status(now).target_c;
            thermal::save_board(&file, &key, |s| s.target_c = Some(tc));
        }
        if p.reset_limits {
            tn.set_limits(TuneLimits::default());
            thermal::save_board(&file, &key, |s| s.limits = None);
        }
        let l = tn.limits();
        let wanted = TuneLimits {
            freq_min_mhz: p.freq_min_mhz.unwrap_or(l.freq_min_mhz),
            freq_max_mhz: p.freq_max_mhz.unwrap_or(l.freq_max_mhz),
            mv_min: p.mv_min.unwrap_or(l.mv_min),
            mv_max: p.mv_max.unwrap_or(l.mv_max),
            vr_backoff_c: p.vr_backoff_c.unwrap_or(l.vr_backoff_c),
            vr_panic_c: p.vr_panic_c.unwrap_or(l.vr_panic_c),
            amps_max: p.amps_max.unwrap_or(l.amps_max),
        };
        if wanted != l {
            tn.set_limits(wanted);
            let kept = tn.limits();
            thermal::save_board(&file, &key, |s| {
                s.limits = (kept != TuneLimits::default()).then_some(kept);
            });
        }
        if p.forget_learned {
            tn.forget_learned(now);
            thermal::save_board(&file, &key, |s| {
                s.frequency_mhz = None;
                s.core_voltage_mv = None;
            });
        }
        info!(board = %d.name, patch = ?p, "NerdQAxe++ tuner settings saved");
    }
    let enabled = patch
        .enabled
        .or(patch.thermal.as_ref().and_then(|p| p.enabled));
    if let Some(e) = enabled {
        thermal::save_board(&file, &key, |s| s.enabled = e);
        d.set_thermal_enabled(e, t).await?;
    }
    Ok(())
}

// =============================================================================
//  Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::profile::{NERDQAXE_PP, NERDQX};

    #[test]
    fn env_overrides_each_boards_defaults() {
        let e = TunerEnv::from_values(Some("efficiency"), Some("62"));
        let c = e.config(&NERDQAXE_PP);
        assert!(c.enabled && c.mode == Mode::Efficiency);
        assert_eq!(
            FanSettings::for_profile(&NERDQX, e.fan_target_c).target_c,
            62.0
        );
        let e = TunerEnv::from_values(Some("off"), Some("99"));
        assert!(!e.config(&NERDQX).enabled);
        assert_eq!(
            FanSettings::for_profile(&NERDQX, e.fan_target_c).target_c,
            58.0
        );
        // unset: the board's own default (NerdQX on, NerdQAxe++ off)
        let e = TunerEnv::from_values(None, None);
        assert!(e.config(&NERDQX).enabled && !e.config(&NERDQAXE_PP).enabled);
        assert_eq!(FanSettings::for_profile(&NERDQAXE_PP, None).target_c, 55.0);
        // the old names are gone
        assert_eq!(TunerEnv::from_values(Some("performance"), None).mode, None);
    }

    #[test]
    fn settings_validation_matches_the_firmware_ranges() {
        let ok = default_config(&NERDQX);
        assert_eq!(ok.temp_limit, 65);
        assert!(validate_config(&NERDQX, &ok).is_ok());
        for bad in [
            Config {
                freq_max: 1300,
                ..ok
            },
            Config {
                freq_min: 950,
                ..ok
            },
            Config {
                volt_min: 1000,
                ..ok
            },
            Config {
                volt_max: 1400,
                ..ok
            },
            Config { fan_cap: 20, ..ok },
            Config {
                temp_limit: 68,
                ..ok
            },
            Config {
                power_cap: 250,
                ..ok
            },
            Config {
                power_cap: 20,
                ..ok
            },
        ] {
            assert!(validate_config(&NERDQX, &bad).is_err(), "{bad:?}");
        }
        // the NerdQAxe++: 800 MHz, 1250 mV, 100 W
        let q = default_config(&NERDQAXE_PP);
        assert!(validate_config(&NERDQAXE_PP, &q).is_ok());
        assert!(validate_config(&NERDQAXE_PP, &Config { freq_max: 850, ..q }).is_err());
        assert!(
            validate_config(
                &NERDQAXE_PP,
                &Config {
                    volt_max: 1300,
                    ..q
                }
            )
            .is_err()
        );
        assert!(
            validate_config(
                &NERDQAXE_PP,
                &Config {
                    power_cap: 120,
                    ..q
                }
            )
            .is_err()
        );
    }

    #[test]
    fn fan_settings_map_to_the_firmware_pid_units() {
        let f = FanSettings::for_profile(&NERDQX, None);
        assert_eq!((f.p, f.i, f.d), (6.0, 0.1, 10.0));
        let pid = f.to_update().pid.unwrap();
        assert_eq!((pid.target_c, pid.p, pid.i, pid.d), (58.0, 600, 10, 1000));
        let m = FanSettings {
            mode: FanMode::Manual,
            manual_percent: 70,
            ..f
        };
        let u = m.to_update();
        assert!(!u.auto && u.pid.is_none() && u.percent == Some(70));
        // the regulator fan: linked by default, and in saved files without it
        assert!(f.vr.to_update().is_none());
        let old: FanSettings = serde_json::from_value(serde_json::json!({
            "mode": "pid", "target_c": 58.0, "p": 6.0, "i": 0.1, "d": 10.0, "manual_percent": 100
        }))
        .unwrap();
        assert_eq!(old.vr.mode, VrFanMode::Linked);
        let patch = TunerPatch {
            fan: Some(FanPatch {
                vr: Some(VrFanPatch {
                    mode: Some(VrFanMode::Pid),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let v = patch.fan(&f).unwrap().vr.to_update().unwrap().pid.unwrap();
        assert_eq!((v.target_c, v.p, v.i, v.d), (65.0, 600, 10, 1000));
        let bad = TunerPatch {
            fan: Some(FanPatch {
                vr: Some(VrFanPatch {
                    mode: Some(VrFanMode::Manual),
                    manual_percent: Some(5),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(bad.fan(&f).is_err());
    }

    #[test]
    fn patch_is_refused_whole() {
        let base = default_config(&NERDQX);
        let p = TunerPatch {
            fan_cap: Some(80),
            power_cap: Some(500),
            ..Default::default()
        };
        assert!(p.config(&NERDQX, &base).is_err());
        let p = TunerPatch {
            fan_cap: Some(80),
            mode: Some(Mode::Efficiency),
            ..Default::default()
        };
        let c = p.config(&NERDQX, &base).unwrap();
        assert_eq!((c.fan_cap, c.mode), (80, Mode::Efficiency));
    }

    #[test]
    fn version_rolling_defaults_to_vr2_auto() {
        let v = VersionRolling::default_for(&NERDQX);
        assert!(v.auto);
        assert_eq!(
            (v.hz_at(&NERDQX, 777.0), v.hz_at(&NERDQX, 900.0)),
            (35_000, 40_541)
        );
        let fixed = VersionRolling { auto: false, ..v };
        assert_eq!(fixed.hz_at(&NERDQX, 1000.0), 35_000);
        let p = TunerPatch {
            version_rolling: Some(VrPatch {
                hz: Some(70_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        // above the 500 ms job-interval cap (65536 Hz)
        assert!(p.version_rolling(&NERDQX, &v).is_err());
        // a value saved by the NerdQX-only build (another shape) is skipped,
        // and the rest of the board's state still loads
        let old: SavedBoard = serde_json::from_str(
            r#"{"enabled":true,"version_rolling":{"mode":"fixed","hz":35000}}"#,
        )
        .unwrap();
        assert_eq!(old.enabled, Some(true));
        assert_eq!(old.version_rolling(), None);
    }

    #[test]
    fn saved_point_round_trips() {
        let mut p = Point {
            base: 837.5,
            mv: 1230,
            ..Default::default()
        };
        p.trim[1] = -6.25;
        p.trim[3] = 12.5;
        let s = SavedPoint::from_point(&p, 4);
        assert_eq!(s.trims_mhz, vec![0.0, -6.25, 0.0, 12.5]);
        assert_eq!(s.to_point(), p);
    }

    #[test]
    fn manual_point_and_presets_follow_the_board() {
        assert_eq!(ManualPoint::default_for(&NERDQX).frequency_mhz, 777.0);
        assert_eq!(ManualPoint::default_for(&NERDQAXE_PP).core_voltage_mv, 1150);
        let m = ManualPoint {
            frequency_mhz: 900.0,
            core_voltage_mv: 1200,
        };
        assert!(m.validate(&NERDQX).is_ok() && m.validate(&NERDQAXE_PP).is_err());
    }

    #[test]
    fn chip_counters_reach_the_nerdqaxe_tuner_only_when_every_chip_reports() {
        use crate::api_client::types::AsicTelemetry;
        let chip = |index: u8, ghs: Option<f64>| AsicTelemetry {
            index,
            hashrate_ghs: ghs,
            ..Default::default()
        };
        let mut board = BoardTelemetry {
            chip_count: Some(4),
            asics: (0..4).map(|i| chip(i, Some(1000.0 + i as f64))).collect(),
            ..Default::default()
        };
        let t = MinerTelemetry::default();
        let i = thermal_input(&board, &t, 0);
        assert_eq!(i.chip_n, 4);
        assert_eq!(i.chip_ghs[..4], [1000.0, 1001.0, 1002.0, 1003.0]);
        assert_eq!(i.chip_counter_ghs, Some(4006.0));
        // one chip without a reading: none (a partial sum would read short)
        board.asics[2].hashrate_ghs = None;
        let i = thermal_input(&board, &t, 0);
        assert_eq!((i.chip_n, i.chip_counter_ghs), (0, None));
        // a chip missing from the list: none
        board.asics.remove(2);
        assert_eq!(thermal_input(&board, &t, 0).chip_n, 0);
    }

    /// Answers every board command with success, keeping what was asked.
    fn recording_board() -> (mpsc::Sender<BoardCommand>, Arc<Mutex<Vec<String>>>) {
        let (tx, mut rx) = mpsc::channel::<BoardCommand>(16);
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                let (what, reply) = match cmd {
                    BoardCommand::SetFrequency { mhz, reply } => (format!("F{mhz}"), reply),
                    BoardCommand::SetChipFrequency { chip, mhz, reply } => {
                        (format!("C{chip}={mhz}"), reply)
                    }
                    BoardCommand::SetCoreVoltage { millivolts, reply } => {
                        (format!("V{millivolts}"), reply)
                    }
                    _ => continue,
                };
                l.lock().unwrap().push(what);
                let _ = reply.send(Ok(()));
            }
        });
        (tx, log)
    }

    #[tokio::test]
    async fn a_chip_trim_runs_one_chip_under_the_board_and_survives_clock_changes() {
        let (tx, log) = recording_board();
        let mut chip_req = [600.0; MAX_CHIPS];
        let mut trims = [0; MAX_CHIPS];
        let mut hw = ThermalHw {
            hw: CommandBoard {
                name: "nqpp",
                sender: &tx,
            },
            chip_req: &mut chip_req,
            trims: &mut trims,
            chips: 4,
        };
        assert!(hw.set_chip_trim(2, 24).await);
        assert!(!hw.set_chip_trim(4, 12).await, "no such chip");
        // a board clock change puts chip 2 back 24 MHz under the new clock
        assert!(hw.set_frequency(612).await);
        assert_eq!(hw.board_mhz(), 612.0);
        // given back
        assert!(hw.set_chip_trim(2, 0).await);
        assert_eq!(*log.lock().unwrap(), ["C2=576", "F612", "C2=588", "C2=612"]);
        assert_eq!((chip_req[2], trims[2]), (612.0, 0));
    }

    /// Each board runs its own model's tuner, and only that one: a
    /// NerdQAxe++ gets the NerdQAxe++ tuner (state in
    /// mujina-thermal-tune.json) and refuses the NerdQX tuner's settings,
    /// and the other way round.
    #[tokio::test(start_paused = true)]
    async fn each_board_runs_only_its_own_tuner() {
        use crate::api::registry::BoardRegistration;
        use crate::api_client::types::{
            PowerMeasurement, SourceTelemetry, TemperatureSensor, ThreadTelemetry,
        };
        use crate::types::Temperature;

        let dir = std::env::temp_dir().join(format!("mujina-tuners-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let board = |name: &str, model: &str, serial: &str| BoardTelemetry {
            name: name.into(),
            model: model.into(),
            serial: Some(serial.into()),
            chip_model: Some("BM1370".into()),
            chip_count: Some(4),
            frequency_mhz: Some(600.0),
            core_setpoint_mv: Some(1150),
            temperatures: vec![TemperatureSensor {
                name: "asic".into(),
                temperature: Some(Temperature::from_celsius(55.0)),
            }],
            powers: vec![PowerMeasurement {
                name: "core".into(),
                voltage_v: Some(1.15),
                current_a: Some(50.0),
                power_w: Some(57.0),
            }],
            ..Default::default()
        };
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut registry = BoardRegistry::new();
        let mut keep = Vec::new();
        for (name, model, serial, thread) in [
            ("nqa", "NerdQAxe++", "aaaa0001", "th-nqa"),
            ("nqx", "NerdQX", "bbbb0002", "th-nqx"),
        ] {
            let (ttx, trx) = watch::channel(board(name, model, serial));
            let (ctx, mut crx) = mpsc::channel::<BoardCommand>(8);
            let log = Arc::clone(&writes);
            let name = name.to_string();
            tokio::spawn(async move {
                while let Some(cmd) = crx.recv().await {
                    let (entry, reply) = match cmd {
                        BoardCommand::SetCoreVoltage { millivolts, reply } => {
                            (format!("{name}:V{millivolts}"), reply)
                        }
                        BoardCommand::SetFrequency { mhz, reply } => {
                            (format!("{name}:F{mhz}"), reply)
                        }
                        BoardCommand::SetChipFrequency { chip, mhz, reply } => {
                            (format!("{name}:C{chip}={mhz}"), reply)
                        }
                        BoardCommand::SetVersionRolling { reply, .. } => {
                            (format!("{name}:VR"), reply)
                        }
                        BoardCommand::SetFanControl { reply, .. } => (format!("{name}:FAN"), reply),
                        BoardCommand::SetVrFanControl { reply, .. } => {
                            (format!("{name}:VRFAN"), reply)
                        }
                    };
                    log.lock().unwrap().push(entry);
                    let _ = reply.send(Ok(()));
                }
            });
            registry.push(BoardRegistration {
                telemetry_rx: trx,
                command_tx: Some(ctx),
                thread_names: vec![thread.to_string()],
            });
            keep.push(ttx);
        }
        let thread = |name: &str| ThreadTelemetry {
            name: name.into(),
            chain: None,
            home_chain: None,
            hashrate: 4_900_000_000_000,
            is_active: true,
            nonces: 0,
            hw_errors: 0,
            chips: vec![],
        };
        let (_miner_tx, miner_rx) = watch::channel(MinerTelemetry {
            threads: vec![thread("th-nqa"), thread("th-nqx")],
            sources: vec![SourceTelemetry {
                pending: false,
                has_work: true,
                name: "pool".into(),
                chain: None,
                url: None,
                difficulty: Some(1000.0),
            }],
            ..Default::default()
        });
        let env = TunerEnv {
            thermal: Some(ThermalTuneConfig {
                mode: ThermalMode::Performance,
                target_c: 62,
            }),
            ..TunerEnv::default()
        };
        let (shared, requests) = shared_with_state(env, dir.join("mujina-tuner.json"));
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run(
            Arc::clone(&shared),
            requests,
            Arc::new(Mutex::new(registry)),
            miner_rx,
            cancel.clone(),
        ));

        time::sleep(Duration::from_secs(10)).await;
        {
            let st = shared.status.lock().unwrap();
            let q = &st["nqa"];
            assert_eq!(q.kind, TunerKind::Nerdqaxe);
            assert!(q.nerdqx.is_none(), "a NerdQAxe++ has no NerdQX tuner");
            let th = q.thermal.as_ref().expect("the NerdQAxe++ tuner");
            assert!(q.enabled && th.enabled);
            assert_eq!(th.target_c, 62);
            let x = &st["nqx"];
            assert_eq!(x.kind, TunerKind::Nerdqx);
            assert!(x.thermal.is_none(), "a NerdQX has no NerdQAxe++ tuner");
            assert!(x.nerdqx.is_some());
        }

        let patch = |board: &str, patch: TunerPatch| {
            let shared = Arc::clone(&shared);
            let board = board.to_string();
            async move {
                let (reply, rx) = oneshot::channel();
                shared
                    .requests
                    .send(TunerRequest::Patch {
                        board,
                        patch,
                        reply,
                    })
                    .await
                    .unwrap();
                rx.await.unwrap().unwrap()
            }
        };
        let qp = |target| TunerPatch {
            thermal: Some(ThermalTunePatch {
                target_c: Some(target),
                ..Default::default()
            }),
            ..Default::default()
        };
        // the NerdQAxe++ tuner's settings: only on the NerdQAxe++
        assert!(
            patch("nqx", qp(60))
                .await
                .unwrap_err()
                .contains("NerdQX tuner")
        );
        let s = patch("nqa", qp(60)).await.unwrap();
        assert_eq!(s.thermal.unwrap().target_c, 60);
        let saved = thermal::load_saved(&dir.join("mujina-thermal-tune.json")).unwrap();
        assert_eq!(saved["aaaa0001"].target_c, Some(60));
        // the NerdQX tuner's settings: only on the NerdQX
        let xp = TunerPatch {
            mode: Some(Mode::Efficiency),
            ..Default::default()
        };
        assert!(
            patch("nqa", xp.clone())
                .await
                .unwrap_err()
                .contains("NerdQAxe++ tuner")
        );
        assert!(patch("nqx", xp).await.is_ok());

        // the NerdQAxe++ tuner steps the whole board after its 5 minutes
        time::sleep(Duration::from_secs(310)).await;
        let w = writes.lock().unwrap().clone();
        assert!(w.iter().any(|e| e.starts_with("nqa:F")), "{w:?}");
        assert!(
            !w.iter().any(|e| e.starts_with("nqa:C")),
            "no per-chip writes on the NerdQAxe++: {w:?}"
        );

        cancel.cancel();
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
