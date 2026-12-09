//! Stratum V2 client support: transport, URLs, and payout verification.
//!
//! The job source that drives an SV2 pool lives in
//! [`crate::job_source::stratum_v2`]; this module holds the pieces it is built
//! from. Protocol types come from SRI's `stratum-core`, pinned to the release
//! pool_sv2 (sv2-apps v0.8.0) is built against.

pub mod noise;
pub mod payout;
pub mod url;

pub use url::{Sv2PoolUrl, is_sv2_url};
