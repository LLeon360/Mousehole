/// Brings a certificate fingerprint that a user entered into the form the daemon compares with:
/// lower case, with colons. Other tools print it in upper case or without colons. Returns `None`
/// if the text is not a SHA-256 fingerprint.
pub fn parse_fingerprint(text: &str) -> Option<String> {
    let digits: String = text.trim().split(':').collect();
    if digits.len() != 64 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digits = digits.to_ascii_lowercase();
    let bytes: Vec<&str> = (0..64).step_by(2).map(|i| &digits[i..i + 2]).collect();
    Some(bytes.join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_forms_other_tools_print() {
        let expected = vec!["ab"; 32].join(":");
        for text in [&expected, &expected.to_uppercase(), &"AB".repeat(32)] {
            assert_eq!(parse_fingerprint(text).as_ref(), Some(&expected));
        }
        assert_eq!(parse_fingerprint(&format!(" {expected}\n")), Some(expected));
        for text in [
            "",
            "ab:cd",
            &"ab".repeat(33),
            &"xy".repeat(32),
            &"ü".repeat(32),
        ] {
            assert_eq!(parse_fingerprint(text), None);
        }
    }
}
