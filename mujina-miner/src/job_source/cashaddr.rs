//! CashAddr (Bitcoin Cash addresses) to output script.
//!
//! Spec: <https://github.com/bitcoincashorg/bitcoincash.org/blob/master/spec/cashaddr.md>
//! plus the CashTokens type bits (CHIP-2022-02): types 2 and 3 are the
//! token-aware forms of P2PKH and P2SH and pay to the same scripts.
//!
//! Only CashAddr is accepted. Legacy base58 addresses are refused on
//! purpose: a `1…` or `3…` address is valid on both BTC and BCH, which is
//! exactly the ambiguity a payout guard should not allow.

use bitcoin::ScriptBuf;

const CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// Which network an address prefix belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BchNetwork {
    /// `bitcoincash:`
    Main,
    /// `bchtest:` (testnet3, testnet4, chipnet, scalenet)
    Test,
    /// `bchreg:`
    Regtest,
}

impl BchNetwork {
    pub fn prefix(self) -> &'static str {
        match self {
            BchNetwork::Main => "bitcoincash",
            BchNetwork::Test => "bchtest",
            BchNetwork::Regtest => "bchreg",
        }
    }

    /// The network a node's `getblockchaininfo` chain name is on.
    pub fn from_chain(chain: &str) -> Option<Self> {
        match chain {
            "main" => Some(BchNetwork::Main),
            "regtest" => Some(BchNetwork::Regtest),
            "test" | "test4" | "testnet4" | "chip" | "chipnet" | "scale" | "scalenet" => {
                Some(BchNetwork::Test)
            }
            _ => None,
        }
    }
}

/// A decoded CashAddr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashAddr {
    pub network: BchNetwork,
    /// Normalised `prefix:payload`, lower case.
    pub address: String,
    pub kind: AddrKind,
    pub hash: Vec<u8>,
    /// Token-aware form (CashTokens types 2/3).
    pub token_aware: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrKind {
    P2pkh,
    P2sh,
}

impl CashAddr {
    /// The output script this address pays to.
    pub fn script(&self) -> ScriptBuf {
        let mut s = Vec::with_capacity(35);
        match (self.kind, self.hash.len()) {
            (AddrKind::P2pkh, 20) => {
                s.extend_from_slice(&[0x76, 0xa9, 0x14]);
                s.extend_from_slice(&self.hash);
                s.extend_from_slice(&[0x88, 0xac]);
            }
            (AddrKind::P2sh, 20) => {
                s.extend_from_slice(&[0xa9, 0x14]);
                s.extend_from_slice(&self.hash);
                s.push(0x87);
            }
            (AddrKind::P2sh, 32) => {
                // P2SH32: OP_HASH256 <32> OP_EQUAL
                s.extend_from_slice(&[0xaa, 0x20]);
                s.extend_from_slice(&self.hash);
                s.push(0x87);
            }
            _ => unreachable!("decode() only accepts 20-byte P2PKH and 20/32-byte P2SH"),
        }
        ScriptBuf::from_bytes(s)
    }
}

fn polymod(values: impl Iterator<Item = u8>) -> u64 {
    const GEN: [u64; 5] = [
        0x98f2bc8e61,
        0x79b76d99e2,
        0xf33e5fb3c4,
        0xae2eabe2a8,
        0x1e4f43e470,
    ];
    let mut c: u64 = 1;
    for d in values {
        let c0 = (c >> 35) as u8;
        c = ((c & 0x07_ffff_ffff) << 5) ^ u64::from(d);
        for (i, g) in GEN.iter().enumerate() {
            if c0 & (1 << i) != 0 {
                c ^= g;
            }
        }
    }
    c ^ 1
}

/// Decode a CashAddr. The `bitcoincash:` / `bchtest:` / `bchreg:` prefix may
/// be left off for mainnet. Mixed case is refused, as the spec requires.
pub fn decode(input: &str) -> Result<CashAddr, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("empty BCH address".into());
    }
    let lower = input.to_ascii_lowercase();
    if lower.starts_with("bc1") || lower.starts_with("tb1") || lower.starts_with("bcrt1") {
        return Err(format!(
            "'{input}' is a Bitcoin (BTC) address; anyone could spend coins sent to it on BCH. Use a CashAddr (bitcoincash:q…)"
        ));
    }
    if !lower.contains(':')
        && input.len() >= 26
        && input.len() <= 35
        && input.starts_with(['1', '3', 'm', 'n', '2'])
    {
        return Err(format!(
            "'{input}' looks like a legacy address, which is valid on both BTC and BCH; use the CashAddr form (bitcoincash:q…)"
        ));
    }
    let has_lower = input.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = input.bytes().any(|b| b.is_ascii_uppercase());
    if has_lower && has_upper {
        return Err(format!("'{input}' mixes upper and lower case"));
    }
    let (prefix, payload) = match lower.split_once(':') {
        Some((p, rest)) => (p.to_string(), rest.to_string()),
        None => ("bitcoincash".to_string(), lower.clone()),
    };
    let network = match prefix.as_str() {
        "bitcoincash" => BchNetwork::Main,
        "bchtest" => BchNetwork::Test,
        "bchreg" => BchNetwork::Regtest,
        other => return Err(format!("unknown CashAddr prefix '{other}:'")),
    };
    let mut data = Vec::with_capacity(payload.len());
    for ch in payload.bytes() {
        match CHARSET.iter().position(|&c| c == ch) {
            Some(v) => data.push(v as u8),
            None => return Err(format!("'{}' is not a CashAddr character", ch as char)),
        }
    }
    if data.len() < 8 + 1 {
        return Err("BCH address too short".into());
    }
    let check = polymod(
        prefix
            .bytes()
            .map(|b| b & 0x1f)
            .chain(std::iter::once(0))
            .chain(data.iter().copied()),
    );
    if check != 0 {
        return Err(format!("'{input}' has a bad checksum (typo?)"));
    }

    // 5-bit groups -> bytes, without the 40-bit checksum.
    let body = &data[..data.len() - 8];
    let mut acc: u32 = 0;
    let mut bits = 0;
    let mut bytes = Vec::with_capacity(body.len() * 5 / 8);
    for &v in body {
        acc = (acc << 5) | u32::from(v);
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    if bits >= 5 || (acc & ((1 << bits) - 1)) != 0 {
        return Err("BCH address has non-zero padding".into());
    }
    let (&version, hash) = bytes.split_first().ok_or("BCH address has no payload")?;
    if version & 0x80 != 0 {
        return Err("BCH address uses a reserved version bit".into());
    }
    let size = match version & 0x07 {
        0 => 20,
        1 => 24,
        2 => 28,
        3 => 32,
        4 => 40,
        5 => 48,
        6 => 56,
        _ => 64,
    };
    if hash.len() != size {
        return Err(format!(
            "BCH address hash is {} bytes but its version says {size}",
            hash.len()
        ));
    }
    let (kind, token_aware) = match (version >> 3) & 0x0f {
        0 => (AddrKind::P2pkh, false),
        1 => (AddrKind::P2sh, false),
        2 => (AddrKind::P2pkh, true),
        3 => (AddrKind::P2sh, true),
        t => return Err(format!("BCH address type {t} is not a payable type")),
    };
    match (kind, size) {
        (AddrKind::P2pkh, 20) | (AddrKind::P2sh, 20) | (AddrKind::P2sh, 32) => {}
        _ => {
            return Err(format!(
                "BCH address with a {size}-byte {kind:?} hash has no standard output script"
            ));
        }
    }
    Ok(CashAddr {
        network,
        address: format!("{prefix}:{payload}"),
        kind,
        hash: hash.to_vec(),
        token_aware,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    // Test vectors from the CashAddr spec (20-byte hashes).
    #[test]
    fn spec_vectors_p2pkh_p2sh() {
        let a = decode("bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekg2").unwrap();
        assert_eq!(a.network, BchNetwork::Main);
        assert_eq!(a.kind, AddrKind::P2pkh);
        assert_eq!(hex(&a.hash), "f5bf48b397dae70be82b3cca4793f8eb2b6cdac9");

        let b = decode("bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t").unwrap();
        assert_eq!(b.network, BchNetwork::Test);
        assert_eq!(b.kind, AddrKind::P2sh);
        assert_eq!(hex(&b.hash), "f5bf48b397dae70be82b3cca4793f8eb2b6cdac9");

        let c = decode("pref:pr6m7j9njldwwzlg9v7v53unlr4jkmx6ey65nvtks5");
        assert!(c.is_err(), "unknown prefix must be refused");
    }

    #[test]
    fn p2sh32_from_the_spec_hash() {
        // The spec's 32-byte test hash, encoded as a type-1 (P2SH) address.
        let a = decode("bitcoincash:pvch8mmxy0rtfrlarg7ucrxxfzds5pamg73h7370aa87d80gyhqxqaw3dsfwg")
            .unwrap();
        assert_eq!(a.kind, AddrKind::P2sh);
        assert_eq!(
            hex(&a.hash),
            "3173ef6623c6b48ffd1a3dcc0cc6489b0a07bb47a37f47cfef4fe69de825c060"
        );
        let s = a.script();
        assert_eq!(s.as_bytes()[0], 0xaa);
        assert_eq!(s.len(), 35);
    }

    #[test]
    fn cashaddr_spec_example() {
        let a = decode("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a").unwrap();
        assert_eq!(a.network, BchNetwork::Main);
        assert_eq!(a.kind, AddrKind::P2pkh);
        assert_eq!(hex(&a.hash), "76a04053bda0a88bda5177b86a15c3b29f559873");
        assert_eq!(
            hex(a.script().as_bytes()),
            "76a91476a04053bda0a88bda5177b86a15c3b29f55987388ac"
        );
        // The CashAddr spec's example (legacy 1BpEi6DfDAUFd7GtittLSdBeYJvcoaVggu).
        // Prefix optional on mainnet; upper case accepted when consistent.
        let b = decode("QPM2QSZNHKS23Z7629MMS6S4CWEF74VCWVY22GDX6A").unwrap();
        assert_eq!(b.hash, a.hash);
    }

    #[test]
    fn token_aware_form_pays_same_script() {
        // CashTokens spec: zr… is the token-aware P2PKH of qr….
        let plain = decode("bitcoincash:qr7fzmep8g7h7ymfxy74lgc0v950j3r2959lhtxxsl").unwrap();
        let token = decode("bitcoincash:zr7fzmep8g7h7ymfxy74lgc0v950j3r295z4y4gq0v").unwrap();
        assert!(token.token_aware);
        assert_eq!(plain.script(), token.script());
    }

    #[test]
    fn refuses_btc_and_legacy_and_typos() {
        assert!(
            decode("bc1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3qccfmv3")
                .unwrap_err()
                .contains("Bitcoin (BTC)")
        );
        assert!(
            decode("1BpEi6DfDAUFd7GtittLSdBeYJvcoaVggu")
                .unwrap_err()
                .contains("legacy")
        );
        assert!(
            decode("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6q")
                .unwrap_err()
                .contains("checksum")
        );
        assert!(
            decode("bitcoincash:Qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a")
                .unwrap_err()
                .contains("mixes")
        );
    }

    #[test]
    fn chain_names() {
        assert_eq!(BchNetwork::from_chain("main"), Some(BchNetwork::Main));
        assert_eq!(BchNetwork::from_chain("regtest"), Some(BchNetwork::Regtest));
        assert_eq!(BchNetwork::from_chain("test4"), Some(BchNetwork::Test));
        assert_eq!(BchNetwork::from_chain("weird"), None);
    }
}
