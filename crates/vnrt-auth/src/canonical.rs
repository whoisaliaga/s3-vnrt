//! The canonical request and the string to sign.
//!
//! The server does not trust the client's encoding of the path or the query: it
//! percent-decodes what arrived and re-encodes it with the SigV4 rules, so two
//! spellings of the same request (`~` and `%7E`, `%2f` and `%2F`) canonicalize
//! identically, exactly as the client's signer did.

use crate::crypto::sha256_hex;

/// The only signing algorithm this service accepts.
pub const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// Scope terminator of every SigV4 credential.
pub const TERMINATOR: &str = "aws4_request";

/// The query parameter that carries a presigned URL's signature. It is the one
/// parameter left out of the canonical query string.
pub const SIGNATURE_PARAM: &str = "X-Amz-Signature";

/// One request header as it arrived: name and raw value.
pub type Header<'a> = (&'a str, &'a [u8]);

/// What a request looks like to the signer: no body, no transport types.
#[derive(Debug, Clone, Copy)]
pub struct RequestHead<'a> {
    /// HTTP method, such as `GET`.
    pub method: &'a str,
    /// Raw request path as received, still percent-encoded.
    pub path: &'a str,
    /// Raw query string as received, without the `?`; empty when there is none.
    pub query: &'a str,
    /// Every request header, in any order. Names compare case-insensitively.
    pub headers: &'a [Header<'a>],
}

impl RequestHead<'_> {
    /// Every value of the header `name`, in arrival order.
    pub fn header_values(&self, name: &str) -> impl Iterator<Item = &[u8]> {
        self.headers
            .iter()
            .filter(move |(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| *value)
    }

    /// The single value of the header `name` as text, if present and valid UTF-8.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.header_values(name)
            .next()
            .and_then(|value| std::str::from_utf8(value).ok())
    }

    /// Decoded `(name, value)` pairs of the query string.
    pub fn query_pairs(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(name), percent_decode(value))
            })
            .collect()
    }
}

/// Builds the canonical request (SigV4 task 1).
///
/// `signed_headers` is the `SignedHeaders` value exactly as the client sent it;
/// `payload_hash` is the hashed-payload line (`UNSIGNED-PAYLOAD` or hex SHA-256).
/// With `presigned`, the `X-Amz-Signature` parameter is left out of the query.
pub fn canonical_request(
    head: &RequestHead<'_>,
    signed_headers: &str,
    payload_hash: &str,
    presigned: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(head.method.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(canonical_uri(head.path).as_bytes());
    out.push(b'\n');
    out.extend_from_slice(canonical_query(head, presigned).as_bytes());
    out.push(b'\n');
    for name in signed_headers.split(';') {
        out.extend_from_slice(name.as_bytes());
        out.push(b':');
        let mut first = true;
        for value in head.header_values(name) {
            if !first {
                out.push(b',');
            }
            first = false;
            push_trimmed(&mut out, value);
        }
        out.push(b'\n');
    }
    out.push(b'\n');
    out.extend_from_slice(signed_headers.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(payload_hash.as_bytes());
    out
}

/// Builds the string to sign (SigV4 task 2).
///
/// `timestamp` is the `x-amz-date` value and `scope` the credential scope
/// `date/region/service/aws4_request`.
pub fn string_to_sign(timestamp: &str, scope: &str, canonical_request: &[u8]) -> String {
    format!(
        "{ALGORITHM}\n{timestamp}\n{scope}\n{}",
        sha256_hex(canonical_request)
    )
}

/// The canonical URI: the decoded path re-encoded segment by segment.
///
/// S3 does not normalize the path (`.` and `..` and repeated `/` are kept),
/// and encodes it once, not twice.
pub fn canonical_uri(raw_path: &str) -> String {
    if raw_path.is_empty() {
        return "/".to_owned();
    }
    uri_encode(&percent_decode(raw_path), false)
}

/// The canonical query string: decoded, re-encoded, sorted by name then value.
fn canonical_query(head: &RequestHead<'_>, presigned: bool) -> String {
    let mut pairs: Vec<(String, String)> = head
        .query_pairs()
        .into_iter()
        .filter(|(name, _)| !(presigned && name == SIGNATURE_PARAM.as_bytes()))
        .map(|(name, value)| (uri_encode(&name, true), uri_encode(&value, true)))
        .collect();
    pairs.sort();
    let mut out = String::new();
    for (index, (name, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(name);
        out.push('=');
        out.push_str(value);
    }
    out
}

/// Appends a header value with leading and trailing whitespace removed and
/// inner runs of spaces collapsed to one.
fn push_trimmed(out: &mut Vec<u8>, value: &[u8]) {
    let is_space = |byte: &u8| *byte == b' ' || *byte == b'\t';
    let start = value
        .iter()
        .position(|b| !is_space(b))
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|b| !is_space(b))
        .map_or(start, |i| i + 1);
    let mut previous_space = false;
    for byte in &value[start..end] {
        if is_space(byte) {
            if !previous_space {
                out.push(b' ');
            }
            previous_space = true;
        } else {
            out.push(*byte);
            previous_space = false;
        }
    }
}

/// SigV4 URI encoding: every byte except the RFC 3986 unreserved characters is
/// `%XX` with uppercase hex. `/` is kept in paths and encoded in query parts.
pub fn uri_encode(bytes: &[u8], encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (byte == b'/' && !encode_slash)
        {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[usize::from(byte >> 4)] as char);
            out.push(HEX[usize::from(byte & 0x0f)] as char);
        }
    }
    out
}

/// Decodes `%XX` escapes. A `%` not followed by two hex digits is kept as is;
/// `+` is a literal plus, never a space.
pub fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(index + 2).and_then(|b| (*b as char).to_digit(16)),
            )
        {
            out.push(((high << 4) | low) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head<'a>(path: &'a str, query: &'a str, headers: &'a [Header<'a>]) -> RequestHead<'a> {
        RequestHead {
            method: "GET",
            path,
            query,
            headers,
        }
    }

    #[test]
    fn paths_are_decoded_then_encoded_once() {
        assert_eq!(canonical_uri(""), "/");
        assert_eq!(canonical_uri("/"), "/");
        assert_eq!(canonical_uri("/test$file.text"), "/test%24file.text");
        assert_eq!(canonical_uri("/a%20b/c~d%7E"), "/a%20b/c~d~");
        assert_eq!(canonical_uri("/a%2fb"), "/a/b");
        assert_eq!(canonical_uri("/caf%C3%A9"), "/caf%C3%A9");
        assert_eq!(canonical_uri("/100%"), "/100%25");
        assert_eq!(canonical_uri("/a//./b/../c"), "/a//./b/../c");
    }

    #[test]
    fn query_is_sorted_and_reencoded() {
        let request = head("/", "prefix=a%2fb&list-type=2&acl&x=a+b&y=%7e", &[]);
        assert_eq!(
            canonical_query(&request, false),
            "acl=&list-type=2&prefix=a%2Fb&x=a%2Bb&y=~"
        );

        let presigned = head("/", "X-Amz-Signature=abc&X-Amz-Date=1", &[]);
        assert_eq!(canonical_query(&presigned, true), "X-Amz-Date=1");
        assert_eq!(
            canonical_query(&presigned, false),
            "X-Amz-Date=1&X-Amz-Signature=abc"
        );
    }

    #[test]
    fn header_values_are_trimmed_collapsed_and_joined() {
        let headers: &[Header<'_>] = &[
            ("Host", b"example.com"),
            ("x-amz-meta-a", b"  one   two  "),
            ("X-Amz-Meta-A", b"three"),
        ];
        let request = head("/k", "", headers);
        let canonical = canonical_request(&request, "host;x-amz-meta-a", "UNSIGNED-PAYLOAD", false);
        assert_eq!(
            String::from_utf8(canonical).unwrap(),
            "GET\n/k\n\nhost:example.com\nx-amz-meta-a:one two,three\n\nhost;x-amz-meta-a\nUNSIGNED-PAYLOAD"
        );
    }
}
