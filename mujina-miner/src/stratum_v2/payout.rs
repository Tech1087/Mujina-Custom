//! Payout guard for solo mining over Stratum V2.
//!
//! With an extended channel the pool builds the coinbase, so a misconfigured
//! (or malicious) pool could hand us work that pays someone else. SRI's
//! pool_sv2 decides the payout from the channel's `user_identity`, using
//! these forms (mirroring `stratum-apps/src/payout.rs`, sv2-apps v0.8.0):
//!
//! | user_identity                           | miner must receive          |
//! |-----------------------------------------|-----------------------------|
//! | `sri/solo/<address>/<worker>`           | 100% of spendable outputs   |
//! | `sri/donate/<pct>/<address>/<worker>`   | (100 - pct)%                |
//! | `<address>` or `<address>.<worker>`     | at least 90% (legacy solo)  |
//! | anything else (`sri/donate/<worker>`)   | nothing to check            |
//!
//! When an address can be derived, every job's coinbase is checked against it
//! before any hashing happens; a job that fails the check is refused.

use std::str::FromStr;

use bitcoin::{Address, Amount, ScriptBuf, Transaction, consensus::deserialize};

/// Legacy `<address>.<worker>` identities only guarantee this share.
const LEGACY_MIN_PERCENT: u8 = 90;

/// What the coinbase of every job must pay us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedPayout {
    /// Address as written in the identity, for logs.
    pub address: String,
    /// Output script that must receive the payout.
    pub script: ScriptBuf,
    /// Minimum percentage of the spendable outputs paid to `script`.
    pub min_percent: u8,
}

/// Work out the payout the pool should honor for `user_identity`.
///
/// `Ok(None)` means the identity carries no address (the pool pays its own
/// configured script), so there is nothing to verify.
pub fn expected_payout(user_identity: &str) -> Result<Option<ExpectedPayout>, String> {
    let identity = user_identity.trim();

    if let Some(rest) = identity.strip_prefix("sri/") {
        let parts: Vec<&str> = rest.split('/').collect();
        return match parts.first().copied() {
            Some("solo") => {
                let address = parts
                    .get(1)
                    .filter(|a| !a.is_empty())
                    .ok_or("sri/solo/ identity needs an address: sri/solo/<address>/<worker>")?;
                Ok(Some(payout_for(address, 100)?))
            }
            Some("donate") => match (parts.get(1), parts.get(2)) {
                (Some(pct), Some(address)) if pct.parse::<u8>().is_ok() => {
                    let pct: u8 = pct.parse().expect("checked above");
                    if pct > 100 {
                        return Err(format!("donation percentage {pct} is over 100"));
                    }
                    Ok(Some(payout_for(address, 100 - pct)?))
                }
                // sri/donate/<worker>: full donation to the pool's own script.
                _ => Ok(None),
            },
            _ => Ok(None),
        };
    }

    // Legacy solo: the part before the first '.' is an address, if it parses.
    let candidate = identity.split('.').next().unwrap_or_default();
    match parse_address(candidate) {
        Ok(script) => Ok(Some(ExpectedPayout {
            address: candidate.to_string(),
            script,
            min_percent: LEGACY_MIN_PERCENT,
        })),
        Err(_) => Ok(None),
    }
}

fn payout_for(address: &str, min_percent: u8) -> Result<ExpectedPayout, String> {
    Ok(ExpectedPayout {
        address: address.to_string(),
        script: parse_address(address)?,
        min_percent,
    })
}

fn parse_address(address: &str) -> Result<ScriptBuf, String> {
    Address::from_str(address)
        .map(|a| a.assume_checked().script_pubkey())
        .map_err(|e| format!("'{address}' is not a valid bitcoin address: {e}"))
}

/// Check a complete (non-witness) coinbase transaction against `expected`.
pub fn check_coinbase(coinbase: &[u8], expected: &ExpectedPayout) -> Result<(), String> {
    let tx: Transaction = deserialize(coinbase)
        .map_err(|e| format!("coinbase does not parse as a transaction: {e}"))?;

    // Zero-value outputs (witness commitment, OP_RETURN tags) aren't spendable.
    let total: Amount = tx.output.iter().map(|o| o.value).sum();
    let ours: Amount = tx
        .output
        .iter()
        .filter(|o| o.script_pubkey == expected.script)
        .map(|o| o.value)
        .sum();

    if total == Amount::ZERO {
        return Err("coinbase pays nothing".to_string());
    }
    // ours / total >= min_percent / 100, in integer sats.
    if (ours.to_sat() as u128) * 100 < (total.to_sat() as u128) * expected.min_percent as u128 {
        return Err(format!(
            "coinbase pays {} of {} to {} (need at least {}%)",
            ours, total, expected.address, expected.min_percent
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "bc1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3qccfmv3";

    #[test]
    fn identity_forms() {
        let solo = expected_payout(&format!("sri/solo/{ADDR}/rig1"))
            .unwrap()
            .unwrap();
        assert_eq!(solo.min_percent, 100);
        assert_eq!(solo.address, ADDR);

        let donate = expected_payout(&format!("sri/donate/2/{ADDR}/rig1"))
            .unwrap()
            .unwrap();
        assert_eq!(donate.min_percent, 98);

        let legacy = expected_payout(&format!("{ADDR}.rig1")).unwrap().unwrap();
        assert_eq!(legacy.min_percent, 90);

        assert_eq!(expected_payout("sri/donate/rig1").unwrap(), None);
        assert_eq!(expected_payout("just-a-worker").unwrap(), None);
    }

    #[test]
    fn bad_solo_address_is_an_error() {
        assert!(expected_payout("sri/solo/notanaddress/w").is_err());
        assert!(expected_payout("sri/solo/").is_err());
        assert!(expected_payout(&format!("sri/donate/101/{ADDR}/w")).is_err());
    }

    fn coinbase_paying(outputs: &[(&ScriptBuf, u64)]) -> Vec<u8> {
        use bitcoin::{
            OutPoint, Sequence, TxIn, TxOut, Witness, absolute::LockTime, transaction::Version,
        };
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::from_bytes(vec![0x03, 0x01, 0x02, 0x03]),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: outputs
                .iter()
                .map(|(s, v)| TxOut {
                    value: Amount::from_sat(*v),
                    script_pubkey: (*s).clone(),
                })
                .collect(),
        };
        bitcoin::consensus::serialize(&tx)
    }

    #[test]
    fn coinbase_checks() {
        let me = expected_payout(&format!("sri/solo/{ADDR}/m"))
            .unwrap()
            .unwrap();
        let other = parse_address("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4").unwrap();
        let op_return = ScriptBuf::from_bytes(vec![0x6a, 0x24, 0xaa]);

        // All spendable value to us, plus a zero-value commitment: ok.
        assert!(
            check_coinbase(
                &coinbase_paying(&[(&me.script, 312_500_000), (&op_return, 0)]),
                &me
            )
            .is_ok()
        );
        // Pays someone else: refused.
        assert!(check_coinbase(&coinbase_paying(&[(&other, 312_500_000)]), &me).is_err());
        // Solo but 1 sat skimmed: refused.
        assert!(
            check_coinbase(
                &coinbase_paying(&[(&me.script, 312_499_999), (&other, 1)]),
                &me
            )
            .is_err()
        );

        // Legacy 90% rule.
        let legacy = expected_payout(&format!("{ADDR}.w")).unwrap().unwrap();
        assert!(
            check_coinbase(&coinbase_paying(&[(&me.script, 90), (&other, 10)]), &legacy).is_ok()
        );
        assert!(
            check_coinbase(&coinbase_paying(&[(&me.script, 89), (&other, 11)]), &legacy).is_err()
        );

        assert!(check_coinbase(&[0x00, 0x01], &me).is_err());
    }
}
