//! The 6-digit pairing code ("short authentication string") shown on two computers.
//!
//! Computers found on the network announce a name and a certificate fingerprint, and anyone can
//! announce any name. Before authorizing such a computer, the user compares the code on both
//! screens. Both derive it from the two certificate fingerprints, so it differs if either
//! computer is not talking to the one the user is looking at.
//!
//! This catches picking the wrong computer, and an impostor that has not prepared. It does not
//! stop a determined attacker on the network: the code has only a million values and depends on
//! nothing but the certificates, so the attacker can generate certificates until the codes
//! match. That takes about a million attempts, or a few thousand if it shows a different
//! certificate to each computer, which is a matter of seconds. Preventing it would take a random
//! value that both computers commit to before revealing it. Comparing the full fingerprints does
//! not have this weakness.

use sha2::{Digest, Sha256};

/// Keeps this hash different from any other hash of the same fingerprints.
const SAS_DOMAIN: &[u8] = b"mousehole-sas-v1";

/// Number of decimal digits in a pairing code.
pub const SAS_DIGITS: usize = 6;

/// Number of different pairing codes; a code is always below this.
pub const SAS_MODULUS: u32 = 1_000_000;

/// The pairing code for two certificate fingerprints, as produced by the daemon's
/// `generate_fingerprint`.
///
/// Both computers must arrive at the same code, so the order and letter case of the fingerprints
/// do not matter. Changing the result breaks pairing with other versions of Mousehole.
pub fn sas_code(fingerprint_a: &str, fingerprint_b: &str) -> String {
    let a = fingerprint_a.trim().to_ascii_lowercase();
    let b = fingerprint_b.trim().to_ascii_lowercase();
    let (first, second) = if a <= b { (a, b) } else { (b, a) };

    let mut hasher = Sha256::new();
    hasher.update(SAS_DOMAIN);
    hasher.update(first.as_bytes());
    hasher.update([0x00]);
    hasher.update(second.as_bytes());
    let digest = hasher.finalize();

    format!("{:0width$}", truncated_code(&digest), width = SAS_DIGITS)
}

/// Reduces the first 20 bits of a digest to a pairing code. 2^20 is slightly more than a
/// million, so the lowest 48,576 codes are twice as likely as the others.
fn truncated_code(digest: &[u8]) -> u32 {
    let top24 = u32::from_be_bytes([0, digest[0], digest[1], digest[2]]);
    (top24 >> 4) % SAS_MODULUS
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP_A: &str = "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99";
    const FP_B: &str = "11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00";

    /// Two computers may run different versions, so the result must never change.
    #[test]
    fn code_is_the_same_in_every_version() {
        assert_eq!(sas_code(FP_A, FP_B), "553140");
    }

    #[test]
    fn order_case_and_whitespace_do_not_matter() {
        let code = sas_code(FP_A, FP_B);
        assert_eq!(sas_code(FP_B, FP_A), code);
        assert_eq!(sas_code(&FP_A.to_ascii_uppercase(), FP_B), code);
        assert_eq!(sas_code(FP_A, &format!("  {FP_B}  ")), code);
    }

    #[test]
    fn another_peer_has_another_code() {
        let other = "de:ad:be:ef:de:ad:be:ef:de:ad:be:ef:de:ad:be:ef";
        assert_ne!(sas_code(FP_A, FP_B), sas_code(FP_A, other));
    }
}
