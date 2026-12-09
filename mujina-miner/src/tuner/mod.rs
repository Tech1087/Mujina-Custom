//! The boards' tuners. Each board model runs its own, and only its own:
//!
//! - [`core`]: the NerdQX tuner, a port of the NerdQX firmware tuner
//!   (ESP-Miner-NerdQAxePlus 1.1.1-console, `main/tuner/tuner_core.cpp`;
//!   unchanged through 1.1.2), line for line. NerdQX boards only.
//! - [`thermal`]: the NerdQAxe++ thermal tuner, holding a chip
//!   temperature. NerdQAxe++ boards only.
//! - [`driver`]: the glue for both (`auto_tuner.cpp`): samples from
//!   telemetry, ordered writes, fans, the manual point, version rolling,
//!   persistence and the API's view.

pub mod core;
pub mod driver;
pub mod thermal;
