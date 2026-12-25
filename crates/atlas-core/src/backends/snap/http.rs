//! Minimal HTTP/1.1 client for snapd's Unix socket.
//!
//! Each request uses its own connection (`Connection: close`), so the response
//! ends at EOF. Bodies may be sent with `Content-Length` or chunked encoding.

use std::io;
use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::error::{AtlasError, Result};
use crate::model::PackageFormat;

/// A raw HTTP response.
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Sends one request to the Unix socket at `socket`.
/// `allow_interaction` lets snapd ask for authorization through polkit.
pub async fn request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    allow_interaction: bool,
) -> Result<Response> {
    let mut stream = UnixStream::connect(socket)
        .await
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                AtlasError::BackendUnavailable(PackageFormat::Snap)
            }
            _ => AtlasError::io(socket, e),
        })?;

    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if allow_interaction {
        head.push_str("X-Allow-Interaction: true\r\n");
    }
    if let Some(body) = body {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    let io_err = |e| AtlasError::io(socket, e);
    stream.write_all(head.as_bytes()).await.map_err(io_err)?;
    if let Some(body) = body {
        stream.write_all(body).await.map_err(io_err)?;
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.map_err(io_err)?;
    parse_response(&raw)
}

fn malformed(what: &str) -> AtlasError {
    AtlasError::Backend {
        format: PackageFormat::Snap,
        message: format!("malformed HTTP response from snapd: {what}"),
    }
}

/// Parses a complete HTTP/1.1 response.
pub fn parse_response(raw: &[u8]) -> Result<Response> {
    let split = find(raw, b"\r\n\r\n").ok_or_else(|| malformed("missing header terminator"))?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| malformed("non-UTF-8 headers"))?;
    let body = &raw[split + 4..];

    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| malformed("bad status line"))?;

    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.eq_ignore_ascii_case("chunked");
        } else if name.eq_ignore_ascii_case("content-length") {
            length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| malformed("bad Content-Length"))?,
            );
        }
    }

    let body = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = length {
        body.get(..length)
            .ok_or_else(|| malformed("truncated body"))?
            .to_vec()
    } else {
        body.to_vec()
    };
    Ok(Response { status, body })
}

/// Decodes a chunked transfer-encoded body.
fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    loop {
        let line_end = find(data, b"\r\n").ok_or_else(|| malformed("truncated chunk header"))?;
        let header =
            std::str::from_utf8(&data[..line_end]).map_err(|_| malformed("bad chunk header"))?;
        let size_hex = header.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| malformed("bad chunk size"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        let chunk = data
            .get(..size)
            .ok_or_else(|| malformed("truncated chunk"))?;
        out.extend_from_slice(chunk);
        data = data.get(size + 2..).unwrap_or_default();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Percent-encodes a query string value.
pub fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_length_body() {
        let raw = b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 4\r\n\r\n{}xx";
        assert_eq!(
            parse_response(raw).unwrap(),
            Response {
                status: 404,
                body: b"{}xx".to_vec()
            }
        );
    }

    #[test]
    fn chunked_body() {
        let raw = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n7;ext=1\r\n, world\r\n0\r\n\r\n";
        let response = parse_response(raw).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"hello, world");
    }

    #[test]
    fn body_until_eof_without_length() {
        let raw = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc";
        assert_eq!(parse_response(raw).unwrap().body, b"abc");
    }

    #[test]
    fn malformed_responses() {
        assert!(parse_response(b"garbage").is_err());
        assert!(parse_response(b"HTTP/1.1 OK\r\n\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc").is_err());
        assert!(
            parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err()
        );
    }

    #[test]
    fn query_encoding() {
        assert_eq!(encode_query("vs code&x=1"), "vs%20code%26x%3D1");
        assert_eq!(encode_query("ünlü"), "%C3%BCnl%C3%BC");
    }
}
