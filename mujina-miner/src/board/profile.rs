//! The NerdQX and NerdQAxe++ Rev 6.1: hardware, envelope, defaults and
//! protection limits in one place, read by the board driver
//! ([`super::nerd`]) and the auto-tuner ([`crate::tuner`]).
//!
//! The numbers come from the NerdQX firmware's board classes
//! (ESP-Miner-NerdQAxePlus 1.1.1-console vr2, `main/boards/nerdqx.cpp` and
//! `nerdqaxeplus2.cpp`) unless noted.

use crate::board::fan_control::FanPid;
use crate::peripheral::tps53647::Tps53647Config;
use crate::tuner::core::Limits;

/// One board model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoardProfile {
    /// `BoardTelemetry::model`.
    pub model: &'static str,
    /// The tuner this board runs. Each model has its own, and a board only
    /// ever runs (and shows) its own.
    pub tuner: TunerKind,
    /// USB PID of the bridge firmware (VID 0xc0de).
    pub usb_pid: u16,
    /// Bridge firmware name, as reported in telemetry.
    pub firmware: &'static str,
    /// Board and thread name prefixes (`nerdqx-<serial>`, `NerdQX-<serial>`).
    pub name_prefix: &'static str,
    pub thread_prefix: &'static str,
    pub regulator: Tps53647Config,
    /// A TMP451 behind a TMUX1109 reads each chip's thermal diode (NerdQX).
    /// Without it the chip temperature is the board sensor + 10 C, as the
    /// firmware estimates it on the NerdQAxe++.
    pub diode_mux: bool,
    pub chips: usize,
    /// BM1370 small cores per chip: GH/s = MHz x cores / 1000.
    pub small_cores: u16,
    /// Names of the two EMC2302 channels (silkscreen), channel 1 first.
    pub fan_names: [&'static str; 2],
    /// Lowest clock the board accepts, MHz.
    pub min_freq_mhz: f32,
    /// `m_absMaxAsicFrequency`, MHz.
    pub abs_max_freq_mhz: f32,
    /// Core voltage envelope, mV; every request is clamped here.
    pub abs_min_mv: u16,
    pub abs_max_mv: u16,
    /// Limits applied when the per-chip diodes are missing on a board that
    /// should have them (the firmware's "TMUX probe failed" safety limits).
    pub fallback_max_freq_mhz: f32,
    pub fallback_max_mv: u16,
    /// Regulator over-current fault, A (`m_ifault`).
    pub vr_trip_a: f32,
    /// The board latches off strictly above these (fan channel overheat).
    pub overheat_asic_c: f32,
    pub overheat_vr_c: f32,
    /// `m_maxPin`: input power ceiling, W (the power cap's upper bound).
    pub max_pin_w: u16,
    /// `m_defaultAsicFrequency` / `m_defaultAsicVoltageMillis`: where the
    /// chain is first brought up, and the manual point by default.
    pub default_mhz: f32,
    pub default_mv: u16,
    /// Eco preset.
    pub eco_mhz: f32,
    pub eco_mv: u16,
    /// Fan PID defaults (`m_pidSettings[0]`).
    pub fan_pid: FanPid,
    /// `m_defaultVrFrequency`, Hz.
    pub vr_default_hz: u32,
    /// `m_asicJobIntervalMs`: how often the chips get a new job.
    pub job_interval_ms: u32,
    /// Tuner settings for a board seen for the first time.
    pub tuner_enabled: bool,
    pub tuner_freq: (u16, u16),
    pub tuner_volt: (u16, u16),
    pub tuner_fan_cap: u8,
    pub tuner_temp_limit: u8,
    pub tuner_power_cap: u16,
}

/// Which tuner a board model runs.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum TunerKind {
    /// The NerdQX firmware's tuner ([`crate::tuner::core`]): per-chip
    /// clock trims on a shared rail, hashrate or efficiency mode.
    Nerdqx,
    /// The NerdQAxe++ tuner ([`crate::tuner::thermal`]): holds a chip
    /// temperature, performance or efficiency mode.
    Nerdqaxe,
}

impl BoardProfile {
    /// Nameplate hashrate of one chip at `mhz`, GH/s.
    pub fn expected_chip_ghs(&self, mhz: f32) -> f64 {
        mhz as f64 * self.small_cores as f64 / 1000.0
    }

    /// The limits the tuner core works inside (`AutoTuner::limits`).
    pub fn limits(&self) -> Limits {
        Limits {
            abs_max_freq: self.abs_max_freq_mhz as u16,
            abs_min_mv: self.abs_min_mv,
            abs_max_mv: self.abs_max_mv,
            vr_trip_a: self.vr_trip_a,
            // VR shutdown temperature minus a 5 C margin
            vr_temp_limit: (self.overheat_vr_c as u8).saturating_sub(5),
            small_cores: self.small_cores,
        }
    }

    /// Highest chip limit: 3 C under the overheat latch, the rule the
    /// firmware's settings page applies.
    pub fn max_temp_limit_c(&self) -> u8 {
        self.overheat_asic_c as u8 - 3
    }

    /// Fastest version rolling the job interval allows (vr2
    /// `PowerManagementTask::vrFrequencyFor`): the 16-bit version field
    /// wraps every 65536 / f seconds, which must stay at least twice the
    /// job interval or a chip repeats versions inside one job.
    pub fn vr_cap_hz(&self) -> u32 {
        (65_536.0 / (2.0 * self.job_interval_ms as f64 / 1000.0)) as u32
    }

    /// Version rolling for a chip at `clock_mhz` (vr2 `vrFrequencyFor`):
    /// `base` scaled by the chip's clock against the board's default clock
    /// when `auto`, then held between 1 kHz and the job-interval cap.
    pub fn vr_hz_for(&self, base: u32, auto: bool, clock_mhz: f32) -> u32 {
        if base == 0 {
            return 0;
        }
        let mut f = base as f64;
        if auto && self.default_mhz > 0.0 && clock_mhz > 0.0 {
            f = base as f64 * clock_mhz as f64 / self.default_mhz as f64;
        }
        f.min(self.vr_cap_hz() as f64)
            .max(VR_FLOOR_HZ as f64)
            .round() as u32
    }
}

/// Lowest version-rolling frequency the firmware writes, Hz.
pub const VR_FLOOR_HZ: u32 = 1_000;

/// Version-rolling frequency for a hash-counting-number register value
/// (ESP-Miner `Asic::vrRegToFreq`).
pub const fn version_rolling_hz(reg: u32) -> u32 {
    const VR_REG_PER_HZ: u64 = 65_536 * 3_000;
    if reg == 0 {
        return 0;
    }
    ((VR_REG_PER_HZ + (reg as u64 / 2)) / reg as u64) as u32
}

/// Hash-counting-number register value for a version-rolling frequency
/// (ESP-Miner `Asic::vrFreqToReg`: 196,608,000 / Hz, rounded).
pub const fn version_rolling_reg(hz: u32) -> u32 {
    const VR_REG_PER_HZ: u64 = 65_536 * 3_000;
    ((VR_REG_PER_HZ + (hz as u64 / 2)) / hz as u64) as u32
}

/// IxTech NerdQX: 4x BM1370 on one TPS53647 rail, a thermal diode per chip.
pub const NERDQX: BoardProfile = BoardProfile {
    model: "NerdQX",
    tuner: TunerKind::Nerdqx,
    usb_pid: 0xcaf2,
    firmware: "nerdqx-raw",
    name_prefix: "nerdqx",
    thread_prefix: "NerdQX",
    regulator: Tps53647Config::NERDQX,
    diode_mux: true,
    chips: 4,
    small_cores: 2040,
    fan_names: ["FAN1", "FAN2"],
    min_freq_mhz: 495.0,
    abs_max_freq_mhz: 1250.0,
    abs_min_mv: 1050,
    abs_max_mv: 1375,
    fallback_max_freq_mhz: 495.0,
    fallback_max_mv: 1150,
    vr_trip_a: 142.0,
    overheat_asic_c: 70.0,
    overheat_vr_c: 70.0,
    max_pin_w: 240,
    default_mhz: 777.0,
    default_mv: 1200,
    eco_mhz: 495.0,
    eco_mv: 1085,
    fan_pid: FanPid {
        target_c: 58.0,
        p: 600,
        i: 10,
        d: 1000,
    },
    vr_default_hz: 35_000,
    job_interval_ms: 500,
    // the firmware's tuner defaults (`tuner::Config`), with the chip limit
    // at 65 C rather than 70 (which sits on the 70 C latch)
    tuner_enabled: true,
    tuner_freq: (700, 900),
    tuner_volt: (1080, 1250),
    tuner_fan_cap: 60,
    tuner_temp_limit: 65,
    tuner_power_cap: 200,
};

/// NerdQAxe++ Rev 6.1: 4x BM1370 on one 3-phase TPS53647 rail, no
/// per-chip diodes (`NerdQaxePlus2`).
pub const NERDQAXE_PP: BoardProfile = BoardProfile {
    model: "NerdQAxe++",
    tuner: TunerKind::Nerdqaxe,
    usb_pid: 0xcaf1,
    firmware: "nerdqaxe-raw",
    name_prefix: "nerdqaxe-pp",
    thread_prefix: "NerdQAxe-PP",
    regulator: Tps53647Config::NERDQAXE_PP,
    diode_mux: false,
    chips: 4,
    small_cores: 2040,
    // M1 is the regulator fan, M2 the ASIC fan
    fan_names: ["M1", "M2"],
    min_freq_mhz: 400.0,
    abs_max_freq_mhz: 800.0,
    abs_min_mv: 1050,
    // the firmware allows 1400; 1250 is the ceiling verified on these
    // boards
    abs_max_mv: 1250,
    fallback_max_freq_mhz: 800.0,
    fallback_max_mv: 1250,
    // m_ifault = 3 phases x 30 A + 5
    vr_trip_a: 95.0,
    overheat_asic_c: 70.0,
    overheat_vr_c: 70.0,
    max_pin_w: 100,
    default_mhz: 600.0,
    default_mv: 1150,
    // the lowest entries of the firmware's frequency and voltage tables
    eco_mhz: 500.0,
    eco_mv: 1120,
    fan_pid: FanPid {
        target_c: 55.0,
        p: 600,
        i: 10,
        d: 1000,
    },
    // BM1370 stock: vrRegToFreq(0x1eb5)
    vr_default_hz: 25_011,
    job_interval_ms: 500,
    // The NerdQX tuner's settings are not used here: this board runs the
    // NerdQAxe++ tuner (`tuner::thermal`). Kept inside the board's envelope.
    tuner_enabled: false,
    tuner_freq: (600, 800),
    tuner_volt: (1150, 1250),
    tuner_fan_cap: 60,
    tuner_temp_limit: 65,
    tuner_power_cap: 100,
};

/// Every board this build drives.
pub const PROFILES: &[&BoardProfile] = &[&NERDQX, &NERDQAXE_PP];

/// The profile for a board model.
pub fn for_model(model: &str) -> Option<&'static BoardProfile> {
    PROFILES.iter().copied().find(|p| p.model == model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_rolling_follows_vr2() {
        let p = NERDQX;
        // 500 ms jobs: 65536 / (2 x 0.5 s)
        assert_eq!(p.vr_cap_hz(), 65_536);
        assert_eq!(p.vr_hz_for(35_000, false, 1000.0), 35_000);
        assert_eq!(p.vr_hz_for(35_000, true, 777.0), 35_000);
        assert_eq!(p.vr_hz_for(35_000, true, 900.0), 40_541);
        assert_eq!(p.vr_hz_for(35_000, true, 1250.0), 56_306);
        assert_eq!(p.vr_hz_for(60_000, true, 1250.0), 65_536);
        assert_eq!(p.vr_hz_for(500, false, 777.0), 1_000);
        assert_eq!(p.vr_hz_for(0, true, 777.0), 0);
        assert_eq!(NERDQAXE_PP.vr_hz_for(25_011, true, 600.0), 25_011);
        assert_eq!(NERDQAXE_PP.vr_hz_for(25_011, true, 750.0), 31_264);
    }

    #[test]
    fn register_conversion_matches_the_firmware() {
        assert_eq!(version_rolling_reg(35_000), 0x15F1);
        assert_eq!(version_rolling_hz(0x15F1), 35_002);
        assert_eq!(version_rolling_hz(0x1EB5), 25_011);
    }

    #[test]
    fn limits_and_defaults_fit_the_envelope() {
        for p in PROFILES {
            assert_eq!(p.limits().vr_temp_limit, 65, "{}", p.model);
            assert!(
                p.tuner_freq.0 as f32 >= p.min_freq_mhz
                    && p.tuner_freq.1 as f32 <= p.abs_max_freq_mhz
            );
            assert!(p.tuner_volt.0 >= p.abs_min_mv && p.tuner_volt.1 <= p.abs_max_mv);
            assert!(p.tuner_power_cap <= p.max_pin_w);
            assert!(p.tuner_temp_limit <= p.max_temp_limit_c());
            assert!((p.min_freq_mhz..=p.abs_max_freq_mhz).contains(&p.default_mhz));
            assert!((p.min_freq_mhz..=p.abs_max_freq_mhz).contains(&p.eco_mhz));
            assert!((p.abs_min_mv..=p.abs_max_mv).contains(&p.default_mv));
            assert!((p.abs_min_mv..=p.abs_max_mv).contains(&p.eco_mv));
            assert!(p.vr_default_hz <= p.vr_cap_hz());
            assert_eq!(for_model(p.model), Some(*p));
        }
        assert_eq!(for_model("Bitaxe"), None);
    }
}
