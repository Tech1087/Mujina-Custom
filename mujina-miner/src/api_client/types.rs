//! API data transfer objects.
//!
//! These types define the API contract shared between the server and
//! clients (CLI, TUI). See `docs/api.md` (at the repository root)
//! for the full API contract documentation, including conventions
//! for null values and units.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::types::Temperature;

/// Full miner telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct MinerTelemetry {
    /// User-chosen friendly name for this miner, or null if unnamed.
    ///
    /// Config rather than measurement, so the API layer attaches it to each
    /// snapshot instead of the scheduler carrying it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub uptime_secs: u64,
    /// Aggregate hashrate in hashes per second.
    pub hashrate: u64,
    pub shares_submitted: u64,
    /// Highest share difficulty achieved so far.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_share: Option<f64>,
    /// Share-path timing: new work to the chips, and a nonce to its source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_path: Option<SharePath>,
    pub paused: bool,
    pub boards: Vec<BoardTelemetry>,
    pub sources: Vec<SourceTelemetry>,
    /// Per-thread measurements, carried from the scheduler so the API can
    /// attach each one to the board that owns it.
    ///
    /// Not serialized: the public contract is the per-board `threads`
    /// array, and repeating the same numbers at the top level would be
    /// two things to keep in agreement.
    #[serde(skip)]
    pub threads: Vec<ThreadTelemetry>,
}

/// Share-path timing, as the NerdQAxePlus firmware's `ShareMetrics` keeps
/// it: the last value and an EWMA (alpha 1/8) of each stage, in ms.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct SharePath {
    /// A new template from a source until every hash thread has been sent
    /// work from it (the firmware's "job latency").
    pub job: PathStat,
    /// A nonce read off a chain until the share is handed to its source
    /// (the firmware's "nonce -> submit"). Shares under the source's
    /// difficulty are not counted.
    pub nonce: PathStat,
    /// The same two stages per chain ("btc", "bch").
    #[serde(default)]
    pub chains: std::collections::BTreeMap<String, ChainPath>,
}

/// Share-path timing for one chain's source.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct ChainPath {
    /// A new template from this chain's source until every hash thread on
    /// it has work from it.
    pub job: PathStat,
    /// A nonce read off a chain until the share is handed to this source.
    pub nonce: PathStat,
}

/// One share-path stage: last value, EWMA (alpha 1/8) and count, in ms.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct PathStat {
    pub last_ms: f64,
    pub avg_ms: f64,
    pub count: u64,
}

impl PathStat {
    /// Add one measurement in milliseconds.
    pub fn add(&mut self, ms: f64) {
        self.last_ms = ms;
        self.avg_ms = if self.count == 0 {
            ms
        } else {
            self.avg_ms + (ms - self.avg_ms) / 8.0
        };
        self.count += 1;
    }

    /// Add the time since `t`.
    pub fn add_since(&mut self, t: std::time::Instant) {
        self.add(t.elapsed().as_secs_f64() * 1000.0);
    }
}

/// Board telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct BoardTelemetry {
    /// URL-friendly identifier (e.g. "bitaxe-e2f56f9b").
    pub name: String,
    pub model: String,
    pub serial: Option<String>,
    /// ASIC chip model on this board (e.g. "BM1370"), or null if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip_model: Option<String>,
    /// Number of ASIC chips on this board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip_count: Option<u32>,
    /// ASIC hash clock in MHz, or null if the board does not report one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_mhz: Option<f32>,
    pub fans: Vec<Fan>,
    pub temperatures: Vec<TemperatureSensor>,
    pub powers: Vec<PowerMeasurement>,
    pub threads: Vec<ThreadTelemetry>,
    /// Number of hash threads the board handed to the backplane.
    ///
    /// Zero means the board is present but contributes nothing to the
    /// aggregate hashrate, either because its hash threads are not
    /// implemented yet or because it has none by design. Unlike `threads`,
    /// which stays empty until per-thread hashrate accounting exists, this
    /// is a fact every board already knows at construction, so clients can
    /// use it to attribute the miner-wide hashrate when exactly one board
    /// is hashing. Always serialized: an absent field means an older
    /// daemon, which a client cannot distinguish from a genuine zero.
    #[serde(default)]
    pub thread_count: u32,
    /// Per-ASIC readings on boards that measure each chip on its own
    /// (NerdQX: a thermal diode per chip, a clock per chip, the chip's own
    /// nonce counter). Empty on boards that do not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asics: Vec<AsicTelemetry>,
    /// Core voltage the board was last commanded, in mV, when the board
    /// tracks it. The measured rail is in `powers` ("core").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_setpoint_mv: Option<u16>,
    /// The measured core rail smoothed over ~10 s (the raw reading moves in
    /// 1.95 mV steps), V.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_voltage_smoothed_v: Option<f32>,
    /// The core regulator's limits and the faults it reported this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regulator: Option<RegulatorTelemetry>,
}

/// What a board's core regulator reports beyond voltage and current.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct RegulatorTelemetry {
    /// Output current at which the regulator trips (IOUT_OC_FAULT_LIMIT), A.
    pub current_trip_a: Option<f32>,
    /// Its rated current (IMAX), A.
    pub current_rated_a: Option<f32>,
    /// Fault or warning events since Mujina started.
    pub fault_count: u64,
    /// The most recent one, decoded (e.g. "IOUT: OC warning").
    pub last_fault: Option<String>,
    /// When it was seen, Unix seconds.
    pub last_fault_unix: Option<u64>,
}

/// One ASIC's readings.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct AsicTelemetry {
    /// Position along the chain, counting from the host.
    pub index: u8,
    /// Chain address.
    pub address: u8,
    /// Hash clock this chip was last given, in MHz.
    pub frequency_mhz: f32,
    /// Die temperature from the chip's own thermal diode, in Celsius, or
    /// null if it could not be read.
    pub temperature_c: Option<f32>,
    /// Hashrate measured by the chip's own nonce counter, in GH/s, or null
    /// until two counter reads have landed.
    pub hashrate_ghs: Option<f64>,
    /// Nameplate hashrate at this clock (clock x small cores), in GH/s.
    pub expected_ghs: f64,
    /// Valid nonces attributed to this chip since start.
    pub nonces: u64,
    /// Hardware errors attributed to this chip since start.
    pub hw_errors: u64,
    /// Hashrate lost to hardware errors from the chip's own error counter
    /// (register 0x4C), in GH/s, or null until two reads have landed.
    /// `error / (hashrate + error)` is the chip's error share.
    #[serde(default)]
    pub error_ghs: Option<f64>,
    /// Best share difficulty from this chip since start.
    #[serde(default)]
    pub best_difficulty: f64,
    /// Version-rolling frequency this chip runs, Hz (register 0x10 in the
    /// NerdQX firmware's units). `None` on boards that don't report it.
    #[serde(default)]
    pub version_rolling_hz: Option<u32>,
}

/// One point of a fan curve: at `temp_c` the fans run `percent`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
pub struct FanCurvePoint {
    pub temp_c: u8,
    pub percent: u8,
}

/// Fan status.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct Fan {
    pub name: String,
    /// What the fan cools, when the board knows: `asic` or `vr` (the
    /// regulator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Measured RPM, or null if the tachometer read failed.
    pub rpm: Option<u32>,
    /// Measured duty cycle, or null if the read failed.
    pub percent: Option<u8>,
    /// Commanded duty cycle the controller is currently driving toward
    /// (the manual setpoint, or the value the automatic curve chose), or
    /// null if no command has been issued yet.
    pub target_percent: Option<u8>,
    /// Whether automatic temperature-tracking control is active, or null
    /// if the board does not expose a controllable fan policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
    /// Automatic-mode target temperature in Celsius, when in auto mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_c: Option<f32>,
    /// Automatic-mode minimum duty cycle, when in auto mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_percent: Option<u8>,
    /// Control mode: `auto`, `curve` or `manual`, when the board reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The curve, in curve mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<Vec<FanCurvePoint>>,
    /// The firmware fan PID settings, in PID mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<FanPidSettings>,
}

/// Firmware fan-PID settings as reported: target and gains (x100).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema, PartialEq)]
pub struct FanPidSettings {
    pub target_c: f32,
    pub p: u16,
    pub i: u16,
    pub d: u16,
}

/// Temperature sensor reading.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct TemperatureSensor {
    pub name: String,
    #[serde(rename = "temperature_c")]
    #[schema(value_type = Option<f32>)]
    pub temperature: Option<Temperature>,
}

/// Voltage, current, and power from a single measurement point.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct PowerMeasurement {
    pub name: String,
    pub voltage_v: Option<f32>,
    pub current_a: Option<f32>,
    pub power_w: Option<f32>,
}

/// Per-thread telemetry.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct ThreadTelemetry {
    pub name: String,
    /// Chain this thread is mining when the miner runs more than one job
    /// source (e.g. "btc", "bch"); absent with a single source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain: Option<String>,
    /// The chain this thread belongs to (`MUJINA_BOARD_CHAINS` or
    /// balancing). Differs from `chain` while the board is lent to another
    /// chain because its own node has no work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_chain: Option<String>,
    /// Hashrate in hashes per second.
    pub hashrate: u64,
    pub is_active: bool,
    /// Nonces the chips returned that hashed correctly (at or above the
    /// chips' ticket difficulty), since the daemon started.
    #[serde(default)]
    pub nonces: u64,
    /// Nonces that did not hash to the chips' ticket difficulty: hardware
    /// errors. `hw_errors / (nonces + hw_errors)` is the error rate.
    #[serde(default)]
    pub hw_errors: u64,
    /// Per-ASIC breakdown, for chains whose silicon identifies which chip
    /// found each nonce. Empty on single-chip boards and on any chain that
    /// does not report it, so an empty list means "not available" rather
    /// than "no chips".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chips: Vec<ChipTelemetry>,
}

/// Per-ASIC telemetry within a chain.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct ChipTelemetry {
    /// Position along the chain, counting from the host.
    pub index: u8,
    /// Hashrate in hashes per second, measured from the shares this chip
    /// produced.
    pub hashrate: u64,
}

/// Writable fields for `PATCH /api/v0/miner`.
///
/// All fields are optional; only those present in the request body are
/// applied. Read-only fields like `uptime_secs` and `hashrate` are not
/// included and cannot be set.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct MinerPatchRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    /// Which chain each board mines, as MUJINA_BOARD_CHAINS
    /// (`NerdQX-1a2b3c4d=btc, NerdQX-5e6f7a8b=bch`). Applied live: the
    /// boards move within a few seconds, no restart. The caller saves it in
    /// mujina.env for the next start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_chains: Option<String>,
}

/// Pool settings as returned by the API.
///
/// The password is never sent back -- the API is unauthenticated, and a
/// client that only needs to know whether one is configured can read
/// `password_set`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct PoolSettingsView {
    pub url: String,
    /// Account the pool authorizes, without the worker suffix.
    pub user: String,
    /// Whether a password is stored. Its value is not disclosed.
    pub password_set: bool,
}

/// Response body for `GET`/`PATCH /settings`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct SettingsResponse {
    /// Friendly miner name, or null if unnamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Configured pool, or null when the miner runs the dummy job source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<PoolSettingsView>,
    /// The full worker string that will be sent to the pool: the pool user
    /// with the miner name appended. Null when no pool is configured.
    ///
    /// Returned so a client can show the effect of naming a miner rather
    /// than making the user infer the concatenation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_username: Option<String>,
    /// True when the saved settings differ from the ones this process is
    /// running with. Pool and name are read once at startup, so a change
    /// only takes effect after a restart and the client must say so.
    pub restart_required: bool,
}

/// Pool fields in a `PATCH /settings` body.
///
/// `url` and `user` are required when `pool` is present; omitting
/// `password` keeps the stored one, which is how a client updates the URL
/// without ever having seen the password.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct PoolSettingsPatch {
    pub url: String,
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

/// Request body for `PATCH /settings`.
///
/// Fields left out are unchanged. Sending `name` as an empty (or
/// whitespace-only) string clears it, rather than needing a `null` that a
/// plain `Option` cannot distinguish from "absent".
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<PoolSettingsPatch>,
}

/// Request body for `PATCH /boards/{name}/fan`.
///
/// `auto` selects the mode; the remaining fields refine it and any left
/// unset keep their current value.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct FanControlRequest {
    /// `true` = automatic temperature-tracking curve, `false` = fixed
    /// manual duty cycle.
    pub auto: bool,
    /// Automatic-mode target ASIC temperature in Celsius.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_c: Option<f32>,
    /// Automatic-mode minimum duty cycle (0--100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_percent: Option<u8>,
    /// Manual-mode fixed duty cycle (0--100), used when `auto` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    /// A temperature-to-duty curve (2-6 points). When present it becomes
    /// the policy and `auto` and the other fields are ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<Vec<FanCurvePoint>>,
}

/// Request body for `PATCH /boards/{name}/tuning`.
///
/// Only the fields present are applied; the board clamps each to a safe
/// range. Setting these is a manual override; an auto-tuner (future) will
/// drive the same knobs.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct TuningRequest {
    /// Target ASIC hash clock, in MHz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_mhz: Option<f32>,
    /// Target ASIC core voltage, in millivolts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_voltage_mv: Option<u16>,
    /// Apply `frequency_mhz` to this chip only (chain index), on boards
    /// that clock chips individually.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip: Option<usize>,
}

/// Body of `GET`/`PATCH /api/v0/logging`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct LoggingSettings {
    /// `normal` or `debug`.
    pub mode: crate::tracing::LogMode,
}

/// Job source telemetry.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct SourceTelemetry {
    pub name: String,
    /// Chain label of this source ("btc", "bch"), when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain: Option<String>,
    /// Connection URL (e.g. "stratum+tcp://pool:3333"), if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// A replacement for the lane's running source, waiting for its first
    /// job; boards stay on the old one until then.
    #[serde(default)]
    pub pending: bool,
    /// The source has sent work.
    #[serde(default)]
    pub has_work: bool,
    /// Current share difficulty set by the source.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_f64_as_integer_when_whole"
    )]
    pub difficulty: Option<f64>,
}

/// Serialize an `Option<f64>` so that whole numbers appear without a
/// fractional part (e.g. `2328` instead of `2328.0`).
fn serialize_opt_f64_as_integer_when_whole<S: serde::Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        None => serializer.serialize_none(),
        Some(v) if v.fract() == 0.0 && v.is_finite() => serializer.serialize_i64(*v as i64),
        Some(v) => serializer.serialize_f64(*v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_difficulty_serializes_as_integer() {
        let source = SourceTelemetry {
            pending: false,
            has_work: true,
            chain: None,
            difficulty: Some(2048.0),
            ..Default::default()
        };
        let json: serde_json::Value = serde_json::to_value(&source).unwrap();
        assert!(
            json["difficulty"].is_u64(),
            "expected integer, got {}",
            json["difficulty"]
        );
    }

    #[test]
    fn fractional_difficulty_serializes_as_float() {
        let source = SourceTelemetry {
            pending: false,
            has_work: true,
            chain: None,
            difficulty: Some(2048.5),
            ..Default::default()
        };
        let json: serde_json::Value = serde_json::to_value(&source).unwrap();
        assert!(
            json["difficulty"].is_f64(),
            "expected float, got {}",
            json["difficulty"]
        );
    }
}
