//! Pairing codes as shown to the user.
//!
//! The computer that starts pairing shows the [`sas_code`](mousehole_ipc::sas::sas_code)
//! of both certificates. The other one has to pick it out of three, because people tend
//! to confirm a plain "do these codes match?" without comparing them.

use gtk::glib;
use mousehole_ipc::sas::{SAS_DIGITS, SAS_MODULUS};

fn random_code() -> String {
    let n = glib::random_int_range(0, SAS_MODULUS as i32) as u32;
    format!("{n:0width$}", width = SAS_DIGITS)
}

/// The genuine code and two different random ones, in random order.
///
/// The caller must also offer "none of these match". If someone impersonates the other
/// computer, the code it shows is not among the three, and a user who had to pick one
/// would authorize the impersonator with a chance of one in three.
pub fn candidate_codes(genuine: &str) -> Vec<String> {
    let mut codes = vec![genuine.to_owned()];
    while codes.len() < 3 {
        let candidate = random_code();
        if !codes.contains(&candidate) {
            codes.push(candidate);
        }
    }
    // Fisher-Yates shuffle
    for i in (1..codes.len()).rev() {
        let j = glib::random_int_range(0, (i + 1) as i32) as usize;
        codes.swap(i, j);
    }
    codes
}

/// A code with a space in the middle, such as `863 398`. For display only; compare the
/// code itself.
pub fn display_code(code: &str) -> String {
    if code.len() == SAS_DIGITS {
        let (lo, hi) = code.split_at(SAS_DIGITS / 2);
        format!("{lo} {hi}")
    } else {
        code.to_owned()
    }
}

/// The start of a certificate fingerprint, to tell computers apart in the window. Too short
/// to verify one.
pub fn short_fingerprint(fingerprint: &str) -> String {
    let start: Vec<&str> = fingerprint.split(':').take(4).collect();
    format!("{}…", start.join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENUINE: &str = "418236";

    #[test]
    fn display_code_groups_into_halves() {
        assert_eq!(display_code("863398"), "863 398");
    }

    #[test]
    fn short_fingerprint_keeps_four_groups() {
        assert_eq!(short_fingerprint("bc:05:ab:7a:a4:de"), "bc:05:ab:7a…");
    }

    #[test]
    fn always_three_distinct_candidates_including_genuine() {
        for _ in 0..1000 {
            let codes = candidate_codes(GENUINE);
            assert_eq!(codes.len(), 3);
            assert!(codes.contains(&GENUINE.to_owned()));
            let mut sorted = codes.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), 3, "candidates must be distinct: {codes:?}");
        }
    }

    #[test]
    fn candidates_are_six_digit_codes() {
        for _ in 0..1000 {
            for code in candidate_codes(GENUINE) {
                assert_eq!(code.len(), SAS_DIGITS);
                assert!(code.chars().all(|c| c.is_ascii_digit()));
            }
        }
    }

    #[test]
    fn genuine_is_not_pinned_to_one_slot() {
        // A fixed position would tell the user which code to pick without comparing.
        let mut seen = [false; 3];
        for _ in 0..2000 {
            let codes = candidate_codes(GENUINE);
            let idx = codes.iter().position(|c| c == GENUINE).unwrap();
            seen[idx] = true;
        }
        assert_eq!(seen, [true, true, true]);
    }
}
