//! Minimal HTTP/1.1 framing for a byte-stream transport (unix socket, TCP).
//!
//! One request per connection with `Connection: close`, so a response is
//! everything up to EOF. The control API is the only peer, so this handles
//! exactly what it sends: a status line, headers, and a body that is either
//! `Content-Length`-delimited, chunked, or read to EOF. Pure, so it is unit
//! tested without a socket.

use crate::error::ClientError;
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::HttpRequest;
use crate::transport::HttpResponse;

/// Serialize `req` for `host`, with an optional bearer token.
#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
pub(crate) fn encode_request(
    req: &HttpRequest,
    host: &str,
    token: Option<&str>,
) -> Result<Vec<u8>, ClientError> {
    if req.path.bytes().any(|b| matches!(b, b'\r' | b'\n')) {
        return Err(ClientError::InvalidResponse(
            "request path contains CR or LF".into(),
        ));
    }
    if token.is_some_and(|value| value.bytes().any(|b| matches!(b, b'\r' | b'\n'))) {
        return Err(ClientError::InvalidCredential("contains CR or LF"));
    }
    if req
        .idempotency_key
        .as_ref()
        .is_some_and(|value| value.bytes().any(|b| !b.is_ascii_graphic()))
    {
        return Err(ClientError::InvalidRequestOption(
            "idempotency key must contain printable ASCII",
        ));
    }
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: application/json\r\n",
        req.method, req.path
    );
    if let Some(token) = token {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(key) = &req.idempotency_key {
        head.push_str(&format!("Idempotency-Key: {key}\r\n"));
    }
    let body = req.body.as_deref().unwrap_or_default();
    if req.body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
fn invalid(msg: impl Into<String>) -> ClientError {
    ClientError::InvalidResponse(msg.into())
}

/// Parse a complete response (everything read until EOF).
#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
pub(crate) fn decode_response(raw: &[u8]) -> Result<HttpResponse, ClientError> {
    parse_response(raw).map(|(response, _)| response)
}

/// Parse what arrived before the stream failed, when the response's own framing
/// proves that nothing is missing. `None` for a truncated response, and for one
/// delimited by the close: without a clean EOF its end is unknown.
#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
pub(crate) fn decode_framed_response(raw: &[u8]) -> Option<HttpResponse> {
    match parse_response(raw) {
        Ok((response, true)) => Some(response),
        _ => None,
    }
}

/// The response in `raw`, and whether its framing (rather than EOF) ends it.
#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
fn parse_response(raw: &[u8]) -> Result<(HttpResponse, bool), ClientError> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| invalid("response ended before its headers did"))?;
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|_| invalid("response headers are not UTF-8"))?;
    let rest = &raw[split + 4..];
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(invalid(format!("not an HTTP/1 response: {status_line:?}")));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid(format!("bad status line {status_line:?}")))?;
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(invalid(format!("malformed header {line:?}")));
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| invalid(format!("bad content-length {value:?}")))?,
            );
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("chunked"));
        }
    }
    let body = if chunked {
        decode_chunked(rest)?
    } else if let Some(length) = length {
        if rest.len() < length {
            return Err(invalid(format!(
                "body truncated: expected {length} bytes, got {}",
                rest.len()
            )));
        }
        rest[..length].to_vec()
    } else {
        rest.to_vec()
    };
    // 204 and 304 never have a body, so their headers are the whole message.
    let framed = chunked || length.is_some() || matches!(status, 204 | 304);
    Ok((HttpResponse { status, body }, framed))
}

#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
fn decode_chunked(rest: &[u8]) -> Result<Vec<u8>, ClientError> {
    let mut body = Vec::new();
    read_chunks(rest, &mut body)?;
    Ok(body)
}

/// Append the chunks in `rest` to `body`. On an error `body` holds what could
/// be decoded before it, including the start of a truncated chunk.
#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
fn read_chunks(mut rest: &[u8], body: &mut Vec<u8>) -> Result<(), ClientError> {
    loop {
        let eol = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| invalid("chunk size line truncated"))?;
        let line =
            std::str::from_utf8(&rest[..eol]).map_err(|_| invalid("chunk size not UTF-8"))?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| invalid(format!("bad chunk size {size_text:?}")))?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Ok(());
        }
        let Some(end) = size.checked_add(2).filter(|&end| end <= rest.len()) else {
            body.extend_from_slice(&rest[..size.min(rest.len())]);
            return Err(invalid("chunk truncated"));
        };
        body.extend_from_slice(&rest[..size]);
        rest = &rest[end..];
    }
}

/// The body decoded from the bytes received so far, and whether it is
/// complete. Without a length or chunked framing only EOF completes it.
#[cfg(not(target_arch = "wasm32"))] // byte-stream framing: the browser uses fetch
pub(crate) fn partial_body(raw: &[u8], length: Option<usize>, chunked: bool) -> (Vec<u8>, bool) {
    if chunked {
        let mut body = Vec::new();
        let complete = read_chunks(raw, &mut body).is_ok();
        (body, complete)
    } else if let Some(length) = length {
        (raw[..length.min(raw.len())].to_vec(), raw.len() >= length)
    } else {
        (raw.to_vec(), false)
    }
}

/// Turn a non-2xx response into [`ClientError::Http`] with the daemon's
/// message and stable error code when the body carries them.
pub(crate) fn error_for(resp: &HttpResponse) -> ClientError {
    // A body that is not the daemon's error envelope is reported verbatim below.
    let (message, code) = match serde_json::from_slice::<crate::dto::ErrorBody>(&resp.body) {
        Ok(body) => (body.error, body.code),
        Err(_) => (None, None),
    };
    ClientError::Http {
        status: resp.status,
        code,
        message: message.unwrap_or_else(|| String::from_utf8_lossy(&resp.body).trim().to_string()),
    }
}

/// Percent-encode one path segment or query value.
pub(crate) fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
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
    use crate::transport::HttpRequest;

    #[test]
    fn request_carries_auth_length_and_body() {
        let req = HttpRequest {
            method: "POST",
            path: "/v1/x?a=1".into(),
            body: Some(b"{}".to_vec()),
            timeout: None,
            idempotency_key: Some("key-1".into()),
        };
        let text = String::from_utf8(encode_request(&req, "h:1", Some("tok")).unwrap()).unwrap();
        assert!(text.starts_with("POST /v1/x?a=1 HTTP/1.1\r\nHost: h:1\r\n"));
        assert!(text.contains("Authorization: Bearer tok\r\n"));
        assert!(text.contains("Idempotency-Key: key-1\r\n"));
        assert!(text.contains("Content-Type: application/json\r\n"));
        assert!(text.ends_with("Content-Length: 2\r\n\r\n{}"));
        let get = HttpRequest {
            method: "GET",
            path: "/v1/sessions".into(),
            body: None,
            timeout: None,
            idempotency_key: None,
        };
        let text = String::from_utf8(encode_request(&get, "localhost", None).unwrap()).unwrap();
        assert!(!text.contains("Authorization"));
        assert!(!text.contains("Content-Type"));
        assert!(text.ends_with("Content-Length: 0\r\n\r\n"));
    }

    #[test]
    fn request_encoding_rejects_crlf_in_token_and_path() {
        let req = HttpRequest {
            method: "GET",
            path: "/v1/sessions".into(),
            body: None,
            timeout: None,
            idempotency_key: None,
        };
        assert!(encode_request(&req, "localhost", Some("safe\r\nX: forged")).is_err());
        let forged_path = HttpRequest {
            method: "GET",
            path: "/v1/sessions\r\nHost: evil".into(),
            body: None,
            timeout: None,
            idempotency_key: None,
        };
        assert!(encode_request(&forged_path, "localhost", None).is_err());
    }

    #[test]
    fn decodes_length_chunked_and_eof_bodies() {
        let r = decode_response(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhiEXTRA").unwrap();
        assert_eq!((r.status, r.body), (200, b"hi".to_vec()));
        let r = decode_response(
            b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!((r.status, r.body), (404, b"abcde".to_vec()));
        let r = decode_response(b"HTTP/1.0 204 No Content\r\nX: y\r\n\r\nrest").unwrap();
        assert_eq!((r.status, r.body), (204, b"rest".to_vec()));
    }

    #[test]
    fn only_a_complete_self_delimited_response_survives_a_failed_read() {
        let complete: [(&[u8], &[u8]); 3] = [
            (b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi", b"hi"),
            (
                b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n",
                b"hi",
            ),
            (b"HTTP/1.1 204 No Content\r\n\r\n", b""),
        ];
        for (raw, body) in complete {
            assert_eq!(decode_framed_response(raw).unwrap().body, body);
        }
        for raw in [
            &b""[..],
            b"HTTP/1.1 200 OK\r\ncontent-le",
            b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nhi",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nhi\r\n",
            b"HTTP/1.1 200 OK\r\n\r\nhi",
        ] {
            assert!(
                decode_framed_response(raw).is_none(),
                "{:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[test]
    fn rejects_malformed_responses() {
        for raw in [
            &b"HTTP/1.1 200 OK\r\n"[..],
            b"SPDY 200 OK\r\n\r\n",
            b"HTTP/1.1 abc OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nnocolon\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: x\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nshort",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nab",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n\xff\r\n",
            b"HTTP/1.1 \xff\r\n\r\n",
        ] {
            assert!(
                matches!(decode_response(raw), Err(ClientError::InvalidResponse(_))),
                "{:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_partial_body_says_whether_it_is_complete() {
        let part = |raw: &[u8], length, chunked| {
            let (body, complete) = partial_body(raw, length, chunked);
            (String::from_utf8(body).unwrap(), complete)
        };
        assert_eq!(part(b"hi", Some(4), false), ("hi".into(), false));
        assert_eq!(part(b"hiyaEXTRA", Some(4), false), ("hiya".into(), true));
        assert_eq!(part(b"", Some(0), false), (String::new(), true));
        assert_eq!(part(b"hi", None, false), ("hi".into(), false));
        assert_eq!(
            part(b"2\r\nhi\r\n4\r\ny", None, true),
            ("hiy".into(), false)
        );
        assert_eq!(
            part(b"2\r\nhi\r\n0\r\n\r\n", None, true),
            ("hi".into(), true)
        );
    }

    #[test]
    fn oversized_chunk_size_is_rejected_not_panicking() {
        let raw = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n0\r\n\r\n";
        assert!(matches!(
            decode_response(raw),
            Err(ClientError::InvalidResponse(_))
        ));
    }

    #[test]
    fn errors_carry_the_daemon_envelope_or_the_raw_body() {
        let e = error_for(&HttpResponse {
            status: 404,
            body: br#"{"error":"no such session","code":"not_found"}"#.to_vec(),
        });
        assert_eq!(
            e,
            ClientError::Http {
                status: 404,
                code: Some("not_found".into()),
                message: "no such session".into()
            }
        );
        let e = error_for(&HttpResponse {
            status: 502,
            body: b" bad gateway \n".to_vec(),
        });
        assert_eq!(
            e,
            ClientError::Http {
                status: 502,
                code: None,
                message: "bad gateway".into()
            }
        );
    }

    #[test]
    fn escapes_reserved_bytes() {
        assert_eq!(escape("a b/c?d&é"), "a%20b%2Fc%3Fd%26%C3%A9");
        assert_eq!(escape("s-1_x.y~"), "s-1_x.y~");
    }
}
