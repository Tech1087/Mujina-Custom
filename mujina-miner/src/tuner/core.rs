//! Auto-tuner decision logic, ported line for line from the NerdQX
//! firmware's `main/tuner/tuner_core.cpp` (ESP-Miner-NerdQAxePlus
//! 1.1.1-console). No I/O: the glue in [`super::driver`] feeds samples
//! and applies the points it asks for.
//!
//! The four BM1370s on the NerdQX share one core-voltage rail, so voltage is
//! board-wide. Clocks can be set per chip, so the tuner runs a shared base
//! frequency plus a per-chip trim (multiples of 6.25 MHz).
//!
//! One change per evaluation: base clock, core voltage or one chip's trim.
//! After a change it waits `SETTLE_S`, then measures for `MEASURE_S` and
//! judges the result:
//!   - stability per chip: hardware-error share (ASIC register 0x4C) and
//!     valid hashrate vs what the chip's own clock should give
//!   - limits: hottest chip, VR temperature, fan duty (the noise cap), input
//!     power, regulator current
//!
//! Order rules: voltage is raised before a clock goes up and lowered only
//! after clocks came down (the glue applies them in that order).
//!
//! Differences from the C++ are mechanical only: `Option`-free plain
//! fields, `String` event text instead of `char[80]`, times as `f32`
//! seconds like the firmware.

// The firmware's per-chip arrays are walked by index throughout.
#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

pub const MAX_CHIPS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Climb frequency and voltage until a temperature, fan, power or
    /// range limit stops it.
    #[default]
    Hashrate,
    /// Hold the clock and walk voltage down to the lowest stable point.
    Efficiency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Disabled.
    Off,
    /// Enabled, waiting for the board to hash.
    Waiting,
    /// Hashing, letting temperatures settle before the first measurement.
    Warmup,
    /// After a change.
    Settling,
    /// Collecting a window.
    Measuring,
    /// After an emergency revert.
    Paused,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Off => "off",
            State::Waiting => "waiting",
            State::Warmup => "warmup",
            State::Settling => "settling",
            State::Measuring => "measuring",
            State::Paused => "paused",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Config {
    pub enabled: bool,
    pub mode: Mode,
    /// Base clock range, MHz.
    pub freq_min: u16,
    pub freq_max: u16,
    /// Core voltage range, mV.
    pub volt_min: u16,
    pub volt_max: u16,
    /// % fan duty the tuner may push the fans to.
    pub fan_cap: u8,
    /// C, hottest chip (keep above the fan PID target).
    pub temp_limit: u8,
    /// W input.
    pub power_cap: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::Hashrate,
            freq_min: 700,
            freq_max: 900,
            volt_min: 1080,
            volt_max: 1250,
            fan_cap: 60,
            temp_limit: 70,
            power_cap: 200,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, ToSchema)]
pub struct Limits {
    /// Firmware ceiling for this board, MHz.
    pub abs_max_freq: u16,
    pub abs_min_mv: u16,
    pub abs_max_mv: u16,
    /// Regulator over-current fault, A (0 = unknown).
    pub vr_trip_a: f32,
    /// C (VR shutdown setting - 5).
    pub vr_temp_limit: u8,
    /// Per chip; GH/s = MHz x cores / 1000.
    pub small_cores: u16,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            abs_max_freq: 1250,
            abs_min_mv: 1050,
            abs_max_mv: 1375,
            vr_trip_a: 142.0,
            vr_temp_limit: 70,
            small_cores: 2040,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    /// Seconds, monotonic.
    pub t: f32,
    /// Chips initialised, not shut down, producing hashrate.
    pub hashing: bool,
    pub n_chips: usize,
    /// C.
    pub chip_temp_max: f32,
    /// C.
    pub vr_temp: f32,
    /// %, highest fan channel.
    pub fan_pct: f32,
    /// W input.
    pub pin: f32,
    /// A regulator output.
    pub iout: f32,
    /// V measured core rail.
    pub vout: f32,
    /// GH/s valid (ASIC counter 0x90).
    pub hash: [f32; MAX_CHIPS],
    /// GH/s hardware errors (ASIC counter 0x4C).
    pub err: [f32; MAX_CHIPS],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Point {
    /// MHz.
    pub base: f32,
    /// Core voltage, mV.
    pub mv: u16,
    /// MHz per chip, multiples of 6.25.
    pub trim: [f32; MAX_CHIPS],
}

impl Point {
    pub fn valid(&self) -> bool {
        self.base > 0.0 && self.mv > 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, ToSchema)]
pub struct ChipStat {
    /// MHz.
    pub freq: f32,
    /// GH/s window average.
    pub hash: f32,
    /// hash / expected at this chip's clock.
    pub ratio: f32,
    /// hardware errors / (valid + errors) x 100.
    pub err_pct: f32,
    /// 0 stable, 1 marginal, 2 unstable.
    pub status: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, ToSchema)]
pub struct Event {
    pub t: u32,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastAct {
    None,
    BaseUp,
    BaseDown,
    MvUp,
    MvDown,
    TrimUp,
    TrimDown,
    Restore,
}

const EVENTS: usize = 24;

fn maxf(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

fn same_point(a: &Point, b: &Point, n: usize) -> bool {
    if (a.base - b.base).abs() > 0.01 || a.mv != b.mv {
        return false;
    }
    for i in 0..n {
        if (a.trim[i] - b.trim[i]).abs() > 0.01 {
            return false;
        }
    }
    true
}

pub struct Core {
    cfg: Config,
    lim: Limits,
    state: State,
    cur: Point,
    good: Point,
    good_dirty: bool,
    release: bool,
    started: bool,
    phase_start: f32,
    pause_until: f32,
    last_fast_guard: f32,
    n: usize,
    holds: i32,
    plateau: f32,
    rail_limited: bool,
    rail_reasserted: bool,
    /// Hashrate mode: a climb failed, raise voltage before retrying.
    want_voltage: bool,
    last: LastAct,
    last_trim_chip: i32,
    /// Lowest proven-unsafe voltage for a base.
    floor_mv: f32,
    floor_base: f32,
    floor_t: f32,
    /// Rail voltage when each chip was trimmed down.
    trim_mv: [f32; MAX_CHIPS],
    pause_after_apply: bool,
    /// A base that failed at <= this voltage.
    ceil_base: f32,
    ceil_mv: f32,
    ceil_t: f32,
    /// Point before a voltage cut; restored if the cut fails.
    walk_snap: Point,
    in_walk: bool,
    /// Repeated failed cuts at the same base: memory doubles each time.
    floor_fails: i32,
    last_emergency_t: f32,
    auto_disabled: bool,
    blocker: &'static str,
    /// Last time seen (tick/applied/set_clock): stamps events logged from
    /// `configure`, which the firmware stamps 0.
    clock: f32,

    // window accumulators
    w_n: i32,
    a_hash: [f64; MAX_CHIPS],
    a_err: [f64; MAX_CHIPS],
    a_fan: f64,
    a_pin: f64,
    a_temp: f64,
    a_vr: f64,
    a_vout: f64,
    m_temp: f32,
    m_vr: f32,
    m_iout: f32,
    w_fan: f32,
    w_pin: f32,
    w_temp: f32,
    stat: [ChipStat; MAX_CHIPS],

    ev: Vec<Event>,
    ev_head: usize,
    ev_n: usize,
    ev_seq: u32,
}

impl Default for Core {
    fn default() -> Self {
        Self {
            cfg: Config::default(),
            lim: Limits::default(),
            state: State::Off,
            cur: Point::default(),
            good: Point::default(),
            good_dirty: false,
            release: false,
            started: false,
            phase_start: 0.0,
            pause_until: 0.0,
            last_fast_guard: -1e9,
            n: 0,
            holds: 0,
            plateau: 0.0,
            rail_limited: false,
            rail_reasserted: false,
            want_voltage: false,
            last: LastAct::None,
            last_trim_chip: -1,
            floor_mv: 0.0,
            floor_base: 0.0,
            floor_t: -1e9,
            trim_mv: [0.0; MAX_CHIPS],
            pause_after_apply: false,
            ceil_base: 0.0,
            ceil_mv: 0.0,
            ceil_t: -1e9,
            walk_snap: Point::default(),
            in_walk: false,
            floor_fails: 0,
            last_emergency_t: -1e9,
            auto_disabled: false,
            blocker: "",
            clock: 0.0,
            w_n: 0,
            a_hash: [0.0; MAX_CHIPS],
            a_err: [0.0; MAX_CHIPS],
            a_fan: 0.0,
            a_pin: 0.0,
            a_temp: 0.0,
            a_vr: 0.0,
            a_vout: 0.0,
            m_temp: 0.0,
            m_vr: 0.0,
            m_iout: 0.0,
            w_fan: 0.0,
            w_pin: 0.0,
            w_temp: 0.0,
            stat: [ChipStat::default(); MAX_CHIPS],
            ev: vec![Event::default(); EVENTS],
            ev_head: 0,
            ev_n: 0,
            ev_seq: 0,
        }
    }
}

impl Core {
    // thresholds (public so the API can report them)
    pub const SETTLE_S: f32 = 60.0;
    pub const MEASURE_S: f32 = 120.0;
    pub const WARMUP_S: f32 = 120.0;
    pub const PAUSE_S: f32 = 1800.0;
    pub const STEP_BASE: f32 = 12.5;
    pub const STEP_TRIM: f32 = 6.25;
    pub const TRIM_MIN: f32 = -50.0;
    pub const TRIM_MAX: f32 = 25.0;
    pub const STEP_MV_UP: i32 = 10;
    pub const STEP_MV_DOWN: i32 = 5;
    pub const RAIL_TOL_MV: i32 = 20;
    /// Efficiency mode: how far a chip may give way to a lower rail.
    pub const EFF_TRIM_MIN: f32 = -12.5;
    pub const UNSTABLE_RATIO: f32 = 0.965;
    pub const MARGINAL_RATIO: f32 = 0.980;
    pub const STRONG_RATIO: f32 = 0.985;
    pub const UNSTABLE_ERR: f32 = 2.0;
    pub const MARGINAL_ERR: f32 = 1.0;
    pub const STRONG_ERR: f32 = 0.3;
    pub const EMERGENCY_RATIO: f32 = 0.85;
    /// Stable holds before a point counts as proven.
    pub const HOLDS_GOOD: i32 = 3;
    /// Hashrate mode: stable holds before trying -5 mV at the top.
    pub const HOLDS_EFF_WALK: i32 = 6;
    pub const FLOOR_MEMORY_S: f32 = 3600.0;

    pub fn log(&mut self, t: f32, text: impl Into<String>) {
        let e = &mut self.ev[self.ev_head];
        e.t = if t > 0.0 { t as u32 } else { 0 };
        e.text = text.into();
        self.ev_head = (self.ev_head + 1) % EVENTS;
        if self.ev_n < EVENTS {
            self.ev_n += 1;
        }
        self.ev_seq = self.ev_seq.wrapping_add(1);
    }

    /// k = 0 newest.
    pub fn event(&self, k: usize) -> &Event {
        let idx = (self.ev_head + EVENTS * 2 - 1 - k) % EVENTS;
        &self.ev[idx]
    }

    pub fn configure(&mut self, cfg: &Config, lim: &Limits) {
        let mut c = *cfg;
        if c.freq_max > lim.abs_max_freq {
            c.freq_max = lim.abs_max_freq;
        }
        if c.freq_min > c.freq_max {
            c.freq_min = c.freq_max;
        }
        if c.volt_min < lim.abs_min_mv {
            c.volt_min = lim.abs_min_mv;
        }
        if c.volt_max > lim.abs_max_mv {
            c.volt_max = lim.abs_max_mv;
        }
        if c.volt_min > c.volt_max {
            c.volt_min = c.volt_max;
        }
        c.fan_cap = c.fan_cap.clamp(25, 100);
        let was_on = self.cfg.enabled && self.state != State::Off;
        let mode_changed = c.mode != self.cfg.mode;
        self.cfg = c;
        self.lim = *lim;
        if !c.enabled {
            if was_on {
                self.release = true;
                let t = self.clock;
                self.log(t, "disabled: restoring manual settings");
            }
            self.state = State::Off;
            self.started = false;
            return;
        }
        if mode_changed && was_on {
            self.plateau = 0.0;
            self.holds = 0;
            self.floor_t = -1e9;
            self.ceil_t = -1e9;
            self.want_voltage = false;
        }
    }

    /// Current running point (from the board) and the last proven point
    /// (saved, may be invalid).
    pub fn begin(&mut self, running: &Point, last_good: &Point) {
        self.cur = *running;
        self.good = Point::default();
        if last_good.valid()
            && last_good.base >= self.cfg.freq_min as f32
            && last_good.base <= self.cfg.freq_max as f32
            && last_good.mv >= self.cfg.volt_min
            && last_good.mv <= self.cfg.volt_max
        {
            self.good = *last_good;
        }
        self.state = if self.cfg.enabled {
            State::Waiting
        } else {
            State::Off
        };
        self.started = false;
        self.holds = 0;
        self.plateau = if self.good.valid() {
            self.good.base
        } else {
            0.0
        };
        self.last = LastAct::None;
        self.rail_limited = false;
        self.rail_reasserted = false;
        self.want_voltage = false;
        self.trim_mv = [0.0; MAX_CHIPS];
    }

    pub fn forget_learned(&mut self) {
        self.good = Point::default();
        self.good_dirty = true;
        self.plateau = 0.0;
        self.floor_t = -1e9;
        self.ceil_t = -1e9;
    }

    pub fn phase_remaining(&self, t: f32) -> f32 {
        let len = match self.state {
            State::Warmup => Self::WARMUP_S,
            State::Settling => Self::SETTLE_S,
            State::Measuring => Self::MEASURE_S,
            State::Paused => return maxf(0.0, self.pause_until - t),
            _ => return 0.0,
        };
        maxf(0.0, len - (t - self.phase_start))
    }

    fn reset_window(&mut self) {
        self.w_n = 0;
        self.a_hash = [0.0; MAX_CHIPS];
        self.a_err = [0.0; MAX_CHIPS];
        self.a_fan = 0.0;
        self.a_pin = 0.0;
        self.a_temp = 0.0;
        self.a_vr = 0.0;
        self.a_vout = 0.0;
        self.m_temp = 0.0;
        self.m_vr = 0.0;
        self.m_iout = 0.0;
    }

    fn enter(&mut self, s: State, t: f32) {
        self.state = s;
        self.phase_start = t;
        if matches!(s, State::Measuring | State::Settling | State::Warmup) {
            self.reset_window();
        }
    }

    fn chip_freq(&self, p: &Point, i: usize) -> f32 {
        p.base + p.trim[i]
    }

    fn floor_memory(&self) -> f32 {
        // 1 h after the first failed cut at a base, then 2 h, 4 h, capped at 8 h
        let mut m = Self::FLOOR_MEMORY_S;
        let mut k = 1;
        while k < self.floor_fails && m < 8.0 * 3600.0 {
            m *= 2.0;
            k += 1;
        }
        if m > 8.0 * 3600.0 { 8.0 * 3600.0 } else { m }
    }

    fn clamp_base(&self, mut b: f32) -> f32 {
        if b < self.cfg.freq_min as f32 {
            b = self.cfg.freq_min as f32;
        }
        if b > self.cfg.freq_max as f32 {
            b = self.cfg.freq_max as f32;
        }
        b
    }

    fn clamp_mv(&self, mut mv: i32) -> u16 {
        if mv < self.cfg.volt_min as i32 {
            mv = self.cfg.volt_min as i32;
        }
        if mv > self.cfg.volt_max as i32 {
            mv = self.cfg.volt_max as i32;
        }
        mv as u16
    }

    fn propose(
        &mut self,
        input: &Point,
        act: LastAct,
        t: f32,
        target: &mut Point,
        what: String,
    ) -> bool {
        let mut p = *input;
        p.base = self.clamp_base(p.base);
        p.mv = self.clamp_mv(p.mv as i32);
        for i in 0..self.n {
            p.trim[i] = p.trim[i].clamp(Self::TRIM_MIN, Self::TRIM_MAX);
            // no chip above the firmware ceiling, none below 100 MHz
            if p.base + p.trim[i] > self.lim.abs_max_freq as f32 {
                p.trim[i] = self.lim.abs_max_freq as f32 - p.base;
            }
            if p.base + p.trim[i] < 100.0 {
                p.trim[i] = 100.0 - p.base;
            }
        }
        if act != LastAct::Restore && same_point(&p, &self.cur, self.n) {
            return false;
        }
        // any move other than the cut itself or a trim made during it ends a voltage-cut test
        if act != LastAct::MvDown && act != LastAct::TrimDown {
            self.in_walk = false;
        }
        *target = p;
        self.last = act;
        self.holds = 0;
        self.log(t, what);
        true
    }

    pub fn applied(&mut self, actual: &Point, ok: bool, t: f32) {
        if !ok {
            self.log(
                t,
                format!(
                    "write failed: running {:.2} MHz / {} mV",
                    actual.base, actual.mv
                ),
            );
        }
        self.cur = *actual;
        self.clock = t;
        if self.pause_after_apply {
            self.pause_after_apply = false;
            self.pause_until = t + Self::PAUSE_S;
            self.enter(State::Paused, t);
        } else {
            self.enter(State::Settling, t);
        }
    }

    /// Called every tick. Returns true with `target` set when the
    /// clocks/voltage should change; the caller applies it in a safe order
    /// and reports what landed with [`Core::applied`].
    pub fn tick(&mut self, s: &Sample, target: &mut Point) -> bool {
        if self.state == State::Off || !self.cfg.enabled {
            return false;
        }
        self.n = s.n_chips.min(MAX_CHIPS);
        let t = s.t;
        self.clock = t;

        if !s.hashing {
            if self.state != State::Waiting && self.state != State::Paused {
                self.state = State::Waiting;
                self.reset_window();
            }
            return false;
        }

        if self.state == State::Waiting {
            self.enter(State::Warmup, t);
            if !self.started {
                self.started = true;
                if self.good.valid() {
                    let good = self.good;
                    return self.propose(
                        &good,
                        LastAct::Restore,
                        t,
                        target,
                        "start: restoring the last proven point".into(),
                    );
                }
                let msg = format!(
                    "start: {:.2} MHz / {} mV, mode {}",
                    self.cur.base,
                    self.cur.mv,
                    if self.cfg.mode == Mode::Hashrate {
                        "max hashrate"
                    } else {
                        "efficiency"
                    }
                );
                self.log(t, msg);
            }
        }

        if self.state == State::Paused {
            if t < self.pause_until {
                return false;
            }
            self.log(t, "pause over, resuming");
            self.enter(State::Settling, t);
        }

        // range changes take effect at once
        if self.cur.base < self.cfg.freq_min as f32 - 0.01
            || self.cur.base > self.cfg.freq_max as f32 + 0.01
            || self.cur.mv < self.cfg.volt_min
            || self.cur.mv > self.cfg.volt_max
        {
            let mut p = self.cur;
            p.base = self.clamp_base(p.base);
            p.mv = self.clamp_mv(p.mv as i32);
            if self.propose(
                &p,
                LastAct::Restore,
                t,
                target,
                "range changed: clamping to the new limits".into(),
            ) {
                return true;
            }
        }

        // fast guard: well past a limit, step down now instead of at the end of the window
        let hot = s.chip_temp_max >= self.cfg.temp_limit as f32 + 3.0;
        let vr_hot = s.vr_temp >= self.lim.vr_temp_limit as f32 + 2.0;
        let power = s.pin >= self.cfg.power_cap as f32 * 1.10;
        let amps = self.lim.vr_trip_a > 0.0 && s.iout >= 0.92 * self.lim.vr_trip_a;
        if (hot || vr_hot || power || amps) && t - self.last_fast_guard >= 20.0 {
            self.last_fast_guard = t;
            let mut p = self.cur;
            let why = if hot {
                "chip temp"
            } else if vr_hot {
                "VR temp"
            } else if power {
                "input power"
            } else {
                "regulator current"
            };
            if p.base - 2.0 * Self::STEP_BASE >= self.cfg.freq_min as f32 {
                p.base -= 2.0 * Self::STEP_BASE;
                let what = format!("guard ({why}): base -> {:.2} MHz", p.base);
                if self.propose(&p, LastAct::BaseDown, t, target, what) {
                    return true;
                }
            } else if p.mv as i32 - Self::STEP_MV_UP >= self.cfg.volt_min as i32 {
                p.mv -= Self::STEP_MV_UP as u16;
                let what = format!("guard ({why}): at frequency floor, {} mV", p.mv);
                if self.propose(&p, LastAct::MvDown, t, target, what) {
                    return true;
                }
            }
        }

        match self.state {
            State::Warmup => {
                if t - self.phase_start >= Self::WARMUP_S {
                    self.enter(State::Measuring, t);
                }
                return false;
            }
            State::Settling => {
                if t - self.phase_start >= Self::SETTLE_S {
                    self.enter(State::Measuring, t);
                }
                return false;
            }
            State::Measuring => {}
            _ => return false,
        }

        // accumulate
        self.w_n += 1;
        for i in 0..self.n {
            self.a_hash[i] += s.hash[i] as f64;
            self.a_err[i] += s.err[i] as f64;
        }
        self.a_fan += s.fan_pct as f64;
        self.a_pin += s.pin as f64;
        self.a_temp += s.chip_temp_max as f64;
        self.a_vr += s.vr_temp as f64;
        self.a_vout += s.vout as f64;
        self.m_temp = maxf(self.m_temp, s.chip_temp_max);
        self.m_vr = maxf(self.m_vr, s.vr_temp);
        self.m_iout = maxf(self.m_iout, s.iout);

        if t - self.phase_start < Self::MEASURE_S || self.w_n < 10 {
            return false;
        }

        if self.decide(t, target) {
            return true;
        }
        if self.state == State::Off {
            return false; // turned itself off
        }
        // hold: start the next window right away
        self.enter(State::Measuring, t);
        false
    }

    fn decide(&mut self, t: f32, target: &mut Point) -> bool {
        let n = self.w_n as f64;
        let mut sum_hash = 0.0f32;
        let mut sum_exp = 0.0f32;
        let mut unstable = [0usize; MAX_CHIPS];
        let mut nu = 0usize;
        let mut n_marginal = 0;
        for i in 0..self.n {
            let freq = self.chip_freq(&self.cur, i);
            let c = &mut self.stat[i];
            c.freq = freq;
            c.hash = (self.a_hash[i] / n) as f32;
            let e = (self.a_err[i] / n) as f32;
            let exp = c.freq * self.lim.small_cores as f32 / 1000.0;
            c.ratio = if exp > 0.0 { c.hash / exp } else { 0.0 };
            c.err_pct = if c.hash + e > 0.0 {
                e / (c.hash + e) * 100.0
            } else {
                0.0
            };
            c.status = if c.ratio < Self::UNSTABLE_RATIO || c.err_pct > Self::UNSTABLE_ERR {
                2
            } else if c.ratio < Self::MARGINAL_RATIO || c.err_pct > Self::MARGINAL_ERR {
                1
            } else {
                0
            };
            if c.status == 2 {
                unstable[nu] = i;
                nu += 1;
            }
            if c.status == 1 {
                n_marginal += 1;
            }
            sum_hash += c.hash;
            sum_exp += exp;
        }
        let board_ratio = if sum_exp > 0.0 {
            sum_hash / sum_exp
        } else {
            0.0
        };
        let fan = (self.a_fan / n) as f32;
        let pin = (self.a_pin / n) as f32;
        let temp = (self.a_temp / n) as f32;
        let vout_mv = (self.a_vout / n) as f32 * 1000.0;
        self.w_fan = fan;
        self.w_pin = pin;
        self.w_temp = temp;

        let mut p = self.cur;

        // 1. emergency: the board as a whole lost a lot of hashrate
        if board_ratio < Self::EMERGENCY_RATIO {
            if t - self.last_emergency_t < 7200.0 {
                self.log(
                    t,
                    format!(
                        "second emergency within 2 h (board at {:.0}%): tuner off, manual settings restored",
                        board_ratio * 100.0
                    ),
                );
                self.auto_disabled = true;
                self.release = true;
                self.state = State::Off;
                self.cfg.enabled = false;
                self.blocker = "turned off after repeated emergencies";
                return false;
            }
            self.last_emergency_t = t;
            self.in_walk = false;
            let what;
            if self.good.valid() && !same_point(&self.good, &self.cur, self.n) {
                p = self.good;
                what = format!(
                    "emergency: board at {:.0}% of expected, back to the last proven point",
                    board_ratio * 100.0
                );
            } else {
                p.base = self.cur.base - 4.0 * Self::STEP_BASE;
                for i in 0..self.n {
                    p.trim[i] = 0.0;
                }
                what = format!(
                    "emergency: board at {:.0}% of expected, base -50 MHz",
                    board_ratio * 100.0
                );
            }
            self.pause_after_apply = true;
            self.blocker = "paused after an emergency revert";
            return self.propose(&p, LastAct::Restore, t, target, what);
        }

        // 2. delivered voltage: a clamped or reset rail makes every other measurement misleading
        if vout_mv > 0.0 && vout_mv < self.cur.mv as f32 - Self::RAIL_TOL_MV as f32 {
            if !self.rail_reasserted {
                self.rail_reasserted = true;
                let cur = self.cur;
                let what = format!(
                    "rail at {:.0} mV for {} mV commanded: writing it again",
                    vout_mv, cur.mv
                );
                return self.propose(&cur, LastAct::Restore, t, target, what);
            }
            if !self.rail_limited {
                let msg = format!(
                    "rail still {:.0} mV below command: no further climbs",
                    self.cur.mv as f32 - vout_mv
                );
                self.log(t, msg);
            }
            self.rail_limited = true;
        } else if vout_mv > 0.0 {
            self.rail_limited = false;
            self.rail_reasserted = false;
        }

        // 3. limits
        let trip = self.lim.vr_trip_a;
        let over_temp = self.m_temp > self.cfg.temp_limit as f32;
        let over_fan = fan > self.cfg.fan_cap as f32;
        let over_vr = self.m_vr > self.lim.vr_temp_limit as f32;
        let over_pwr = pin > self.cfg.power_cap as f32;
        let over_cur = trip > 0.0 && self.m_iout > 0.85 * trip;
        let pwr_room =
            pin <= 0.92 * self.cfg.power_cap as f32 && (trip <= 0.0 || self.m_iout <= 0.80 * trip);
        let therm_room = fan <= self.cfg.fan_cap as f32 - 5.0
            && temp <= self.cfg.temp_limit as f32 - 2.0
            && self.m_vr <= self.lim.vr_temp_limit as f32 - 5.0;
        let headroom = pwr_room && therm_room && !self.rail_limited;
        if over_temp || over_fan || over_vr || over_pwr || over_cur {
            let why = if over_temp {
                "chip temperature"
            } else if over_fan {
                "fan cap"
            } else if over_vr {
                "VR temperature"
            } else if over_pwr {
                "power cap"
            } else {
                "regulator current"
            };
            self.blocker = why;
            if p.base - Self::STEP_BASE >= self.cfg.freq_min as f32 {
                p.base -= Self::STEP_BASE;
                let what = format!("over {why}: base -> {:.2} MHz", p.base);
                return self.propose(&p, LastAct::BaseDown, t, target, what);
            }
            if p.mv as i32 - Self::STEP_MV_UP >= self.cfg.volt_min as i32 {
                p.mv -= Self::STEP_MV_UP as u16;
                let what = format!("over {why} at the frequency floor: {} mV", p.mv);
                return self.propose(&p, LastAct::MvDown, t, target, what);
            }
            self.holds += 1;
            return false;
        }

        // 4. instability
        if nu > 0 {
            let u = unstable[0];
            if self.in_walk {
                // a voltage cut is being tested. Efficiency mode lets one weak chip give a little clock
                // (-6.25 MHz on one chip is ~0.2% of board hashrate at the same J/TH, +5 mV is ~0.9% more
                // core power); anything more and the cut failed: back to the point before it, trims included.
                if self.cfg.mode == Mode::Efficiency
                    && nu == 1
                    && self.cur.trim[u] - Self::STEP_TRIM >= Self::EFF_TRIM_MIN
                {
                    p.trim[u] -= Self::STEP_TRIM;
                    self.trim_mv[u] = self.cur.mv as f32;
                    self.last_trim_chip = u as i32;
                    let what = format!(
                        "ASIC {u} unstable at {} mV: trim {:+.2} MHz instead of more voltage",
                        self.cur.mv, p.trim[u]
                    );
                    return self.propose(&p, LastAct::TrimDown, t, target, what);
                }
                self.in_walk = false;
                self.floor_fails = if (self.floor_base - self.walk_snap.base).abs() < 0.01
                    && (self.floor_mv - self.cur.mv as f32).abs() < 0.5
                {
                    self.floor_fails + 1
                } else {
                    1
                };
                self.floor_mv = self.cur.mv as f32;
                self.floor_base = self.walk_snap.base;
                self.floor_t = t;
                p = self.walk_snap;
                let what = format!(
                    "{} mV too low (ASIC {u} unstable): back to {} mV, next try in {:.0} h",
                    self.cur.mv,
                    p.mv,
                    self.floor_memory() / 3600.0
                );
                return self.propose(&p, LastAct::MvUp, t, target, what);
            }
            if self.last == LastAct::TrimUp
                && self.last_trim_chip >= 0
                && self.stat[self.last_trim_chip as usize].status == 2
            {
                let c = self.last_trim_chip as usize;
                p.trim[c] -= Self::STEP_TRIM;
                self.trim_mv[c] = self.cur.mv as f32;
                let what = format!(
                    "ASIC {c} unstable after trim-up: trim {:+.2} MHz",
                    p.trim[c]
                );
                self.last_trim_chip = c as i32;
                return self.propose(&p, LastAct::TrimDown, t, target, what);
            }
            if nu == 1 && self.cur.trim[u] - Self::STEP_TRIM >= Self::TRIM_MIN {
                p.trim[u] -= Self::STEP_TRIM;
                self.trim_mv[u] = self.cur.mv as f32;
                self.last_trim_chip = u as i32;
                let what = format!(
                    "ASIC {u} unstable ({:.1}% of expected, {:.2}% errors): trim {:+.2} MHz",
                    self.stat[u].ratio * 100.0,
                    self.stat[u].err_pct,
                    p.trim[u]
                );
                return self.propose(&p, LastAct::TrimDown, t, target, what);
            }
            if self.last == LastAct::BaseUp {
                p.base -= Self::STEP_BASE;
                self.ceil_base = self.cur.base;
                self.ceil_mv = self.cur.mv as f32;
                self.ceil_t = t;
                if self.cur.mv as i32 + Self::STEP_MV_UP <= self.cfg.volt_max as i32 {
                    self.want_voltage = true;
                }
                let what = format!(
                    "{nu} chip(s) unstable after the climb: base -> {:.2} MHz",
                    p.base
                );
                return self.propose(&p, LastAct::BaseDown, t, target, what);
            }
            if self.cur.mv as i32 + Self::STEP_MV_UP <= self.cfg.volt_max as i32
                && pwr_room
                && !self.rail_limited
            {
                p.mv = self.cur.mv + Self::STEP_MV_UP as u16;
                let what = format!("{nu} chip(s) unstable: {} mV", p.mv);
                return self.propose(&p, LastAct::MvUp, t, target, what);
            }
            if p.base - Self::STEP_BASE >= self.cfg.freq_min as f32 {
                p.base -= Self::STEP_BASE;
                let what = format!(
                    "{nu} chip(s) unstable, no voltage headroom: base -> {:.2} MHz",
                    p.base
                );
                return self.propose(&p, LastAct::BaseDown, t, target, what);
            }
            self.blocker = "unstable at the bottom of the ranges";
            self.holds += 1;
            return false;
        }

        // 5. everything stable or marginal: bookkeeping
        let all_stable = n_marginal == 0;
        if self.in_walk && all_stable {
            self.in_walk = false; // the voltage cut held
        }
        if self.in_walk && self.cfg.mode == Mode::Hashrate {
            // max hashrate mode does not keep a cut that leaves chips near their limit
            self.in_walk = false;
            self.floor_fails = if (self.floor_base - self.walk_snap.base).abs() < 0.01
                && (self.floor_mv - self.cur.mv as f32).abs() < 0.5
            {
                self.floor_fails + 1
            } else {
                1
            };
            self.floor_mv = self.cur.mv as f32;
            self.floor_base = self.walk_snap.base;
            self.floor_t = t;
            let snap = self.walk_snap;
            let what = format!(
                "{} mV leaves chips near their limit: back to {} mV",
                self.cur.mv, snap.mv
            );
            return self.propose(&snap, LastAct::MvUp, t, target, what);
        }
        if all_stable && self.holds + 1 >= Self::HOLDS_GOOD && !self.rail_limited {
            if !same_point(&self.good, &self.cur, self.n) {
                self.good = self.cur;
                self.good_dirty = true;
                let msg = format!("proven: {:.2} MHz / {} mV", self.cur.base, self.cur.mv);
                self.log(t, msg);
            }
            if self.cur.base > self.plateau {
                self.plateau = self.cur.base;
            }
        }
        let floor_active = (self.floor_base - self.cur.base).abs() < 0.01
            && t - self.floor_t < self.floor_memory();
        let walk_mv = self.cur.mv as i32 - Self::STEP_MV_DOWN;
        let can_walk_down = walk_mv >= self.cfg.volt_min as i32
            && (!floor_active || walk_mv as f32 > self.floor_mv);

        // a chip trimmed down earlier can come back once the rail is higher than when it failed
        for i in 0..self.n {
            if self.cur.trim[i] < 0.0
                && self.stat[i].status == 0
                && self.cur.mv as f32 >= self.trim_mv[i] + Self::STEP_MV_UP as f32
                && headroom
            {
                p.trim[i] += Self::STEP_TRIM;
                self.last_trim_chip = i as i32;
                let what = format!(
                    "ASIC {i} stable at {} mV: trim back to {:+.2} MHz",
                    self.cur.mv, p.trim[i]
                );
                return self.propose(&p, LastAct::TrimUp, t, target, what);
            }
        }

        let at_top = self.cur.base + Self::STEP_BASE > self.cfg.freq_max as f32;
        let proving =
            self.plateau > 0.0 && self.cur.base + Self::STEP_BASE > self.plateau && self.holds < 1;
        let ceil_blocked = t - self.ceil_t < Self::FLOOR_MEMORY_S
            && self.cur.base + Self::STEP_BASE >= self.ceil_base - 0.01
            && self.cur.mv as f32 <= self.ceil_mv;
        let eff = self.cfg.mode == Mode::Efficiency;

        if self.want_voltage
            && headroom
            && !at_top
            && self.cur.mv as i32 + Self::STEP_MV_UP <= self.cfg.volt_max as i32
        {
            self.want_voltage = false;
            p.mv = self.cur.mv + Self::STEP_MV_UP as u16;
            let what = format!("more voltage before the next climb: {} mV", p.mv);
            return self.propose(&p, LastAct::MvUp, t, target, what);
        }
        if !all_stable {
            // on the way up a chip near its limit gets more voltage; efficiency mode at the top accepts it
            if !(eff && at_top)
                && headroom
                && self.cur.mv as i32 + Self::STEP_MV_UP <= self.cfg.volt_max as i32
            {
                p.mv = self.cur.mv + Self::STEP_MV_UP as u16;
                let what = format!("{n_marginal} chip(s) near their limit: {} mV", p.mv);
                return self.propose(&p, LastAct::MvUp, t, target, what);
            }
            self.blocker = if self.cur.mv as i32 + Self::STEP_MV_UP > self.cfg.volt_max as i32 {
                "voltage range max"
            } else {
                "chips near their limit"
            };
            self.holds += 1;
            return false;
        }
        if headroom && !at_top && !proving && !ceil_blocked {
            p.base = self.cur.base + Self::STEP_BASE;
            let what = format!(
                "climb: base -> {:.2} MHz (fan {:.0}%, {:.0} W)",
                p.base, fan, pin
            );
            return self.propose(&p, LastAct::BaseUp, t, target, what);
        }
        if !eff && headroom && at_top {
            // range max reached: let the strongest chip run ahead of the base
            let mut best: i32 = -1;
            for i in 0..self.n {
                let c = &self.stat[i];
                if c.ratio >= Self::STRONG_RATIO
                    && c.err_pct <= Self::STRONG_ERR
                    && self.cur.trim[i] >= 0.0
                    && self.cur.trim[i] + Self::STEP_TRIM <= Self::TRIM_MAX
                    && (best < 0 || c.err_pct < self.stat[best as usize].err_pct)
                {
                    best = i as i32;
                }
            }
            if best >= 0 && !(self.last == LastAct::TrimDown && self.last_trim_chip == best) {
                let b = best as usize;
                p.trim[b] += Self::STEP_TRIM;
                self.last_trim_chip = best;
                let what = format!("ASIC {b} has margin: trim {:+.2} MHz", p.trim[b]);
                return self.propose(&p, LastAct::TrimUp, t, target, what);
            }
        }
        // try a little less voltage: efficiency mode once the clock can't go higher, hashrate mode
        // only after the top has held for a while
        let walk_time = if eff {
            self.holds >= 1
        } else {
            self.holds + 1 >= Self::HOLDS_EFF_WALK
        };
        if (at_top || !headroom || ceil_blocked) && walk_time && can_walk_down && !self.in_walk {
            self.walk_snap = self.cur;
            self.in_walk = true;
            p.mv = walk_mv as u16;
            let what = format!("stable: trying {} mV", p.mv);
            return self.propose(&p, LastAct::MvDown, t, target, what);
        }
        self.blocker = if proving {
            "proving the current point"
        } else if eff && at_top && !can_walk_down {
            "lowest stable voltage found"
        } else if ceil_blocked {
            "next clock failed at this voltage"
        } else if at_top {
            "frequency range max"
        } else if !pwr_room {
            "power or current headroom"
        } else if self.rail_limited {
            "voltage rail below command"
        } else if fan > self.cfg.fan_cap as f32 - 5.0 {
            "fan cap"
        } else {
            "temperature headroom"
        };
        self.holds += 1;
        false
    }

    // ---- glue helpers (not in the firmware) -------------------------------

    /// Time for events logged outside `tick` (configure, reset).
    pub fn set_clock(&mut self, t: f32) {
        self.clock = t;
    }

    /// Something outside the tuner changed the chips' conditions (the
    /// version-rolling frequency): throw away a window in progress and
    /// settle again before measuring.
    pub fn restart_window(&mut self, t: f32, why: &str) {
        if matches!(self.state, State::Measuring | State::Settling) {
            self.log(t, format!("{why}: settling again before measuring"));
            self.enter(State::Settling, t);
        }
    }

    /// Clear the "turned itself off" flag when the operator re-enables.
    pub fn rearm(&mut self) {
        self.auto_disabled = false;
        self.blocker = "";
    }

    // ---- status -----------------------------------------------------------

    /// The point the manual settings restore on disable: caller handles it.
    pub fn wants_release(&self) -> bool {
        self.release
    }
    /// Turned itself off after repeated emergencies.
    pub fn auto_disabled(&self) -> bool {
        self.auto_disabled
    }
    pub fn released(&mut self) {
        self.release = false;
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn current(&self) -> &Point {
        &self.cur
    }
    pub fn last_good(&self) -> &Point {
        &self.good
    }
    pub fn last_good_dirty(&self) -> bool {
        self.good_dirty
    }
    pub fn clear_last_good_dirty(&mut self) {
        self.good_dirty = false;
    }
    pub fn plateau(&self) -> f32 {
        self.plateau
    }
    pub fn holds(&self) -> i32 {
        self.holds
    }
    pub fn rail_limited(&self) -> bool {
        self.rail_limited
    }
    pub fn chip(&self, i: usize) -> &ChipStat {
        &self.stat[i]
    }
    pub fn n_chips(&self) -> usize {
        self.n
    }
    pub fn blocker(&self) -> &'static str {
        self.blocker
    }
    pub fn config(&self) -> &Config {
        &self.cfg
    }
    pub fn limits(&self) -> &Limits {
        &self.lim
    }
    pub fn last_window_fan(&self) -> f32 {
        self.w_fan
    }
    pub fn last_window_pin(&self) -> f32 {
        self.w_pin
    }
    pub fn last_window_temp(&self) -> f32 {
        self.w_temp
    }
    pub fn event_count(&self) -> usize {
        self.ev_n
    }
    /// Increments with every logged event.
    pub fn event_seq(&self) -> u32 {
        self.ev_seq
    }
}

// =============================================================================
//  Tests: a simulated NerdQX run through the core, firmware-style
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// A NerdQX model: per-chip silicon limit rising 9 MHz per 10 mV,
    /// errors creeping in near it, temperature from power and fan, a fan
    /// that holds 58 C up to its duty (like the PID), input power ~ f x V^2.
    struct Board {
        p: Point,
        limit_at_1200: [f32; 4],
        temp_scale: f32,
        /// Core W per MHz per chip at 1.1 V.
        k: f32,
    }

    impl Board {
        fn chip_freq(&self, i: usize) -> f32 {
            self.p.base + self.p.trim[i]
        }
        fn limit(&self, i: usize) -> f32 {
            self.limit_at_1200[i] + 0.9 * (self.p.mv as f32 - 1200.0)
        }
        fn quality(&self, i: usize) -> (f32, f32) {
            let m = self.limit(i) - self.chip_freq(i);
            if m > 25.0 {
                (0.995, 0.001)
            } else if m > 0.0 {
                (0.990, 0.006)
            } else if m > -15.0 {
                (0.975, 0.014)
            } else {
                (0.92, 0.04)
            }
        }
        fn core_w(&self) -> f32 {
            (0..4)
                .map(|i| self.k * self.chip_freq(i) * (self.p.mv as f32 / 1100.0).powi(2))
                .sum()
        }
        fn sample(&self, t: f32) -> Sample {
            let w = self.core_w();
            // fans hold 58 C while they can: duty grows with heat
            let fan = ((w - 60.0) * 0.9 * self.temp_scale).clamp(15.0, 100.0);
            let temp = if fan < 100.0 {
                58.0
            } else {
                58.0 + (w - 150.0) * 0.3
            };
            let mut s = Sample {
                t,
                hashing: true,
                n_chips: 4,
                chip_temp_max: temp,
                vr_temp: 50.0,
                fan_pct: fan,
                pin: w / 0.9 + 6.0,
                iout: w / (self.p.mv as f32 / 1000.0),
                vout: self.p.mv as f32 / 1000.0 - 0.004,
                ..Default::default()
            };
            for i in 0..4 {
                let (r, e) = self.quality(i);
                let h = self.chip_freq(i) * 2.04 * r;
                s.hash[i] = h;
                s.err[i] = h * e / (1.0 - e);
            }
            s
        }
    }

    fn run(core: &mut Core, b: &mut Board, secs: u32) -> Vec<String> {
        let mut log = vec![];
        let mut t = 0.0;
        let mut seen = core.event_seq();
        while t < secs as f32 {
            let mut target = Point::default();
            if core.tick(&b.sample(t), &mut target) {
                b.p = target;
                core.applied(&target, true, t);
            }
            while seen != core.event_seq() {
                seen = seen.wrapping_add(1);
                log.push(core.event(0).text.clone());
            }
            t += 2.0;
        }
        log
    }

    fn start(cfg: Config, base: f32, mv: u16) -> (Core, Board) {
        let mut core = Core::default();
        core.configure(&cfg, &Limits::default());
        let p = Point {
            base,
            mv,
            ..Default::default()
        };
        core.begin(&p, &Point::default());
        (
            core,
            Board {
                p,
                limit_at_1200: [900.0, 880.0, 920.0, 870.0],
                temp_scale: 1.0,
                k: 0.026,
            },
        )
    }

    fn cfg(mode: Mode) -> Config {
        Config {
            enabled: true,
            mode,
            freq_min: 700,
            freq_max: 900,
            volt_min: 1080,
            volt_max: 1250,
            fan_cap: 100,
            temp_limit: 70,
            power_cap: 400,
        }
    }

    #[test]
    fn hashrate_mode_climbs_raises_voltage_and_trims_the_weak_chip() {
        let (mut core, mut b) = start(cfg(Mode::Hashrate), 750.0, 1100);
        let log = run(&mut core, &mut b, 6 * 3600);
        assert!(
            log.iter().any(|l| l.starts_with("climb: base -> 762.50")),
            "{log:#?}"
        );
        assert!(
            log.iter()
                .any(|l| l.contains("mV") && l.contains("unstable")
                    || l.contains("near their limit"))
        );
        // ends well above where it started, every chip inside its limit + the marginal band
        assert!(b.p.base > 800.0, "base {} log {log:#?}", b.p.base);
        assert!(b.p.mv > 1100);
        for i in 0..4 {
            assert!(
                b.chip_freq(i) <= b.limit(i) + 15.0,
                "chip {i}: {} > {}",
                b.chip_freq(i),
                b.limit(i)
            );
        }
        assert!(core.last_good().valid(), "{log:#?}");
        assert!(log.iter().any(|l| l.starts_with("proven:")));
    }

    #[test]
    fn regulator_current_holds_a_marginal_climb() {
        // a hungrier board: 80% of the 142 A trip stops the extra voltage
        let (mut core, mut b) = start(cfg(Mode::Hashrate), 750.0, 1100);
        b.k = 0.032;
        run(&mut core, &mut b, 6 * 3600);
        let iout = b.core_w() / (b.p.mv as f32 / 1000.0);
        assert!(iout <= 0.85 * 142.0, "{iout} A");
        assert_eq!(core.blocker(), "chips near their limit");
    }

    #[test]
    fn efficiency_mode_walks_voltage_down_at_the_top() {
        let mut c = cfg(Mode::Efficiency);
        c.freq_max = 750;
        c.freq_min = 700;
        let (mut core, mut b) = start(c, 750.0, 1250);
        let log = run(&mut core, &mut b, 8 * 3600);
        assert!(
            log.iter().any(|l| l.starts_with("stable: trying 1245 mV")),
            "{log:#?}"
        );
        assert!(b.p.mv < 1200, "mv {} {log:#?}", b.p.mv);
        assert_eq!(b.p.base, 750.0);
    }

    #[test]
    fn fan_cap_stops_the_climb_and_steps_down() {
        let mut c = cfg(Mode::Hashrate);
        c.fan_cap = 30;
        let (mut core, mut b) = start(c, 800.0, 1200);
        let log = run(&mut core, &mut b, 3600);
        assert!(
            log.iter().any(|l| l.starts_with("over fan cap: base ->")),
            "{log:#?}"
        );
        assert!(b.p.base < 800.0);
    }

    #[test]
    fn fast_guard_steps_down_two_notches_on_a_hot_chip() {
        let (mut core, b) = start(cfg(Mode::Hashrate), 800.0, 1200);
        let mut s = b.sample(0.0);
        let mut target = Point::default();
        core.tick(&s, &mut target); // waiting -> warmup
        s.t = 10.0;
        s.chip_temp_max = 74.0;
        assert!(core.tick(&s, &mut target));
        assert_eq!(target.base, 775.0);
        assert_eq!(core.event(0).text, "guard (chip temp): base -> 775.00 MHz");
    }

    #[test]
    fn emergency_reverts_then_second_one_turns_the_tuner_off() {
        let (mut core, b) = start(cfg(Mode::Hashrate), 800.0, 1200);
        let mut target = Point::default();
        let mut t = 0.0;
        let mut bad = b.sample(0.0);
        for h in bad.hash.iter_mut().take(4) {
            *h *= 0.5;
        }
        let mut reverted = false;
        while t < 2.0 * 3600.0 && core.state() != State::Off {
            bad.t = t;
            if core.tick(&bad, &mut target) {
                reverted = true;
                core.applied(&target, true, t);
                assert_eq!(core.state(), State::Paused);
            }
            t += 2.0;
        }
        assert!(reverted);
        assert_eq!(core.state(), State::Off);
        assert!(core.auto_disabled() && core.wants_release());
    }

    #[test]
    fn restores_the_last_proven_point_on_start() {
        let mut core = Core::default();
        core.configure(&cfg(Mode::Hashrate), &Limits::default());
        let running = Point {
            base: 777.0,
            mv: 1200,
            ..Default::default()
        };
        let mut good = Point {
            base: 837.5,
            mv: 1230,
            ..Default::default()
        };
        good.trim[2] = -6.25;
        core.begin(&running, &good);
        let b = Board {
            p: running,
            limit_at_1200: [900.0; 4],
            temp_scale: 1.0,
            k: 0.026,
        };
        let mut target = Point::default();
        assert!(core.tick(&b.sample(0.0), &mut target));
        assert_eq!(target, good);
        assert_eq!(core.event(0).text, "start: restoring the last proven point");
    }

    #[test]
    fn range_change_clamps_at_once_and_disable_asks_for_release() {
        let (mut core, b) = start(cfg(Mode::Hashrate), 850.0, 1240);
        let mut target = Point::default();
        core.tick(&b.sample(0.0), &mut target);
        let mut c = cfg(Mode::Hashrate);
        c.freq_max = 800;
        c.volt_max = 1200;
        core.configure(&c, &Limits::default());
        assert!(core.tick(&b.sample(2.0), &mut target));
        assert_eq!((target.base, target.mv), (800.0, 1200));
        c.enabled = false;
        core.configure(&c, &Limits::default());
        assert!(core.wants_release());
        assert_eq!(core.state(), State::Off);
    }

    #[test]
    fn configure_clamps_to_board_limits_like_the_firmware() {
        let mut core = Core::default();
        let c = Config {
            freq_max: 2000,
            volt_min: 900,
            volt_max: 1500,
            fan_cap: 10,
            ..cfg(Mode::Hashrate)
        };
        core.configure(&c, &Limits::default());
        let got = core.config();
        assert_eq!(
            (got.freq_max, got.volt_min, got.volt_max, got.fan_cap),
            (1250, 1050, 1375, 25)
        );
    }
}
