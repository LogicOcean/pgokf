// SPDX-License-Identifier: AGPL-3.0-only
//! Pure RFC 3986 percent-encoding helpers shared by service clients,
//! graph/concept href builders, and Askama template filters.

use std::fmt::Write as _;

/// Percent-encode a query-string value (RFC 3986 unreserved characters
/// pass through; everything else, including `/`, is encoded).
#[must_use]
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Percent-decode a query-string value (`+` decodes as a space, as in
/// form encoding). Invalid escapes pass through unchanged.
#[must_use]
pub fn percent_decode(value: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(hi * 16 + lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Encode a concept id for a path: each `/`-separated segment is
/// percent-encoded, the separators are kept.
#[must_use]
pub fn encode_path(value: &str) -> String {
    value
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encode_and_decode_round_trip_reserved_characters() {
        // Arrange
        let raw = "runbooks/db failover?a=1&b=2#top";

        // Act
        let encoded = percent_encode(raw);
        let decoded = percent_decode(&encoded);

        // Assert
        assert_eq!(encoded, "runbooks%2Fdb%20failover%3Fa%3D1%26b%3D2%23top");
        assert_eq!(decoded, raw);
        assert_eq!(percent_decode("a+b%ZZ"), "a b%ZZ");
    }

    #[test]
    fn encode_path_preserves_slashes_while_encoding_segments() {
        // Arrange / Act / Assert
        assert_eq!(encode_path("docs/my guide/v1#2"), "docs/my%20guide/v1%232");
    }
}
