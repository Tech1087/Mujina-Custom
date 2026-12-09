//! Virtual-device transport.
//!
//! Events for boards that are not on USB (the simulated NerdQX of a
//! `--features sim` build). They are synthesized at startup rather than
//! discovered from hardware.

/// Transport events for virtual devices.
#[derive(Debug)]
pub enum TransportEvent {
    /// A virtual device was connected (enabled via environment).
    CpuDeviceConnected(CpuDeviceInfo),

    /// A virtual device was disconnected.
    CpuDeviceDisconnected { device_id: String },
}

/// Information about a virtual device.
#[derive(Debug, Clone)]
pub struct CpuDeviceInfo {
    /// Unique identifier for this virtual device.
    pub device_id: String,

    /// Number of mining threads to create.
    pub thread_count: usize,

    /// Target CPU duty cycle percentage (1-100).
    pub duty_percent: u8,
}
