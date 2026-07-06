//! Short Authentication String (SAS) pairing codes.
//!
//! When a peer is added via one-click mDNS discovery there is no independent
//! verification that the advertised fingerprint really belongs to the device
//! the user intends to pair with — a LAN attacker can advertise itself under a
//! victim's name (Trust-On-First-Use gap). A SAS closes that gap the same way
//! Bluetooth SSP / Signal safety numbers do: both machines derive an identical
//! short code from the two certificate *fingerprints* (i.e. the pinned key
//! material, not any advertised free-text field), display it, and the human
//! confirms it matches on both screens before either fingerprint is
//! authorized. An impostor presents a different key, so its code cannot match
//! the real device's screen.
//!
//! The derivation is deterministic and *commutative*: both ends compute the
//! same code regardless of who initiated, because the two fingerprints are
//! ordered canonically before hashing.
//!
//! ```text
//! code = base10( truncate( SHA-256( DOMAIN || min(fpA,fpB) || 0x00 || max(fpA,fpB) ), 20 bits ) )
//! ```
//!
//! A fixed domain tag and an explicit separator between the two fingerprints
//! keep the hash input unambiguous even if the fingerprint format ever changes
//! (the `0x00` byte cannot occur in a colon-hex fingerprint), and bind the code
//! to this specific use.

use sha2::{Digest, Sha256};

/// Domain-separation tag mixed into every SAS hash so the derivation can't
/// collide with any other use of the same fingerprints.
const SAS_DOMAIN: &[u8] = b"mousehole-sas-v1";

/// Number of decimal digits in a pairing code. Six digits (Bluetooth SSP
/// style) is short enough to read aloud / compare at a glance while leaving a
/// 1-in-a-million chance that an attacker's mismatched code happens to
/// coincide.
pub const SAS_DIGITS: usize = 6;

/// The number of distinct 6-digit codes (`10^SAS_DIGITS`); a code is always in
/// `0..SAS_MODULUS`.
pub const SAS_MODULUS: u32 = 1_000_000;

/// Derive the shared 6-digit pairing code from the two peers' certificate
/// fingerprints (colon-separated lowercase hex, as produced by the daemon's
/// `generate_fingerprint`).
///
/// The result is independent of argument order (`sas_code(a, b) ==
/// sas_code(b, a)`) so both machines display the same code without agreeing on
/// who is "first". Comparison is case-insensitive to tolerate either casing of
/// the hex fingerprint.
pub fn sas_code(fingerprint_a: &str, fingerprint_b: &str) -> String {
    let a = fingerprint_a.trim().to_ascii_lowercase();
    let b = fingerprint_b.trim().to_ascii_lowercase();
    // canonical order so the concatenation — and thus the digest — is identical
    // on both ends regardless of which side initiated the pairing.
    let (lo, hi) = if a <= b { (&a, &b) } else { (&b, &a) };

    let mut hasher = Sha256::new();
    hasher.update(SAS_DOMAIN);
    hasher.update(lo.as_bytes());
    hasher.update([0x00]); // separator: unambiguous even if fp length changes
    hasher.update(hi.as_bytes());
    let digest = hasher.finalize();

    format!("{:0width$}", truncated_code(&digest), width = SAS_DIGITS)
}

/// Reduce a digest to a 6-digit code: take the top 20 bits of the digest
/// (3 bytes big-endian, drop the low 4) then fold into the 6-digit space.
/// `2^20` (1_048_576) is only slightly larger than `10^6`, so the resulting
/// bias (values `0..48_575` are marginally more likely) is immaterial for a
/// human-compared confirmation code.
fn truncated_code(digest: &[u8]) -> u32 {
    let top24 = (u32::from(digest[0]) << 16) | (u32::from(digest[1]) << 8) | u32::from(digest[2]);
    let truncated = top24 >> 4; // 0..=0xF_FFFF (20 bits)
    truncated % SAS_MODULUS
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP_A: &str = "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99";
    const FP_B: &str = "11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00";

    #[test]
    fn code_is_deterministic() {
        assert_eq!(sas_code(FP_A, FP_B), sas_code(FP_A, FP_B));
    }

    #[test]
    fn code_is_commutative() {
        // both machines must show the same code without agreeing on order.
        assert_eq!(sas_code(FP_A, FP_B), sas_code(FP_B, FP_A));
    }

    #[test]
    fn code_is_six_digits() {
        let code = sas_code(FP_A, FP_B);
        assert_eq!(code.len(), SAS_DIGITS);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
        let n: u32 = code.parse().unwrap();
        assert!(n < SAS_MODULUS);
    }

    #[test]
    fn code_is_case_insensitive() {
        assert_eq!(
            sas_code(&FP_A.to_ascii_uppercase(), FP_B),
            sas_code(FP_A, FP_B)
        );
        assert_eq!(sas_code(FP_A, &format!("  {FP_B}  ")), sas_code(FP_A, FP_B));
    }

    #[test]
    fn different_peers_generally_differ() {
        // a different peer fingerprint should (overwhelmingly likely) yield a
        // different code — the whole point of an impostor's code not matching.
        let other = "de:ad:be:ef:de:ad:be:ef:de:ad:be:ef:de:ad:be:ef";
        assert_ne!(sas_code(FP_A, FP_B), sas_code(FP_A, other));
    }
}
