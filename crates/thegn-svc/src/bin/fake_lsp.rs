//! A minimal fake language server for tests: speaks just enough LSP base
//! protocol over stdio to exercise `LspClient` (and the host's live wiring)
//! end-to-end with no real server installed. It answers `initialize` (and
//! immediately pushes one `publishDiagnostics`), and returns canned results for
//! the request methods the client wraps.
//!
//! Deliberately self-contained — it depends only on `serde_json`, not the
//! `thegn-svc` lib, so the binary stays tiny and spawns fast (a heavyweight
//! debug binary made the e2e cold-start flaky). The framing is re-implemented
//! inline; `thegn_svc::lsp::framing` has the canonical, unit-tested copy.

use std::io::{Read, Write, stdin, stdout};

use serde_json::{Value, json};

const MAX_FRAME_LENGTH: usize = 16 * 1024 * 1024;

/// Upper bound on a single frame's header block before it is treated as junk.
const MAX_HEADER_LENGTH: usize = 64 * 1024;

#[derive(Debug)]
struct Flags {
    no_hover: bool,
    clear: bool,
    deep_symbols: bool,
    echo_open: bool,
    flood: usize,
}

impl Flags {
    fn from_args(args: &[String]) -> Self {
        let flood = args
            .iter()
            .skip_while(|arg| arg.as_str() != "--flood")
            .nth(1)
            .and_then(|value| value.as_str().parse::<usize>().ok())
            .unwrap_or(0);
        Self {
            no_hover: args.iter().any(|arg| arg.as_str() == "--no-hover"),
            clear: args.iter().any(|arg| arg.as_str() == "--clear"),
            deep_symbols: args.iter().any(|arg| arg.as_str() == "--deep-symbols"),
            echo_open: args.iter().any(|arg| arg.as_str() == "--echo-open"),
            flood,
        }
    }
}

fn frame(body: &str) -> Vec<u8> {
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body.as_bytes());
    out
}

fn send(out: &mut impl Write, body: &Value) {
    let _ = out.write_all(&frame(&body.to_string())); // best-effort: fake server; peer may be gone
    let _ = out.flush(); // best-effort: fake server; peer may be gone
}

fn reply(out: &mut impl Write, id: &Value, result: Value) {
    send(
        out,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    );
}

fn reply_to_unhandled(out: &mut impl Write, msg: &Value) {
    // JSON-RPC responses also carry an id, but omit method. They are not
    // requests and must not receive a response of their own.
    if msg.get("method").and_then(Value::as_str).is_none() {
        return;
    }
    if let Some(id) = msg.get("id") {
        reply(out, id, Value::Null);
    }
}

fn deep_symbol_result() -> Value {
    let mut symbol = json!({
        "name": "leaf",
        "kind": 12,
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }
    });
    for index in 0..=64 {
        symbol = json!({
            "name": format!("deep{index}"),
            "kind": 12,
            "range": { "start": { "line": index, "character": 0 }, "end": { "line": index, "character": 0 } },
            "children": [symbol]
        });
    }
    json!([symbol])
}

/// Pull the next complete message body out of `buf`, draining it. A header
/// block with no usable `Content-Length` is dropped (not left at the head of
/// the buffer, where it would wedge every later message). A header longer than
/// `MAX_HEADER_LENGTH` is discarded through its terminating separator, with
/// `discarding_header` carrying that discard state across reads.
fn next_message(buf: &mut Vec<u8>, discarding_header: &mut bool) -> Option<String> {
    loop {
        if *discarding_header {
            match buf.windows(4).position(|w| w == b"\r\n\r\n") {
                Some(sep) => {
                    buf.drain(..sep + 4);
                    *discarding_header = false;
                    continue;
                }
                None => {
                    let keep = buf.len().saturating_sub(3);
                    buf.drain(..keep);
                    return None;
                }
            }
        }
        let sep = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
            Some(sep) => sep,
            None => {
                // A separator may straddle this read boundary, so a valid
                // at-limit header can still be missing up to three of its bytes.
                if buf.len() > MAX_HEADER_LENGTH + 3 {
                    *discarding_header = true;
                    let keep = buf.len().saturating_sub(3);
                    buf.drain(..keep);
                }
                return None;
            }
        };
        let start = sep + 4;
        if sep > MAX_HEADER_LENGTH {
            buf.drain(..start);
            continue;
        }
        let len: Option<usize> = std::str::from_utf8(&buf[..sep]).ok().and_then(|header| {
            header.split("\r\n").find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
        });
        let Some(len) = len else {
            buf.drain(..start);
            continue;
        };
        let Some(end) = start.checked_add(len).filter(|_| len <= MAX_FRAME_LENGTH) else {
            buf.drain(..start);
            continue;
        };
        if buf.len() < end {
            return None;
        }
        let body = String::from_utf8_lossy(&buf[start..end]).into_owned();
        buf.drain(..end);
        return Some(body);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let flags = Flags::from_args(&args);
    let mut buf: Vec<u8> = Vec::new();
    let mut discarding_header = false;
    let mut input = stdin().lock();
    let mut out = stdout().lock();
    let mut chunk = [0u8; 4096];

    'serve: loop {
        let n = match input.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);

        while let Some(body) = next_message(&mut buf, &mut discarding_header) {
            let Ok(msg) = serde_json::from_str::<Value>(&body) else {
                continue;
            };
            let id = msg.get("id").cloned();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");

            match method {
                "initialize" => {
                    // Declare the capabilities we actually answer, so the client's
                    // negotiation gate lets these requests through. The `--no-hover`
                    // argv flag omits `hoverProvider` to exercise the gate's negative
                    // path (an argv flag, not an env var, so parallel tests can't leak
                    // it into one another's child).
                    let mut caps = json!({
                        "documentSymbolProvider": true,
                        "workspaceSymbolProvider": true,
                        "definitionProvider": true,
                        "referencesProvider": true,
                        "hoverProvider": true,
                    });
                    if flags.no_hover {
                        caps.as_object_mut().unwrap().remove("hoverProvider");
                    }
                    // `--flood N`: publish N unique documents BEFORE the
                    // initialize reply, so a client's `initialize()` returning
                    // proves every flood notification was already dispatched.
                    for index in 0..flags.flood {
                        send(
                            &mut out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "textDocument/publishDiagnostics",
                                "params": {
                                    "uri": format!("file:///proj/flood/{index}.rs"),
                                    "diagnostics": [{
                                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                                        "severity": 2,
                                        "message": format!("flood {index}")
                                    }]
                                }
                            }),
                        );
                    }
                    reply(
                        &mut out,
                        &id.unwrap_or(Value::Null),
                        json!({ "capabilities": caps }),
                    );
                    // Push a diagnostic so the client's notification path is exercised.
                    send(
                        &mut out,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/publishDiagnostics",
                            "params": {
                                "uri": "file:///proj/src/lib.rs",
                                "diagnostics": [{
                                    "range": { "start": { "line": 2, "character": 4 },
                                               "end": { "line": 2, "character": 9 } },
                                    "severity": 1,
                                    "message": "fake error",
                                    "source": "fake-lsp",
                                    "code": "F001"
                                }]
                            }
                        }),
                    );
                    // `--clear`: then clear the same document (a complete,
                    // empty publication that must supersede the update).
                    if flags.clear {
                        send(
                            &mut out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "textDocument/publishDiagnostics",
                                "params": { "uri": "file:///proj/src/lib.rs", "diagnostics": [] }
                            }),
                        );
                    }
                }
                "textDocument/documentSymbol" => reply(
                    &mut out,
                    &id.unwrap_or(Value::Null),
                    // A name no tree-sitter parse of the fixture would produce, so
                    // a test seeing it knows the result came from the server.
                    if flags.deep_symbols {
                        deep_symbol_result()
                    } else {
                        json!([{
                            "name": "lspProbe", "kind": 12,
                            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 2, "character": 0 } },
                            "selectionRange": { "start": { "line": 0, "character": 3 }, "end": { "line": 0, "character": 8 } }
                        }])
                    },
                ),
                "workspace/symbol" => reply(
                    &mut out,
                    &id.unwrap_or(Value::Null),
                    json!([{
                        "name": "lspProbe", "kind": 12,
                        "location": { "uri": "file:///proj/src/lib.rs",
                            "range": { "start": { "line": 0, "character": 3 }, "end": { "line": 0, "character": 8 } } }
                    }]),
                ),
                "textDocument/definition" => reply(
                    &mut out,
                    &id.unwrap_or(Value::Null),
                    json!({ "uri": "file:///proj/src/lib.rs",
                        "range": { "start": { "line": 0, "character": 3 }, "end": { "line": 0, "character": 8 } } }),
                ),
                "textDocument/references" => reply(
                    &mut out,
                    &id.unwrap_or(Value::Null),
                    json!([
                        { "uri": "file:///proj/src/lib.rs",
                          "range": { "start": { "line": 5, "character": 4 }, "end": { "line": 5, "character": 9 } } },
                        { "uri": "file:///proj/src/main.rs",
                          "range": { "start": { "line": 9, "character": 8 }, "end": { "line": 9, "character": 13 } } }
                    ]),
                ),
                "textDocument/hover" => reply(
                    &mut out,
                    &id.unwrap_or(Value::Null),
                    json!({ "contents": { "kind": "markdown", "value": "fn greet() -> u8" } }),
                ),
                // `--echo-open`: answer didOpen with a diagnostic carrying the
                // received text length, proving a large document arrived whole.
                "textDocument/didOpen" if flags.echo_open => {
                    let doc = msg.get("params").and_then(|p| p.get("textDocument"));
                    let uri = doc
                        .and_then(|d| d.get("uri"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let len = doc
                        .and_then(|d| d.get("text"))
                        .and_then(Value::as_str)
                        .map_or(0, str::len);
                    send(
                        &mut out,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/publishDiagnostics",
                            "params": { "uri": uri, "diagnostics": [{
                                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                                "message": format!("opened {len}")
                            }]}
                        }),
                    );
                }
                "shutdown" => reply(&mut out, &id.unwrap_or(Value::Null), Value::Null),
                "exit" => break 'serve,
                _ => reply_to_unhandled(&mut out, &msg),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_without_method_is_not_replied_to() {
        let response = json!({ "jsonrpc": "2.0", "id": 7, "result": Value::Null });
        let mut output = Vec::new();

        reply_to_unhandled(&mut output, &response);

        assert!(output.is_empty());
    }

    #[test]
    fn unhandled_request_with_method_gets_null_response() {
        let request = json!({ "jsonrpc": "2.0", "id": 7, "method": "unknown" });
        let mut output = Vec::new();

        reply_to_unhandled(&mut output, &request);

        let frame = String::from_utf8(output).expect("response frame is UTF-8");
        let (_, body) = frame
            .split_once("\r\n\r\n")
            .expect("response has a content-length header");
        let response: Value = serde_json::from_str(body).expect("response body is JSON");
        assert_eq!(response["id"], 7);
        assert_eq!(response["result"], Value::Null);
    }

    #[test]
    fn headerless_frame_does_not_wedge_later_messages() {
        let mut buf = b"X-Junk: 1\r\n\r\nContent-Length: 2\r\n\r\n{}".to_vec();
        let mut discarding_header = false;
        assert_eq!(
            next_message(&mut buf, &mut discarding_header).as_deref(),
            Some("{}")
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn unterminated_header_is_discarded_without_unbounded_growth() {
        let mut buf = vec![b'X'; MAX_HEADER_LENGTH + 4];
        let mut discarding_header = false;
        assert!(next_message(&mut buf, &mut discarding_header).is_none());
        assert!(discarding_header);
        assert!(buf.len() <= 3);
        buf.extend_from_slice(&[b'X'; 4096]);
        assert!(next_message(&mut buf, &mut discarding_header).is_none());
        assert!(buf.len() <= 3);
    }

    #[test]
    fn at_limit_header_with_split_separator_is_accepted() {
        let mut buf = b"Content-Length: 2\r\nX-Pad: ".to_vec();
        buf.resize(MAX_HEADER_LENGTH, b'X');
        let mut discarding_header = false;
        assert!(next_message(&mut buf, &mut discarding_header).is_none());
        assert_eq!(buf.len(), MAX_HEADER_LENGTH);
        for byte in b"\r\n\r\n{}" {
            buf.push(*byte);
            let message = next_message(&mut buf, &mut discarding_header);
            if *byte == b'}' {
                assert_eq!(message.as_deref(), Some("{}"));
            } else {
                assert!(message.is_none());
            }
        }
        assert!(buf.is_empty());
        assert!(!discarding_header);
    }

    #[test]
    fn overlong_header_with_valid_looking_tail_is_discarded() {
        let mut buf = Vec::new();
        let mut discarding_header = false;
        for _ in 0..17 {
            buf.extend_from_slice(&[b'X'; 4096]);
            assert!(next_message(&mut buf, &mut discarding_header).is_none());
        }
        assert!(discarding_header);
        buf.extend_from_slice(b"Content-Length: 2\r\n\r\n{}");
        assert!(next_message(&mut buf, &mut discarding_header).is_none());
        assert!(!discarding_header);
        assert_eq!(buf.as_slice(), b"{}");
    }

    #[test]
    fn oversized_frame_does_not_wedge_later_messages() {
        let mut buf = format!(
            "Content-Length: {}\r\n\r\nContent-Length: 2\r\n\r\n{{}}",
            usize::MAX
        )
        .into_bytes();
        let mut discarding_header = false;
        assert_eq!(
            next_message(&mut buf, &mut discarding_header).as_deref(),
            Some("{}")
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn unterminated_oversized_header_does_not_grow_unbounded() {
        let mut buf = vec![b'x'; MAX_HEADER_LENGTH + 4];
        let mut discarding_header = false;
        assert_eq!(next_message(&mut buf, &mut discarding_header), None);
        assert!(discarding_header);
        assert_eq!(buf.len(), 3);

        buf.extend_from_slice(b"\r\n\r\nContent-Length: 2\r\n\r\n{}");
        assert_eq!(
            next_message(&mut buf, &mut discarding_header).as_deref(),
            Some("{}")
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn flags_parse_command_line_once_per_session() {
        let args: Vec<String> = [
            "fake_lsp",
            "--no-hover",
            "--flood",
            "42",
            "--deep-symbols",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let flags = Flags::from_args(&args);
        assert!(flags.no_hover);
        assert_eq!(flags.flood, 42);
        assert!(flags.deep_symbols);
        assert!(!flags.clear);
        assert!(!flags.echo_open);
    }

    #[test]
    fn serve_loop_does_not_reparse_process_args_per_message() {
        let production = include_str!("fake_lsp.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production section precedes tests");
        assert_eq!(production.matches("std::env::args").count(), 1);
    }
}
