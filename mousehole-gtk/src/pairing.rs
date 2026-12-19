//! SAS pairing-code presentation helpers.
//!
//! The shared [`sas_code`](mousehole_ipc::sas::sas_code) is displayed with a
//! number-matching UX (Microsoft-Authenticator style): the initiator shows the
//! single genuine code, and the responder must pick it out of three. Forcing
//! an active selection defeats the click-through habituation of a plain
//! "do these match? [Confirm]" prompt, under which a careless user approves a
//! MITM almost every time.

use gtk::glib;
use mousehole_ipc::sas::{SAS_DIGITS, SAS_MODULUS};

fn random_code() -> String {
    let n = glib::random_int_range(0, SAS_MODULUS as i32) as u32;
    format!("{n:0width$}", width = SAS_DIGITS)
}

/// Build the three candidate codes shown on the responder: the genuine SAS code
/// plus two locally-generated random decoys, in a random order.
///
/// Decoys are distinct from the genuine code and from each other, so there is
/// always exactly one correct choice. They are full-entropy 6-digit values: the
/// decoys exist only to defeat click-through habituation, they are *not* the
/// security — that comes from the SAS entropy and the mandatory "none of these
/// match" abort the caller must also offer.
pub fn candidate_codes(genuine: &str) -> Vec<String> {
    let mut codes = vec![genuine.to_owned()];
    while codes.len() < 3 {
        let candidate = random_code();
        if !codes.contains(&candidate) {
            codes.push(candidate);
        }
    }
    // Fisher–Yates shuffle so the genuine code isn't always in the first slot.
    for i in (1..codes.len()).rev() {
        let j = glib::random_int_range(0, (i + 1) as i32) as usize;
        codes.swap(i, j);
    }
    codes
}

/// Format a SAS code for display by grouping it into two halves separated by a
/// space (e.g. `"863398"` -> `"863 398"`), the way consumer device-login codes
/// are shown. This is purely cosmetic: the underlying value and its full
/// entropy are unchanged, and code comparison always uses the raw string.
pub fn display_code(code: &str) -> String {
    if code.len() == SAS_DIGITS {
        let (lo, hi) = code.split_at(SAS_DIGITS / 2);
        format!("{lo} {hi}")
    } else {
        code.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENUINE: &str = "418236";

    #[test]
    fn display_code_groups_into_halves() {
        assert_eq!(display_code("863398"), "863 398");
        assert_eq!(
            display_code(&display_code("863398").replace(' ', "")),
            "863 398"
        );
    }

    #[test]
    fn display_code_leaves_comparison_value_intact() {
        // the grouped form must never be used for matching; stripping the space
        // recovers the exact raw code.
        let raw = "287952";
        assert_eq!(display_code(raw).replace(' ', ""), raw);
    }

    #[test]
    fn always_three_distinct_candidates_including_genuine() {
        for _ in 0..1000 {
            let codes = candidate_codes(GENUINE);
            assert_eq!(codes.len(), 3);
            assert!(codes.contains(&GENUINE.to_owned()));
            // all distinct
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
        // over many draws the genuine code must land in every slot at least
        // once — guards against an accidental fixed position that would leak
        // which candidate is correct.
        let mut seen = [false; 3];
        for _ in 0..2000 {
            let codes = candidate_codes(GENUINE);
            let idx = codes.iter().position(|c| c == GENUINE).unwrap();
            seen[idx] = true;
        }
        assert_eq!(seen, [true, true, true]);
    }
}
