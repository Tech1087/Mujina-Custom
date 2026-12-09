//! The NerdQAxe++ tuner: holds the chips at a set temperature by moving
//! the hash clock and core voltage one notch at a time. It runs **only**
//! for NerdQAxe++ boards; the NerdQX has its own tuner ([`super::core`]).
//!
//! Chip health from the chips' own counters, the point table, heat per
//! watt learned per board and weak-chip clock trim, on top of a port of
//! the NerdQAxe++ LAN v10.x firmware tuner (`main/autotune.cpp`, v10.7.2)
//! with the changes listed below.
//! Only the plumbing differs here: [`super::driver`] feeds it the board's
//! readings and carries out its writes (and the board's fans, manual point
//! and version rolling, as for every board), and its per-board state lives
//! in `mujina-thermal-tune.json` in the state directory.
//!
//! # Policy (the firmware's, except where noted)
//!
//! - Hard envelope 400-800 MHz, 1050-1250 mV; one notch is 12 MHz / 10 mV.
//! - One decision per 5 minutes, from the average of the last 30 two-second
//!   samples (at least 15). A 60 s settle follows enabling or a panic.
//! - Chip health (not in the firmware, 2026-11-21): the board's hashrate
//!   against clock x cores, its weakest chip against the median chip, and
//!   the hardware-error rate say whether the voltage is enough for the
//!   clock. Without it (an unknown chip) the firmware's coupled steps apply.
//! - Thermal band `[target - 3, target + 2]`:
//!   - above `target + 2` (or the regulator over its step-down, or the
//!     current over its limit): voltage down 10 mV while the chips stay
//!     full; when that leaves them short, the 10 mV goes back with the clock
//!     12 MHz down, and the rest of the hot spell takes clock. (Firmware:
//!     clock and voltage together.)
//!   - inside: hold (converged);
//!   - below `target - 3`: PERFORMANCE raises the clock alone; EFFICIENCY
//!     steps the clock down. (Firmware: +12 MHz with +10 mV every step.)
//!   - chips short for two evaluations in a row (one when far short:
//!     under 88% of expected), below target: +10 mV, no
//!     clock; at the top voltage the clock goes down instead and that clock
//!     isn't climbed to again for 2 h.
//! - 68 C average: step down. 69 C instantaneous: immediate step down and a
//!   60 s settle, outside the evaluation cadence.
//! - Hashrate down more than 20% between evaluations: revert to the last
//!   known-good point and pause 30 minutes; a second within 2 hours stops
//!   the tuning (guards stay on). (The firmware disabled it outright; this
//!   follows the NerdQX tuner, ESP-Miner-NerdQAxePlus 1.1.2.)
//! - Regulator current (after the NerdQX tuner): the window average over
//!   the board's limit (default the regulator's 90 A rating) steps down,
//!   climbs need 3 A of room, and fast guards act within seconds on a
//!   reading within 2 A of the 95 A trip or a collapsed rail.
//! - Plateau memory (PERFORMANCE): a clock held through 3 consecutive holds
//!   is remembered; below target (not just below target - 3) the tuner may
//!   climb back to it.
//! - Rail-delivery guard: when the measured rail averages more than 30 mV
//!   under the commanded voltage, climbs freeze; the commanded voltage is
//!   re-asserted once per episode.
//! - Writes are ordered: voltage before clock going up (and the clock is
//!   not raised if the voltage write fails), clock before voltage going
//!   down. Bookkeeping follows only the writes that landed.
//! - The converged point is saved after the third consecutive hold.
//!
//! # Differences, all forced by the platform
//!
//! - Reject rate is not tracked: the firmware recorded it for display only,
//!   and mujina has no per-board accept/reject count.
//! - Pool outages: the firmware would read the hashrate collapse during an
//!   outage as a hardware fault and revert. Here, while the board has no
//!   work (no job from the pool, mining paused, or the rail down) samples
//!   are discarded and the hashrate baseline is reset, so an outage is
//!   never compared against a hashing window. Temperature safety (the 69 C
//!   panic) still runs.
//! - While the tuner is on it is the only writer of the board's clock and
//!   voltage (the manual tuning endpoint is refused); switched off, the
//!   board's manual point is applied, and switching it back on starts the
//!   tuner from wherever the board runs then.
//! - Mode and target are seeded from the environment (`MUJINA_THERMAL_TUNE`,
//!   `MUJINA_THERMAL_TARGET_C`); a board's own settings, saved when changed
//!   on the Boards page or through the API, win after that.
//!
//! Fans are never touched by the tuner (they follow the board's fan
//! settings). The board's own overheat trip (70 C) is independent of this
//! module and stays armed whether it runs or not.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::board::profile::NERDQAXE_PP;
use crate::tracing::prelude::*;

// =============================================================================
//  Constants -- the firmware's `autotune.h`, verbatim.
// =============================================================================

/// Hard safety envelope, NerdQAxe++ Rev 6.1 verified-safe limits.
pub const FREQ_MIN_MHZ: u16 = 400;
pub const FREQ_MAX_MHZ: u16 = 800;
pub const VOLTAGE_MIN_MV: u16 = NERDQAXE_PP.abs_min_mv;
pub const VOLTAGE_MAX_MV: u16 = NERDQAXE_PP.abs_max_mv;
pub const FREQ_STEP_MHZ: i32 = 12;
pub const VOLTAGE_STEP_MV: i32 = 10;

/// Default target die temperature.
pub const TEMP_TARGET_C: i32 = 65;
/// Step down above this average temperature (not user-settable).
pub const TEMP_BACKOFF_C: i32 = 68;
/// Immediate step down at this instantaneous temperature.
pub const TEMP_PANIC_C: i32 = 69;
/// Step down this far above target.
pub const TEMP_OVER_TARGET_C: i32 = 2;
/// Push only this far below target.
pub const TEMP_SAFE_BELOW_C: i32 = 3;
/// Re-climb toward the plateau only this far below target. Without it a
/// board converged right at target climbed straight back over it: on
/// 2026-11-10 board A re-climbed at 66.0 C (target 66) and latched off
/// eight minutes later.
pub const TEMP_RECLIMB_BELOW_C: i32 = 2;
/// The board latches off when its regulator sensor passes
/// `NERDQAXE_PP.overheat_vr_c` (70 C). Step down at once at this reading.
pub const VR_PANIC_C: f32 = 68.0;
/// Step down when the regulator's average reaches this.
pub const VR_BACKOFF_C: f32 = 65.0;
/// No climbing while the regulator's average is this close to the backoff
/// (60 C by default; it runs 40-50 C in normal operation).
pub const VR_CLIMB_MARGIN_C: f32 = 5.0;
/// Lowest regulator limit a board can be given.
pub const VR_LIMIT_MIN_C: f32 = 45.0;

/// The regulator's over-current trip (IOUT_OC_FAULT_LIMIT, set at
/// bring-up), A. At it the regulator pulls the rail down, as it did on
/// 2026-11-20 (1.0 V for 1.25 V commanded at ~94 A).
pub const CURRENT_TRIP_A: f32 = NERDQAXE_PP.regulator.ifault_a;
/// Default current limit: the regulator's rated current (IMAX: 3 phases x
/// 30 A). The window average above it steps the clock down.
pub const CURRENT_MAX_A: f32 = NERDQAXE_PP.regulator.imax_a as f32;
/// Lowest current limit accepted, A.
pub const CURRENT_LIMIT_MIN_A: f32 = 40.0;
/// No climbing unless the window's peak stays this far under the limit, A
/// (a chip draws more as it warms, so a climb needs room to grow into).
pub const CURRENT_CLIMB_MARGIN_A: f32 = 3.0;
/// Fast guard: a single reading this close to the trip steps down at
/// once, without waiting for the evaluation, A. (NerdQX: 92% of trip.)
pub const CURRENT_GUARD_MARGIN_A: f32 = 2.0;
/// The measured rail this far under the command means the regulator is
/// limiting (collapsed), not drooping, mV.
pub const RAIL_COLLAPSE_MV: f32 = 100.0;
/// Consecutive ticks (2 s each) a collapse must last before the guard acts.
pub const RAIL_COLLAPSE_TICKS: u8 = 2;
/// A fast guard steps the clock down this many notches.
pub const GUARD_FREQ_NOTCHES: i32 = 2;
/// Fast guards act at most this often.
pub const GUARD_INTERVAL: Duration = Duration::from_secs(30);
/// After a hashrate emergency the tuner reverts and pauses this long
/// (NerdQX: 30 minutes) instead of switching itself off.
pub const EMERGENCY_PAUSE: Duration = Duration::from_secs(30 * 60);
/// A second emergency within this long stops the tuning; its guards keep
/// running (NerdQX: 2 hours).
pub const EMERGENCY_WINDOW: Duration = Duration::from_secs(2 * 3600);
/// With no last proven point to go back to, an emergency steps the clock
/// down this many notches (NerdQX: -50 MHz).
pub const EMERGENCY_FREQ_NOTCHES: i32 = 4;

/// A board's own envelope, inside the hard one above. Saved per board;
/// the defaults are the hard envelope. The regulator limits can only be
/// lowered.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TuneLimits {
    pub freq_min_mhz: u16,
    pub freq_max_mhz: u16,
    pub mv_min: u16,
    pub mv_max: u16,
    /// Step down when the regulator's average reaches this, C.
    pub vr_backoff_c: f32,
    /// Step down at once at this regulator reading, C.
    pub vr_panic_c: f32,
    /// Step down when the core current averages above this, A. Climbs
    /// need the window's peak [`CURRENT_CLIMB_MARGIN_A`] under it.
    #[serde(default = "default_amps_max")]
    pub amps_max: f32,
}

fn default_amps_max() -> f32 {
    CURRENT_MAX_A
}

impl Default for TuneLimits {
    fn default() -> Self {
        Self {
            freq_min_mhz: FREQ_MIN_MHZ,
            freq_max_mhz: FREQ_MAX_MHZ,
            mv_min: VOLTAGE_MIN_MV,
            mv_max: VOLTAGE_MAX_MV,
            vr_backoff_c: VR_BACKOFF_C,
            vr_panic_c: VR_PANIC_C,
            amps_max: CURRENT_MAX_A,
        }
    }
}

impl TuneLimits {
    /// Inside the hard envelope, each minimum under its maximum (by at
    /// least one step), the regulator limits never above the defaults and
    /// the backoff under the panic.
    pub fn sanitized(self) -> Self {
        let freq_max = self
            .freq_max_mhz
            .clamp(FREQ_MIN_MHZ + FREQ_STEP_MHZ as u16, FREQ_MAX_MHZ);
        let freq_min = self
            .freq_min_mhz
            .clamp(FREQ_MIN_MHZ, freq_max - FREQ_STEP_MHZ as u16);
        let mv_max = self
            .mv_max
            .clamp(VOLTAGE_MIN_MV + VOLTAGE_STEP_MV as u16, VOLTAGE_MAX_MV);
        let mv_min = self
            .mv_min
            .clamp(VOLTAGE_MIN_MV, mv_max - VOLTAGE_STEP_MV as u16);
        let vr_panic = self.vr_panic_c.clamp(VR_LIMIT_MIN_C + 1.0, VR_PANIC_C);
        let vr_backoff = self
            .vr_backoff_c
            .clamp(VR_LIMIT_MIN_C, (vr_panic - 1.0).min(VR_BACKOFF_C));
        let amps_max = if self.amps_max.is_finite() {
            self.amps_max
        } else {
            CURRENT_MAX_A
        };
        Self {
            freq_min_mhz: freq_min,
            freq_max_mhz: freq_max,
            mv_min,
            mv_max,
            vr_backoff_c: vr_backoff,
            vr_panic_c: vr_panic,
            // Only lower, like the regulator temperatures.
            amps_max: amps_max.clamp(CURRENT_LIMIT_MIN_A, CURRENT_MAX_A),
        }
    }

    /// No climbing at or above this regulator average.
    pub fn vr_climb_max_c(&self) -> f32 {
        self.vr_backoff_c - VR_CLIMB_MARGIN_C
    }
}
/// Lowest target accepted.
pub const TEMP_TARGET_MIN_C: i32 = 45;
/// Highest target accepted (backoff - 2).
pub const TEMP_TARGET_MAX_C: i32 = TEMP_BACKOFF_C - 2;

pub const HASHRATE_DROP_PCT: f64 = 20.0;

// ----- Chip health: is the voltage enough for the clock? -----
// (2026-11-21) Climbs used to add 10 mV with every 12 MHz, the firmware's
// rule, so a board starting low reached 1,250 mV at 525 MHz. Now the clock
// climbs alone and voltage goes up only when the chips fall short at the
// clock they have; when hot, voltage comes down first, until they fall
// short, and only then the clock. "Short" is judged by hashrate, not only
// errors: starved BM1370 cores stop returning nonces rather than return
// bad ones (the 2026-10-08 undervolt lesson).
/// Board hashrate under this share of `clock x cores` is short of voltage.
pub const HEALTH_SHORT_RATIO: f64 = 0.94;
/// At or over this share (and nothing else wrong) there is voltage to spare.
pub const HEALTH_FULL_RATIO: f64 = 0.97;
/// The weakest chip under this share of the median chip is short.
pub const CHIP_SHORT_BALANCE: f64 = 0.85;
/// The weakest chip at or over this share of the median is fine.
pub const CHIP_FULL_BALANCE: f64 = 0.90;
/// Hardware-error rate over the window above which the chips are short.
pub const ERRORS_SHORT: f64 = 0.005;
/// ... and at or under which they are fine.
pub const ERRORS_FULL: f64 = 0.002;
/// Evaluations in a row the chips must be short before voltage is added.
/// One reading under 94% happens by chance about once in 30 (the 5-minute
/// hashrate wanders ~3%); voltage only comes back down when hot, so a
/// chance reading must not add it.
pub const SHORT_CONFIRM_EVALS: u8 = 2;
/// Smallest partial step onto the edge of the clock range (the hash thread
/// accepts a PLL setting within 2 MHz of a request).
pub const EDGE_STEP_MIN_MHZ: i32 = 3;
/// So far short that it is no chance reading (4 standard deviations or
/// more): voltage at once, without waiting for a second reading
/// (2026-11-21: board B read 82% at 741 MHz twice, 10 min, before it got
/// voltage).
pub const HEALTH_DEEP_SHORT_RATIO: f64 = 0.88;
/// ... the weakest chip this far under the median ...
pub const CHIP_DEEP_SHORT_BALANCE: f64 = 0.85;

// ----- Chip health from the chips' own counters (2026-11-25) -----
// The board hashrate above comes from shares, about five a second, so a
// 5-minute reading wanders +/-2.4% on its own (72 h of readings at fixed
// clock and voltage, 2026-11-23/24). Each BM1370 also counts every
// difficulty-1 nonce it finds, ~340 a second, read every 5 s: summed over
// the evaluation interval that is ~8x steadier. With it one reading is
// enough, and the goal can sit where the chips are actually well fed
// (+10 mV is worth about 2 points of "expected" near the knee) instead of
// below the noise.
/// Under this share of expected the chips need voltage.
pub const GOAL_RATIO: f64 = 0.965;
/// ... or the weakest chip under this share of the median.
pub const GOAL_BALANCE: f64 = 0.93;
/// At or over this share of expected, with the weakest chip at or over
/// [`SPARE_BALANCE`], there is voltage to spare (to take away when hot).
/// (0.99 at first; the boards' counters top out at 98.5-99.3% of expected,
/// so board A read "spare" only by rounding and its voltage stayed put
/// while the clock went down 250 MHz. The weakest chip is what shows the
/// voltage running short: 87% when starved, 97-99% when fed.)
pub const SPARE_RATIO: f64 = 0.98;
pub const SPARE_BALANCE: f64 = 0.96;
/// Most chips a board's per-chip readings and trims cover.
pub const MAX_CHIPS: usize = 8;
/// One chip clock trim step and the most a chip runs under the board, MHz
/// (as the chain thread allows).
pub const TRIM_STEP_MHZ: u8 = 12;
pub const TRIM_MAX_MHZ: u8 = 48;
/// A trim stays only if the chip lost no more than this share of its own
/// hashrate for it (it draws less power too); else it is undone.
pub const TRIM_KEEP_LOSS: f64 = 0.01;
/// After a trim that didn't pay, that chip isn't trimmed again for this long.
pub const TRIM_BLOCK: Duration = Duration::from_secs(6 * 3600);
/// After this many trials of a chip that didn't pay at about the same clock
/// and voltage, that chip isn't tried again there (2026-12-01/02: chip 0 of
/// board A lost ~2% on each of three trials, 6 h apart).
pub const TRIM_GIVE_UP_AFTER: u8 = 2;
/// "About the same": the board within this of where the trials failed.
pub const TRIM_GIVE_UP_NEAR_MHZ: u16 = 25;
pub const TRIM_GIVE_UP_NEAR_MV: u16 = 20;
/// A trimmed chip with its share to spare is given 12 MHz back after this
/// long, or once the board's voltage rose 20 mV since the trim.
pub const UNTRIM_PROBE: Duration = Duration::from_secs(6 * 3600);
pub const UNTRIM_MV_RISE: u16 = 20;
/// "One weak chip": the others at least this far over the median.
pub const WEAK_OTHERS_BALANCE: f64 = 0.95;
/// Counter readings (ticks) at one operating point for a precise reading:
/// two minutes.
pub const COUNTER_MIN_TICKS: u32 = 60;
/// Counter readings this long after a step settled are left out (each
/// chip is read once a minute and the settle is a minute), ms.
const COUNTER_LAG_MS: u64 = 20_000;
/// Chip temperature per watt of core power, C/W, to start from; each board
/// learns its own from its steps (the chip temperature change over the
/// power change across a step). Measured 2026-11-26 over 40 steps:
/// board B 0.24, board A 0.35. (The first build assumed 0.14, from a fit
/// that the room's daily swing fooled: its hot cuts were ~2.5x too deep and
/// board A ratcheted down to 465 MHz in an evening.)
pub const RTH_DEFAULT_C_PER_W: f32 = 0.30;
pub const RTH_MIN_C_PER_W: f32 = 0.10;
pub const RTH_MAX_C_PER_W: f32 = 0.60;
/// Weight of each new step's measurement.
pub const RTH_LEARN: f32 = 0.3;
/// When hot, aim this far under `target + 2`.
pub const HOT_AIM_UNDER_C: f32 = 0.5;
/// Climbs stop this far under the target (prediction included).
pub const CLIMB_MARGIN_C: f32 = 0.3;
/// Most clock notches one hot step takes.
pub const HOT_MAX_NOTCHES: i32 = 3;
/// Core power that does not scale with the clock, W (the fits: 19-25 W).
pub const STATIC_POWER_W: f32 = 20.0;
/// A point-table entry older than this is not trusted, s.
pub const TABLE_TRUST_S: u64 = 7 * 86400;
/// ... and older than this is dropped, s.
pub const TABLE_KEEP_S: u64 = 30 * 86400;
/// Most entries kept per board.
pub const TABLE_MAX_POINTS: usize = 400;
/// Readings an entry needs before it is used.
pub const TABLE_MIN_READINGS: u16 = 2;
/// Readings averaged in an entry (older ones fade).
pub const TABLE_AVERAGE_OVER: u16 = 12;
/// ... or this many hardware errors.
pub const ERRORS_DEEP_SHORT: f64 = 0.02;
/// Fewest nonces in a window for its error rate to count.
pub const ERRORS_MIN_NONCES: u64 = 200;
/// A clock found short at the top voltage is not climbed to again for this long.
pub const SHORT_CEILING_TTL: Duration = Duration::from_secs(2 * 3600);
/// Small cores per chip, for the expected hashrate (same table as the console).
pub fn small_cores(chip_model: &str) -> Option<u32> {
    match chip_model {
        "BM1370" => Some(2040),
        "BM1368" => Some(1276),
        "BM1366" => Some(894),
        "BM1397" => Some(672),
        _ => None,
    }
}

/// Whether the chips get enough voltage for their clock, from the window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Health {
    /// Measured / expected hashrate.
    ratio: Option<f64>,
    /// Weakest chip / median chip.
    balance: Option<f64>,
    /// Hardware errors / nonces since the last evaluation.
    errors: Option<f64>,
    /// The ratio comes from the chips' counters (steady), not from shares.
    precise: bool,
}

impl Health {
    fn known(&self) -> bool {
        self.ratio.is_some()
    }

    fn short(&self) -> bool {
        let (r_min, b_min) = if self.precise {
            (GOAL_RATIO, GOAL_BALANCE)
        } else {
            (HEALTH_SHORT_RATIO, CHIP_SHORT_BALANCE)
        };
        self.ratio.is_some_and(|r| r < r_min)
            || self.balance.is_some_and(|b| b < b_min)
            || self.errors.is_some_and(|e| e > ERRORS_SHORT)
    }

    /// Clearly more voltage than the clock needs: some can go.
    fn spare(&self) -> bool {
        if !self.precise {
            return self.full();
        }
        self.ratio.is_some_and(|r| r >= SPARE_RATIO)
            && self.balance.is_none_or(|b| b >= SPARE_BALANCE)
            && self.errors.is_none_or(|e| e <= ERRORS_FULL)
    }

    fn verdict(&self) -> &'static str {
        if !self.known() {
            "unknown"
        } else if self.deep_short() {
            "far short of voltage"
        } else if self.short() {
            "short of voltage"
        } else if self.spare() {
            "voltage to spare"
        } else {
            "healthy"
        }
    }

    /// Short beyond any chance reading: act on one evaluation.
    fn deep_short(&self) -> bool {
        self.ratio.is_some_and(|r| r < HEALTH_DEEP_SHORT_RATIO)
            || self.balance.is_some_and(|b| b < CHIP_DEEP_SHORT_BALANCE)
            || self.errors.is_some_and(|e| e > ERRORS_DEEP_SHORT)
    }

    /// Clearly enough voltage: room to take some away.
    fn full(&self) -> bool {
        self.ratio.is_some_and(|r| r >= HEALTH_FULL_RATIO)
            && self.balance.is_none_or(|b| b >= CHIP_FULL_BALANCE)
            && self.errors.is_none_or(|e| e <= ERRORS_FULL)
    }

    fn describe(&self) -> String {
        let mut out = Vec::new();
        if let Some(r) = self.ratio {
            out.push(format!("{:.0}% of expected", r * 100.0));
        }
        if let Some(b) = self.balance {
            out.push(format!("weakest chip {:.0}% of median", b * 100.0));
        }
        if let Some(e) = self.errors {
            out.push(format!("errors {:.2}%", e * 100.0));
        }
        if out.is_empty() {
            "unknown".into()
        } else {
            if self.ratio.is_some() {
                out.push(if self.precise {
                    "chip counters".into()
                } else {
                    "shares".into()
                });
            }
            out.join(", ")
        }
    }
}

/// Chip health readings collected between evaluations, at one operating
/// point (reset by every step and while not hashing or settling).
#[derive(Clone, Copy, Debug, Default)]
struct HealthAcc {
    ticks: u32,
    counter_ticks: u32,
    counter_ghs: f64,
    balance_ticks: u32,
    balance: f64,
    share_ghs: f64,
    power_w: f64,
    temp_c: f64,
    amps_ticks: u32,
    amps: f64,
    /// Each chip's counter, summed over `chip_ticks` (chain order).
    chip_ticks: u32,
    chip_n: u8,
    chip_ghs: [f64; MAX_CHIPS],
}

/// What one operating point measured, averaged over its last readings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PointStats {
    /// Readings averaged (capped at [`TABLE_AVERAGE_OVER`]).
    pub readings: u16,
    /// Hashrate over expected, 0-1.
    pub ratio: f32,
    /// Weakest chip over the median chip, 0-1 (1 when unknown).
    pub weakest: f32,
    /// Measured hashrate, TH/s.
    pub ths: f32,
    /// Core power, W.
    pub watts: f32,
    /// Core current, A.
    pub amps: f32,
    /// Chip temperature, C.
    pub temp_c: f32,
    /// Last reading, Unix seconds.
    pub seen_unix: u64,
}

impl PointStats {
    fn healthy(&self) -> bool {
        self.readings >= TABLE_MIN_READINGS
            && self.ratio as f64 >= GOAL_RATIO
            && self.weakest as f64 >= GOAL_BALANCE
    }

    /// Short on its readings: one is enough to avoid going back there.
    fn short(&self) -> bool {
        self.readings >= 1 && (self.ratio as f64) < GOAL_RATIO
            || self.readings >= 1 && (self.weakest as f64) < GOAL_BALANCE
    }
}

/// One row of the point table, as saved and as the API shows it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TablePoint {
    pub frequency_mhz: u16,
    pub core_voltage_mv: u16,
    /// Measured with the chips at or above `target - 3` (warm), or cooler.
    pub warm: bool,
    #[serde(flatten)]
    pub stats: PointStats,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What each clock and voltage measured on this board: the tuner's memory
/// of where the chips are healthy and what each point costs in watts.
#[derive(Clone, Debug, Default)]
struct PointTable {
    points: HashMap<(u16, u16, bool), PointStats>,
    dirty: bool,
}

impl PointTable {
    fn from_rows(rows: &[TablePoint], now_unix: u64) -> Self {
        let mut t = Self::default();
        for r in rows {
            if now_unix.saturating_sub(r.stats.seen_unix) <= TABLE_KEEP_S && r.stats.readings > 0 {
                t.points
                    .insert((r.frequency_mhz, r.core_voltage_mv, r.warm), r.stats);
            }
        }
        t
    }

    fn rows(&self) -> Vec<TablePoint> {
        let mut v: Vec<TablePoint> = self
            .points
            .iter()
            .map(|(&(f, mv, warm), s)| TablePoint {
                frequency_mhz: f,
                core_voltage_mv: mv,
                warm,
                stats: *s,
            })
            .collect();
        v.sort_by_key(|r| {
            (
                std::cmp::Reverse(r.frequency_mhz),
                r.core_voltage_mv,
                !r.warm,
            )
        });
        v
    }

    fn record(&mut self, f: u16, mv: u16, warm: bool, reading: PointStats) {
        let e = self.points.entry((f, mv, warm)).or_default();
        let n = (e.readings + 1).min(TABLE_AVERAGE_OVER);
        let k = 1.0 / n as f32;
        let fresh = e.readings == 0;
        let mix = |old: f32, new: f32| if fresh { new } else { old + (new - old) * k };
        *e = PointStats {
            readings: n,
            ratio: mix(e.ratio, reading.ratio),
            weakest: mix(e.weakest, reading.weakest),
            ths: mix(e.ths, reading.ths),
            watts: mix(e.watts, reading.watts),
            amps: mix(e.amps, reading.amps),
            temp_c: mix(e.temp_c, reading.temp_c),
            seen_unix: reading.seen_unix,
        };
        if self.points.len() > TABLE_MAX_POINTS
            && let Some(oldest) = self
                .points
                .iter()
                .min_by_key(|(_, s)| s.seen_unix)
                .map(|(k, _)| *k)
        {
            self.points.remove(&oldest);
        }
        self.dirty = true;
    }

    fn get(&self, f: u16, mv: u16, warm: bool, now_unix: u64) -> Option<&PointStats> {
        self.points
            .get(&(f, mv, warm))
            .filter(|s| now_unix.saturating_sub(s.seen_unix) <= TABLE_TRUST_S)
    }

    fn known_short(&self, f: u16, mv: u16, warm: bool, now_unix: u64) -> bool {
        self.get(f, mv, warm, now_unix).is_some_and(|s| s.short())
    }

    /// The lowest voltage known healthy at this clock, if any.
    fn healthy_mv(&self, f: u16, warm: bool, now_unix: u64) -> Option<u16> {
        self.points
            .iter()
            .filter(|((pf, _, pw), s)| {
                *pf == f
                    && *pw == warm
                    && s.healthy()
                    && now_unix.saturating_sub(s.seen_unix) <= TABLE_TRUST_S
            })
            .map(|(&(_, mv, _), _)| mv)
            .min()
    }

    /// The healthy point with the most hashrate within these bounds.
    #[allow(clippy::too_many_arguments)]
    fn best(
        &self,
        warm: bool,
        freq: std::ops::RangeInclusive<u16>,
        mv: std::ops::RangeInclusive<u16>,
        max_watts: f32,
        max_amps: f32,
        exclude: (u16, u16),
        now_unix: u64,
    ) -> Option<(u16, u16, PointStats)> {
        self.points
            .iter()
            .filter(|((f, v, w), s)| {
                *w == warm
                    && (*f, *v) != exclude
                    && freq.contains(f)
                    && mv.contains(v)
                    && s.healthy()
                    && s.watts <= max_watts
                    && (s.amps <= 0.0 || s.amps <= max_amps)
                    && now_unix.saturating_sub(s.seen_unix) <= TABLE_TRUST_S
            })
            .max_by(|a, b| {
                a.1.ths
                    .total_cmp(&b.1.ths)
                    .then(b.1.watts.total_cmp(&a.1.watts))
            })
            .map(|(&(f, v, _), s)| (f, v, *s))
    }
}
pub const EVAL_INTERVAL: Duration = Duration::from_secs(300);
pub const SETTLE: Duration = Duration::from_secs(60);
pub const NVS_COMMIT_HOLDS: i32 = 3;
pub const VOLTAGE_DELIVERY_TOL_MV: i32 = 30;
pub const SAMPLE_WINDOW: usize = 30;
pub const HISTORY_DEPTH: usize = 64;
/// The firmware's power-management loop period.
pub const TICK: Duration = Duration::from_secs(2);

/// Board model this tuner drives. The envelope above is this board's.
pub const BOARD_MODEL: &str = "NerdQAxe++";

const EVAL_INTERVAL_MS: u64 = EVAL_INTERVAL.as_millis() as u64;
const SETTLE_MS: u64 = SETTLE.as_millis() as u64;

/// Measured core rail above which the board counts as powered, mV.
const RAIL_UP_MIN_MV: f32 = 300.0;

// =============================================================================
//  Types
// =============================================================================

/// Which way the tuner walks the clock when the chip is cool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThermalMode {
    /// Walk the clock down for the best J/TH.
    Efficiency,
    /// Walk the clock up to the thermal ceiling.
    #[default]
    Performance,
}

impl ThermalMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "performance" | "perf" => Some(Self::Performance),
            "efficiency" | "eff" => Some(Self::Efficiency),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Efficiency => "EFFICIENCY",
            Self::Performance => "PERFORMANCE",
        }
    }
}

/// Tuner state, with the firmware's names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TuneState {
    Disabled,
    Settling,
    Evaluating,
    SteppingUp,
    SteppingDown,
    Converged,
    Reverted,
    CappedHigh,
    CappedLow,
}

/// One tick's worth of board readings.
#[derive(Clone, Copy, Debug, Default)]
pub struct TickInput {
    /// Milliseconds on the tuner's monotonic clock.
    pub now_ms: u64,
    /// Hottest ASIC temperature, C.
    pub chip_temp_c: Option<f32>,
    /// Regulator temperature, C (the board's overheat latch watches it too).
    pub vr_temp_c: Option<f32>,
    /// Measured core rail, mV.
    pub vout_mv: Option<f32>,
    /// Core power, W.
    pub power_w: Option<f32>,
    /// Core (regulator output) current, A.
    pub core_current_a: Option<f32>,
    /// The board's own measured hashrate, GH/s.
    pub hashrate_ghs: Option<f64>,
    /// Clock the board reports it was last given, MHz.
    pub board_freq_mhz: Option<u16>,
    /// Whether the board is actually hashing pool work right now.
    pub hashing: bool,
    /// Expected hashrate per MHz of clock (cores x chips), GH/s. `None`
    /// (unknown chip) leaves the firmware's coupled clock+voltage steps.
    pub expected_ghs_per_mhz: Option<f64>,
    /// Weakest chip's hashrate over the median chip's.
    pub chip_balance: Option<f64>,
    /// The chips' own hash counters summed, GH/s: only when every chip
    /// reports (steadier than `hashrate_ghs`, which comes from shares).
    pub chip_counter_ghs: Option<f64>,
    /// Each chip's counter, GH/s, in chain order (index = chain index):
    /// the first `chip_n`, only when every chip reports.
    pub chip_n: u8,
    pub chip_ghs: [f64; MAX_CHIPS],
    /// Good nonces and hardware errors since the daemon started.
    pub nonces: Option<u64>,
    pub hw_errors: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    temp_c: f32,
    vr_c: Option<f32>,
    vout_mv: f32,
    power_w: f32,
    current_a: Option<f32>,
    hashrate_ghs: f64,
    chip_balance: Option<f64>,
}

/// One decision, as kept in the history ring.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct HistoryEntry {
    /// Seconds before the status was taken.
    pub seconds_ago: u64,
    pub frequency_mhz: u16,
    pub core_voltage_mv: u16,
    pub chip_temp_c: f32,
    pub power_w: f32,
    /// Window-average core current, A (0 when not measured).
    pub current_a: f32,
    pub hashrate_ghs: f64,
    pub joules_per_th: f32,
    pub reason: String,
    pub state: TuneState,
}

#[derive(Clone, Debug)]
struct Record {
    at_ms: u64,
    freq: u16,
    mv: u16,
    temp_c: f32,
    power_w: f32,
    current_a: f32,
    hashrate_ghs: f64,
    j_per_th: f32,
    reason: String,
    state: TuneState,
}

/// Something the driver must write to the state file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistEvent {
    /// Third consecutive hold: save the operating point.
    Converged {
        frequency_mhz: u16,
        core_voltage_mv: u16,
    },
    /// Hashrate emergency: save the point it reverted to (the tuner stays
    /// on; a second one within two hours stops it until the next restart).
    Reverted {
        frequency_mhz: u16,
        core_voltage_mv: u16,
    },
    /// Learned chip degrees per watt, in thousandths.
    Rth { milli_c_per_w: u16 },
    /// Each chip's clock trim, MHz under the board's (chain order).
    ChipTrims { mhz: [u8; MAX_CHIPS] },
}

/// Hardware writes the tuner needs. Each returns whether the write landed.
#[async_trait]
pub trait TuneBoard: Send {
    async fn set_voltage(&mut self, millivolts: u16) -> bool;
    async fn set_frequency(&mut self, mhz: u16) -> bool;
    /// Run one chip (chain index) `below_mhz` under the board's clock.
    /// Boards that can't answer false.
    async fn set_chip_trim(&mut self, _chip: u8, _below_mhz: u16) -> bool {
        false
    }
}

/// Snapshot the API returns for `GET /boards/{name}/thermal-tune`.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ThermalTuneStatus {
    pub board: String,
    pub enabled: bool,
    pub mode: ThermalMode,
    pub target_c: i32,
    /// This board's envelope (clock, voltage, regulator limits).
    pub limits: TuneLimits,
    pub state: TuneState,
    /// Why the tuner is in its current state.
    pub reason: String,
    /// Clock the tuner believes is in effect, MHz.
    pub frequency_mhz: u16,
    /// Core voltage the tuner believes is commanded, mV.
    pub core_voltage_mv: u16,
    /// Highest clock sustained through 3 holds this session (PERFORMANCE).
    pub plateau_mhz: Option<u16>,
    /// Window-averaged measured core rail at the last evaluation, mV.
    pub delivered_mv: Option<u16>,
    pub rail_limited: bool,
    pub consecutive_holds: i32,
    pub seconds_to_next_eval: u64,
    /// Samples currently in the averaging window (decisions need 15).
    pub samples: usize,
    /// Whether the board was hashing pool work at the last tick.
    pub hashing: bool,
    /// Core current at the last tick, A.
    pub current_a: Option<f32>,
    /// Peak core current in the last evaluation window, A.
    pub peak_current_a: Option<f32>,
    /// Where the regulator trips, A.
    pub current_trip_a: f32,
    /// Tuning stopped itself after repeated hashrate emergencies; the
    /// guards (temperature, current, rail) still run. Cleared by
    /// re-enabling or a restart.
    pub stopped: bool,
    /// Chip health at the last evaluation.
    pub health: Option<HealthStatus>,
    /// What the tuner keeps the chips at.
    pub goal: String,
    /// Chip degrees per watt the hot steps are sized with.
    pub rth_c_per_w: f32,
    /// What each clock and voltage measured on this board (highest clock
    /// first).
    pub table: Vec<TablePoint>,
    /// Each chip at the last evaluation that had every chip's counter
    /// (chain order): its clock trim and its share against the median
    /// chip, per MHz of its own clock.
    pub chips: Vec<ChipStatus>,
    /// The last chip clock trim decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_note: Option<String>,
    /// Most recent decisions first.
    pub history: Vec<HistoryEntry>,
}

/// One chip as the tuner sees it.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ChipStatus {
    pub index: u8,
    /// MHz under the board's clock (0: with the board).
    pub trim_mhz: u8,
    /// Its hashrate, GH/s.
    pub ghs: f64,
    /// Its hashrate per MHz of its own clock over the median chip's, %.
    pub vs_median_pct: f64,
}

/// Chip health as the tuner judged it.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct HealthStatus {
    /// Hashrate over clock x cores, %.
    pub expected_pct: Option<f64>,
    /// Weakest chip over the median chip, %.
    pub weakest_pct: Option<f64>,
    /// Hardware errors over nonces since the evaluation before, %.
    pub errors_pct: Option<f64>,
    /// "chip counters" (steady) or "shares" (+/-2.4% per reading).
    pub source: String,
    /// "short of voltage", "healthy", "voltage to spare", ...
    pub verdict: String,
}

/// The NerdQAxe++ tuner's part of `PATCH /boards/{name}/tuner` (`thermal`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct ThermalTunePatch {
    pub enabled: Option<bool>,
    pub mode: Option<ThermalMode>,
    /// Target ASIC temperature, C. Clamped to 45-66.
    pub target_c: Option<i32>,
    /// This board's envelope; fields left out keep their value. Clamped to
    /// the hard envelope; regulator limits only lower.
    pub freq_min_mhz: Option<u16>,
    pub freq_max_mhz: Option<u16>,
    pub mv_min: Option<u16>,
    pub mv_max: Option<u16>,
    pub vr_backoff_c: Option<f32>,
    pub vr_panic_c: Option<f32>,
    /// Current limit, A (only lower than the regulator's rated current).
    pub amps_max: Option<f32>,
    /// Back to the hard envelope and default regulator limits.
    #[serde(default)]
    pub reset_limits: bool,
    /// Forget the learned plateau and the saved operating point.
    #[serde(default)]
    pub forget_learned: bool,
}

// =============================================================================
//  The tuner
// =============================================================================

/// One board's tuner. Mirrors the firmware's `Autotune` class.
pub struct ThermalTuner {
    name: String,
    enabled: bool,
    mode: ThermalMode,
    target_c: i32,
    limits: TuneLimits,
    state: TuneState,

    current_freq: u16,
    current_mv: u16,
    last_good_freq: u16,
    last_good_mv: u16,

    plateau_freq: u16,

    delivered_mv: u16,
    rail_limited: bool,
    rail_reassert_done: bool,
    rail_clamp_logged: bool,

    last_decision_ms: u64,
    settle_until_ms: u64,
    consecutive_holds: i32,
    last_eval_hashrate_ghs: f64,
    last_reason: String,

    samples: VecDeque<Sample>,
    history: VecDeque<Record>,
    hashing: bool,
    persist: Vec<PersistEvent>,

    /// Core current at the last tick, and the peak of the last window.
    current_a: Option<f32>,
    peak_current_a: f32,
    /// Ticks in a row the rail has been collapsed under its command.
    rail_collapse_ticks: u8,
    /// When a fast guard last acted.
    last_guard_ms: Option<u64>,
    /// When the last hashrate emergency was.
    last_emergency_ms: Option<u64>,
    /// Tuning stopped after a second emergency; guards still run.
    stopped: bool,

    /// Chip health inputs: expected GH/s per MHz, and the nonce / error
    /// counters now and at the last evaluation.
    expected_ghs_per_mhz: Option<f64>,
    counters_now: Option<(u64, u64)>,
    counters_at_eval: Option<(u64, u64)>,
    /// Health at the last evaluation.
    health: Health,
    /// The last hot step took voltage away (chips were full).
    hot_volts_down: bool,
    /// The clock this hot spell found the voltage floor at: hot steps there
    /// take clock; at another clock the voltage is tried again (a lower
    /// clock needs less).
    hot_floor_mhz: Option<u16>,
    /// Chip C per core W, learned from steps.
    rth: f32,
    /// Landed steps so far, and the reading before the last one:
    /// (steps then, temp, power).
    steps_landed: u32,
    rth_before: Option<(u32, f32, f32)>,
    /// A clock found short at the top voltage, and when.
    short_ceiling: Option<(u16, u64)>,
    /// Evaluations in a row the chips were short.
    short_streak: u8,
    /// Health readings since the last evaluation or step.
    acc: HealthAcc,
    /// What each point measured.
    table: PointTable,
    /// Chip temperature less what the board's own power explains
    /// (`temp - RTH * power`), at the last evaluation: its trend is the
    /// room's.
    ambient_prev: Option<(u64, f32)>,
    /// Each chip's clock trim, MHz under the board (chain order), as the
    /// tuner wants it, and as the board last took it.
    trims: [u8; MAX_CHIPS],
    hw_trims: [u8; MAX_CHIPS],
    /// When each chip was last trimmed or given clock back, and the board
    /// voltage then.
    trim_at: [(u64, u16); MAX_CHIPS],
    /// No trim for a chip before this (a trim that didn't pay).
    trim_blocked_until: [u64; MAX_CHIPS],
    /// Trials that didn't pay, per chip, and the board point of the last.
    trim_failed: [(u8, (u16, u16)); MAX_CHIPS],
    /// A trim being judged: (chip, its GH/s before, board point then,
    /// evaluations waited).
    trim_trial: Option<TrimTrial>,
    /// The last evaluation's per-chip view.
    chips: Option<ChipView>,
    trim_note: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct TrimTrial {
    chip: u8,
    before_ghs: f64,
    point: (u16, u16),
    waited: u8,
}

/// Each chip's counter over an evaluation, against its own clock.
#[derive(Clone, Copy, Debug)]
struct ChipView {
    n: usize,
    ghs: [f64; MAX_CHIPS],
    /// GH/s per MHz of its own clock over the median chip's.
    rel: [f64; MAX_CHIPS],
    weakest: usize,
    /// The second-lowest `rel`.
    second: f64,
}

impl ChipView {
    fn new(n: usize, ghs: [f64; MAX_CHIPS], freq: u16, trims: &[u8; MAX_CHIPS]) -> Option<Self> {
        if !(3..=MAX_CHIPS).contains(&n) || freq == 0 {
            return None;
        }
        let mut per = [0.0; MAX_CHIPS];
        for i in 0..n {
            let clock = freq.saturating_sub(trims[i] as u16).max(1) as f64;
            per[i] = ghs[i] / clock;
        }
        let mut sorted: Vec<f64> = per[..n].to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let median = if n.is_multiple_of(2) {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
        } else {
            sorted[n / 2]
        };
        if median <= 0.0 {
            return None;
        }
        let mut rel = [0.0; MAX_CHIPS];
        for i in 0..n {
            rel[i] = per[i] / median;
        }
        let weakest = (0..n).min_by(|a, b| rel[*a].total_cmp(&rel[*b]))?;
        Some(Self {
            n,
            ghs,
            rel,
            weakest,
            second: sorted[1] / median,
        })
    }

    fn balance(&self) -> f64 {
        self.rel[self.weakest]
    }
}

impl ThermalTuner {
    /// A tuner for a board currently at `freq`/`mv`, enabled or not.
    ///
    /// Like the firmware's `init()`: if enabled, start in SETTLING with a
    /// 60 s settle. The first evaluation waits out the 5 minute interval
    /// from now: the firmware's clock starts at the board's boot, and this
    /// is the moment the board appeared.
    pub fn new(
        name: impl Into<String>,
        freq: u16,
        mv: u16,
        enabled: bool,
        mode: ThermalMode,
        target_c: i32,
        now_ms: u64,
    ) -> Self {
        let mut t = Self {
            name: name.into(),
            enabled,
            mode,
            target_c: clamp_target(target_c),
            limits: TuneLimits::default(),
            state: TuneState::Disabled,
            current_freq: freq,
            current_mv: mv,
            last_good_freq: freq,
            last_good_mv: mv,
            plateau_freq: 0,
            delivered_mv: 0,
            rail_limited: false,
            rail_reassert_done: false,
            rail_clamp_logged: false,
            last_decision_ms: now_ms,
            settle_until_ms: 0,
            consecutive_holds: 0,
            last_eval_hashrate_ghs: 0.0,
            last_reason: String::new(),
            samples: VecDeque::with_capacity(SAMPLE_WINDOW),
            history: VecDeque::with_capacity(HISTORY_DEPTH),
            hashing: false,
            persist: Vec::new(),
            current_a: None,
            peak_current_a: 0.0,
            rail_collapse_ticks: 0,
            last_guard_ms: None,
            last_emergency_ms: None,
            stopped: false,
            expected_ghs_per_mhz: None,
            counters_now: None,
            counters_at_eval: None,
            health: Health::default(),
            hot_volts_down: false,
            hot_floor_mhz: None,
            rth: RTH_DEFAULT_C_PER_W,
            steps_landed: 0,
            rth_before: None,
            short_ceiling: None,
            short_streak: 0,
            acc: HealthAcc::default(),
            table: PointTable::default(),
            ambient_prev: None,
            trims: [0; MAX_CHIPS],
            hw_trims: [0; MAX_CHIPS],
            trim_at: [(0, 0); MAX_CHIPS],
            trim_blocked_until: [0; MAX_CHIPS],
            trim_failed: [(0, (0, 0)); MAX_CHIPS],
            trim_trial: None,
            chips: None,
            trim_note: None,
        };
        info!(
            board = %t.name,
            enabled,
            mode = t.mode.as_str(),
            target_c = t.target_c,
            frequency_mhz = freq,
            core_voltage_mv = mv,
            "Thermal tuner init"
        );
        if enabled {
            t.transition(TuneState::Settling, "boot - settling");
            t.settle_until_ms = now_ms + SETTLE_MS;
        } else {
            t.transition(TuneState::Disabled, "off");
        }
        t
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn state(&self) -> TuneState {
        self.state
    }

    /// Each chip's clock trim, MHz under the board (chain order).
    pub fn chip_trims(&self) -> [u8; MAX_CHIPS] {
        self.trims
    }

    pub fn current(&self) -> (u16, u16) {
        (self.current_freq, self.current_mv)
    }

    /// Persistence work produced since the last call.
    pub fn take_persist(&mut self) -> Vec<PersistEvent> {
        std::mem::take(&mut self.persist)
    }

    /// This board's learned chip degrees per watt.
    pub fn set_rth(&mut self, c_per_w: f32) {
        self.rth = c_per_w.clamp(RTH_MIN_C_PER_W, RTH_MAX_C_PER_W);
    }

    /// The chip clock trims saved for this board; written to the board on
    /// the next tick.
    pub fn set_chip_trims(&mut self, mhz: [u8; MAX_CHIPS], now_ms: u64) {
        for (i, t) in mhz.iter().enumerate() {
            self.trims[i] = (*t).min(TRIM_MAX_MHZ);
            if *t > 0 {
                self.trim_at[i] = (now_ms, self.current_mv);
            }
        }
        if self.trims.iter().any(|t| *t > 0) {
            info!(board = %self.name, trims = ?&self.trims[..], "chip clock trims restored");
        }
    }

    /// Load the point table saved for this board.
    pub fn set_table(&mut self, rows: &[TablePoint]) {
        self.table = PointTable::from_rows(rows, unix_now());
        if !self.table.points.is_empty() {
            info!(board = %self.name, points = self.table.points.len(), "point table loaded");
        }
    }

    /// The table to save, when it changed since the last call.
    pub fn take_table(&mut self) -> Option<Vec<TablePoint>> {
        if !self.table.dirty {
            return None;
        }
        self.table.dirty = false;
        Some(self.table.rows())
    }

    // --- setters (the firmware's REST surface) ------------------------------

    pub fn set_enabled(&mut self, enable: bool, now_ms: u64) {
        // Enabling a tuner that stopped itself restarts the tuning.
        if enable == self.enabled && !(enable && self.stopped) {
            return;
        }
        self.enabled = enable;
        if enable {
            // Snapshot current settings as the "last known good" baseline.
            self.last_good_freq = self.current_freq;
            self.last_good_mv = self.current_mv;
            self.consecutive_holds = 0;
            self.last_eval_hashrate_ghs = 0.0;
            self.plateau_freq = 0;
            self.rail_reassert_done = false;
            self.rail_clamp_logged = false;
            self.samples.clear();
            self.stopped = false;
            self.last_emergency_ms = None;
            self.settle_until_ms = now_ms + SETTLE_MS;
            self.transition(TuneState::Settling, "enabled by user");
            info!(board = %self.name, mode = self.mode.as_str(), target_c = self.target_c,
                "Thermal tuner ENABLED");
        } else {
            self.transition(TuneState::Disabled, "disabled by user");
            info!(board = %self.name, "Thermal tuner DISABLED");
        }
    }

    pub fn set_mode(&mut self, mode: ThermalMode, now_ms: u64) {
        if mode == self.mode {
            return;
        }
        self.mode = mode;
        self.consecutive_holds = 0;
        self.plateau_freq = 0;
        self.rail_reassert_done = false;
        self.rail_clamp_logged = false;
        if self.enabled {
            self.transition(TuneState::Settling, "mode changed");
            self.settle_until_ms = now_ms + SETTLE_MS;
        }
        info!(board = %self.name, mode = mode.as_str(), "Thermal tuner mode changed");
    }

    pub fn set_target(&mut self, target_c: i32) {
        let target_c = clamp_target(target_c);
        if target_c == self.target_c {
            return;
        }
        self.target_c = target_c;
        info!(board = %self.name, target_c, "Thermal tuner target changed");
    }

    /// This board's envelope. A clock or voltage now outside it is moved
    /// inside on the next tick.
    pub fn set_limits(&mut self, limits: TuneLimits) {
        let limits = limits.sanitized();
        if limits == self.limits {
            return;
        }
        self.limits = limits;
        if self.plateau_freq > limits.freq_max_mhz {
            self.plateau_freq = limits.freq_max_mhz;
        }
        info!(board = %self.name, freq_min = limits.freq_min_mhz, freq_max = limits.freq_max_mhz,
            mv_min = limits.mv_min, mv_max = limits.mv_max, vr_backoff_c = limits.vr_backoff_c,
            vr_panic_c = limits.vr_panic_c, amps_max = limits.amps_max, "Thermal tuner limits changed");
    }

    pub fn limits(&self) -> TuneLimits {
        self.limits
    }

    /// Forget what the tuner learned (plateau, holds, last good point):
    /// it starts over from where the board is now.
    pub fn forget_learned(&mut self, now_ms: u64) {
        self.plateau_freq = 0;
        self.consecutive_holds = 0;
        self.last_good_freq = self.current_freq;
        self.last_good_mv = self.current_mv;
        self.last_eval_hashrate_ghs = 0.0;
        self.samples.clear();
        self.acc = HealthAcc::default();
        self.table.points.clear();
        self.table.dirty = true;
        self.short_ceiling = None;
        if self.trims.iter().any(|t| *t > 0) {
            self.trims = [0; MAX_CHIPS];
            self.persist
                .push(PersistEvent::ChipTrims { mhz: self.trims });
        }
        self.trim_trial = None;
        self.trim_blocked_until = [0; MAX_CHIPS];
        self.trim_failed = [(0, (0, 0)); MAX_CHIPS];
        self.trim_note = None;
        if self.enabled {
            self.settle_until_ms = now_ms + SETTLE_MS;
            self.transition(TuneState::Settling, "learned point forgotten");
        }
        info!(board = %self.name, "Thermal tuner: learned point forgotten");
    }

    /// Bring a clock or voltage outside this board's envelope back inside
    /// (after the limits were changed). True if it stepped.
    async fn enforce_limits(&mut self, now_ms: u64, board: &mut dyn TuneBoard) -> bool {
        let l = self.limits;
        let f = self.current_freq.clamp(l.freq_min_mhz, l.freq_max_mhz);
        let v = self.current_mv.clamp(l.mv_min, l.mv_max);
        if f == self.current_freq && v == self.current_mv {
            return false;
        }
        let df = f as i32 - self.current_freq as i32;
        let dv = v as i32 - self.current_mv as i32;
        self.apply_step(df, dv, "board limits changed", now_ms, board)
            .await;
        self.consecutive_holds = 0;
        true
    }

    // --- per-tick work -------------------------------------------------------

    fn sample_tick(&mut self, input: &TickInput) {
        self.hashing = input.hashing;
        if !input.hashing {
            // No pool work: nothing measured now says anything about the
            // silicon. Start the window and the drop baseline afresh once
            // hashing resumes.
            self.samples.clear();
            self.last_eval_hashrate_ghs = 0.0;
            self.counters_at_eval = None;
            self.acc = HealthAcc::default();
            self.ambient_prev = None;
            return;
        }
        let (Some(temp_c), Some(vout_mv), Some(power_w), Some(hashrate_ghs)) = (
            input.chip_temp_c,
            input.vout_mv,
            input.power_w,
            input.hashrate_ghs,
        ) else {
            return;
        };
        if self.samples.len() == SAMPLE_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample {
            temp_c,
            vr_c: input.vr_temp_c,
            vout_mv,
            power_w,
            current_a: input.core_current_a,
            hashrate_ghs,
            chip_balance: input.chip_balance,
        });
        // Health readings for this operating point, once a step settled.
        if input.now_ms >= self.settle_until_ms {
            let a = &mut self.acc;
            a.ticks += 1;
            a.share_ghs += hashrate_ghs;
            a.power_w += power_w as f64;
            a.temp_c += temp_c as f64;
            // Each chip's counter is read once a minute; the first reading
            // after the settle can still reach back over the step.
            if let Some(c) = input.chip_counter_ghs.filter(|c| *c > 0.0)
                && input.now_ms >= self.settle_until_ms + COUNTER_LAG_MS
            {
                a.counter_ticks += 1;
                a.counter_ghs += c;
            }
            if let Some(b) = input.chip_balance {
                a.balance_ticks += 1;
                a.balance += b;
            }
            let n = (input.chip_n as usize).min(MAX_CHIPS);
            if n >= 3
                && input.now_ms >= self.settle_until_ms + COUNTER_LAG_MS
                && (a.chip_ticks == 0 || a.chip_n as usize == n)
            {
                a.chip_ticks += 1;
                a.chip_n = n as u8;
                for i in 0..n {
                    a.chip_ghs[i] += input.chip_ghs[i];
                }
            }
            if let Some(amps) = input.core_current_a {
                a.amps_ticks += 1;
                a.amps += amps as f64;
            }
        }
        self.expected_ghs_per_mhz = input.expected_ghs_per_mhz;
        if let (Some(n), Some(e)) = (input.nonces, input.hw_errors) {
            self.counters_now = Some((n, e));
        }
    }

    fn have_enough_samples(&self) -> bool {
        self.samples.len() >= SAMPLE_WINDOW / 2
    }

    /// Called every [`TICK`]. Cheap except once per evaluation interval.
    pub async fn tick(&mut self, input: TickInput, board: &mut dyn TuneBoard) {
        if !self.enabled || self.state == TuneState::Disabled {
            return;
        }

        self.current_a = input.core_current_a;
        if self.stopped {
            self.hashing = input.hashing;
        } else {
            self.sample_tick(&input);
        }
        let now_ms = input.now_ms;
        self.sync_trims(board).await;

        // === A clock or voltage outside this board's limits: move inside ===
        if !self.stopped && self.enforce_limits(now_ms, board).await {
            self.last_decision_ms = now_ms;
            return;
        }

        // === Fast guards: rail collapse and regulator current ===
        // Every tick, settling or not, and even after the tuning stopped
        // itself: they only ever step down.
        if self.guards(&input, board).await {
            self.last_decision_ms = now_ms;
            if self.stopped {
                self.transition(
                    TuneState::Reverted,
                    "tuning stopped after repeated emergencies; guards active",
                );
            }
            return;
        }

        // === Hard temperature panic: trip regardless of timing ===
        if let Some(chip_now) = input.chip_temp_c
            && chip_now >= TEMP_PANIC_C as f32
            && self.state != TuneState::Settling
        {
            warn!(board = %self.name, chip_c = chip_now, panic_c = TEMP_PANIC_C,
                "PANIC: chip temperature critical - emergency step down");
            self.apply_step(
                -FREQ_STEP_MHZ,
                -VOLTAGE_STEP_MV,
                "panic: chip temp critical",
                now_ms,
                board,
            )
            .await;
            self.settle_until_ms = now_ms + SETTLE_MS;
            self.transition(TuneState::Settling, "panic settling");
            self.last_decision_ms = now_ms;
            if self.stopped {
                self.transition(
                    TuneState::Reverted,
                    "tuning stopped after repeated emergencies; guards active",
                );
            }
            return;
        }

        // === Regulator near the board's overheat latch: same response ===
        if let Some(vr_now) = input.vr_temp_c
            && vr_now >= self.limits.vr_panic_c
            && self.state != TuneState::Settling
        {
            warn!(board = %self.name, vr_c = vr_now, panic_c = self.limits.vr_panic_c,
                latch_c = NERDQAXE_PP.overheat_vr_c,
                "PANIC: regulator temperature critical - emergency step down");
            self.apply_step(
                -FREQ_STEP_MHZ,
                -VOLTAGE_STEP_MV,
                "panic: regulator temp critical",
                now_ms,
                board,
            )
            .await;
            self.settle_until_ms = now_ms + SETTLE_MS;
            self.transition(TuneState::Settling, "panic settling");
            self.last_decision_ms = now_ms;
            if self.stopped {
                self.transition(
                    TuneState::Reverted,
                    "tuning stopped after repeated emergencies; guards active",
                );
            }
            return;
        }

        // Stopped: guards only, no tuning.
        if self.stopped {
            return;
        }

        // === Settling state: wait until the settle window expires ===
        if self.state == TuneState::Settling {
            if now_ms < self.settle_until_ms {
                return;
            }
            self.transition(TuneState::Evaluating, "settle complete");
        }

        // === Time-gated evaluation ===
        if now_ms.saturating_sub(self.last_decision_ms) < EVAL_INTERVAL_MS {
            return;
        }
        if !self.have_enough_samples() {
            return;
        }
        self.evaluate(now_ms, input.board_freq_mhz, board).await;
    }

    /// The fast guards (after the NerdQX tuner's): act within seconds
    /// instead of at the next evaluation, and only ever step down.
    ///
    /// - The rail collapsed under its command (measured more than
    ///   [`RAIL_COLLAPSE_MV`] low for [`RAIL_COLLAPSE_TICKS`] ticks): the
    ///   regulator is limiting, nearly always on current. Write the
    ///   voltage again and take the clock down two notches. The hashrate
    ///   lost meanwhile is not held against the next window.
    /// - A current reading within [`CURRENT_GUARD_MARGIN_A`] of the trip:
    ///   two notches down before the regulator gets there.
    ///
    /// At most once per [`GUARD_INTERVAL`]. True if it acted.
    async fn guards(&mut self, input: &TickInput, board: &mut dyn TuneBoard) -> bool {
        let now_ms = input.now_ms;
        let collapsed = input.hashing
            && input.vout_mv.is_some_and(|v| {
                v > RAIL_UP_MIN_MV && v + RAIL_COLLAPSE_MV < self.current_mv as f32
            });
        self.rail_collapse_ticks = if collapsed {
            self.rail_collapse_ticks.saturating_add(1)
        } else {
            0
        };
        let ready = self
            .last_guard_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= GUARD_INTERVAL.as_millis() as u64);
        if !ready {
            return false;
        }
        let near_trip = input.hashing
            && input
                .core_current_a
                .is_some_and(|a| a >= CURRENT_TRIP_A - CURRENT_GUARD_MARGIN_A);
        let rail = self.rail_collapse_ticks >= RAIL_COLLAPSE_TICKS;
        if !rail && !near_trip {
            return false;
        }
        let vout = input.vout_mv.unwrap_or(0.0);
        let amps = input.core_current_a;
        let reason = if rail {
            warn!(board = %self.name, commanded_mv = self.current_mv, delivered_mv = vout as u32,
                current_a = amps, trip_a = CURRENT_TRIP_A, freq = self.current_freq,
                "GUARD: core rail collapsed under its command - regulator limiting; re-writing the voltage and stepping down");
            let wrote = board.set_voltage(self.current_mv).await;
            if !wrote {
                error!(board = %self.name, mv = self.current_mv, "guard: voltage re-write FAILED");
            }
            format!("guard: rail at {vout:.0} mV for {} mV", self.current_mv)
        } else {
            warn!(board = %self.name, current_a = amps, trip_a = CURRENT_TRIP_A,
                margin_a = CURRENT_GUARD_MARGIN_A, freq = self.current_freq,
                "GUARD: regulator current near its trip - stepping down");
            format!(
                "guard: {:.1} A near the {CURRENT_TRIP_A:.0} A trip",
                amps.unwrap_or(0.0)
            )
        };
        let at_floor = self.current_freq as i32 - FREQ_STEP_MHZ < self.limits.freq_min_mhz as i32;
        let (df, dv) = if at_floor {
            (0, -VOLTAGE_STEP_MV)
        } else {
            (-GUARD_FREQ_NOTCHES * FREQ_STEP_MHZ, 0)
        };
        self.apply_step(df, dv, &reason, now_ms, board).await;
        self.last_guard_ms = Some(now_ms);
        self.rail_collapse_ticks = 0;
        self.consecutive_holds = 0;
        if rail {
            // What was measured while the rail was down says nothing about
            // the silicon; start the window and the drop baseline afresh.
            self.samples.clear();
            self.last_eval_hashrate_ghs = 0.0;
        }
        self.settle_until_ms = now_ms + SETTLE_MS;
        self.transition(TuneState::Settling, &reason);
        let r = Record {
            at_ms: now_ms,
            freq: self.current_freq,
            mv: self.current_mv,
            temp_c: input.chip_temp_c.unwrap_or(0.0),
            power_w: input.power_w.unwrap_or(0.0),
            current_a: amps.unwrap_or(0.0),
            hashrate_ghs: input.hashrate_ghs.unwrap_or(0.0),
            j_per_th: 0.0,
            reason,
            state: self.state,
        };
        self.record(r);
        true
    }

    async fn evaluate(&mut self, now_ms: u64, board_freq: Option<u16>, board: &mut dyn TuneBoard) {
        self.last_decision_ms = now_ms;

        let n = self.samples.len() as f32;
        let avg_temp = self.samples.iter().map(|s| s.temp_c).sum::<f32>() / n;
        let avg_power = self.samples.iter().map(|s| s.power_w).sum::<f32>() / n;
        let avg_vout = self.samples.iter().map(|s| s.vout_mv).sum::<f32>() / n;
        let avg_hr = self.samples.iter().map(|s| s.hashrate_ghs).sum::<f64>() / n as f64;
        let vr_readings: Vec<f32> = self.samples.iter().filter_map(|s| s.vr_c).collect();
        let avg_vr = (!vr_readings.is_empty())
            .then(|| vr_readings.iter().sum::<f32>() / vr_readings.len() as f32);
        let vr_allows_climb = avg_vr.is_none_or(|v| v < self.limits.vr_climb_max_c());
        let amps: Vec<f32> = self.samples.iter().filter_map(|s| s.current_a).collect();
        let avg_amps = (!amps.is_empty()).then(|| amps.iter().sum::<f32>() / amps.len() as f32);
        let peak_amps = amps
            .iter()
            .copied()
            .fold(None, |m: Option<f32>, a| Some(m.map_or(a, |m| m.max(a))));
        self.peak_current_a = peak_amps.unwrap_or(0.0);
        // Climbing adds current; it needs room under the limit to grow into.
        let amps_allow_climb =
            peak_amps.is_none_or(|a| a <= self.limits.amps_max - CURRENT_CLIMB_MARGIN_A);

        // ----- chip health: hashrate against clock x cores, the weakest chip, errors -----
        let balances: Vec<f64> = self.samples.iter().filter_map(|s| s.chip_balance).collect();
        let errors = match (self.counters_at_eval, self.counters_now) {
            (Some((n0, e0)), Some((n1, e1)))
                if n1 >= n0 && e1 >= e0 && (n1 - n0) + (e1 - e0) >= ERRORS_MIN_NONCES =>
            {
                Some((e1 - e0) as f64 / ((n1 - n0) + (e1 - e0)) as f64)
            }
            _ => None,
        };
        self.counters_at_eval = self.counters_now;
        // The chips' counters over everything measured at this point since
        // it settled, when they cover two minutes; else the shares.
        let acc = std::mem::take(&mut self.acc);
        let precise = acc.counter_ticks >= COUNTER_MIN_TICKS;
        let measured_ghs = if precise {
            acc.counter_ghs / acc.counter_ticks as f64
        } else {
            avg_hr
        };
        // Each chip against its own clock, when every chip's counter
        // covered the readings.
        let view = if acc.chip_ticks >= COUNTER_MIN_TICKS {
            let t = acc.chip_ticks as f64;
            let mut g = [0.0; MAX_CHIPS];
            for (i, x) in g.iter_mut().enumerate().take(acc.chip_n as usize) {
                *x = acc.chip_ghs[i] / t;
            }
            ChipView::new(acc.chip_n as usize, g, self.current_freq, &self.trims)
        } else {
            None
        };
        if view.is_some() {
            self.chips = view;
        }
        // A trimmed chip is expected at its own clock, and judged against
        // the others per MHz.
        let trimmed = self.trims.iter().any(|t| *t > 0);
        let n_chips = view
            .map(|v| v.n)
            .or(self.chips.map(|v| v.n))
            .unwrap_or(4)
            .max(1);
        let trim_sum: u32 = self.trims[..n_chips.min(MAX_CHIPS)]
            .iter()
            .map(|t| *t as u32)
            .sum();
        let eff_freq = self.current_freq as f64 - trim_sum as f64 / n_chips as f64;
        let health = Health {
            ratio: self
                .expected_ghs_per_mhz
                .filter(|g| *g > 0.0 && self.current_freq > 0)
                .map(|g| measured_ghs / (g * eff_freq.max(1.0))),
            balance: if let Some(v) = view.filter(|_| trimmed) {
                Some(v.balance())
            } else if acc.balance_ticks >= COUNTER_MIN_TICKS {
                Some(acc.balance / acc.balance_ticks as f64)
            } else {
                (!balances.is_empty()).then(|| balances.iter().sum::<f64>() / balances.len() as f64)
            },
            errors,
            precise,
        };
        self.health = health;
        let warm = avg_temp >= (self.target_c - TEMP_SAFE_BELOW_C) as f32;
        let now_unix = unix_now();
        // Remember what this point measured (a reading spanning a step or
        // a settle never gets here: both reset the readings).
        if let Some(ratio) = health.ratio
            && acc.ticks >= COUNTER_MIN_TICKS
        {
            let t = acc.ticks as f64;
            self.table.record(
                self.current_freq,
                self.current_mv,
                warm,
                PointStats {
                    readings: 1,
                    ratio: ratio as f32,
                    weakest: health.balance.unwrap_or(1.0) as f32,
                    ths: (measured_ghs / 1000.0) as f32,
                    watts: (acc.power_w / t) as f32,
                    amps: if acc.amps_ticks > 0 {
                        (acc.amps / acc.amps_ticks as f64) as f32
                    } else {
                        0.0
                    },
                    temp_c: (acc.temp_c / t) as f32,
                    seen_unix: now_unix,
                },
            );
        }
        // The room's trend: chip temperature less what the board's power
        // explains, against the evaluation before.
        // This board's degrees per watt, from the step before this reading:
        // the reading just before it against this one, all at the new point.
        if let Some((steps, t0, p0)) = self.rth_before
            && steps + 1 == self.steps_landed
            && acc.ticks >= COUNTER_MIN_TICKS
            && (avg_power - p0).abs() >= 1.0
        {
            let sample = (avg_temp - t0) / (avg_power - p0);
            if (0.05..=1.0).contains(&sample) {
                let before = self.rth;
                self.rth = (self.rth + (sample - self.rth) * RTH_LEARN)
                    .clamp(RTH_MIN_C_PER_W, RTH_MAX_C_PER_W);
                debug!(board = %self.name, sample, rth = self.rth, before, "degrees per watt learned from a step");
                self.persist.push(PersistEvent::Rth {
                    milli_c_per_w: (self.rth * 1000.0).round() as u16,
                });
            }
        }
        self.rth_before = Some((self.steps_landed, avg_temp, avg_power));
        let ambient_now = avg_temp - self.rth * avg_power;
        let ambient_rise = self
            .ambient_prev
            .filter(|(at, _)| now_ms.saturating_sub(*at) <= 2 * EVAL_INTERVAL_MS)
            .map(|(_, a)| ambient_now - a);
        self.ambient_prev = Some((now_ms, ambient_now));
        self.short_streak = if health.short() {
            self.short_streak.saturating_add(1)
        } else {
            0
        };
        if self
            .short_ceiling
            .is_some_and(|(_, at)| now_ms.saturating_sub(at) > SHORT_CEILING_TTL.as_millis() as u64)
        {
            self.short_ceiling = None;
        }

        // ----- reconcile bookkeeping with what the board reports -----
        if let Some(b_freq) = board_freq
            && b_freq > 0
            && b_freq != self.current_freq
        {
            warn!(board = %self.name, bookkept = self.current_freq, reported = b_freq,
                "reconcile: adopting the clock the board reports");
            self.current_freq = b_freq;
        }

        // ----- delivered-voltage guard -----
        self.delivered_mv = (avg_vout + 0.5) as u16;
        let was_limited = self.rail_limited;
        self.rail_limited =
            (self.delivered_mv as i32 + VOLTAGE_DELIVERY_TOL_MV) < self.current_mv as i32;
        if self.rail_limited && !was_limited {
            warn!(board = %self.name, commanded_mv = self.current_mv, delivered_mv = self.delivered_mv,
                tol_mv = VOLTAGE_DELIVERY_TOL_MV,
                "RAIL LIMITED: rail delivers less than commanded - climbs frozen until it recovers");
        } else if !self.rail_limited && was_limited {
            info!(board = %self.name, commanded_mv = self.current_mv, delivered_mv = self.delivered_mv,
                "rail delivery recovered - climbs unfrozen");
            self.rail_reassert_done = false;
            self.rail_clamp_logged = false;
        }

        // ----- one-shot re-assert of the commanded voltage -----
        if self.rail_limited && !self.rail_reassert_done {
            self.rail_reassert_done = true;
            let wrote = board.set_voltage(self.current_mv).await;
            warn!(board = %self.name, commanded_mv = self.current_mv,
                write = if wrote { "accepted" } else { "FAILED" },
                "re-asserting commanded voltage once; delivery re-checked next evaluation");
        } else if self.rail_limited && self.rail_reassert_done && !self.rail_clamp_logged {
            self.rail_clamp_logged = true;
            error!(board = %self.name, delivered_mv = self.delivered_mv, commanded_mv = self.current_mv,
                "re-assert did not restore delivery - genuine rail clamp, climbs remain frozen");
        }

        let j_per_th = if avg_hr > 1.0 {
            avg_power / (avg_hr as f32 / 1000.0)
        } else {
            0.0
        };

        info!(
            board = %self.name,
            freq = self.current_freq,
            mv = self.current_mv,
            avg_t = format!("{avg_temp:.1}"),
            avg_p = format!("{avg_power:.1}"),
            avg_hr_ghs = format!("{avg_hr:.1}"),
            j_th = format!("{j_per_th:.2}"),
            mode = self.mode.as_str(),
            target = self.target_c,
            state = ?self.state,
            holds = self.consecutive_holds,
            plateau = self.plateau_freq,
            v_del = self.delivered_mv,
            rail_limited = self.rail_limited,
            avg_a = avg_amps.map(|a| format!("{a:.1}")),
            peak_a = peak_amps.map(|a| format!("{a:.1}")),
            amps_max = self.limits.amps_max,
            chips = %health.describe(),
            "thermal tune evaluate"
        );

        let rec = |t: &Self, reason: String| Record {
            at_ms: now_ms,
            freq: t.current_freq,
            mv: t.current_mv,
            temp_c: avg_temp,
            power_w: avg_power,
            current_a: avg_amps.unwrap_or(0.0),
            hashrate_ghs: avg_hr,
            j_per_th,
            reason,
            state: t.state,
        };

        // ----- 1. Catastrophic hashrate drop: emergency revert -----
        // As in the NerdQX tuner: back to the last proven point (or four
        // notches down if this is it) and a 30 minute pause. Only a second
        // emergency within two hours stops the tuning, and even then the
        // guards keep running. (It used to switch the tuner off for good,
        // saved, which left a board on its last clock with nothing to step
        // it down: 2026-11-20.)
        if self.last_eval_hashrate_ghs > 100.0
            && avg_hr < self.last_eval_hashrate_ghs * (1.0 - HASHRATE_DROP_PCT / 100.0)
        {
            let drop = 100.0 * (1.0 - avg_hr / self.last_eval_hashrate_ghs);
            let second = self
                .last_emergency_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < EMERGENCY_WINDOW.as_millis() as u64);
            self.last_emergency_ms = Some(now_ms);
            error!(board = %self.name, from_ghs = self.last_eval_hashrate_ghs, to_ghs = avg_hr,
                drop_pct = format!("{drop:.0}"), second, "REVERT: hashrate dropped");
            let (df, dv) = if (self.last_good_freq, self.last_good_mv)
                != (self.current_freq, self.current_mv)
            {
                (
                    self.last_good_freq as i32 - self.current_freq as i32,
                    self.last_good_mv as i32 - self.current_mv as i32,
                )
            } else {
                (-EMERGENCY_FREQ_NOTCHES * FREQ_STEP_MHZ, 0)
            };
            if !self
                .apply_step(df, dv, "emergency revert", now_ms, board)
                .await
            {
                error!(board = %self.name, freq = self.current_freq, mv = self.current_mv,
                    "revert writes incomplete");
            }
            self.persist.push(PersistEvent::Reverted {
                frequency_mhz: self.current_freq,
                core_voltage_mv: self.current_mv,
            });
            self.last_good_freq = self.current_freq;
            self.last_good_mv = self.current_mv;
            self.consecutive_holds = 0;
            self.samples.clear();
            self.last_eval_hashrate_ghs = 0.0;
            if second {
                self.stopped = true;
                error!(board = %self.name,
                    "second hashrate emergency within 2 h: tuning stopped (guards stay on) until re-enabled or restarted");
                self.transition(
                    TuneState::Reverted,
                    "tuning stopped after repeated emergencies; guards active",
                );
            } else {
                self.settle_until_ms = now_ms + EMERGENCY_PAUSE.as_millis() as u64;
                self.transition(
                    TuneState::Settling,
                    "paused 30 min after a hashrate emergency",
                );
            }
            let r = rec(self, format!("reverted hr drop {drop:.0}%"));
            self.record(r);
            return;
        }
        self.last_eval_hashrate_ghs = avg_hr;

        // ----- 1b. A chip clock trim on trial: keep it if it paid -----
        if let Some(mut tr) = self.trim_trial.take() {
            let c = tr.chip as usize;
            let same_point = (self.current_freq, self.current_mv) == tr.point;
            let verdict = match view {
                Some(v) if same_point && c < v.n => {
                    let after = v.ghs[c];
                    let change = 100.0 * (after / tr.before_ghs.max(1.0) - 1.0);
                    if after >= tr.before_ghs * (1.0 - TRIM_KEEP_LOSS) {
                        let note = format!(
                            "chip {c} trim to {} MHz under the board kept: {:.0} -> {:.0} GH/s ({change:+.1}%) on {} MHz less",
                            self.trims[c], tr.before_ghs, after, TRIM_STEP_MHZ
                        );
                        info!(board = %self.name, chip = c, trim = self.trims[c], before = tr.before_ghs, after, "chip clock trim kept");
                        self.trim_note = Some(note);
                        None
                    } else {
                        Some((
                            true,
                            format!(
                                "chip {c} trim undone: {:.0} -> {:.0} GH/s ({change:+.1}%), the clock cost more than it gained",
                                tr.before_ghs, after
                            ),
                        ))
                    }
                }
                _ if !same_point => Some((
                    false,
                    format!("chip {c} trim undone: the board stepped before it could be judged"),
                )),
                _ => {
                    tr.waited += 1;
                    if tr.waited >= 3 {
                        Some((
                            false,
                            format!("chip {c} trim undone: its counter didn't report to judge it"),
                        ))
                    } else {
                        self.trim_trial = Some(tr);
                        None
                    }
                }
            };
            if let Some((block, mut why)) = verdict {
                if block {
                    self.trim_blocked_until[c] = now_ms + TRIM_BLOCK.as_millis() as u64;
                    let near = self.trim_given_up_near(c);
                    let n = if near { self.trim_failed[c].0 } else { 0 }.saturating_add(1);
                    self.trim_failed[c] = (n, (self.current_freq, self.current_mv));
                    if n >= TRIM_GIVE_UP_AFTER {
                        why.push_str(&format!(
                            "; {n} trials of chip {c} didn't pay here: not tried again until the board is {TRIM_GIVE_UP_NEAR_MHZ} MHz or {TRIM_GIVE_UP_NEAR_MV} mV away"
                        ));
                    }
                }
                let back = self.trims[c].saturating_sub(TRIM_STEP_MHZ);
                let ok = self.write_trim(c, back, &why, now_ms, board).await;
                self.consecutive_holds = 0;
                let r = rec(
                    self,
                    if ok {
                        why
                    } else {
                        format!("{why}: WRITE FAILED")
                    },
                );
                self.record(r);
                return;
            }
        }

        // ----- 2. Too hot (hard safety net): step down -----
        // Clock and voltage, unless the chips have no voltage to spare:
        // then the 10 mV would leave them short, and the next evaluation
        // would put it back for another 12 MHz (2026-12-01, board A, three
        // times in one evening: 24 MHz a step at the same voltage). Clock
        // alone sheds less heat a step; the next evaluation takes more if
        // it is still hot.
        if avg_temp >= TEMP_BACKOFF_C as f32 {
            // (At the lowest clock only the voltage is left to give.)
            let keep_v =
                health.known() && !health.spare() && self.current_freq > self.limits.freq_min_mhz;
            let ok = self
                .apply_step(
                    -FREQ_STEP_MHZ,
                    if keep_v { 0 } else { -VOLTAGE_STEP_MV },
                    if keep_v {
                        "chip temp above backoff threshold (clock only: no voltage to spare)"
                    } else {
                        "chip temp above backoff threshold"
                    },
                    now_ms,
                    board,
                )
                .await;
            self.consecutive_holds = 0;
            let reason = if ok {
                format!(
                    "step down: temp {avg_temp:.1}C{}",
                    if keep_v { ", clock only" } else { "" }
                )
            } else {
                "step down WRITE FAILED".to_string()
            };
            let r = rec(self, reason);
            self.record(r);
            return;
        }

        // ----- 2b. Above target + hysteresis: shed what the heat needs -----
        // Sized by the board's own degrees per watt: back to half a degree
        // under the line, plus what the room added since the last reading.
        // A room cooling off by itself, barely over the line, is left to.
        let hot_line = (self.target_c + TEMP_OVER_TARGET_C) as f32;
        if avg_temp > hot_line {
            let rise = ambient_rise.unwrap_or(0.0);
            if health.known() && rise <= -0.15 && avg_temp < hot_line + 0.3 {
                self.consecutive_holds = 0;
                self.transition(
                    TuneState::Converged,
                    "warm but the room is cooling: waiting",
                );
                let r = rec(
                    self,
                    format!("hold: {avg_temp:.1}C, room cooling {rise:+.1}C"),
                );
                self.record(r);
                return;
            }
            let shed_w = ((avg_temp - (hot_line - HOT_AIM_UNDER_C)) + rise.max(0.0)) / self.rth;
            let (df, dv, how) = self.hot_step(&health, shed_w, avg_power, warm, now_unix);
            let ok = self
                .apply_step(
                    df,
                    dv,
                    "chip temp above user target + hysteresis",
                    now_ms,
                    board,
                )
                .await;
            self.consecutive_holds = 0;
            let reason = if ok {
                format!(
                    "step down ({how}): {avg_temp:.1}C > target {}C+{}",
                    self.target_c, TEMP_OVER_TARGET_C
                )
            } else {
                "step down WRITE FAILED".to_string()
            };
            let r = rec(self, reason);
            self.record(r);
            return;
        }

        // ----- 2c. Regulator hot: step down clock and voltage -----
        if let Some(vr) = avg_vr
            && vr >= self.limits.vr_backoff_c
        {
            let one_notch = self.watts_per_notch(avg_power);
            let (df, dv, how) = self.hot_step(&health, one_notch, avg_power, warm, now_unix);
            let ok = self
                .apply_step(df, dv, "regulator temp above backoff", now_ms, board)
                .await;
            self.consecutive_holds = 0;
            let reason = if ok {
                format!(
                    "step down ({how}): regulator {vr:.1}C >= {}C",
                    self.limits.vr_backoff_c
                )
            } else {
                "step down WRITE FAILED".to_string()
            };
            let r = rec(self, reason);
            self.record(r);
            return;
        }

        // ----- 2d. Regulator current over the board's limit: step down -----
        if let Some(a) = avg_amps
            && a > self.limits.amps_max
        {
            let at_floor =
                self.current_freq as i32 - FREQ_STEP_MHZ < self.limits.freq_min_mhz as i32;
            let (df, dv) = if health.known() {
                // Voltage first here too: less voltage is less current
                // without giving up clock, while the chips stay full.
                let one_notch = self.watts_per_notch(avg_power);
                let (df, dv, _) = self.hot_step(&health, one_notch, avg_power, warm, now_unix);
                (df, dv)
            } else if at_floor
                && self.current_mv as i32 - VOLTAGE_STEP_MV >= self.limits.mv_min as i32
            {
                (0, -VOLTAGE_STEP_MV)
            } else {
                (-FREQ_STEP_MHZ, 0)
            };
            let ok = self
                .apply_step(df, dv, "core current above the limit", now_ms, board)
                .await;
            self.consecutive_holds = 0;
            let reason = if ok {
                format!("step down: {a:.1} A > {:.0} A", self.limits.amps_max)
            } else {
                "step down WRITE FAILED".to_string()
            };
            let r = rec(self, reason);
            self.record(r);
            return;
        }

        // ----- 3. (Reject-rate step-down removed in the firmware, v10.6.4.) -----

        // ----- 4. Healthy: push in the mode's direction when well below target -----
        let in_safe_below_band = avg_temp < (self.target_c - TEMP_SAFE_BELOW_C) as f32;
        // Not hot this time: the hot spell's voltage search is over; once
        // well below target the next spell searches again.
        self.hot_volts_down = false;
        if in_safe_below_band {
            self.hot_floor_mhz = None;
        }

        // ----- 4a. Chips short of voltage for their clock: more voltage -----
        // Below the target: voltage, straight to what this clock is known
        // to need. Between the target and the hot line (where the boards
        // spend most of the day; 2026-11-24 they sat short there for an
        // hour and a half with nothing done): a known healthy point for no
        // more watts, else 10 mV more and 12 MHz less, about the same heat.
        let v_room = self.current_mv as i32 + VOLTAGE_STEP_MV <= self.limits.mv_max as i32;
        let room = v_room && vr_allows_climb && amps_allow_climb;
        // A counter reading is steady enough to act on alone; a share
        // reading needs a second. A clock step with no voltage to give costs
        // hashrate for 2 h: one reading more (2026-11-22: two chance 93%
        // share readings at 87.6 A took board A from 789 to 777 MHz).
        let confirm_volts = if health.precise {
            1
        } else {
            SHORT_CONFIRM_EVALS
        };
        let confirm_clock = if health.precise {
            2
        } else if !v_room {
            SHORT_CONFIRM_EVALS
        } else {
            SHORT_CONFIRM_EVALS + 1
        };
        let near_target = avg_temp >= self.target_c as f32;
        let volts_confirmed = self.short_streak >= confirm_volts || health.deep_short();
        let clock_confirmed = self.short_streak >= confirm_clock || health.deep_short();
        if health.short() && !self.rail_limited {
            // One chip short while the others are fine, where the board
            // would otherwise give up clock on all of them or more heat:
            // that chip alone runs 12 MHz lower, on trial.
            if (near_target || !room)
                && volts_confirmed
                && let Some(v) = view
                && let Some((c, why)) = self.trim_candidate(&v, now_ms)
            {
                self.start_trim_trial(c, &v, &why, now_ms, board).await;
                self.consecutive_holds = 0;
                let r = rec(self, format!("{why} ({})", health.describe()));
                self.record(r);
                return;
            }
            let max_amps = self.limits.amps_max - CURRENT_CLIMB_MARGIN_A;
            let step: Option<(i32, i32, String)> = if room && !near_target && volts_confirmed {
                let dv = self.voltage_jump(warm, now_unix, peak_amps);
                Some(if dv > VOLTAGE_STEP_MV {
                    (
                        0,
                        dv,
                        format!(
                            "chips short of voltage: {dv} mV up, to what {} MHz is known to need",
                            self.current_freq
                        ),
                    )
                } else {
                    (0, dv, "chips short of voltage: voltage up".to_string())
                })
            } else if room && near_target && volts_confirmed {
                let (f, mv) = (self.current_freq, self.current_mv);
                let known = self
                    .table
                    .best(
                        warm,
                        f.saturating_sub(2 * FREQ_STEP_MHZ as u16)..=f,
                        mv..=mv + 3 * VOLTAGE_STEP_MV as u16,
                        avg_power + 0.5,
                        max_amps,
                        (f, mv),
                        now_unix,
                    )
                    .filter(|(_, _, s)| s.ths as f64 * 1000.0 >= measured_ghs * 0.98);
                Some(match known {
                    Some((kf, kmv, s)) => (
                        kf as i32 - f as i32,
                        kmv as i32 - mv as i32,
                        format!(
                            "chips short near the target: to {kf} MHz / {kmv} mV, known healthy ({:.2} TH/s at {:.0} W)",
                            s.ths, s.watts
                        ),
                    ),
                    None => (
                        -FREQ_STEP_MHZ,
                        VOLTAGE_STEP_MV,
                        "chips short near the target: 10 mV more, 12 MHz less (about the same heat)".to_string(),
                    ),
                })
            } else if !room && clock_confirmed {
                // No voltage to give: this clock is too high for them here.
                self.short_ceiling = Some((self.current_freq, now_ms));
                let why = if !v_room {
                    "chips short at the top voltage: clock down"
                } else if !amps_allow_climb {
                    "chips short, no voltage room under the current limit: clock down"
                } else {
                    "chips short, no voltage room with the regulator warm: clock down"
                };
                Some((-FREQ_STEP_MHZ, 0, why.to_string()))
            } else {
                None
            };
            if let Some((df, dv, why)) = step {
                let ok = self.apply_step(df, dv, &why, now_ms, board).await;
                self.consecutive_holds = 0;
                let r = rec(
                    self,
                    if ok {
                        format!("{why} ({})", health.describe())
                    } else {
                        format!("{why}: WRITE FAILED")
                    },
                );
                self.record(r);
                return;
            }
        }
        // ----- 4b. One chip keeps the voltage on the others: trim it -----
        // Healthy, but the voltage can't come off (when warm, or to save
        // power) only because one chip lacks the 96% the others have. A
        // trial: kept only if that chip's own hashrate holds.
        if !health.short()
            && !self.rail_limited
            && (warm || self.mode == ThermalMode::Efficiency)
            && self.trim_trial.is_none()
            && let Some(v) = view
            && let Some((c, why)) = self.spare_trim_candidate(&v, now_ms)
        {
            self.start_trim_trial(c, &v, &why, now_ms, board).await;
            self.consecutive_holds = 0;
            let r = rec(self, format!("{why} ({})", health.describe()));
            self.record(r);
            return;
        }

        // ----- 4c. A trimmed chip with its share to spare: clock back -----
        // After 6 h, or once the board's voltage rose 20 mV since the trim
        // (more voltage may carry the chip's full clock again).
        if self.trim_trial.is_none()
            && let Some(v) = view
            && let Some(c) = (0..v.n).find(|&i| {
                self.trims[i] > 0
                    && v.rel[i] >= SPARE_BALANCE
                    && (now_ms.saturating_sub(self.trim_at[i].0) >= UNTRIM_PROBE.as_millis() as u64
                        || self.current_mv >= self.trim_at[i].1 + UNTRIM_MV_RISE)
            })
        {
            let to = self.trims[c].saturating_sub(TRIM_STEP_MHZ);
            let why = format!(
                "chip {c} has its share to spare ({:.0}% of the median per MHz): {} MHz under the board, was {}",
                v.rel[c] * 100.0,
                to,
                self.trims[c]
            );
            let ok = self.write_trim(c, to, &why, now_ms, board).await;
            self.consecutive_holds = 0;
            let r = rec(
                self,
                if ok {
                    why
                } else {
                    format!("{why}: WRITE FAILED")
                },
            );
            self.record(r);
            return;
        }

        // The next clock up was short at the top voltage within the last 2 h.
        let next_is_short = self
            .short_ceiling
            .is_some_and(|(c, _)| self.current_freq + FREQ_STEP_MHZ as u16 >= c);
        // With chip health known the clock climbs alone; voltage follows only
        // when the chips need it (4a). Unknown chips: the firmware's +12/+10.
        // The last notch toward the clock range's edge lands on the edge
        // (2026-11-21: board B stopped at 789 MHz under an 800 MHz ceiling,
        // since 801 was out of range). A step under 2 MHz isn't worth a write.
        let up_step = FREQ_STEP_MHZ.min(self.limits.freq_max_mhz as i32 - self.current_freq as i32);
        let down_step =
            FREQ_STEP_MHZ.min(self.current_freq as i32 - self.limits.freq_min_mhz as i32);
        // ... except that when the table knows the next clock needs more
        // voltage, the climb takes it along (voltage first), up to 20 mV.
        let climb_dv = if !health.known() {
            self.voltage_up_delta()
        } else {
            let next = (self.current_freq as i32 + up_step) as u16;
            self.table
                .healthy_mv(next, warm, now_unix)
                .filter(|mv| *mv > self.current_mv)
                .map(|mv| {
                    ((mv - self.current_mv) as i32)
                        .min(2 * VOLTAGE_STEP_MV)
                        .min(self.limits.mv_max as i32 - self.current_mv as i32)
                })
                .unwrap_or(0)
        };

        match self.mode {
            ThermalMode::Efficiency => {
                // Voltage the chips don't need is heat for nothing: take it,
                // unless the table knows 10 mV less is short here.
                let below = self.current_mv.saturating_sub(VOLTAGE_STEP_MV as u16);
                if health.spare()
                    && health.precise
                    && !near_target
                    && below >= self.limits.mv_min
                    && !self
                        .table
                        .known_short(self.current_freq, below, warm, now_unix)
                {
                    let why = "efficiency: chips have voltage to spare: voltage down";
                    let ok = self
                        .apply_step(0, -VOLTAGE_STEP_MV, why, now_ms, board)
                        .await;
                    self.consecutive_holds = 0;
                    let r = rec(
                        self,
                        if ok {
                            format!("{why} ({})", health.describe())
                        } else {
                            format!("{why}: WRITE FAILED")
                        },
                    );
                    self.record(r);
                    return;
                }
                if down_step >= EDGE_STEP_MIN_MHZ && in_safe_below_band {
                    let ok = self
                        .apply_step(-down_step, 0, "efficiency: try lower freq", now_ms, board)
                        .await;
                    self.consecutive_holds = 0;
                    let r = rec(
                        self,
                        if ok {
                            "eff: trial step down"
                        } else {
                            "eff step WRITE FAILED"
                        }
                        .to_string(),
                    );
                    self.record(r);
                    return;
                }
            }
            ThermalMode::Performance => {
                // With chip health known, climb while the step is predicted to
                // stay under the target (one notch is ~0.3-0.4 C here), not
                // only 3 C under it, where the firmware's rule left them.
                let step_w = self.watts_per_notch(avg_power) * up_step.max(0) as f32
                    / FREQ_STEP_MHZ as f32
                    + climb_dv.max(0) as f32 / VOLTAGE_STEP_MV as f32 * 0.017 * avg_power;
                let predicted = avg_temp + self.rth * step_w + ambient_rise.unwrap_or(0.0).max(0.0);
                let room_to_target =
                    health.known() && predicted < self.target_c as f32 - CLIMB_MARGIN_C;
                if (in_safe_below_band || room_to_target)
                    && vr_allows_climb
                    && amps_allow_climb
                    && !self.rail_limited
                    && !next_is_short
                    && !health.short()
                    && up_step >= EDGE_STEP_MIN_MHZ
                {
                    let v_delta = climb_dv;
                    let ok = self
                        .apply_step(up_step, v_delta, "performance: room to grow", now_ms, board)
                        .await;
                    self.consecutive_holds = 0;
                    let r = rec(
                        self,
                        if ok {
                            "perf: trial step up"
                        } else {
                            "perf step-up ABORTED (write)"
                        }
                        .to_string(),
                    );
                    self.record(r);
                    return;
                }

                // ----- 4b. Plateau-memory re-climb -----
                if !in_safe_below_band
                    && vr_allows_climb
                    && amps_allow_climb
                    && !self.rail_limited
                    && self.plateau_freq > 0
                    && avg_temp < (self.target_c - TEMP_RECLIMB_BELOW_C) as f32
                    && self.current_freq as i32 + FREQ_STEP_MHZ <= self.plateau_freq as i32
                    && self.current_freq as i32 + FREQ_STEP_MHZ <= self.limits.freq_max_mhz as i32
                    && !next_is_short
                    && !health.short()
                {
                    let v_delta = climb_dv;
                    let ok = self
                        .apply_step(
                            FREQ_STEP_MHZ,
                            v_delta,
                            "re-climb toward plateau",
                            now_ms,
                            board,
                        )
                        .await;
                    self.consecutive_holds = 0;
                    let reason = if ok {
                        format!("reclimb ->{} @{avg_temp:.1}C", self.plateau_freq)
                    } else {
                        "reclimb ABORTED (write)".to_string()
                    };
                    let r = rec(self, reason);
                    self.record(r);
                    return;
                }

                if up_step < EDGE_STEP_MIN_MHZ {
                    self.transition(TuneState::CappedHigh, "at frequency ceiling");
                } else if !amps_allow_climb {
                    self.transition(TuneState::CappedHigh, "core current near the limit");
                } else if in_safe_below_band && next_is_short {
                    self.transition(
                        TuneState::CappedHigh,
                        "next clock was short of voltage at the top voltage",
                    );
                }
            }
        }

        // ----- 5. No reason to move: HOLD -----
        if self.mode == ThermalMode::Performance && self.rail_limited {
            self.transition(TuneState::CappedHigh, "voltage rail below command");
        }
        self.consecutive_holds += 1;
        {
            let at_freq_cap = up_step < EDGE_STEP_MIN_MHZ;
            let at_freq_floor = down_step < EDGE_STEP_MIN_MHZ;
            let rail_hold = self.mode == ThermalMode::Performance && self.rail_limited;
            // Cool enough to climb, held only by the current: capped, not converged.
            let amps_hold = self.mode == ThermalMode::Performance
                && in_safe_below_band
                && (!amps_allow_climb || next_is_short);
            if amps_hold {
                self.transition(TuneState::CappedHigh, "core current near the limit");
            }
            // Efficiency mode parked at the clock floor: say so, rather than
            // keep showing the last step down (2026-11-21: "Stepping down"
            // for an hour at 405 MHz).
            if self.mode == ThermalMode::Efficiency && at_freq_floor {
                self.transition(TuneState::CappedLow, "at frequency floor");
            }
            if !rail_hold
                && !amps_hold
                && !at_freq_cap
                && !(self.mode == ThermalMode::Efficiency && at_freq_floor)
            {
                self.transition(TuneState::Converged, "in target band");
            }
        }
        if self.consecutive_holds == NVS_COMMIT_HOLDS {
            self.persist.push(PersistEvent::Converged {
                frequency_mhz: self.current_freq,
                core_voltage_mv: self.current_mv,
            });
            info!(board = %self.name, freq = self.current_freq, mv = self.current_mv,
                "converged - operating point saved");
            if self.mode == ThermalMode::Performance && self.current_freq > self.plateau_freq {
                self.plateau_freq = self.current_freq;
                info!(board = %self.name, plateau_mhz = self.plateau_freq, holds = NVS_COMMIT_HOLDS,
                    "plateau memory recorded");
            }
        }
        self.last_good_freq = self.current_freq;
        self.last_good_mv = self.current_mv;

        let r = rec(
            self,
            if health.known() {
                format!(
                    "hold (#{}): chips {} ({})",
                    self.consecutive_holds,
                    health.verdict(),
                    health.describe()
                )
            } else {
                format!("hold (#{})", self.consecutive_holds)
            },
        );
        self.record(r);
    }

    /// Core watts one 12 MHz notch is worth here (the clock-scaled part of
    /// the power, over the clock).
    fn watts_per_notch(&self, avg_power: f32) -> f32 {
        let f = self.current_freq.max(1) as f32;
        ((avg_power - STATIC_POWER_W).max(avg_power * 0.5) * FREQ_STEP_MHZ as f32 / f).max(0.5)
    }

    /// More voltage for short chips: what the table knows this clock needs
    /// (up to 30 mV in one step, ~1 A per 10 mV of current room), else 10.
    fn voltage_jump(&self, warm: bool, now_unix: u64, peak_amps: Option<f32>) -> i32 {
        let room = self.limits.mv_max as i32 - self.current_mv as i32;
        let known = self
            .table
            .healthy_mv(self.current_freq, warm, now_unix)
            .filter(|mv| *mv > self.current_mv)
            .map(|mv| (mv - self.current_mv) as i32)
            .unwrap_or(VOLTAGE_STEP_MV);
        let mut dv =
            (known / VOLTAGE_STEP_MV * VOLTAGE_STEP_MV).clamp(VOLTAGE_STEP_MV, 3 * VOLTAGE_STEP_MV);
        while dv > VOLTAGE_STEP_MV
            && peak_amps.is_some_and(|a| {
                a + (dv / VOLTAGE_STEP_MV) as f32 > self.limits.amps_max - CURRENT_CLIMB_MARGIN_A
            })
        {
            dv -= VOLTAGE_STEP_MV;
        }
        dv.min(room).max(0)
    }

    /// A hot step that sheds about `shed_w` watts.
    ///
    /// 1. The voltage cut before this left the chips short: the 10 mV goes
    ///    back with the clock, and the rest of this hot spell takes clock
    ///    (2026-11-24: board A went 1170 -> 1090 mV over an evening with
    ///    a chip at 85-89%, since only "short" stopped the cuts).
    /// 2. The table knows a healthy point nearby for the watts: the one
    ///    with the most hashrate (a starved point is worse both ways:
    ///    board B 776/1160 gave 5.58 TH/s at 95.8 W, 764/1160 5.92 at 94.9).
    /// 3. The chips have voltage to spare: 10 mV first (plus clock if more
    ///    is needed), unless the table knows that is short.
    /// 4. Clock, one notch per notch's worth of watts, up to three.
    ///
    /// Without chip health, the firmware's clock and voltage together.
    /// The chip to trim: the one short chip when the others are fine,
    /// Whether the board is about where chip `c`'s last failed trial was.
    fn trim_given_up_near(&self, c: usize) -> bool {
        let (n, (f, mv)) = self.trim_failed[c];
        n > 0
            && self.current_freq.abs_diff(f) < TRIM_GIVE_UP_NEAR_MHZ
            && self.current_mv.abs_diff(mv) < TRIM_GIVE_UP_NEAR_MV
    }

    /// Chip `c` failed its trials here often enough not to try again.
    fn trim_given_up(&self, c: usize) -> bool {
        self.trim_failed[c].0 >= TRIM_GIVE_UP_AFTER && self.trim_given_up_near(c)
    }

    /// with room under the most a chip is trimmed and not blocked.
    fn trim_candidate(&self, v: &ChipView, now_ms: u64) -> Option<(usize, String)> {
        let g = self.expected_ghs_per_mhz.filter(|g| *g > 0.0)? / v.n as f64;
        let w = v.weakest;
        if v.rel[w] >= GOAL_BALANCE || v.second < WEAK_OTHERS_BALANCE {
            return None;
        }
        if self.trims[w] + TRIM_STEP_MHZ > TRIM_MAX_MHZ
            || now_ms < self.trim_blocked_until[w]
            || self.trim_given_up(w)
        {
            return None;
        }
        // The others, at their own clocks, at the goal or over.
        let (mut got, mut want) = (0.0, 0.0);
        for i in (0..v.n).filter(|i| *i != w) {
            got += v.ghs[i];
            want += g * self.current_freq.saturating_sub(self.trims[i] as u16) as f64;
        }
        if want <= 0.0 || got / want < GOAL_RATIO {
            return None;
        }
        Some((
            w,
            format!(
                "chip {w} alone short ({:.0}% of the median per MHz, the others at {:.1}% of expected): \
                 chip {w} {} MHz under the board, on trial",
                v.rel[w] * 100.0,
                100.0 * got / want,
                self.trims[w] + TRIM_STEP_MHZ
            ),
        ))
    }

    /// The chip to trim when only it keeps the board from voltage to spare:
    /// the others spare by a margin, it under the spare line.
    fn spare_trim_candidate(&self, v: &ChipView, now_ms: u64) -> Option<(usize, String)> {
        let g = self.expected_ghs_per_mhz.filter(|g| *g > 0.0)? / v.n as f64;
        let w = v.weakest;
        if v.rel[w] >= SPARE_BALANCE || v.second < SPARE_BALANCE + 0.01 {
            return None;
        }
        if self.trims[w] + TRIM_STEP_MHZ > TRIM_MAX_MHZ
            || now_ms < self.trim_blocked_until[w]
            || self.trim_given_up(w)
        {
            return None;
        }
        let (mut got, mut want) = (0.0, 0.0);
        for i in (0..v.n).filter(|i| *i != w) {
            got += v.ghs[i];
            want += g * self.current_freq.saturating_sub(self.trims[i] as u16) as f64;
        }
        if want <= 0.0 || got / want < SPARE_RATIO {
            return None;
        }
        Some((
            w,
            format!(
                "only chip {w} keeps the voltage on ({:.0}% of the median per MHz, the others {:.1}% of expected): \
                 chip {w} {} MHz under the board, on trial",
                v.rel[w] * 100.0,
                100.0 * got / want,
                self.trims[w] + TRIM_STEP_MHZ
            ),
        ))
    }

    /// Trim chip `c` 12 MHz more and judge it at the next evaluation.
    async fn start_trim_trial(
        &mut self,
        c: usize,
        v: &ChipView,
        why: &str,
        now_ms: u64,
        board: &mut dyn TuneBoard,
    ) {
        let to = self.trims[c] + TRIM_STEP_MHZ;
        if self.write_trim(c, to, why, now_ms, board).await {
            self.trim_trial = Some(TrimTrial {
                chip: c as u8,
                before_ghs: v.ghs[c],
                point: (self.current_freq, self.current_mv),
                waited: 0,
            });
        }
    }

    /// Run chip `c` `mhz` under the board's clock; its readings start over.
    async fn write_trim(
        &mut self,
        c: usize,
        mhz: u8,
        why: &str,
        now_ms: u64,
        board: &mut dyn TuneBoard,
    ) -> bool {
        let ok = board.set_chip_trim(c as u8, mhz as u16).await;
        if ok {
            info!(board = %self.name, chip = c, from = self.trims[c], to = mhz, reason = why, "chip clock trim applied");
            self.trims[c] = mhz;
            self.hw_trims[c] = mhz;
            self.trim_at[c] = (now_ms, self.current_mv);
            self.persist
                .push(PersistEvent::ChipTrims { mhz: self.trims });
            self.settle_until_ms = now_ms + SETTLE_MS;
            self.acc = HealthAcc::default();
        } else {
            warn!(board = %self.name, chip = c, to = mhz, reason = why, "chip clock trim write FAILED");
        }
        self.trim_note = Some(if ok {
            why.to_string()
        } else {
            format!("{why}: write failed")
        });
        ok
    }

    /// Bring the board's chip trims to what the tuner wants (after a
    /// restore or a forget). A board that won't take one keeps it off.
    async fn sync_trims(&mut self, board: &mut dyn TuneBoard) {
        for c in 0..MAX_CHIPS {
            if self.trims[c] == self.hw_trims[c] {
                continue;
            }
            if board.set_chip_trim(c as u8, self.trims[c] as u16).await {
                info!(board = %self.name, chip = c, mhz = self.trims[c], "chip clock trim written");
                self.hw_trims[c] = self.trims[c];
            } else {
                warn!(board = %self.name, chip = c, mhz = self.trims[c], "chip clock trim not taken; dropped");
                self.trims[c] = self.hw_trims[c];
                self.persist
                    .push(PersistEvent::ChipTrims { mhz: self.trims });
            }
        }
    }

    fn hot_step(
        &mut self,
        h: &Health,
        shed_w: f32,
        avg_power: f32,
        warm: bool,
        now_unix: u64,
    ) -> (i32, i32, String) {
        let v_room_down = self.current_mv as i32 - VOLTAGE_STEP_MV >= self.limits.mv_min as i32;
        let v_room_up = self.current_mv as i32 + VOLTAGE_STEP_MV <= self.limits.mv_max as i32;
        if !h.known() {
            return (
                -FREQ_STEP_MHZ,
                if v_room_down { -VOLTAGE_STEP_MV } else { 0 },
                "clock and voltage".into(),
            );
        }
        let per_notch = self.watts_per_notch(avg_power);
        let notches = ((shed_w / per_notch).ceil() as i32).clamp(1, HOT_MAX_NOTCHES);
        let shed = shed_w.clamp(0.5 * per_notch, HOT_MAX_NOTCHES as f32 * per_notch);
        let clock = |n: i32| -(n * FREQ_STEP_MHZ);
        let n_txt = |n: i32| {
            if n == 1 {
                "clock down".to_string()
            } else {
                format!("clock down {} MHz", n * FREQ_STEP_MHZ)
            }
        };
        if self.hot_volts_down {
            self.hot_volts_down = false;
            if h.short() {
                // The floor is this voltage at the clock it lands on.
                let lands = (self.current_freq as i32 + clock(notches))
                    .max(self.limits.freq_min_mhz as i32);
                self.hot_floor_mhz = Some(lands as u16);
                return (
                    clock(notches),
                    if v_room_up { VOLTAGE_STEP_MV } else { 0 },
                    format!(
                        "chips short after the voltage cut: voltage back, {}",
                        n_txt(notches)
                    ),
                );
            }
            if !h.spare() {
                // Healthy, no longer spare: that was the last voltage cut.
                self.hot_floor_mhz = Some(self.current_freq);
            }
        }
        let (f, mv) = (self.current_freq, self.current_mv);
        let low_f = f
            .saturating_sub((HOT_MAX_NOTCHES * FREQ_STEP_MHZ) as u16)
            .max(self.limits.freq_min_mhz);
        if let Some((kf, kmv, s)) = self.table.best(
            warm,
            low_f..=f,
            mv.saturating_sub(2 * VOLTAGE_STEP_MV as u16)
                .max(self.limits.mv_min)
                ..=(mv + 2 * VOLTAGE_STEP_MV as u16).min(self.limits.mv_max),
            avg_power - shed,
            self.limits.amps_max - CURRENT_CLIMB_MARGIN_A,
            (f, mv),
            now_unix,
        ) {
            return (
                kf as i32 - f as i32,
                kmv as i32 - mv as i32,
                format!(
                    "to {kf} MHz / {kmv} mV, the most hashrate known for the watts ({:.2} TH/s at {:.0} W)",
                    s.ths, s.watts
                ),
            );
        }
        let below = mv.saturating_sub(VOLTAGE_STEP_MV as u16);
        if self.hot_floor_mhz != Some(f)
            && h.spare()
            && v_room_down
            && !self.table.known_short(f, below, warm, now_unix)
        {
            self.hot_volts_down = true;
            let more = notches - 1;
            return if more > 0 {
                (
                    clock(more),
                    -VOLTAGE_STEP_MV,
                    format!("voltage down (chips have it to spare), {}", n_txt(more)),
                )
            } else {
                (
                    0,
                    -VOLTAGE_STEP_MV,
                    "voltage down, chips have it to spare".into(),
                )
            };
        }
        (clock(notches), 0, n_txt(notches))
    }

    fn voltage_up_delta(&self) -> i32 {
        if self.current_mv as i32 + VOLTAGE_STEP_MV <= self.limits.mv_max as i32 {
            VOLTAGE_STEP_MV
        } else {
            0
        }
    }

    /// Apply a step, bounded by the hard envelope. Returns true only if
    /// every wanted write landed; bookkeeping follows what landed.
    async fn apply_step(
        &mut self,
        freq_delta: i32,
        voltage_delta: i32,
        reason: &str,
        now_ms: u64,
        board: &mut dyn TuneBoard,
    ) -> bool {
        let new_freq = (self.current_freq as i32 + freq_delta).clamp(
            self.limits.freq_min_mhz as i32,
            self.limits.freq_max_mhz as i32,
        );
        let new_v = (self.current_mv as i32 + voltage_delta)
            .clamp(self.limits.mv_min as i32, self.limits.mv_max as i32);

        let freq_clamped_high = freq_delta > 0
            && new_freq == self.limits.freq_max_mhz as i32
            && self.current_freq as i32 + freq_delta > self.limits.freq_max_mhz as i32;
        let freq_clamped_low = freq_delta < 0
            && new_freq == self.limits.freq_min_mhz as i32
            && (self.current_freq as i32 + freq_delta) < self.limits.freq_min_mhz as i32;

        let freq_wanted = new_freq as u16 != self.current_freq;
        let v_wanted = new_v as u16 != self.current_mv;
        let (mut freq_ok, mut v_ok) = (false, false);
        let mut abort_logged = false;

        if freq_wanted || v_wanted {
            if v_wanted && freq_wanted && voltage_delta > 0 && freq_delta > 0 {
                // Raise voltage first; only clock up on confirmed headroom.
                v_ok = board.set_voltage(new_v as u16).await;
                if v_ok {
                    freq_ok = board.set_frequency(new_freq as u16).await;
                } else {
                    error!(board = %self.name, from_mv = self.current_mv, to_mv = new_v,
                        freq = self.current_freq, reason,
                        "step ABORTED: voltage write failed; frequency unchanged");
                    abort_logged = true;
                }
            } else if v_wanted && freq_wanted && voltage_delta < 0 && freq_delta < 0 {
                // Clock down first; only drop voltage once the clock landed.
                freq_ok = board.set_frequency(new_freq as u16).await;
                if freq_ok {
                    v_ok = board.set_voltage(new_v as u16).await;
                } else {
                    error!(board = %self.name, from_mhz = self.current_freq, to_mhz = new_freq,
                        mv = self.current_mv, reason,
                        "step-down frequency write failed; keeping voltage");
                    abort_logged = true;
                }
            } else if v_wanted && freq_wanted {
                // Opposite directions: clock first, so the chips never run a
                // higher clock on less voltage, nor draw the extra current of
                // more voltage at the old clock. No clock, no voltage change.
                freq_ok = board.set_frequency(new_freq as u16).await;
                if freq_ok {
                    v_ok = board.set_voltage(new_v as u16).await;
                } else {
                    error!(board = %self.name, from_mhz = self.current_freq, to_mhz = new_freq,
                        mv = self.current_mv, reason,
                        "frequency write failed; voltage unchanged");
                    abort_logged = true;
                }
            } else {
                if v_wanted {
                    v_ok = board.set_voltage(new_v as u16).await;
                }
                if freq_wanted {
                    freq_ok = board.set_frequency(new_freq as u16).await;
                }
            }

            if freq_wanted && freq_ok {
                self.current_freq = new_freq as u16;
            }
            if v_wanted && v_ok {
                self.current_mv = new_v as u16;
            }

            if !abort_logged {
                if freq_wanted && !freq_ok {
                    error!(board = %self.name, to_mhz = new_freq, still_mhz = self.current_freq, reason,
                        "frequency write FAILED");
                }
                if v_wanted && !v_ok {
                    error!(board = %self.name, to_mv = new_v, still_mv = self.current_mv, reason,
                        "voltage write FAILED");
                }
            }

            if (freq_wanted && freq_ok) || (v_wanted && v_ok) {
                info!(board = %self.name, freq = self.current_freq, mv = self.current_mv,
                    df = freq_delta, dv = voltage_delta, reason, "step applied");
                self.settle_until_ms = now_ms + SETTLE_MS;
                // A new point: its readings start over.
                self.acc = HealthAcc::default();
                self.steps_landed += 1;
                if freq_delta > 0 || (freq_delta == 0 && voltage_delta > 0) {
                    self.transition(TuneState::SteppingUp, reason);
                } else if freq_delta < 0 || voltage_delta < 0 {
                    self.transition(TuneState::SteppingDown, reason);
                }
            }
        }

        if freq_clamped_high {
            self.transition(TuneState::CappedHigh, "at frequency ceiling");
        }
        if freq_clamped_low {
            self.transition(TuneState::CappedLow, "at frequency floor");
        }

        (!freq_wanted || freq_ok) && (!v_wanted || v_ok)
    }

    /// Move to a saved operating point at startup (the firmware boots at
    /// its NVS values). Uses the same ordered, verified writes as a step.
    pub async fn restore_point(
        &mut self,
        freq: u16,
        mv: u16,
        now_ms: u64,
        board: &mut dyn TuneBoard,
    ) -> bool {
        let freq = freq.clamp(self.limits.freq_min_mhz, self.limits.freq_max_mhz);
        let mv = mv.clamp(self.limits.mv_min, self.limits.mv_max);
        let state = self.state;
        let reason = self.last_reason.clone();
        let ok = self
            .apply_step(
                freq as i32 - self.current_freq as i32,
                mv as i32 - self.current_mv as i32,
                "restore saved operating point",
                now_ms,
                board,
            )
            .await;
        // A restore is not a tuning decision: keep the boot state.
        self.state = state;
        self.last_reason = reason;
        self.last_good_freq = self.current_freq;
        self.last_good_mv = self.current_mv;
        ok
    }

    fn transition(&mut self, state: TuneState, reason: &str) {
        self.state = state;
        self.last_reason = reason.to_string();
    }

    fn record(&mut self, r: Record) {
        if self.history.len() == HISTORY_DEPTH {
            self.history.pop_front();
        }
        self.history.push_back(r);
    }

    pub fn seconds_to_next_eval(&self, now_ms: u64) -> u64 {
        if !self.enabled {
            return 0;
        }
        let deadline = if self.state == TuneState::Settling {
            self.settle_until_ms
        } else {
            self.last_decision_ms + EVAL_INTERVAL_MS
        };
        deadline.saturating_sub(now_ms) / 1000
    }

    pub fn status(&self, now_ms: u64) -> ThermalTuneStatus {
        ThermalTuneStatus {
            board: self.name.clone(),
            enabled: self.enabled,
            mode: self.mode,
            target_c: self.target_c,
            limits: self.limits,
            state: self.state,
            reason: self.last_reason.clone(),
            frequency_mhz: self.current_freq,
            core_voltage_mv: self.current_mv,
            plateau_mhz: (self.plateau_freq > 0).then_some(self.plateau_freq),
            delivered_mv: (self.delivered_mv > 0).then_some(self.delivered_mv),
            rail_limited: self.rail_limited,
            consecutive_holds: self.consecutive_holds,
            seconds_to_next_eval: self.seconds_to_next_eval(now_ms),
            samples: self.samples.len(),
            hashing: self.hashing,
            current_a: self.current_a,
            peak_current_a: (self.peak_current_a > 0.0).then_some(self.peak_current_a),
            current_trip_a: CURRENT_TRIP_A,
            stopped: self.stopped,
            health: self.health.known().then(|| HealthStatus {
                expected_pct: self.health.ratio.map(|r| r * 100.0),
                weakest_pct: self.health.balance.map(|b| b * 100.0),
                errors_pct: self.health.errors.map(|e| e * 100.0),
                source: if self.health.precise {
                    "chip counters"
                } else {
                    "shares"
                }
                .into(),
                verdict: self.health.verdict().into(),
            }),
            goal: format!(
                "chips at {:.1}% of expected or more and the weakest chip at {:.0}% of the median or more; \
                 voltage comes off only at {:.0}% and {:.0}%",
                GOAL_RATIO * 100.0,
                GOAL_BALANCE * 100.0,
                SPARE_RATIO * 100.0,
                SPARE_BALANCE * 100.0
            ),
            rth_c_per_w: self.rth,
            table: self.table.rows(),
            chips: self
                .chips
                .map(|v| {
                    (0..v.n)
                        .map(|i| ChipStatus {
                            index: i as u8,
                            trim_mhz: self.trims[i],
                            ghs: (v.ghs[i] * 10.0).round() / 10.0,
                            vs_median_pct: (v.rel[i] * 1000.0).round() / 10.0,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            trim_note: self.trim_note.clone(),
            history: self
                .history
                .iter()
                .rev()
                .map(|r| HistoryEntry {
                    seconds_ago: now_ms.saturating_sub(r.at_ms) / 1000,
                    frequency_mhz: r.freq,
                    core_voltage_mv: r.mv,
                    chip_temp_c: r.temp_c,
                    power_w: r.power_w,
                    current_a: r.current_a,
                    hashrate_ghs: r.hashrate_ghs,
                    joules_per_th: r.j_per_th,
                    reason: r.reason.clone(),
                    state: r.state,
                })
                .collect(),
        }
    }
}

fn clamp_target(target_c: i32) -> i32 {
    target_c.clamp(TEMP_TARGET_MIN_C, TEMP_TARGET_MAX_C)
}

// =============================================================================
//  Configuration
// =============================================================================

/// Daemon-wide settings, from the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalTuneConfig {
    pub mode: ThermalMode,
    pub target_c: i32,
}

impl ThermalTuneConfig {
    /// `MUJINA_THERMAL_TUNE` = `performance` | `efficiency` enables it;
    /// unset, empty or `off` leaves clocks and voltages to be set by hand.
    pub fn from_env() -> Option<Self> {
        if std::env::var("MUJINA_THERMAL_UNDERVOLT").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "on" | "1" | "true" | "yes"
            )
        }) {
            warn!(
                "MUJINA_THERMAL_UNDERVOLT is no longer supported and is ignored; the tuner follows the firmware's voltage schedule"
            );
        }
        Self::from_values(
            std::env::var("MUJINA_THERMAL_TUNE").ok().as_deref(),
            std::env::var("MUJINA_THERMAL_TARGET_C").ok().as_deref(),
        )
    }

    pub fn from_values(mode: Option<&str>, target: Option<&str>) -> Option<Self> {
        let mode = mode.map(str::trim).filter(|m| !m.is_empty())?;
        if matches!(
            mode.to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        ) {
            return None;
        }
        let mode = ThermalMode::parse(mode).unwrap_or_else(|| {
            warn!(
                value = mode,
                "MUJINA_THERMAL_TUNE not recognized; using performance"
            );
            ThermalMode::Performance
        });
        let target_c = match target.map(str::trim).filter(|t| !t.is_empty()) {
            None => TEMP_TARGET_C,
            Some(t) => match t.parse::<i32>() {
                Ok(c) => {
                    let clamped = clamp_target(c);
                    if clamped != c {
                        warn!(
                            requested = c,
                            using = clamped,
                            "MUJINA_THERMAL_TARGET_C clamped to 45-66"
                        );
                    }
                    clamped
                }
                Err(_) => {
                    warn!(
                        value = t,
                        "MUJINA_THERMAL_TARGET_C not a whole number; using 65"
                    );
                    TEMP_TARGET_C
                }
            },
        };
        Some(Self { mode, target_c })
    }
}

// =============================================================================
//  Persistence
// =============================================================================

/// What survives a restart, per board serial.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedBoard {
    /// `false` after a hashrate revert or an API disable; the tuner then
    /// stays off for this board until re-enabled through the API.
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub frequency_mhz: Option<u16>,
    pub core_voltage_mv: Option<u16>,
    /// This board's own mode and target (otherwise the environment's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ThermalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_c: Option<i32>,
    /// This board's envelope (otherwise the hard one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<TuneLimits>,
    /// Read only, to migrate state saved by the removed undervolt
    /// extension: how far it had cut below the firmware's voltage. Never
    /// written back.
    #[serde(default, skip_serializing)]
    pub undervolt_cut_mv: Option<u16>,
    /// Learned chip degrees per watt, thousandths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rth_milli_c_per_w: Option<u16>,
    /// Each chip's clock trim, MHz under the board (chain order).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip_trim_mhz: Option<[u8; MAX_CHIPS]>,
}

fn default_true() -> bool {
    true
}

/// Give back a cut saved by the removed undervolt extension, so a board
/// whose saved point was trimmed restarts on the firmware's voltage
/// schedule. Returns the migrated entry, or None if nothing changed.
pub fn migrate_undervolt_cut(saved: SavedBoard) -> Option<SavedBoard> {
    let cut = saved.undervolt_cut_mv.filter(|&c| c > 0)?;
    let mut out = saved;
    if let Some(mv) = saved.core_voltage_mv {
        out.core_voltage_mv = Some((mv + cut).min(VOLTAGE_MAX_MV));
    }
    out.undervolt_cut_mv = None;
    Some(out)
}

/// `<MUJINA_STATE_DIR>/mujina-thermal-tune.json`.
pub fn default_state_path() -> PathBuf {
    crate::config::state_dir().join("mujina-thermal-tune.json")
}

/// The saved state, or an error if the file exists but cannot be used.
///
/// A missing file is simply empty. Anything else is an error rather than
/// an empty map: writing an empty map back would erase every board's
/// saved state, including a revert's `enabled: false`.
pub fn load_saved(path: &Path) -> Result<HashMap<String, SavedBoard>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn save_board(path: &Path, key: &str, update: impl FnOnce(&mut SavedBoard)) {
    let mut all = match load_saved(path) {
        Ok(all) => all,
        Err(e) => {
            error!(error = %e, "Thermal-tune state file unreadable; not overwriting it. Fix or remove it.");
            return;
        }
    };
    let entry = all.entry(key.to_string()).or_insert(SavedBoard {
        enabled: true,
        ..Default::default()
    });
    update(entry);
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
        warn!(error = %e, path = %tmp.display(), "Failed to write thermal-tune state");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        warn!(error = %e, path = %path.display(), "Failed to commit thermal-tune state");
    }
}

/// `<MUJINA_STATE_DIR>/mujina-tune-table.json`: each board's point table
/// (what each clock and voltage measured).
pub fn default_table_path() -> PathBuf {
    crate::config::state_dir().join("mujina-tune-table.json")
}

/// Every board's saved point table; empty when missing or unreadable (a
/// table is only measurements, relearnt as the tuner runs).
pub fn load_tables(path: &Path) -> HashMap<String, Vec<TablePoint>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            warn!(error = %e, "point table file unreadable; starting the tables afresh");
            HashMap::new()
        }),
        Err(_) => HashMap::new(),
    }
}

pub fn save_table(path: &Path, key: &str, rows: Vec<TablePoint>) {
    let mut all = load_tables(path);
    if rows.is_empty() {
        all.remove(key);
    } else {
        all.insert(key.to_string(), rows);
    }
    let Ok(bytes) = serde_json::to_vec(&all) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, path)) {
        warn!(error = %e, path = %path.display(), "Failed to save the point table");
    }
}

// =============================================================================
//  Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Records writes; can be told to fail them.
    #[derive(Default)]
    struct MockBoard {
        writes: Vec<String>,
        fail_voltage: bool,
        fail_frequency: bool,
    }

    #[async_trait]
    impl TuneBoard for MockBoard {
        async fn set_voltage(&mut self, mv: u16) -> bool {
            self.writes.push(format!("V{mv}"));
            !self.fail_voltage
        }
        async fn set_frequency(&mut self, mhz: u16) -> bool {
            self.writes.push(format!("F{mhz}"));
            !self.fail_frequency
        }
        async fn set_chip_trim(&mut self, chip: u8, mhz: u16) -> bool {
            self.writes.push(format!("T{chip}-{mhz}"));
            true
        }
    }

    const S: u64 = 1000;

    fn input(now_ms: u64, temp: f32, hr_ghs: f64, vout_mv: f32, freq: u16) -> TickInput {
        TickInput {
            now_ms,
            chip_temp_c: Some(temp),
            vr_temp_c: None,
            vout_mv: Some(vout_mv),
            power_w: Some(62.0),
            core_current_a: None,
            hashrate_ghs: Some(hr_ghs),
            board_freq_mhz: Some(freq),
            hashing: true,
            expected_ghs_per_mhz: None,
            chip_balance: None,
            chip_counter_ghs: None,
            chip_n: 0,
            chip_ghs: [0.0; MAX_CHIPS],
            nonces: None,
            hw_errors: None,
        }
    }

    /// Like [`run_for`], with a core current and a delivered-rail offset.
    #[allow(clippy::too_many_arguments)]
    async fn run_amps(
        t: &mut ThermalTuner,
        b: &mut MockBoard,
        from_ms: u64,
        secs: u64,
        temp: f32,
        hr: f64,
        amps: f32,
        rail_short_mv: f32,
    ) -> u64 {
        let mut now = from_ms;
        while now < from_ms + secs * S {
            now += 2 * S;
            let (f, mv) = t.current();
            let mut i = input(now, temp, hr, mv as f32 - rail_short_mv, f);
            i.core_current_a = Some(amps);
            t.tick(i, b).await;
        }
        now
    }

    /// Drive a tuner for `secs` seconds of 2 s ticks at a fixed reading,
    /// feeding back the clock it last set and the voltage it commanded.
    async fn run_for(
        t: &mut ThermalTuner,
        b: &mut MockBoard,
        from_ms: u64,
        secs: u64,
        temp: f32,
        hr: f64,
    ) -> u64 {
        let mut now = from_ms;
        while now < from_ms + secs * S {
            now += 2 * S;
            let (f, mv) = t.current();
            t.tick(input(now, temp, hr, mv as f32, f), b).await;
        }
        now
    }

    /// Like [`run_for`] with chip health known: the hashrate is `ratio` of
    /// a NerdQAxe++'s expected rate at whatever clock the tuner set.
    async fn run_health(
        t: &mut ThermalTuner,
        b: &mut MockBoard,
        from_ms: u64,
        secs: u64,
        temp: f32,
        ratio: impl Fn(u16, u16) -> f64,
    ) -> u64 {
        let per_mhz = 2040.0 * 4.0 / 1000.0;
        let mut now = from_ms;
        while now < from_ms + secs * S {
            now += 2 * S;
            let (f, mv) = t.current();
            let mut i = input(now, temp, per_mhz * f as f64 * ratio(f, mv), mv as f32, f);
            i.expected_ghs_per_mhz = Some(per_mhz);
            t.tick(i, b).await;
        }
        now
    }

    /// Like [`run_health`], with core power and the chip balance given,
    /// and (if `counters`) the chips' own counters summed, which the tuner
    /// trusts on one reading.
    #[allow(clippy::too_many_arguments)]
    async fn run_counters(
        t: &mut ThermalTuner,
        b: &mut MockBoard,
        from_ms: u64,
        secs: u64,
        temp: f32,
        watts: f32,
        health: impl Fn(u16, u16) -> (f64, f64),
        counters: bool,
    ) -> u64 {
        let per_mhz = 2040.0 * 4.0 / 1000.0;
        let mut now = from_ms;
        while now < from_ms + secs * S {
            now += 2 * S;
            let (f, mv) = t.current();
            let (ratio, balance) = health(f, mv);
            let ghs = per_mhz * f as f64 * ratio;
            let mut i = input(now, temp, ghs, mv as f32, f);
            i.expected_ghs_per_mhz = Some(per_mhz);
            i.power_w = Some(watts);
            i.chip_balance = Some(balance);
            i.chip_counter_ghs = counters.then_some(ghs);
            t.tick(i, b).await;
        }
        now
    }

    fn tuner(freq: u16, mv: u16) -> ThermalTuner {
        ThermalTuner::new("t", freq, mv, true, ThermalMode::Performance, 65, 0)
    }

    #[tokio::test]
    async fn first_decision_waits_for_settle_and_the_eval_interval() {
        let mut t = tuner(600, 1150);
        let mut b = MockBoard::default();
        // 298 s: settled, but the 300 s interval since t=0 has not passed.
        let now = run_for(&mut t, &mut b, 0, 298, 55.0, 4600.0).await;
        assert!(b.writes.is_empty());
        assert_eq!(t.state(), TuneState::Evaluating);
        run_for(&mut t, &mut b, now, 2, 55.0, 4600.0).await;
        // Cool (55 < 62): performance steps up, voltage first.
        assert_eq!(b.writes, ["V1160", "F612"]);
        assert_eq!(t.current(), (612, 1160));
        assert_eq!(t.state(), TuneState::SteppingUp);
    }

    #[tokio::test]
    async fn late_adopted_board_waits_the_full_interval() {
        // Adopted 20 minutes into the daemon's life: the first decision is
        // still 5 minutes after adoption, not right after the settle.
        let start = 1_200 * S;
        let mut t = ThermalTuner::new("t", 600, 1150, true, ThermalMode::Performance, 65, start);
        let mut b = MockBoard::default();
        let now = run_for(&mut t, &mut b, start, 298, 55.0, 4600.0).await;
        assert!(b.writes.is_empty());
        run_for(&mut t, &mut b, now, 2, 55.0, 4600.0).await;
        assert_eq!(b.writes, ["V1160", "F612"]);
    }

    #[tokio::test]
    async fn holds_inside_band_and_saves_after_three_holds_then_sets_plateau() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        // 63 C is inside [62, 67]: hold every 5 minutes.
        let mut now = 0;
        for _ in 0..3 {
            now = run_for(&mut t, &mut b, now, 300, 63.0, 4600.0).await;
        }
        assert!(b.writes.is_empty());
        assert_eq!(t.state(), TuneState::Converged);
        assert_eq!(
            t.take_persist(),
            [PersistEvent::Converged {
                frequency_mhz: 700,
                core_voltage_mv: 1200
            }]
        );
        assert_eq!(t.status(now).plateau_mhz, Some(700));
    }

    #[tokio::test]
    async fn above_target_plus_two_steps_down_clock_first() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 300, 67.5, 4600.0).await;
        assert_eq!(b.writes, ["F688", "V1190"]);
        assert_eq!(t.state(), TuneState::SteppingDown);
    }

    #[tokio::test]
    async fn above_target_at_voltage_floor_steps_clock_only() {
        let mut t = tuner(700, 1050);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 300, 67.5, 4600.0).await;
        assert_eq!(b.writes, ["F688"]);
    }

    #[tokio::test]
    async fn backoff_at_68_average() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        // 68.5 instantaneous < 69 panic, but >= 68 backoff on average.
        run_for(&mut t, &mut b, 0, 300, 68.5, 4600.0).await;
        assert_eq!(b.writes, ["F688", "V1190"]);
    }

    #[tokio::test]
    async fn backoff_keeps_the_voltage_when_there_is_none_to_spare() {
        // 97% of expected, weakest chip 95%: healthy, nothing to spare.
        // Taking 10 mV would leave them short (2026-12-01, board A).
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        run_counters(
            &mut t,
            &mut b,
            0,
            300,
            68.5,
            80.0,
            |_, _| (0.97, 0.95),
            true,
        )
        .await;
        assert_eq!(b.writes, ["F688"], "{:?}", t.history);
    }

    #[tokio::test]
    async fn backoff_takes_voltage_too_when_it_is_spare() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        run_counters(
            &mut t,
            &mut b,
            0,
            300,
            68.5,
            80.0,
            |_, _| (0.99, 0.99),
            true,
        )
        .await;
        assert_eq!(b.writes, ["F688", "V1190"], "{:?}", t.history);
    }

    #[tokio::test]
    async fn backoff_at_the_lowest_clock_still_takes_voltage() {
        let mut t = tuner(FREQ_MIN_MHZ, 1200);
        let mut b = MockBoard::default();
        run_counters(
            &mut t,
            &mut b,
            0,
            300,
            68.5,
            80.0,
            |_, _| (0.97, 0.95),
            true,
        )
        .await;
        assert_eq!(b.writes, ["V1190"], "{:?}", t.history);
    }

    #[tokio::test]
    async fn panic_at_69_is_immediate_but_not_while_settling() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        // During the 60 s boot settle, no panic step.
        let now = run_for(&mut t, &mut b, 0, 58, 69.5, 4600.0).await;
        assert!(b.writes.is_empty());
        // Right after it, immediately.
        let now = run_for(&mut t, &mut b, now, 4, 69.5, 4600.0).await;
        assert_eq!(b.writes, ["F688", "V1190"]);
        assert_eq!(t.state(), TuneState::Settling);
        // Next panic only after the new 60 s settle.
        let now = run_for(&mut t, &mut b, now, 56, 69.5, 4600.0).await;
        assert_eq!(b.writes.len(), 2);
        run_for(&mut t, &mut b, now, 6, 69.5, 4600.0).await;
        assert_eq!(b.writes, ["F688", "V1190", "F676", "V1180"]);
    }

    #[tokio::test]
    async fn hashrate_drop_reverts_and_pauses_then_a_second_stops_tuning_but_not_the_guards() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        // A hold at 700/1200 makes it last-good.
        let now = run_for(&mut t, &mut b, 0, 300, 63.0, 4600.0).await;
        // Cool: step up to 712/1210.
        let now = run_for(&mut t, &mut b, now, 300, 55.0, 4600.0).await;
        assert_eq!(t.current(), (712, 1210));
        // Hashrate collapses by more than 20%: back to 700/1200 and a pause,
        // but the tuner stays on (it used to switch itself off, saved).
        let now = run_for(&mut t, &mut b, now, 300, 55.0, 3000.0).await;
        assert_eq!(t.current(), (700, 1200));
        assert_eq!(&b.writes[2..], ["F700", "V1200"]);
        assert_eq!(t.state(), TuneState::Settling);
        assert!(t.is_enabled());
        assert!(!t.status(now).stopped);
        assert!(t.status(now).seconds_to_next_eval > 25 * 60);
        assert_eq!(
            t.take_persist(),
            [PersistEvent::Reverted {
                frequency_mhz: 700,
                core_voltage_mv: 1200
            }]
        );
        // Nothing moves during the 30 minute pause.
        let now = run_for(&mut t, &mut b, now, 29 * 60, 55.0, 4600.0).await;
        assert_eq!(b.writes.len(), 4);
        // After it, tuning resumes where it is: still cool, so it climbs.
        let now = run_for(&mut t, &mut b, now, 2 * 60, 55.0, 4600.0).await;
        assert_eq!(t.current(), (712, 1210));
        // A second drop within 2 h: reverted, and tuning stops.
        let now = run_for(&mut t, &mut b, now, 300, 55.0, 3000.0).await;
        assert_eq!(t.current(), (700, 1200));
        assert_eq!(t.state(), TuneState::Reverted);
        assert!(t.status(now).stopped && t.is_enabled());
        let writes = b.writes.len();
        let now = run_for(&mut t, &mut b, now, 900, 55.0, 3000.0).await;
        assert_eq!(b.writes.len(), writes, "no tuning while stopped");
        // But the current guard still steps it down.
        run_amps(
            &mut t,
            &mut b,
            now,
            4,
            55.0,
            3000.0,
            CURRENT_TRIP_A - 1.0,
            0.0,
        )
        .await;
        assert_eq!(t.current(), (676, 1200));
        assert_eq!(t.state(), TuneState::Reverted);
        // Re-enabling restarts the tuning.
        t.set_enabled(true, now);
        assert!(!t.status(now).stopped);
        assert_eq!(t.state(), TuneState::Settling);
    }

    #[tokio::test]
    async fn current_guard_steps_down_two_notches_at_once_even_while_settling() {
        let mut t = tuner(800, 1250);
        let mut b = MockBoard::default();
        // 94 A, as board A drew on 2026-11-20: within 2 A of the 95 A trip.
        let now = run_amps(&mut t, &mut b, 0, 2, 64.0, 6600.0, 94.0, 0.0).await;
        assert_eq!(b.writes, ["F776"]);
        assert_eq!(t.state(), TuneState::Settling);
        // At most once per 30 s.
        let now = run_amps(&mut t, &mut b, now, 26, 64.0, 6600.0, 94.0, 0.0).await;
        assert_eq!(b.writes, ["F776"]);
        run_amps(&mut t, &mut b, now, 4, 64.0, 6600.0, 94.0, 0.0).await;
        assert_eq!(b.writes, ["F776", "F752"]);
        // 92 A is under the guard (the evaluation's limit handles it).
        let mut t = tuner(800, 1250);
        let mut b = MockBoard::default();
        run_amps(&mut t, &mut b, 0, 60, 64.0, 6600.0, 92.0, 0.0).await;
        assert!(b.writes.is_empty());
    }

    #[tokio::test]
    async fn collapsed_rail_rewrites_the_voltage_steps_down_and_is_not_a_revert() {
        let mut t = tuner(800, 1250);
        let mut b = MockBoard::default();
        // Proven at 800 with a hashing baseline.
        let now = run_amps(&mut t, &mut b, 0, 300, 64.0, 6600.0, 88.0, 0.0).await;
        assert!(b.writes.is_empty());
        // The rail falls to 1000 mV (250 short) and hashrate with it. One
        // tick is not enough...
        let now = run_amps(&mut t, &mut b, now, 2, 56.0, 4200.0, 58.0, 250.0).await;
        assert!(b.writes.is_empty());
        // ...two are: voltage written again, clock two notches down.
        let now = run_amps(&mut t, &mut b, now, 2, 56.0, 4200.0, 58.0, 250.0).await;
        assert_eq!(b.writes, ["V1250", "F776"]);
        assert_eq!(t.state(), TuneState::Settling);
        // The rail recovers. The hashrate lost meanwhile is not an emergency.
        run_amps(&mut t, &mut b, now, 600, 64.0, 6400.0, 86.0, 0.0).await;
        assert!(t.is_enabled() && !t.status(now).stopped);
        assert!(
            t.take_persist()
                .iter()
                .all(|e| !matches!(e, PersistEvent::Reverted { .. }))
        );
    }

    #[tokio::test]
    async fn average_current_over_the_limit_steps_down_and_near_it_blocks_climbs() {
        // 91 A average against the 90 A default: one notch down.
        let mut t = tuner(800, 1250);
        let mut b = MockBoard::default();
        run_amps(&mut t, &mut b, 0, 300, 63.0, 6600.0, 91.0, 0.0).await;
        assert_eq!(b.writes, ["F788"]);
        // Cool chips but 88 A: no climb (peak must be 3 A under the limit).
        let mut t = tuner(776, 1250);
        let mut b = MockBoard::default();
        let now = run_amps(&mut t, &mut b, 0, 300, 55.0, 6400.0, 88.0, 0.0).await;
        assert!(b.writes.is_empty());
        assert_eq!(t.state(), TuneState::CappedHigh);
        assert_eq!(t.status(now).peak_current_a, Some(88.0));
        // 86 A: room, so it climbs.
        run_amps(&mut t, &mut b, now, 300, 55.0, 6400.0, 86.0, 0.0).await;
        assert_eq!(b.writes, ["F788"]);
        // A lower per-board limit applies too.
        let mut t = tuner(800, 1250);
        t.set_limits(TuneLimits {
            amps_max: 85.0,
            ..TuneLimits::default()
        });
        let mut b = MockBoard::default();
        run_amps(&mut t, &mut b, 0, 300, 63.0, 6600.0, 87.0, 0.0).await;
        assert_eq!(b.writes, ["F788"]);
    }

    #[tokio::test]
    async fn pool_outage_resets_baseline_instead_of_reverting() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        let mut now = run_for(&mut t, &mut b, 0, 300, 63.0, 4600.0).await;
        // Outage: not hashing for 10 minutes.
        for _ in 0..300 {
            now += 2 * S;
            let mut i = input(now, 60.0, 0.0, 1200.0, 700);
            i.hashing = false;
            t.tick(i, &mut b).await;
        }
        assert_eq!(t.status(now).samples, 0);
        // Back, with the windowed hashrate still depressed: no revert.
        run_for(&mut t, &mut b, now, 300, 63.0, 2500.0).await;
        assert!(t.is_enabled());
        assert_ne!(t.state(), TuneState::Reverted);
        assert!(b.writes.is_empty());
    }

    #[tokio::test]
    async fn voltage_write_failure_aborts_the_clock_raise() {
        let mut t = tuner(600, 1150);
        let mut b = MockBoard {
            fail_voltage: true,
            ..Default::default()
        };
        run_for(&mut t, &mut b, 0, 300, 55.0, 4600.0).await;
        assert_eq!(b.writes, ["V1160"]);
        assert_eq!(t.current(), (600, 1150));
    }

    #[tokio::test]
    async fn frequency_write_failure_keeps_voltage_on_the_way_down() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard {
            fail_frequency: true,
            ..Default::default()
        };
        run_for(&mut t, &mut b, 0, 300, 67.5, 4600.0).await;
        assert_eq!(b.writes, ["F688"]);
        assert_eq!(t.current(), (700, 1200));
    }

    #[tokio::test]
    async fn voltage_tracks_up_to_the_ceiling_then_clock_climbs_alone() {
        let mut t = tuner(700, 1250);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 300, 55.0, 4600.0).await;
        assert_eq!(b.writes, ["F712"]);
        assert_eq!(t.current(), (712, 1250));
    }

    #[tokio::test]
    async fn caps_at_800_mhz() {
        let mut t = tuner(798, 1250);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 300, 55.0, 4600.0).await;
        // 2 MHz under the ceiling: not worth a write, capped.
        assert!(b.writes.is_empty());
        assert_eq!(t.state(), TuneState::CappedHigh);
    }

    #[tokio::test]
    async fn rail_limited_freezes_climbs_and_reasserts_once() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        // Rail delivers 1150 against 1200 commanded (> 30 mV short).
        let mut now = 0;
        while now < 300 * S {
            now += 2 * S;
            t.tick(input(now, 55.0, 4600.0, 1150.0, 700), &mut b).await;
        }
        // Re-assert once, no climb, CAPPED_HIGH.
        assert_eq!(b.writes, ["V1200"]);
        assert_eq!(t.state(), TuneState::CappedHigh);
        assert!(t.status(now).rail_limited);
        let until = now + 300 * S;
        while now < until {
            now += 2 * S;
            t.tick(input(now, 55.0, 4600.0, 1150.0, 700), &mut b).await;
        }
        // Still frozen, no second re-assert.
        assert_eq!(b.writes, ["V1200"]);
    }

    #[tokio::test]
    async fn plateau_reclimb_below_target_but_inside_band() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        // Prove 700 with three holds.
        let mut now = 0;
        for _ in 0..3 {
            now = run_for(&mut t, &mut b, now, 300, 63.0, 4600.0).await;
        }
        // Heat: step down to 688.
        now = run_for(&mut t, &mut b, now, 300, 67.5, 4600.0).await;
        assert_eq!(t.current(), (688, 1190));
        // 64 C: below target 65, but not by 2 C: a climb from here lands
        // over target (how board A latched off on 2026-11-10). It holds.
        now = run_for(&mut t, &mut b, now, 300, 64.0, 4600.0).await;
        assert_eq!(t.current(), (688, 1190));
        // 62.5 C: inside the band (classic rule would hold) and 2 C under
        // target, so it climbs back to the plateau, and no further.
        now = run_for(&mut t, &mut b, now, 300, 62.5, 4600.0).await;
        assert_eq!(t.current(), (700, 1200));
        run_for(&mut t, &mut b, now, 300, 62.5, 4600.0).await;
        assert_eq!(t.current(), (700, 1200));
    }

    /// Like `run_for`, with a regulator reading.
    async fn run_vr(
        t: &mut ThermalTuner,
        b: &mut MockBoard,
        from_ms: u64,
        secs: u64,
        temp: f32,
        vr: f32,
    ) -> u64 {
        let mut now = from_ms;
        while now < from_ms + secs * S {
            now += 2 * S;
            let (f, mv) = t.current();
            let mut i = input(now, temp, 4600.0, mv as f32, f);
            i.vr_temp_c = Some(vr);
            t.tick(i, b).await;
        }
        now
    }

    #[test]
    fn limits_stay_inside_the_envelope() {
        let l = TuneLimits {
            freq_min_mhz: 900,
            freq_max_mhz: 300,
            mv_min: 1300,
            mv_max: 900,
            vr_backoff_c: 80.0,
            vr_panic_c: 90.0,
            amps_max: 200.0,
        }
        .sanitized();
        // The current limit only goes down from the regulator's rating.
        assert_eq!(l.amps_max, CURRENT_MAX_A);
        assert_eq!(
            TuneLimits {
                amps_max: 10.0,
                ..TuneLimits::default()
            }
            .sanitized()
            .amps_max,
            CURRENT_LIMIT_MIN_A
        );
        assert_eq!(
            TuneLimits {
                amps_max: 85.0,
                ..TuneLimits::default()
            }
            .sanitized()
            .amps_max,
            85.0
        );
        assert!(
            l.freq_max_mhz >= FREQ_MIN_MHZ + FREQ_STEP_MHZ as u16 && l.freq_max_mhz <= FREQ_MAX_MHZ
        );
        assert!(l.freq_min_mhz + FREQ_STEP_MHZ as u16 <= l.freq_max_mhz);
        assert!(l.mv_min + VOLTAGE_STEP_MV as u16 <= l.mv_max && l.mv_max <= VOLTAGE_MAX_MV);
        // Regulator limits never above the defaults, backoff under panic.
        assert_eq!(l.vr_panic_c, VR_PANIC_C);
        assert_eq!(l.vr_backoff_c, VR_BACKOFF_C);
        let l = TuneLimits {
            vr_backoff_c: 70.0,
            vr_panic_c: 55.0,
            ..TuneLimits::default()
        }
        .sanitized();
        assert_eq!(l.vr_panic_c, 55.0);
        assert_eq!(l.vr_backoff_c, 54.0);
        assert_eq!(l.vr_climb_max_c(), 49.0);
    }

    #[tokio::test]
    async fn lowered_ceiling_steps_the_board_down_and_caps_climbs() {
        let mut t = tuner(800, 1250);
        let mut b = MockBoard::default();
        t.set_limits(TuneLimits {
            freq_max_mhz: 776,
            mv_max: 1230,
            ..TuneLimits::default()
        });
        // Next tick: clock down first, then voltage.
        let now = run_for(&mut t, &mut b, 0, 2, 55.0, 4600.0).await;
        assert_eq!(b.writes, ["F776", "V1230"]);
        assert_eq!(t.current(), (776, 1230));
        // Cool chips: no climb past the board's ceiling.
        run_for(&mut t, &mut b, now, 900, 55.0, 4600.0).await;
        assert_eq!(t.current(), (776, 1230));
        assert_eq!(t.state(), TuneState::CappedHigh);
    }

    #[tokio::test]
    async fn lower_regulator_limit_steps_down_sooner() {
        let mut t = tuner(700, 1200);
        t.set_limits(TuneLimits {
            vr_backoff_c: 55.0,
            vr_panic_c: 60.0,
            ..TuneLimits::default()
        });
        let mut b = MockBoard::default();
        // 61 C would be fine by default; under this board's 60 C it panics.
        run_vr(&mut t, &mut b, 0, 62, 60.0, 61.0).await;
        assert_eq!(b.writes, ["F688", "V1190"]);
    }

    #[tokio::test]
    async fn forgetting_clears_the_plateau() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        let mut now = 0;
        for _ in 0..3 {
            now = run_for(&mut t, &mut b, now, 300, 63.0, 4600.0).await;
        }
        assert_eq!(t.status(now).plateau_mhz, Some(700));
        t.forget_learned(now);
        assert_eq!(t.status(now).plateau_mhz, None);
        assert_eq!(t.state(), TuneState::Settling);
    }

    #[tokio::test]
    async fn regulator_panic_steps_down_before_the_latch() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        // Chips fine, regulator at 68.5 (the board latches above 70).
        let now = run_vr(&mut t, &mut b, 0, 62, 60.0, 68.5).await;
        assert_eq!(b.writes, ["F688", "V1190"]);
        assert_eq!(t.state(), TuneState::Settling);
        // 67 C: under the panic, over the backoff: the next evaluation
        // steps down again.
        run_vr(&mut t, &mut b, now, 300, 60.0, 67.0).await;
        assert_eq!(t.current(), (676, 1180));
    }

    #[tokio::test]
    async fn warm_regulator_blocks_climbs() {
        let mut t = tuner(600, 1150);
        let mut b = MockBoard::default();
        // Cool chips would step up; a 61 C regulator holds it.
        let now = run_vr(&mut t, &mut b, 0, 300, 55.0, 61.0).await;
        assert!(b.writes.is_empty());
        // At 45 C the climb goes ahead.
        run_vr(&mut t, &mut b, now, 300, 55.0, 45.0).await;
        assert_eq!(b.writes, ["V1160", "F612"]);
    }

    #[tokio::test]
    async fn efficiency_mode_walks_down_when_cool() {
        let mut t = ThermalTuner::new("t", 600, 1150, true, ThermalMode::Efficiency, 65, 0);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 300, 55.0, 4600.0).await;
        assert_eq!(b.writes, ["F588"]);
    }

    #[tokio::test]
    async fn with_full_chips_the_clock_climbs_alone() {
        let mut t = tuner(405, 1150);
        let mut b = MockBoard::default();
        let mut now = 0;
        for _ in 0..3 {
            now = run_health(&mut t, &mut b, now, 300, 55.0, |_, _| 1.0).await;
        }
        assert_eq!(b.writes, ["F417", "F429", "F441"]);
        assert_eq!(t.current(), (441, 1150));
    }

    #[tokio::test]
    async fn short_chips_get_voltage_then_the_clock_climbs_again() {
        let mut t = tuner(600, 1150);
        let mut b = MockBoard::default();
        // Short (90% of expected) until the voltage reaches 1170 mV.
        let ratio = |_: u16, mv: u16| if mv < 1170 { 0.90 } else { 1.0 };
        let mut now = run_health(&mut t, &mut b, 0, 300, 55.0, ratio).await;
        // One short reading: no climb, and no voltage yet (could be chance).
        assert!(b.writes.is_empty(), "{:?}", b.writes);
        for _ in 0..3 {
            now = run_health(&mut t, &mut b, now, 300, 55.0, ratio).await;
        }
        assert_eq!(b.writes, ["V1160", "V1170", "F612"]);
        // A weak chip counts as short too (one chip 84% of the others: far
        // short, so each reading acts).
        for (balance, want) in [(0.84, &["V1160", "V1170"][..])] {
            let mut t = tuner(600, 1150);
            let mut b = MockBoard::default();
            let mut now = 0;
            while now < 600 * S {
                now += 2 * S;
                let (f, mv) = t.current();
                let mut i = input(now, 55.0, 8.16 * f as f64, mv as f32, f);
                i.expected_ghs_per_mhz = Some(8.16);
                i.chip_balance = Some(balance);
                t.tick(i, &mut b).await;
            }
            assert_eq!(b.writes, want, "weakest chip {balance}");
        }
    }

    #[tokio::test]
    async fn short_under_the_current_limit_takes_a_third_reading_before_the_clock() {
        // 789 MHz / 1,180 mV at 87.6 A (the limit is 90, climbs need 87):
        // voltage can't go up, so a clock step needs three short readings.
        let mut t = tuner(789, 1180);
        let mut b = MockBoard::default();
        let per_mhz = 8.16;
        let mut now = 0;
        let eval = |t: &mut ThermalTuner, b: &mut MockBoard, from: u64, ratio: f64| {
            let mut n = from;
            let mut inputs = Vec::new();
            while n < from + 300 * S {
                n += 2 * S;
                let (f, mv) = t.current();
                let mut i = input(n, 62.0, per_mhz * f as f64 * ratio, mv as f32, f);
                i.expected_ghs_per_mhz = Some(per_mhz);
                i.core_current_a = Some(87.6);
                inputs.push(i);
            }
            let _ = b;
            (n, inputs)
        };
        for ratio in [0.93, 0.93] {
            let (n, inputs) = eval(&mut t, &mut b, now, ratio);
            for i in inputs {
                t.tick(i, &mut b).await;
            }
            now = n;
        }
        assert!(
            b.writes.is_empty(),
            "two short readings at the current limit: {:?}",
            b.writes
        );
        let (n, inputs) = eval(&mut t, &mut b, now, 0.93);
        for i in inputs {
            t.tick(i, &mut b).await;
        }
        let _ = n;
        assert_eq!(b.writes, ["F777"]);
        assert!(
            t.history
                .iter()
                .any(|h| h.reason.contains("under the current limit"))
        );
    }

    #[tokio::test]
    async fn the_last_notch_lands_on_the_clock_ceiling_and_floor() {
        let mut t = tuner(789, 1200);
        let mut b = MockBoard::default();
        let mut now = 0;
        for _ in 0..3 {
            now = run_health(&mut t, &mut b, now, 300, 58.0, |_, _| 1.0).await;
        }
        assert_eq!(b.writes, ["F800"]);
        assert_eq!(t.state(), TuneState::CappedHigh);
        let mut t = ThermalTuner::new("t", 405, 1150, true, ThermalMode::Efficiency, 65, 0);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 900, 53.0, 3300.0).await;
        assert_eq!(b.writes, ["F400"]);
        assert_eq!(t.state(), TuneState::CappedLow);
    }

    #[tokio::test]
    async fn a_deep_short_gets_voltage_on_the_first_reading() {
        let mut t = tuner(741, 1150);
        let mut b = MockBoard::default();
        // 82%, as board B read at 741 MHz / 1,150 mV on 2026-11-21.
        let ratio = |_: u16, mv: u16| if mv < 1170 { 0.82 } else { 1.0 };
        let mut now = run_health(&mut t, &mut b, 0, 300, 60.0, ratio).await;
        assert_eq!(b.writes, ["V1160"]);
        now = run_health(&mut t, &mut b, now, 300, 60.0, ratio).await;
        assert_eq!(b.writes, ["V1160", "V1170"]);
        run_health(&mut t, &mut b, now, 300, 60.0, ratio).await;
        assert_eq!(b.writes, ["V1160", "V1170", "F753"]);
        // A mild short (92%) still waits for a second reading.
        let mut t = tuner(741, 1150);
        let mut b = MockBoard::default();
        let now = run_health(&mut t, &mut b, 0, 300, 60.0, |_, _| 0.92).await;
        assert!(b.writes.is_empty(), "{:?}", b.writes);
        run_health(&mut t, &mut b, now, 300, 60.0, |_, _| 0.92).await;
        assert_eq!(b.writes, ["V1160"]);
    }

    #[tokio::test]
    async fn short_at_the_top_voltage_takes_the_clock_down_and_does_not_climb_back() {
        let mut t = tuner(600, 1250);
        let mut b = MockBoard::default();
        let ratio = |f: u16, _: u16| if f >= 600 { 0.90 } else { 1.0 };
        let mut now = 0;
        for _ in 0..4 {
            now = run_health(&mut t, &mut b, now, 300, 55.0, ratio).await;
        }
        assert_eq!(b.writes, ["F588"]);
        assert_eq!(t.state(), TuneState::CappedHigh);
    }

    #[tokio::test]
    async fn hot_takes_voltage_first_until_the_chips_fall_short_then_clock() {
        let mut t = tuner(600, 1250);
        let mut b = MockBoard::default();
        // Full above 1230 mV at 600 MHz; at 588 MHz 1230 is enough.
        let ratio = |f: u16, mv: u16| {
            if mv >= 1240 || (f < 600 && mv >= 1230) {
                1.0
            } else {
                0.90
            }
        };
        let mut now = 0;
        for _ in 0..5 {
            // 67.2 C: over the 65 C target's band, under the 68 C backstop;
            // at 270 W one notch is about the 5 W it takes to get back to
            // 66.5 C.
            now = run_counters(
                &mut t,
                &mut b,
                now,
                300,
                67.2,
                270.0,
                |f, mv| (ratio(f, mv), 1.0),
                false,
            )
            .await;
        }
        // 1250 -> 1240 -> 1230 (short) -> voltage back with the clock down
        // (clock first); at 588 MHz that voltage is the floor: clock; at
        // 576 MHz the voltage is tried again (a lower clock needs less).
        assert_eq!(
            b.writes,
            ["V1240", "V1230", "F588", "V1240", "F576", "V1230"]
        );
        assert_eq!(t.current(), (576, 1230));
        // Back in the band: hold, nothing more taken.
        now = run_health(&mut t, &mut b, now, 300, 64.0, ratio).await;
        assert_eq!(b.writes.len(), 6);
        let _ = now;
    }

    fn row(f: u16, mv: u16, warm: bool, ratio: f32, ths: f32, watts: f32) -> TablePoint {
        TablePoint {
            frequency_mhz: f,
            core_voltage_mv: mv,
            warm,
            stats: PointStats {
                readings: 3,
                ratio,
                weakest: 0.97,
                ths,
                watts,
                amps: 0.0,
                temp_c: 66.0,
                seen_unix: unix_now(),
            },
        }
    }

    #[tokio::test]
    async fn counter_readings_get_voltage_on_the_first_reading() {
        let mut t = tuner(600, 1150);
        let mut b = MockBoard::default();
        // 95% of expected (short of the 96.5% goal) until 1170 mV.
        let h = |_: u16, mv: u16| (if mv < 1170 { 0.95 } else { 1.0 }, 1.0);
        let mut now = 0;
        for _ in 0..3 {
            now = run_counters(&mut t, &mut b, now, 300, 60.0, 62.0, h, true).await;
        }
        assert_eq!(b.writes, ["V1160", "V1170", "F612"]);
        let st = t.status(now);
        let hs = st.health.expect("health");
        assert_eq!(hs.source, "chip counters");
        assert_eq!(hs.verdict, "voltage to spare");
        // From shares alone (their own, looser, thresholds) a short reading
        // waits for a second one.
        let mut t = tuner(600, 1150);
        let mut b = MockBoard::default();
        run_counters(
            &mut t,
            &mut b,
            0,
            300,
            60.0,
            62.0,
            |_, _| (0.93, 1.0),
            false,
        )
        .await;
        assert!(b.writes.is_empty(), "{:?}", b.writes);
    }

    #[tokio::test]
    async fn short_near_the_target_trades_clock_for_voltage() {
        // 66 C: over the 65 C target, under the 67 C line, where the old
        // tuner did nothing for short chips.
        let mut t = tuner(600, 1150);
        let mut b = MockBoard::default();
        let h = |_: u16, mv: u16| (if mv < 1160 { 0.95 } else { 0.98 }, 1.0);
        let mut now = 0;
        for _ in 0..3 {
            now = run_counters(&mut t, &mut b, now, 300, 66.0, 62.0, h, true).await;
        }
        // Clock first (opposite directions), then the voltage; then held.
        assert_eq!(b.writes, ["F588", "V1160"]);
        assert_eq!(t.state(), TuneState::Converged);
        let _ = now;
    }

    #[tokio::test]
    async fn the_table_sends_short_chips_straight_to_the_voltage_they_needed() {
        let mut t = tuner(600, 1150);
        t.set_table(&[row(600, 1180, false, 0.99, 4.85, 60.0)]);
        let mut b = MockBoard::default();
        let h = |_: u16, mv: u16| (if mv < 1180 { 0.95 } else { 0.99 }, 1.0);
        run_counters(&mut t, &mut b, 0, 300, 58.0, 62.0, h, true).await;
        assert_eq!(b.writes, ["V1180"]);
    }

    #[tokio::test]
    async fn hot_takes_the_known_point_with_the_most_hashrate_for_the_watts() {
        // 776/1160 starved at 95.8 W (as board B was); 67.4 C wants ~3.5 W
        // off. Known: 752/1150 healthy at 90 W, 776/1180 healthy but 98 W.
        let mut t = tuner(776, 1160);
        t.set_table(&[
            row(752, 1150, true, 0.975, 5.70, 90.0),
            row(764, 1140, true, 0.97, 5.65, 91.0),
            row(776, 1180, true, 0.98, 6.14, 98.4),
        ]);
        let mut b = MockBoard::default();
        let h = |f: u16, mv: u16| (if f >= 776 && mv < 1180 { 0.88 } else { 0.975 }, 0.95);
        run_counters(&mut t, &mut b, 0, 300, 67.4, 95.8, h, true).await;
        assert_eq!(b.writes, ["F752", "V1150"]);
    }

    #[tokio::test]
    async fn hot_cuts_are_sized_to_the_heat_and_a_cooling_room_is_waited_for() {
        let mut t = tuner(700, 1150);
        let mut b = MockBoard::default();
        let h = |_: u16, _: u16| (0.975, 0.97);
        // 67.9 C at 90 W: 10 W over the aim, ~1.2 W a notch: three notches.
        let now = run_counters(&mut t, &mut b, 0, 300, 67.9, 90.0, h, true).await;
        assert_eq!(b.writes, ["F664"]);
        // Still over the line, but the room cooled 0.6 C: wait.
        let now = run_counters(&mut t, &mut b, now, 300, 67.2, 88.0, h, true).await;
        assert_eq!(b.writes, ["F664"]);
        // The room warms again: one more cut.
        run_counters(&mut t, &mut b, now, 300, 67.6, 88.0, h, true).await;
        assert_eq!(b.writes.len(), 2);
    }

    #[tokio::test]
    async fn each_board_learns_its_degrees_per_watt_from_its_steps() {
        let mut t = tuner(700, 1150);
        let mut b = MockBoard::default();
        let h = |_: u16, _: u16| (0.975, 0.97);
        // 67.5 C at 90 W, starting from 0.30 C/W: ~3.3 W to shed, three notches.
        let now = run_counters(&mut t, &mut b, 0, 300, 67.5, 90.0, h, true).await;
        assert_eq!(b.writes, ["F664"]);
        // The board answers at 0.35 C/W: 4.2 W less, 1.47 C cooler.
        run_counters(&mut t, &mut b, now, 300, 67.5 - 0.35 * 4.2, 85.8, h, true).await;
        let rth = t.status(now).rth_c_per_w;
        assert!((rth - 0.315).abs() < 0.002, "{rth}");
        assert!(
            t.take_persist()
                .contains(&PersistEvent::Rth { milli_c_per_w: 315 })
        );
        // A saved value comes back, within bounds.
        t.set_rth(2.0);
        assert_eq!(t.status(now).rth_c_per_w, RTH_MAX_C_PER_W);
    }

    #[tokio::test]
    async fn hot_voltage_cuts_stop_once_the_chips_are_no_longer_spare() {
        let mut t = tuner(600, 1250);
        let mut b = MockBoard::default();
        // Spare at 1240+, healthy at 1230, short under.
        let h = |_: u16, mv: u16| {
            (
                if mv >= 1240 {
                    1.0
                } else if mv >= 1230 {
                    0.975
                } else {
                    0.95
                },
                1.0,
            )
        };
        let mut now = 0;
        for _ in 0..4 {
            now = run_counters(&mut t, &mut b, now, 300, 67.2, 270.0, h, true).await;
        }
        // Never down to 1220 (short): clock once 1230 stopped being spare.
        assert_eq!(b.writes, ["V1240", "V1230", "F588", "F576"]);
        let _ = now;
    }

    #[tokio::test]
    async fn efficiency_takes_voltage_the_chips_do_not_need_but_not_twice_into_a_short() {
        let mut t = ThermalTuner::new("t", 600, 1200, true, ThermalMode::Efficiency, 65, 0);
        let mut b = MockBoard::default();
        let h = |_: u16, mv: u16| (if mv >= 1180 { 1.0 } else { 0.96 }, 1.0);
        let mut now = 0;
        for _ in 0..5 {
            now = run_counters(&mut t, &mut b, now, 300, 58.0, 62.0, h, true).await;
        }
        // 1200 -> 1170 (short) -> back to 1180, which the table now knows
        // is the floor here: the clock walks down instead.
        assert_eq!(b.writes, ["V1190", "V1180", "V1170", "V1180", "F588"]);
        let _ = now;
    }

    #[test]
    fn the_point_table_keeps_a_month_and_trusts_a_week() {
        let now = unix_now();
        let mut old = row(700, 1150, true, 0.98, 5.5, 85.0);
        old.stats.seen_unix = now - 31 * 86400;
        let mut stale = row(712, 1150, true, 0.98, 5.6, 86.0);
        stale.stats.seen_unix = now - 8 * 86400;
        let t = PointTable::from_rows(&[old, stale, row(724, 1160, true, 0.98, 5.7, 88.0)], now);
        assert_eq!(t.points.len(), 2);
        assert!(t.get(712, 1150, true, now).is_none());
        assert_eq!(t.healthy_mv(724, true, now), Some(1160));
        assert_eq!(t.rows()[0].frequency_mhz, 724);
        // Readings average over the last dozen.
        let mut t = PointTable::default();
        for r in [0.90f32, 1.0] {
            t.record(
                700,
                1150,
                true,
                PointStats {
                    readings: 1,
                    ratio: r,
                    weakest: 1.0,
                    seen_unix: now,
                    ..Default::default()
                },
            );
        }
        let s = t.get(700, 1150, true, now).unwrap();
        assert_eq!(s.readings, 2);
        assert!((s.ratio - 0.95).abs() < 1e-6);
        assert!(t.known_short(700, 1150, true, now));
    }

    #[tokio::test]
    async fn efficiency_mode_at_the_clock_floor_reports_capped_low() {
        let mut t = ThermalTuner::new("t", 400, 1150, true, ThermalMode::Efficiency, 65, 0);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 900, 53.0, 3300.0).await;
        assert!(b.writes.is_empty(), "{:?}", b.writes);
        assert_eq!(t.state(), TuneState::CappedLow);
    }

    #[tokio::test]
    async fn reconcile_adopts_the_reported_clock() {
        let mut t = tuner(700, 1200);
        let mut b = MockBoard::default();
        let mut now = 0;
        while now < 300 * S {
            now += 2 * S;
            t.tick(input(now, 63.0, 4600.0, 1200.0, 650), &mut b).await;
        }
        assert_eq!(t.current(), (650, 1200));
    }

    #[tokio::test]
    async fn disabled_tuner_never_writes() {
        let mut t = ThermalTuner::new("t", 700, 1200, false, ThermalMode::Performance, 65, 0);
        let mut b = MockBoard::default();
        run_for(&mut t, &mut b, 0, 900, 69.5, 4600.0).await;
        assert!(b.writes.is_empty());
        assert_eq!(t.state(), TuneState::Disabled);
    }

    /// Four chips with their own health (ratio of their own clock's
    /// expected, given board clock, voltage and the chip's trim), counters
    /// on, at a fixed temperature.
    async fn run_chips(
        t: &mut ThermalTuner,
        b: &mut MockBoard,
        from_ms: u64,
        secs: u64,
        temp: f32,
        chip: impl Fn(usize, u16, u16, u8) -> f64,
    ) -> u64 {
        let per_mhz = 2040.0 * 4.0 / 1000.0;
        let mut now = from_ms;
        while now < from_ms + secs * S {
            now += 2 * S;
            let (f, mv) = t.current();
            let trims = t.chip_trims();
            let mut g = [0.0; MAX_CHIPS];
            for (i, x) in g.iter_mut().enumerate().take(4) {
                *x = per_mhz / 4.0
                    * f.saturating_sub(trims[i] as u16) as f64
                    * chip(i, f, mv, trims[i]);
            }
            let sum: f64 = g[..4].iter().sum();
            let mut sorted = g[..4].to_vec();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let mut i = input(now, temp, sum, mv as f32, f);
            i.expected_ghs_per_mhz = Some(per_mhz);
            i.power_w = Some(90.0);
            i.chip_balance = Some(sorted[0] / ((sorted[1] + sorted[2]) / 2.0));
            i.chip_counter_ghs = Some(sum);
            i.chip_n = 4;
            i.chip_ghs = g;
            t.tick(i, b).await;
        }
        now
    }

    #[tokio::test]
    async fn one_short_chip_near_the_target_is_trimmed_and_kept_when_it_pays() {
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        // Chip 3 at 80% of its clock's share, +3 points per 12 MHz trimmed:
        // its own hashrate holds, so the trim stays.
        let chip = |i: usize, _f: u16, _mv: u16, trim: u8| {
            if i == 3 {
                0.80 + 0.03 * trim as f64 / 12.0
            } else {
                0.99
            }
        };
        let now = run_chips(&mut t, &mut b, 0, 320, 65.5, chip).await;
        assert_eq!(
            b.writes,
            vec!["T3-12"],
            "a trim, not 10 mV more and 12 MHz less: {:?}",
            t.history
        );
        assert_eq!(t.current(), (600, 1100));
        let now = run_chips(&mut t, &mut b, now, 320, 65.5, chip).await;
        // Kept, and chip 3 still short: the next 12 MHz, on trial too.
        assert_eq!(b.writes, vec!["T3-12", "T3-24"], "{:?}", t.history);
        assert!(t.take_persist().contains(&PersistEvent::ChipTrims {
            mhz: [0, 0, 0, 12, 0, 0, 0, 0]
        }));
        // Judged per MHz of its own clock, the board's balance is back
        // over the goal at 24 MHz under.
        let now = run_chips(&mut t, &mut b, now, 1200, 65.5, chip).await;
        assert!(t.chip_trims()[3] >= 24, "{:?}", b.writes);
        let s = t.status(now);
        assert_eq!(s.chips.len(), 4);
        assert_eq!(s.chips[3].trim_mhz, t.chip_trims()[3]);
    }

    #[test]
    fn a_chip_whose_trims_keep_failing_is_not_tried_again_near_there() {
        let mut t = tuner(600, 1100);
        assert!(!t.trim_given_up(0));
        // One failed trial: blocked for 6 h only (trim_blocked_until).
        t.trim_failed[0] = (1, (600, 1100));
        assert!(!t.trim_given_up(0));
        // Two at about the same clock and voltage: given up there ...
        t.trim_failed[0] = (2, (600, 1100));
        assert!(t.trim_given_up(0));
        t.current_freq = 588;
        t.current_mv = 1110;
        assert!(t.trim_given_up(0));
        // ... but tried again once the board has moved well away.
        t.current_freq = 570;
        assert!(!t.trim_given_up(0));
        t.current_freq = 600;
        t.current_mv = 1125;
        assert!(!t.trim_given_up(0));
        // Other chips are not affected.
        t.current_mv = 1100;
        assert!(!t.trim_given_up(1));
    }

    #[tokio::test]
    async fn a_failed_trim_is_counted_at_the_point_it_failed() {
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        let chip = |i: usize, _f: u16, _mv: u16, trim: u8| {
            if i == 3 {
                0.80 + 0.003 * trim as f64 / 12.0
            } else {
                0.99
            }
        };
        let now = run_chips(&mut t, &mut b, 0, 320, 65.5, chip).await;
        let _ = run_chips(&mut t, &mut b, now, 320, 65.5, chip).await;
        assert_eq!(b.writes, vec!["T3-12", "T3-0"]);
        assert_eq!(t.trim_failed[3], (1, (600, 1100)));
        assert!(!t.trim_given_up(3));
    }

    #[tokio::test]
    async fn a_trim_that_costs_the_chip_hashrate_is_undone_and_not_tried_again_soon() {
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        // The trim barely helps: chip 3 loses more clock than it gains.
        let chip = |i: usize, _f: u16, _mv: u16, trim: u8| {
            if i == 3 {
                0.80 + 0.003 * trim as f64 / 12.0
            } else {
                0.99
            }
        };
        let now = run_chips(&mut t, &mut b, 0, 320, 65.5, chip).await;
        assert_eq!(b.writes, vec!["T3-12"]);
        let now = run_chips(&mut t, &mut b, now, 320, 65.5, chip).await;
        assert_eq!(b.writes, vec!["T3-12", "T3-0"], "{:?}", t.history);
        assert_eq!(t.chip_trims()[3], 0);
        // Then the board's own way: 10 mV more and 12 MHz less near the
        // target, no trim.
        let _ = run_chips(&mut t, &mut b, now, 1200, 65.5, chip).await;
        assert_eq!(
            b.writes.iter().filter(|w| w.starts_with('T')).count(),
            2,
            "{:?}",
            b.writes
        );
        assert!(b.writes.iter().any(|w| w == "V1110"), "{:?}", b.writes);
    }

    #[tokio::test]
    async fn no_trim_when_the_chips_are_short_together_or_below_the_target_with_room() {
        // All four short alike: voltage, as before.
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        let _ = run_chips(&mut t, &mut b, 0, 320, 65.5, |_, _, _, _| 0.93).await;
        assert!(
            !b.writes.iter().any(|w| w.starts_with('T')),
            "{:?}",
            b.writes
        );
        // One short chip well below the target, with voltage room: voltage.
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        let _ = run_chips(&mut t, &mut b, 0, 320, 58.0, |i, _, _, _| {
            if i == 3 { 0.80 } else { 0.99 }
        })
        .await;
        assert!(
            !b.writes.iter().any(|w| w.starts_with('T')),
            "{:?}",
            b.writes
        );
        assert!(
            b.writes.iter().any(|w| w.starts_with('V')),
            "{:?}",
            b.writes
        );
    }

    #[tokio::test]
    async fn one_chip_holding_the_voltage_up_when_warm_is_trimmed_on_trial() {
        // Healthy (chip 3 at 94% of the median), the others spare: chip 3
        // alone keeps the voltage from coming off. A trim that costs it
        // more than 1% of its hashrate is undone.
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        let chip = |i: usize, _f: u16, _mv: u16, _trim: u8| if i == 3 { 0.935 } else { 0.995 };
        let now = run_chips(&mut t, &mut b, 0, 320, 65.5, chip).await;
        assert_eq!(b.writes, vec!["T3-12"], "{:?}", t.history);
        let _ = run_chips(&mut t, &mut b, now, 320, 65.5, chip).await;
        assert_eq!(b.writes, vec!["T3-12", "T3-0"], "{:?}", t.history);
        // Cool, in performance: no trim (the clock is worth more there).
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        let _ = run_chips(&mut t, &mut b, 0, 320, 58.0, chip).await;
        assert!(
            !b.writes.iter().any(|w| w.starts_with('T')),
            "{:?}",
            b.writes
        );
    }

    #[tokio::test]
    async fn saved_trims_are_written_on_the_first_tick_and_given_back_when_spare() {
        let mut t = tuner(600, 1100);
        let mut b = MockBoard::default();
        t.set_chip_trims([0, 0, 24, 0, 0, 0, 0, 0], 0);
        let now = run_chips(&mut t, &mut b, 0, 4, 60.0, |_, _, _, _| 0.99).await;
        assert_eq!(b.writes, vec!["T2-24"]);
        // Every chip full at its clock: after 6 h, 12 MHz back.
        let _ = run_chips(&mut t, &mut b, now, 6 * 3600 + 400, 64.5, |_, _, _, _| 0.99).await;
        assert!(b.writes.contains(&"T2-12".to_string()), "{:?}", b.writes);
    }

    #[tokio::test]
    async fn restore_point_goes_voltage_first_and_keeps_boot_state() {
        let mut t = tuner(525, 1150);
        let mut b = MockBoard::default();
        assert!(t.restore_point(712, 1210, 0, &mut b).await);
        assert_eq!(b.writes, ["V1210", "F712"]);
        assert_eq!(t.state(), TuneState::Settling);
        // Out-of-envelope saved values are clamped.
        let mut t = tuner(525, 1150);
        let mut b = MockBoard::default();
        t.restore_point(900, 1400, 0, &mut b).await;
        assert_eq!(t.current(), (800, 1250));
    }

    #[test]
    fn target_is_clamped_like_the_firmware() {
        let t = ThermalTuner::new("t", 600, 1150, true, ThermalMode::Performance, 80, 0);
        assert_eq!(t.status(0).target_c, 66);
        let t = ThermalTuner::new("t", 600, 1150, true, ThermalMode::Performance, 30, 0);
        assert_eq!(t.status(0).target_c, 45);
    }

    #[test]
    fn config_from_env_values() {
        assert_eq!(ThermalTuneConfig::from_values(None, None), None);
        assert_eq!(
            ThermalTuneConfig::from_values(Some("off"), Some("60")),
            None
        );
        assert_eq!(
            ThermalTuneConfig::from_values(Some("performance"), None),
            Some(ThermalTuneConfig {
                mode: ThermalMode::Performance,
                target_c: 65
            })
        );
        assert_eq!(
            ThermalTuneConfig::from_values(Some("Efficiency"), Some("62")),
            Some(ThermalTuneConfig {
                mode: ThermalMode::Efficiency,
                target_c: 62
            })
        );
        assert_eq!(
            ThermalTuneConfig::from_values(Some("performance"), Some("70")).map(|c| c.target_c),
            Some(66)
        );
    }

    #[test]
    fn undervolt_cut_from_old_state_is_given_back() {
        let s: SavedBoard = serde_json::from_str(
            r#"{"enabled":true,"frequency_mhz":800,"core_voltage_mv":1150,
                "hw_error_baseline_pct":0.0,"undervolt_cut_mv":100}"#,
        )
        .unwrap();
        let m = migrate_undervolt_cut(s).unwrap();
        assert_eq!(m.core_voltage_mv, Some(1250));
        assert_eq!(m.frequency_mhz, Some(800));
        // Never written back.
        assert!(!serde_json::to_string(&m).unwrap().contains("undervolt"));
        // Capped at the envelope; nothing to do without a cut.
        let m = migrate_undervolt_cut(SavedBoard {
            core_voltage_mv: Some(1200),
            ..s
        })
        .unwrap();
        assert_eq!(m.core_voltage_mv, Some(1250));
        assert!(
            migrate_undervolt_cut(SavedBoard {
                undervolt_cut_mv: Some(0),
                ..s
            })
            .is_none()
        );
    }

    #[test]
    fn saved_board_defaults_to_enabled() {
        let s: SavedBoard =
            serde_json::from_str(r#"{"frequency_mhz":700,"core_voltage_mv":1200}"#).unwrap();
        assert!(s.enabled);
    }
}
