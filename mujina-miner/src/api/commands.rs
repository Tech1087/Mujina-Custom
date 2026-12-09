//! Command types sent from API handlers to backend components.
//!
//! Each command carries a oneshot reply channel so the handler can
//! await the result and translate it into an HTTP response.

use anyhow::Result;
use tokio::sync::oneshot;

/// Commands from the API to the scheduler.
pub enum SchedulerCommand {
    /// Pause job distribution to all threads.
    PauseMining { reply: oneshot::Sender<Result<()>> },

    /// Resume job distribution after a pause.
    ResumeMining { reply: oneshot::Sender<Result<()>> },

    /// New board-to-lane rules (MUJINA_BOARD_CHAINS syntax), applied now.
    SetBoardChains {
        rules: String,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Replace the whole routing config (a mining-source reload).
    SetRouting {
        routing: crate::scheduler::RoutingConfig,
    },

    /// Stop and remove every source of a lane ("pool", "btc", "bch").
    RemoveLane {
        lane: String,
        reply: oneshot::Sender<Result<()>>,
    },
}

/// A requested change to a board's fan control policy.
///
/// Fields left `None` keep their current value, so a caller can flip
/// only the target temperature without disturbing the minimum speed.
#[derive(Clone, Copy, Debug, Default)]
pub struct FanControlUpdate {
    /// `true` = automatic temperature-tracking curve, `false` = fixed
    /// manual duty cycle. Required; the other fields refine the chosen mode.
    pub auto: bool,
    /// Automatic-mode target ASIC temperature, in Celsius.
    pub target_c: Option<f32>,
    /// Automatic-mode minimum duty cycle (0--100).
    pub min_percent: Option<u8>,
    /// Manual-mode fixed duty cycle (0--100).
    pub percent: Option<u8>,
    /// A temperature-to-duty curve. When set, it is the new policy and
    /// the other fields are ignored.
    pub curve: Option<crate::board::fan_control::FanCurve>,
    /// The firmware fan PID. When set, it is the new policy (wins over the
    /// other fields, like a curve).
    pub pid: Option<crate::board::fan_control::FanPid>,
}

/// Commands from the API to board management.
pub enum BoardCommand {
    /// Update the fan control policy on the board this channel serves.
    SetFanControl {
        update: FanControlUpdate,
        reply: oneshot::Sender<Result<()>>,
    },

    /// The regulator fan's own policy, on boards with a separate regulator
    /// fan output (NerdQX, NerdQAxe++). `None` links it to the ASIC fan.
    SetVrFanControl {
        update: Option<FanControlUpdate>,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Set the ASIC core voltage, in millivolts. The board clamps to a
    /// safe range before applying.
    SetCoreVoltage {
        millivolts: u16,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Set the ASIC hash clock, in MHz. The board clamps to a safe range
    /// and ramps to the new value.
    SetFrequency {
        mhz: f32,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Set one ASIC's hash clock, in MHz, by chain index. Boards that
    /// cannot clock chips individually reply with an error.
    SetChipFrequency {
        chip: usize,
        mhz: f32,
        reply: oneshot::Sender<Result<()>>,
    },

    /// Set the chips' version-rolling frequency in Hz (the NerdQX
    /// firmware's "VR frequency": hash counting number, register 0x10),
    /// for every chip (`chip = None`) or one chip by chain index. Live, no
    /// re-init. Boards without BM13xx chips reply with an error.
    SetVersionRolling {
        chip: Option<usize>,
        hz: u32,
        reply: oneshot::Sender<Result<()>>,
    },
}
