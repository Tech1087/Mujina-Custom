//! Software SHA-256 hashing for the simulated board (`--features sim`).
//!
//! Not a miner on its own: the simulated NerdQX in `board::nerd_sim` runs one
//! of these threads so a development build finds real shares without
//! hardware.

mod hasher;
mod thread;

pub use thread::CpuHashThread;
