//! Fan control policy shared by every board that has a controllable fan.
//!
//! Three modes: a fixed duty the operator sets, an automatic controller that
//! holds the ASIC die temperature near a target, or a temperature-to-duty
//! curve the operator draws (piecewise linear between up to
//! [`FAN_CURVE_MAX_POINTS`] points).
//!
//! The automatic controller The automatic curve is PI
//! control on an EMA-filtered temperature -- the proportional term does the
//! fast response, and a small integral term erases the steady-state offset
//! a proportional-only curve leaves once the fan settles at an equilibrium
//! duty.
//!
//! This lives here rather than in one board because the policy is a
//! property of "an ASIC with a fan and a thermometer", not of any
//! particular board's I2C layout. Boards differ in how many fan headers
//! they drive and which controller chip does it; they do not differ in what
//! duty a given temperature deserves.

use crate::api::FanControlUpdate;

/// Default automatic-mode target ASIC die temperature, in Celsius.
pub const DEFAULT_FAN_TARGET_C: f32 = 60.0;
/// Default automatic-mode minimum fan duty cycle, in percent.
pub const DEFAULT_FAN_MIN_PERCENT: u8 = 25;
/// Accepted range for an automatic-mode target temperature. The ceiling
/// stays clear of the 80 C emergency threshold so auto control actually
/// engages before an emergency shutdown would.
const MIN_FAN_TARGET_C: f32 = 40.0;
const MAX_FAN_TARGET_C: f32 = 75.0;
/// Never let the automatic minimum drop to zero: a running ASIC always
/// needs some airflow, and the emergency path is a backstop, not a plan.
const MIN_FAN_FLOOR_PERCENT: u8 = 10;
/// Temperature span above the target over which the automatic curve ramps
/// the fan from `min_percent` up to 100%.
const FAN_RAMP_SPAN_C: f32 = 15.0;
/// EMA smoothing weight applied to each new temperature reading before it
/// reaches the fan curve, damping sensor noise so the fan doesn't hunt
/// tick-to-tick. Lower is smoother but slower to react.
const FAN_TEMP_EMA_ALPHA: f32 = 0.3;
/// Proportional gain, in fan-percent per degree Celsius of error above
/// `target_c`. A single reading `FAN_RAMP_SPAN_C` above target drives duty
/// to full on its own, so the integral term only has to correct
/// steady-state droop, not carry the whole response.
const FAN_KP: f32 = (100 - DEFAULT_FAN_MIN_PERCENT as i32) as f32 / FAN_RAMP_SPAN_C;
/// Integral gain, in fan-percent per (degree-Celsius x second) of
/// accumulated error. Small: it exists to erase the residual offset a
/// proportional-only curve leaves, not to drive the fast response.
const FAN_KI: f32 = 0.05;
/// Anti-windup clamp on the integral accumulator, in degree-Celsius x
/// seconds. Bounds the integral term's maximum contribution to
/// `FAN_KI * FAN_INTEGRAL_MAX` percentage points, and limits how long a
/// past excursion keeps pushing the fan after temperature recovers.
const FAN_INTEGRAL_MAX: f32 = 400.0;

/// Most points a fan curve may have.
pub const FAN_CURVE_MAX_POINTS: usize = 6;
/// Temperatures a curve point may name, in Celsius.
const FAN_CURVE_MIN_C: u8 = 20;
const FAN_CURVE_MAX_C: u8 = 90;

pub use crate::api_client::types::FanCurvePoint;

/// A validated fan curve: 2 to [`FAN_CURVE_MAX_POINTS`] points, strictly
/// rising in temperature and never falling in duty. Below the first point
/// the fans run the first point's duty; above the last, the last's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanCurve {
    points: [FanCurvePoint; FAN_CURVE_MAX_POINTS],
    len: usize,
}

impl FanCurve {
    /// Build a curve from operator input, or say why it is unusable.
    ///
    /// Points are sorted by temperature; duplicates are refused. Duty is
    /// clamped to the floor..=100 band and made non-decreasing (a point
    /// asking for less airflow at a higher temperature is raised to the
    /// previous point's duty), so a curve can never slow the fans as the
    /// chips heat up.
    pub fn new(points: &[FanCurvePoint]) -> Result<Self, String> {
        if points.len() < 2 || points.len() > FAN_CURVE_MAX_POINTS {
            return Err(format!(
                "a fan curve needs 2 to {FAN_CURVE_MAX_POINTS} points, got {}",
                points.len()
            ));
        }
        let mut sorted: Vec<FanCurvePoint> = points.to_vec();
        sorted.sort_by_key(|p| p.temp_c);
        let mut out = [FanCurvePoint::default(); FAN_CURVE_MAX_POINTS];
        let mut floor = MIN_FAN_FLOOR_PERCENT;
        for (i, p) in sorted.iter().enumerate() {
            if !(FAN_CURVE_MIN_C..=FAN_CURVE_MAX_C).contains(&p.temp_c) {
                return Err(format!(
                    "curve temperature {} C is outside {FAN_CURVE_MIN_C}-{FAN_CURVE_MAX_C} C",
                    p.temp_c
                ));
            }
            if i > 0 && p.temp_c == sorted[i - 1].temp_c {
                return Err(format!("two curve points at {} C", p.temp_c));
            }
            let percent = p.percent.clamp(floor, 100);
            floor = percent;
            out[i] = FanCurvePoint {
                temp_c: p.temp_c,
                percent,
            };
        }
        Ok(Self {
            points: out,
            len: sorted.len(),
        })
    }

    pub fn points(&self) -> &[FanCurvePoint] {
        &self.points[..self.len]
    }

    /// Duty for a temperature, interpolated linearly between points.
    pub fn duty(&self, temp_c: f32) -> u8 {
        let pts = self.points();
        let first = pts[0];
        let last = pts[pts.len() - 1];
        if temp_c <= first.temp_c as f32 {
            return first.percent;
        }
        if temp_c >= last.temp_c as f32 {
            return last.percent;
        }
        for w in pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            if temp_c <= b.temp_c as f32 {
                let span = (b.temp_c - a.temp_c) as f32;
                let frac = (temp_c - a.temp_c as f32) / span;
                let duty = a.percent as f32 + frac * (b.percent as f32 - a.percent as f32);
                return duty.round().clamp(0.0, 100.0) as u8;
            }
        }
        last.percent
    }
}

/// Fan control policy for a board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FanControl {
    /// Hold the ASIC die temperature near `target_c`, driving the fan
    /// between `min_percent` and 100% as temperature rises.
    Auto { target_c: f32, min_percent: u8 },
    /// Fixed duty cycle set by the operator; no temperature feedback.
    Manual { percent: u8 },
    /// Operator-drawn temperature-to-duty curve.
    Curve(FanCurve),
    /// The NerdQAxe++/NerdQX firmware's fan PID (`PID_v1_bc`, 2 s sample,
    /// reverse acting, 15-100% output): holds the input temperature at
    /// `target_c`. Gains are in the firmware's units, x100 (600 = 6.00).
    Pid(FanPid),
}

/// Firmware fan-PID settings (`FanController` in ESP-Miner-NerdQAxePlus
/// 1.1.1). The NerdQX defaults are IxTech's: 58 C, P 6.00, I 0.10, D 10.00.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FanPid {
    pub target_c: f32,
    pub p: u16,
    pub i: u16,
    pub d: u16,
}

impl FanPid {
    /// IxTech's NerdQX defaults (`boards/nerdqx.cpp`).
    pub const NERDQX: Self = Self {
        target_c: 58.0,
        p: 600,
        i: 10,
        d: 1000,
    };
    /// Firmware output limits, percent.
    pub const OUT_MIN: f32 = 15.0;
    pub const OUT_MAX: f32 = 100.0;
    /// Firmware sample time, seconds (`POLL_RATE` 2000 ms).
    pub const SAMPLE_S: f32 = 2.0;
}

impl Default for FanControl {
    fn default() -> Self {
        FanControl::Auto {
            target_c: DEFAULT_FAN_TARGET_C,
            min_percent: DEFAULT_FAN_MIN_PERCENT,
        }
    }
}

impl FanControl {
    /// Apply a partial update from the API, carrying forward any value the
    /// caller left unset from the current policy (or the defaults when
    /// switching into a mode that has no prior value to inherit).
    pub fn with_update(self, update: FanControlUpdate) -> Self {
        // A curve, when given, wins: it is a complete policy on its own.
        if let Some(curve) = update.curve {
            return FanControl::Curve(curve);
        }
        // Current auto parameters, falling back to defaults if we are
        // switching over from manual mode.
        let (cur_target, cur_min) = match self {
            FanControl::Auto {
                target_c,
                min_percent,
            } => (target_c, min_percent),
            FanControl::Manual { .. } | FanControl::Curve(_) | FanControl::Pid(_) => {
                (DEFAULT_FAN_TARGET_C, DEFAULT_FAN_MIN_PERCENT)
            }
        };
        if let Some(pid) = update.pid {
            return FanControl::Pid(FanPid {
                target_c: pid.target_c.clamp(MIN_FAN_TARGET_C, MAX_FAN_TARGET_C),
                ..pid
            });
        }
        if update.auto {
            FanControl::Auto {
                target_c: update
                    .target_c
                    .unwrap_or(cur_target)
                    .clamp(MIN_FAN_TARGET_C, MAX_FAN_TARGET_C),
                min_percent: update
                    .min_percent
                    .unwrap_or(cur_min)
                    .clamp(MIN_FAN_FLOOR_PERCENT, 100),
            }
        } else {
            let cur_manual = match self {
                FanControl::Manual { percent } => percent,
                // No prior manual value: fall back to full speed, the safe
                // default, rather than something arbitrary.
                FanControl::Auto { .. } | FanControl::Curve(_) | FanControl::Pid(_) => 100,
            };
            FanControl::Manual {
                percent: update.percent.unwrap_or(cur_manual),
            }
        }
    }

    /// Automatic-mode target temperature, or `None` in manual mode.
    pub fn target_c(self) -> Option<f32> {
        match self {
            FanControl::Auto { target_c, .. } => Some(target_c),
            FanControl::Pid(p) => Some(p.target_c),
            FanControl::Manual { .. } | FanControl::Curve(_) => None,
        }
    }

    /// Automatic-mode minimum duty, or `None` in manual mode.
    pub fn min_percent(self) -> Option<u8> {
        match self {
            FanControl::Auto { min_percent, .. } => Some(min_percent),
            FanControl::Pid(_) => Some(FanPid::OUT_MIN as u8),
            FanControl::Manual { .. } | FanControl::Curve(_) => None,
        }
    }

    /// Whether the duty follows temperature (automatic or curve).
    pub fn is_auto(self) -> bool {
        matches!(
            self,
            FanControl::Auto { .. } | FanControl::Curve(_) | FanControl::Pid(_)
        )
    }

    /// The PID settings, in PID mode.
    pub fn pid(self) -> Option<FanPid> {
        match self {
            FanControl::Pid(p) => Some(p),
            _ => None,
        }
    }

    /// The curve, in curve mode.
    pub fn curve(self) -> Option<FanCurve> {
        match self {
            FanControl::Curve(c) => Some(c),
            _ => None,
        }
    }

    /// Mode name for telemetry: `auto`, `curve`, `manual` or `pid`.
    pub fn mode_name(self) -> &'static str {
        match self {
            FanControl::Auto { .. } => "auto",
            FanControl::Curve(_) => "curve",
            FanControl::Manual { .. } => "manual",
            FanControl::Pid(_) => "pid",
        }
    }
}

/// Smooth a raw temperature reading with an exponential moving average,
/// seeding the filter with the first sample rather than an arbitrary
/// starting guess.
fn ema_filter(prev: Option<f32>, sample: f32, alpha: f32) -> f32 {
    match prev {
        Some(p) => p + alpha * (sample - p),
        None => sample,
    }
}

/// Advance the fan PI controller's integral term by one tick. Accumulates
/// `(temp_c - target_c) * dt_s`, so it unwinds again once the temperature
/// drops back under target rather than latching at its peak forever.
/// Clamped to `[0, FAN_INTEGRAL_MAX]`: it never goes negative (the
/// proportional floor already owns below-target duty) and never grows large
/// enough to keep the fan pinned long after a past excursion.
fn integrate_fan_error(integral: f32, temp_c: f32, target_c: f32, dt_s: f32) -> f32 {
    let error = temp_c - target_c;
    (integral + error * dt_s).clamp(0.0, FAN_INTEGRAL_MAX)
}

/// Automatic fan curve: PI control on the (EMA-filtered) ASIC die
/// temperature. `min_percent` and 100% remain hard floor and ceiling
/// regardless of how large the integral term gets.
fn auto_fan_duty(temp_c: f32, target_c: f32, min_percent: u8, integral: f32) -> u8 {
    let min_percent = (min_percent.min(100)) as f32;
    let error_above_target = (temp_c - target_c).max(0.0);
    let duty = min_percent + FAN_KP * error_above_target + FAN_KI * integral;
    duty.clamp(min_percent, 100.0).round() as u8
}

/// The policy plus the filter and integrator state it needs between ticks.
///
/// A board owns one of these and asks it for a duty each monitor cycle;
/// how that duty reaches the silicon is the board's business.
#[derive(Debug, Default)]
pub struct FanController {
    control: FanControl,
    /// EMA-filtered ASIC die temperature fed to the PI controller. `None`
    /// until the first usable reading arrives.
    filtered_temp: Option<f32>,
    /// Accumulated integral error, in degree-Celsius x seconds. Reset
    /// whenever control is not in automatic mode.
    integral: f32,
    /// Firmware PID state: `outputSum` and `lastInput`. `None` until the
    /// first PID cycle, which starts bumpless from the duty in force.
    pid_state: Option<(f32, f32)>,
    /// Last duty this controller asked for (100 before the first).
    last_duty: Option<u8>,
}

impl FanController {
    /// Start in a specific mode, for boards whose safe resting state is not
    /// the shared default (a board that parks its rail, say, and should sit
    /// at a known loud duty until something asks otherwise).
    pub fn new(control: FanControl) -> Self {
        Self {
            control,
            ..Default::default()
        }
    }

    pub fn control(&self) -> FanControl {
        self.control
    }

    /// Apply a partial policy update from the API.
    pub fn update(&mut self, update: FanControlUpdate) {
        self.control = self.control.with_update(update);
    }

    /// The duty to command this cycle, given the ASIC temperature reading
    /// (`None` when the sensor could not be read) and the time since the
    /// last call.
    ///
    /// Returns `None` in automatic mode with no reading: the fan is left
    /// where it is rather than guessed at, and the filter and integrator
    /// hold their values until a reading returns. Sustained sensor failure
    /// is the board's emergency path to handle, not this one's.
    pub fn tick(&mut self, asic_temp_c: Option<f32>, dt_s: f32) -> Option<u8> {
        let duty = self.tick_inner(asic_temp_c, dt_s);
        if duty.is_some() {
            self.last_duty = duty;
        }
        duty
    }

    fn tick_inner(&mut self, asic_temp_c: Option<f32>, dt_s: f32) -> Option<u8> {
        if !matches!(self.control, FanControl::Pid(_)) {
            self.pid_state = None;
        }
        match self.control {
            FanControl::Pid(pid) => asic_temp_c.map(|t| {
                self.filtered_temp = None;
                self.integral = 0.0;
                let start = self.last_duty.unwrap_or(100) as f32;
                let (sum, last) = self.pid_state.unwrap_or((start, t));
                let (out, sum) = pid_compute(pid, t, sum, last);
                self.pid_state = Some((sum, t));
                out.round().clamp(0.0, 100.0) as u8
            }),
            FanControl::Manual { percent } => {
                // Reset the PI state so a later switch back to automatic
                // starts clean rather than resuming a stale integral.
                self.filtered_temp = None;
                self.integral = 0.0;
                Some(percent)
            }
            FanControl::Auto {
                target_c,
                min_percent,
            } => asic_temp_c.map(|t| {
                let filtered = ema_filter(self.filtered_temp, t, FAN_TEMP_EMA_ALPHA);
                self.filtered_temp = Some(filtered);
                self.integral = integrate_fan_error(self.integral, filtered, target_c, dt_s);
                auto_fan_duty(filtered, target_c, min_percent, self.integral)
            }),
            FanControl::Curve(curve) => asic_temp_c.map(|t| {
                // Same smoothing as automatic mode, so the curve does not
                // chase sensor noise; no integrator.
                let filtered = ema_filter(self.filtered_temp, t, FAN_TEMP_EMA_ALPHA);
                self.filtered_temp = Some(filtered);
                self.integral = 0.0;
                curve.duty(filtered)
            }),
        }
    }
}

/// One cycle of the firmware's `PID::Compute` (PID_v1_bc, proportional on
/// error, reverse acting, back-calculation anti-windup) at the firmware's
/// 2 s sample time. Returns (output, new outputSum).
///
/// Gains as the firmware sets them: `SetTunings` at a 2 s sample time gives
/// kp = P, ki = I x 2 s, kd = D / 2 s, all negated for reverse action.
pub fn pid_compute(pid: FanPid, input: f32, output_sum: f32, last_input: f32) -> (f32, f32) {
    let kp = -(pid.p as f32 / 100.0);
    let ki = -(pid.i as f32 / 100.0) * FanPid::SAMPLE_S;
    let kd = -(pid.d as f32 / 100.0) / FanPid::SAMPLE_S;
    let (out_min, out_max) = (FanPid::OUT_MIN, FanPid::OUT_MAX);
    let error = pid.target_c - input;
    let d_input = input - last_input;
    let mut sum = output_sum + ki * error;
    sum = sum.clamp(out_min, out_max);
    let mut output = kp * error + sum - kd * d_input;
    if output > out_max {
        sum -= output - out_max;
        output = out_max;
    } else if output < out_min {
        sum += out_min - output;
        output = out_min;
    }
    (output, sum)
}

/// The two fan outputs of the NerdQX and NerdQAxe++ (one EMC2302): the
/// ASIC fan and the regulator fan, the firmware's channel 0 and channel 1
/// (`FanController::update` in ESP-Miner-NerdQAxePlus). Linked (the
/// firmware's default), the regulator fan runs at the ASIC fan's duty and
/// the ASIC PID holds its target on the hotter of the chips and the
/// regulator. Unlinked, the regulator fan has its own policy, a fixed duty
/// or a PID on the regulator's temperature, and the ASIC PID sees the chips
/// alone.
#[derive(Debug)]
pub struct FanPair {
    pub asic: FanController,
    /// `None` while linked.
    pub vr: Option<FanController>,
    pub asic_percent: u8,
    pub vr_percent: u8,
}

impl FanPair {
    pub fn new(control: FanControl, percent: u8) -> Self {
        Self {
            asic: FanController::new(control),
            vr: None,
            asic_percent: percent,
            vr_percent: percent,
        }
    }

    /// A policy update for the ASIC fan. A manual duty takes effect now.
    pub fn set_asic(&mut self, update: FanControlUpdate) {
        self.asic.update(update);
        if let FanControl::Manual { percent } = self.asic.control() {
            self.asic_percent = percent.min(100);
        }
        if self.vr.is_none() {
            self.vr_percent = self.asic_percent;
        }
    }

    /// The regulator fan's policy: `None` links it to the ASIC fan. A manual
    /// duty takes effect now; a PID starts from the duty in force.
    pub fn set_vr(&mut self, update: Option<FanControlUpdate>) {
        match update {
            None => {
                self.vr = None;
                self.vr_percent = self.asic_percent;
            }
            Some(u) => {
                let mut c = self.vr.take().unwrap_or_else(|| {
                    FanController::new(FanControl::Manual {
                        percent: self.vr_percent,
                    })
                });
                c.update(u);
                if let FanControl::Manual { percent } = c.control() {
                    self.vr_percent = percent.min(100);
                }
                self.vr = Some(c);
            }
        }
    }

    /// One monitor cycle. True when either duty changed.
    pub fn tick(&mut self, asic_c: Option<f32>, vr_c: Option<f32>, dt_s: f32) -> bool {
        let before = (self.asic_percent, self.vr_percent);
        let asic_input = match (self.vr.is_none(), self.asic.control()) {
            (true, FanControl::Pid(_)) => match (asic_c, vr_c) {
                (Some(a), Some(v)) => Some(a.max(v)),
                (a, v) => a.or(v),
            },
            _ => asic_c,
        };
        if let Some(p) = self.asic.tick(asic_input, dt_s) {
            self.asic_percent = p;
        }
        match self.vr.as_mut() {
            None => self.vr_percent = self.asic_percent,
            Some(c) => {
                if let Some(p) = c.tick(vr_c, dt_s) {
                    self.vr_percent = p;
                }
            }
        }
        before != (self.asic_percent, self.vr_percent)
    }

    /// Both fans to 100% and linked (the overheat latch).
    pub fn full(&mut self) {
        self.asic = FanController::new(FanControl::Manual { percent: 100 });
        self.vr = None;
        self.asic_percent = 100;
        self.vr_percent = 100;
    }

    /// One fan's report. `vr` picks the regulator fan.
    pub fn report(&self, vr: bool, name: &str, rpm: Option<u32>) -> crate::api_client::types::Fan {
        let (control, percent) = match (vr, &self.vr) {
            (true, Some(c)) => (c.control(), self.vr_percent),
            (true, None) => (self.asic.control(), self.vr_percent),
            (false, _) => (self.asic.control(), self.asic_percent),
        };
        let mode = if vr && self.vr.is_none() {
            "linked"
        } else {
            control.mode_name()
        };
        crate::api_client::types::Fan {
            name: name.into(),
            role: Some(if vr { "vr" } else { "asic" }.into()),
            rpm,
            percent: Some(percent),
            target_percent: Some(percent),
            auto: Some(control.is_auto()),
            target_c: control.target_c(),
            min_percent: control.min_percent(),
            mode: Some(mode.into()),
            curve: control.curve().map(|c| c.points().to_vec()),
            pid: control
                .pid()
                .map(|p| crate::api_client::types::FanPidSettings {
                    target_c: p.target_c,
                    p: p.p,
                    i: p.i,
                    d: p.d,
                }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_pid_holds_target_and_saturates_like_the_firmware() {
        let pid = FanPid::NERDQX;
        // At target with no change, the output is the integral sum.
        let (out, sum) = pid_compute(pid, 58.0, 40.0, 58.0);
        assert_eq!((out, sum), (40.0, 40.0));
        // 2 C over target: P adds 12 points, I adds 0.4 per cycle.
        let (out, sum) = pid_compute(pid, 60.0, 40.0, 60.0);
        assert!(
            (sum - 40.4).abs() < 1e-4 && (out - 52.4).abs() < 1e-4,
            "{out} {sum}"
        );
        // A rising temperature adds D: 1 C in one cycle is +5 points.
        let (out, _) = pid_compute(pid, 59.0, 40.0, 58.0);
        assert!((out - (6.0 + 40.2 + 5.0)).abs() < 1e-4, "{out}");
        // Far below target the output sits at 15% and the sum is backed off.
        let (out, sum) = pid_compute(pid, 40.0, 15.0, 40.0);
        assert_eq!(out, 15.0);
        assert!(sum > 15.0);
        // Far above, 100%.
        assert_eq!(pid_compute(pid, 80.0, 50.0, 80.0).0, 100.0);
    }

    #[test]
    fn pid_mode_starts_bumpless_from_the_duty_in_force() {
        let mut c = FanController::new(FanControl::Manual { percent: 60 });
        assert_eq!(c.tick(Some(58.0), 2.0), Some(60));
        c.update(FanControlUpdate {
            auto: true,
            target_c: None,
            min_percent: None,
            percent: None,
            curve: None,
            pid: Some(FanPid::NERDQX),
        });
        // At target, steady: stays at 60%.
        assert_eq!(c.tick(Some(58.0), 2.0), Some(60));
        assert_eq!(c.control().mode_name(), "pid");
    }

    // With a zero integral the PI curve collapses to a proportional-only
    // curve, so these first four cases (integral = 0.0) pin down that
    // behavior on its own.

    #[test]
    fn holds_minimum_at_or_below_target() {
        let min = DEFAULT_FAN_MIN_PERCENT;
        let target = DEFAULT_FAN_TARGET_C;
        assert_eq!(auto_fan_duty(target - 10.0, target, min, 0.0), min);
        assert_eq!(auto_fan_duty(target, target, min, 0.0), min);
    }

    #[test]
    fn reaches_full_at_top_of_ramp() {
        let min = DEFAULT_FAN_MIN_PERCENT;
        let target = DEFAULT_FAN_TARGET_C;
        assert_eq!(
            auto_fan_duty(target + FAN_RAMP_SPAN_C, target, min, 0.0),
            100
        );
        // Beyond the ramp span the fan stays clamped at 100%.
        assert_eq!(auto_fan_duty(target + 50.0, target, min, 0.0), 100);
    }

    #[test]
    fn ramps_linearly_between_target_and_full() {
        let min = 25;
        let target = 60.0;
        // Halfway up the 15 C span: 25% + 0.5 * (100 - 25) = 62.5 -> 63.
        assert_eq!(
            auto_fan_duty(target + FAN_RAMP_SPAN_C / 2.0, target, min, 0.0),
            63
        );
    }

    #[test]
    fn clamps_minimum_above_one_hundred() {
        // A nonsensical minimum never drives the fan past 100%.
        assert_eq!(auto_fan_duty(200.0, 60.0, 250, 0.0), 100);
    }

    #[test]
    fn integral_term_lifts_duty_above_proportional_floor() {
        // Same reading, but a wound-up integral from past error pushes
        // duty above what the proportional term alone would give.
        let target = 60.0;
        let min = 25;
        let proportional_only = auto_fan_duty(target, target, min, 0.0);
        let with_integral = auto_fan_duty(target, target, min, 100.0);
        assert!(with_integral > proportional_only);
        assert_eq!(with_integral, min + (FAN_KI * 100.0).round() as u8);
    }

    #[test]
    fn integral_never_pushes_past_ceiling() {
        assert_eq!(auto_fan_duty(75.0, 60.0, 25, FAN_INTEGRAL_MAX * 10.0), 100);
    }

    #[test]
    fn integral_accumulates_while_above_target() {
        assert_eq!(integrate_fan_error(0.0, 65.0, 60.0, 2.0), 10.0);
    }

    #[test]
    fn integral_unwinds_below_target_and_floors_at_zero() {
        // A prior wind-up of 10.0 fully unwinds (and stays non-negative)
        // once temperature drops 5 C under target for 2s.
        assert_eq!(integrate_fan_error(10.0, 55.0, 60.0, 2.0), 0.0);
    }

    #[test]
    fn integral_saturates_at_anti_windup_clamp() {
        assert_eq!(
            integrate_fan_error(FAN_INTEGRAL_MAX - 1.0, 100.0, 60.0, 2.0),
            FAN_INTEGRAL_MAX
        );
    }

    #[test]
    fn ema_filter_seeds_from_first_sample() {
        assert_eq!(ema_filter(None, 42.0, 0.3), 42.0);
    }

    #[test]
    fn ema_filter_smooths_toward_new_sample() {
        // 30% weight on the new sample: 60 -> 60 + 0.3*(70-60) = 63.
        let filtered = ema_filter(Some(60.0), 70.0, 0.3);
        assert_eq!(filtered, 63.0);
        // Smoothed, so it moves toward but does not jump to the raw
        // reading in one tick.
        assert!(filtered > 60.0 && filtered < 70.0);
    }

    #[test]
    fn update_changes_only_specified_auto_fields() {
        let start = FanControl::Auto {
            target_c: 60.0,
            min_percent: 25,
        };
        // Change only the target; minimum is carried forward.
        let updated = start.with_update(FanControlUpdate {
            auto: true,
            target_c: Some(55.0),
            min_percent: None,
            percent: None,
            curve: None,
            pid: None,
        });
        assert_eq!(
            updated,
            FanControl::Auto {
                target_c: 55.0,
                min_percent: 25
            }
        );
    }

    #[test]
    fn update_clamps_unsafe_auto_params() {
        // A target above the emergency threshold and a zero floor are both
        // pulled back into safe bounds so auto control still cools the chip.
        let updated = FanControl::default().with_update(FanControlUpdate {
            auto: true,
            target_c: Some(119.0),
            min_percent: Some(0),
            percent: None,
            curve: None,
            pid: None,
        });
        assert_eq!(
            updated,
            FanControl::Auto {
                target_c: MAX_FAN_TARGET_C,
                min_percent: MIN_FAN_FLOOR_PERCENT,
            }
        );
    }

    #[test]
    fn update_switches_auto_to_manual() {
        let start = FanControl::default();
        let updated = start.with_update(FanControlUpdate {
            auto: false,
            target_c: None,
            min_percent: None,
            percent: Some(70),
            curve: None,
            pid: None,
        });
        assert_eq!(updated, FanControl::Manual { percent: 70 });
    }

    #[test]
    fn update_switching_to_auto_from_manual_uses_defaults() {
        let start = FanControl::Manual { percent: 80 };
        let updated = start.with_update(FanControlUpdate {
            auto: true,
            target_c: None,
            min_percent: None,
            percent: None,
            curve: None,
            pid: None,
        });
        assert_eq!(
            updated,
            FanControl::Auto {
                target_c: DEFAULT_FAN_TARGET_C,
                min_percent: DEFAULT_FAN_MIN_PERCENT
            }
        );
    }

    #[test]
    fn manual_mode_commands_the_operator_duty_and_clears_pi_state() {
        let mut c = FanController::new(FanControl::Auto {
            target_c: 60.0,
            min_percent: 25,
        });
        // Wind the integrator up while hot.
        c.tick(Some(80.0), 2.0);
        assert!(c.integral > 0.0);

        c.update(FanControlUpdate {
            auto: false,
            percent: Some(42),
            ..Default::default()
        });
        assert_eq!(c.tick(Some(80.0), 2.0), Some(42));
        assert_eq!(c.integral, 0.0);
        assert_eq!(c.filtered_temp, None);
    }

    #[test]
    fn auto_mode_without_a_reading_leaves_the_fan_alone() {
        let mut c = FanController::default();
        assert_eq!(c.tick(None, 2.0), None);
        // The filter must not have been seeded with a fabricated sample.
        assert_eq!(c.filtered_temp, None);
    }

    fn pt(temp_c: u8, percent: u8) -> FanCurvePoint {
        FanCurvePoint { temp_c, percent }
    }

    #[test]
    fn curve_interpolates_and_holds_ends() {
        let c = FanCurve::new(&[pt(40, 30), pt(60, 60), pt(70, 100)]).unwrap();
        assert_eq!(c.duty(20.0), 30);
        assert_eq!(c.duty(40.0), 30);
        assert_eq!(c.duty(50.0), 45);
        assert_eq!(c.duty(65.0), 80);
        assert_eq!(c.duty(70.0), 100);
        assert_eq!(c.duty(95.0), 100);
    }

    #[test]
    fn curve_sorts_and_never_lowers_duty_as_it_heats() {
        let c = FanCurve::new(&[pt(70, 50), pt(40, 80)]).unwrap();
        // Sorted to 40 C -> 80%, 70 C -> 50%, and the second is raised to 80%.
        assert_eq!(c.points(), &[pt(40, 80), pt(70, 80)]);
        // Duty floor applies.
        let c = FanCurve::new(&[pt(40, 0), pt(70, 100)]).unwrap();
        assert_eq!(c.points()[0].percent, MIN_FAN_FLOOR_PERCENT);
    }

    #[test]
    fn curve_rejects_bad_input() {
        assert!(FanCurve::new(&[pt(40, 50)]).is_err());
        assert!(FanCurve::new(&[pt(40, 50), pt(40, 60)]).is_err());
        assert!(FanCurve::new(&[pt(10, 50), pt(60, 60)]).is_err());
        assert!(FanCurve::new(&[pt(40, 50); 7]).is_err());
    }

    #[test]
    fn curve_mode_follows_temperature() {
        let curve = FanCurve::new(&[pt(40, 30), pt(70, 100)]).unwrap();
        let mut c = FanController::new(FanControl::Curve(curve));
        assert_eq!(c.tick(None, 2.0), None);
        assert_eq!(c.tick(Some(40.0), 2.0), Some(30));
        let mut d = 0;
        for _ in 0..30 {
            d = c.tick(Some(70.0), 2.0).unwrap();
        }
        assert_eq!(d, 100);
        assert!(c.control().is_auto());
        assert_eq!(c.control().mode_name(), "curve");
    }

    #[test]
    fn auto_mode_raises_duty_as_temperature_climbs() {
        let mut c = FanController::default();
        let cool = c.tick(Some(50.0), 2.0).unwrap();
        // Repeated hot readings pull the EMA up and wind the integrator.
        let mut hot = cool;
        for _ in 0..20 {
            hot = c.tick(Some(75.0), 2.0).unwrap();
        }
        assert!(hot > cool, "duty {hot} should exceed {cool}");
    }

    #[test]
    fn fan_pair_linked_follows_the_hotter_and_unlinked_splits() {
        let pid = FanControl::Pid(FanPid::NERDQX);
        let mut f = FanPair::new(pid, 50);
        // linked: one duty on both, from max(chip 50, VR 80)
        for _ in 0..20 {
            f.tick(Some(50.0), Some(80.0), 2.0);
        }
        assert_eq!(f.asic_percent, f.vr_percent);
        assert_eq!(
            f.asic_percent, 100,
            "VR far over the 58 C target drives both to full"
        );
        // unlinked, the regulator fan fixed at 40%: the ASIC PID sees the chips only
        f.set_vr(Some(FanControlUpdate {
            auto: false,
            percent: Some(40),
            ..Default::default()
        }));
        assert_eq!(f.vr_percent, 40);
        for _ in 0..60 {
            f.tick(Some(45.0), Some(80.0), 2.0);
        }
        assert_eq!(f.vr_percent, 40);
        assert_eq!(
            f.asic_percent, 15,
            "chips under target: the ASIC fan drops to the floor"
        );
        assert_eq!(f.report(true, "M1", None).mode.as_deref(), Some("manual"));
        // the regulator fan on its own PID at 65 C on the VR
        f.set_vr(Some(FanControlUpdate {
            auto: true,
            pid: Some(FanPid {
                target_c: 65.0,
                ..FanPid::NERDQX
            }),
            ..Default::default()
        }));
        for _ in 0..60 {
            f.tick(Some(45.0), Some(80.0), 2.0);
        }
        assert_eq!(f.vr_percent, 100);
        assert_eq!(f.asic_percent, 15);
        // relinked: the ASIC duty again
        f.set_vr(None);
        assert_eq!(f.vr_percent, f.asic_percent);
        assert_eq!(f.report(true, "M1", None).mode.as_deref(), Some("linked"));
        f.full();
        assert_eq!(
            (f.asic_percent, f.vr_percent, f.vr.is_none()),
            (100, 100, true)
        );
    }
}
