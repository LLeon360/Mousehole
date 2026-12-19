//! The `text/uri-list` format (RFC 2483) for lists of local files.

use std::path::{Path, PathBuf};

/// One `file://` URI per line. Every line ends with CRLF, including the last one.
pub fn encode(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| format!("{}\r\n", path_to_uri(path)))
        .collect()
}

/// The paths of all `file://` URIs in a list. Comments and other URIs are skipped.
pub fn parse(list: &str) -> Vec<PathBuf> {
    list.lines()
        .map(str::trim)
        .filter_map(uri_to_path)
        .collect()
}

fn path_to_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    // a host name may come before the path, as in `file://localhost/tmp`
    let rest = uri.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    Some(path_from_bytes(percent_decode(path)))
}

/// Invalid escape sequences are kept as they are.
fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = match bytes[i..] {
            [b'%', high, low, ..] => hex_digit(high).zip(hex_digit(low)),
            _ => None,
        };
        match escaped {
            Some((high, low)) => {
                decoded.push((high << 4) | low);
                i += 3;
            }
            None => {
                decoded.push(bytes[i]);
                i += 1;
            }
        }
    }
    decoded
}

fn hex_digit(byte: u8) -> Option<u8> {
    char::from(byte).to_digit(16).map(|digit| digit as u8)
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}

/// Only for the tests, which also run on Windows.
#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_paths_can_be_parsed_again() {
        let paths = [
            PathBuf::from("/tmp/a.txt"),
            PathBuf::from("/tmp/my file (1).txt"),
        ];
        let list = encode(&paths);
        assert_eq!(
            list,
            "file:///tmp/a.txt\r\nfile:///tmp/my%20file%20%281%29.txt\r\n"
        );
        assert_eq!(parse(&list), paths);
    }

    #[cfg(unix)]
    #[test]
    fn path_that_is_not_utf8_is_preserved() {
        let path = path_from_bytes(b"/tmp/caf\xe9".to_vec());
        assert_eq!(path_to_uri(&path), "file:///tmp/caf%E9");
        assert_eq!(uri_to_path("file:///tmp/caf%E9"), Some(path));
    }

    #[test]
    fn other_lines_are_skipped() {
        let list = "# comment\r\n\
                    file:///tmp/a.txt\r\n\
                    \r\n\
                    https://example.com/x\r\n\
                    file://localhost/tmp/b.bin\r\n";
        let expected = [PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.bin")];
        assert_eq!(parse(list), expected);
    }

    #[test]
    fn invalid_escapes_are_kept() {
        assert_eq!(percent_decode("a%20b"), b"a b");
        assert_eq!(percent_decode("%2"), b"%2");
        assert_eq!(percent_decode("%zz"), b"%zz");
    }
}
