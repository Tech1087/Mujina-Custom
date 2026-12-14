//! Stratum V2 pool URLs.
//!
//! SV2 pools authenticate themselves with a long-lived *authority* key; the
//! miner verifies the pool's Noise certificate against it during the
//! handshake. The key travels in the URL path, following the convention SRI
//! and other SV2 implementations use:
//!
//! ```text
//! stratum2+tcp://192.0.2.10:43333/9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72
//! ```
//!
//! The key is the same base58check string pool_sv2 prints and stores as
//! `authority_public_key`: a 2-byte little-endian version (always 1)
//! followed by a 32-byte x-only secp256k1 public key.
//!
//! An authority key is required. Connecting without one would still be
//! encrypted but unauthenticated, which defeats the point of moving off
//! Stratum v1.

use bitcoin::secp256k1::XOnlyPublicKey;

/// URL scheme for Stratum V2 over TCP.
pub const SCHEME: &str = "stratum2+tcp://";

/// Only authority-key encoding version SV2 defines.
const AUTHORITY_KEY_VERSION: u16 = 1;

/// Whether `url` names a Stratum V2 pool.
pub fn is_sv2_url(url: &str) -> bool {
    url.trim().starts_with(SCHEME)
}

/// A parsed `stratum2+tcp://host:port/authority_key` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sv2PoolUrl {
    /// Hostname or IP literal, IPv6 brackets removed.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// X-only authority public key the pool's Noise certificate must be
    /// signed with.
    pub authority_pubkey: [u8; 32],
}

impl Sv2PoolUrl {
    /// Parse and validate an SV2 pool URL.
    pub fn parse(url: &str) -> Result<Self, &'static str> {
        let rest = url
            .trim()
            .strip_prefix(SCHEME)
            .ok_or("SV2 pool URL must start with stratum2+tcp://")?;

        let (authority, key) = rest.split_once('/').ok_or(
            "SV2 pool URL needs the pool's authority public key, e.g. \
             stratum2+tcp://host:43333/<authority_public_key>",
        )?;

        // rsplit_once, not split_once: an IPv6 literal is full of colons and
        // only the last one separates the port.
        let (host, port) = authority
            .rsplit_once(':')
            .ok_or("SV2 pool URL needs a port, e.g. stratum2+tcp://host:43333/<key>")?;
        crate::config::check_pool_host(host)?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let port = port
            .parse::<u16>()
            .map_err(|_| "pool URL port must be a number from 0 to 65535")?;

        let authority_pubkey = decode_authority_pubkey(key.trim_end_matches('/'))?;

        Ok(Self {
            host: host.to_string(),
            port,
            authority_pubkey,
        })
    }

    /// `host:port`, for logs and the source name.
    pub fn endpoint(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Decode a base58check authority public key into its 32 x-only bytes.
pub fn decode_authority_pubkey(encoded: &str) -> Result<[u8; 32], &'static str> {
    if encoded.is_empty() {
        return Err("SV2 pool URL has an empty authority public key");
    }
    let decoded = bitcoin::base58::decode_check(encoded)
        .map_err(|_| "authority public key is not valid base58check")?;
    if decoded.len() != 34 {
        return Err("authority public key has the wrong length (expected 34 bytes decoded)");
    }
    let version = u16::from_le_bytes([decoded[0], decoded[1]]);
    if version != AUTHORITY_KEY_VERSION {
        return Err("authority public key has an unknown version (expected 1)");
    }
    let key: [u8; 32] = decoded[2..].try_into().expect("length checked above");
    XOnlyPublicKey::from_slice(&key)
        .map_err(|_| "authority public key is not a valid secp256k1 x-only key")?;
    Ok(key)
}

/// Encode 32 x-only bytes in the base58check form pool_sv2 uses.
///
/// Only needed to build test fixtures; production code always decodes.
#[cfg(test)]
pub fn encode_authority_pubkey(key: &[u8; 32]) -> String {
    let mut bytes = Vec::with_capacity(34);
    bytes.extend_from_slice(&AUTHORITY_KEY_VERSION.to_le_bytes());
    bytes.extend_from_slice(key);
    bitcoin::base58::encode_check(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Authority public key from SRI's example pool configuration.
    const SRI_EXAMPLE_KEY: &str = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";

    #[test]
    fn parses_sri_example_url() {
        let url = Sv2PoolUrl::parse(&format!(
            "stratum2+tcp://192.0.2.10:43333/{SRI_EXAMPLE_KEY}"
        ))
        .unwrap();
        assert_eq!(url.host, "192.0.2.10");
        assert_eq!(url.port, 43333);
        assert_eq!(
            encode_authority_pubkey(&url.authority_pubkey),
            SRI_EXAMPLE_KEY
        );
        assert_eq!(url.endpoint(), "192.0.2.10:43333");
    }

    #[test]
    fn parses_ipv6_and_trailing_slash() {
        let url =
            Sv2PoolUrl::parse(&format!("stratum2+tcp://[::1]:43333/{SRI_EXAMPLE_KEY}/")).unwrap();
        assert_eq!(url.host, "::1");
        assert_eq!(url.endpoint(), "[::1]:43333");
    }

    #[test]
    fn rejects_missing_key() {
        assert!(Sv2PoolUrl::parse("stratum2+tcp://pool.example:43333").is_err());
        assert!(Sv2PoolUrl::parse("stratum2+tcp://pool.example:43333/").is_err());
    }

    #[test]
    fn rejects_corrupt_key() {
        let mut bad = SRI_EXAMPLE_KEY.to_string();
        bad.replace_range(5..6, if &bad[5..6] == "a" { "b" } else { "a" });
        assert!(Sv2PoolUrl::parse(&format!("stratum2+tcp://pool.example:43333/{bad}")).is_err());
    }

    #[test]
    fn rejects_bad_port_and_host() {
        assert!(
            Sv2PoolUrl::parse(&format!("stratum2+tcp://pool.example/{SRI_EXAMPLE_KEY}")).is_err()
        );
        assert!(Sv2PoolUrl::parse(&format!("stratum2+tcp://:43333/{SRI_EXAMPLE_KEY}")).is_err());
        assert!(
            Sv2PoolUrl::parse(&format!(
                "stratum2+tcp://pool.example:99999/{SRI_EXAMPLE_KEY}"
            ))
            .is_err()
        );
        // The port typed into the host field.
        assert_eq!(
            Sv2PoolUrl::parse(&format!("stratum2+tcp://3336:3336/{SRI_EXAMPLE_KEY}")),
            Err("enter the pool's host name or IP address, not the port")
        );
        assert!(
            Sv2PoolUrl::parse(&format!("stratum2+tcp://192.0.2.18:3336/{SRI_EXAMPLE_KEY}")).is_ok()
        );
    }

    #[test]
    fn scheme_detection() {
        assert!(is_sv2_url("stratum2+tcp://pool.example:43333/key"));
        assert!(!is_sv2_url("stratum+tcp://pool.example:3333"));
    }
}
