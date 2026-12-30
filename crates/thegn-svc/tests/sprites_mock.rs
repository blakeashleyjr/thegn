//! Replay mock for the Sprites provider — a tiny **no-dependency** HTTP server
//! seeded with the EXACT responses the live `api.sprites.dev` v1 API returned
//! during development. It exercises `SpritesProvider` for both **request
//! encoding** (method / path / query / body) and **response parsing** against
//! real bytes, deterministically (no token, no network, no cost). The fixtures
//! were captured live; this locks in the corrections found there (fs `PUT` +
//! query-param path, checkpoint `POST /checkpoint` singular + NDJSON stream).
//!
//! Run: `cargo test -p thegn-svc --test sprites_mock`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures_util::future::BoxFuture;
use thegn_svc::provider::{
    FileEntry, Provider, ProviderCheckpoints, ProviderEgress, ProviderFiles, RemoteProvider,
    SpritesProvider,
};
use thegn_svc::sprites::ledger::OwnerScope;

#[path = "common/sprites_mock_support.rs"]
mod support;
use support::*;

#[derive(Default)]
struct UploadProbe {
    writes: Arc<Mutex<Vec<String>>>,
}

impl ProviderFiles for UploadProbe {
    fn read<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async { Err(anyhow!("unused")) })
    }

    fn write<'a>(&'a self, _: &'a str, path: &'a str, _: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        let writes = Arc::clone(&self.writes);
        let path = path.to_string();
        Box::pin(async move {
            writes.lock().unwrap().push(path);
            Ok(())
        })
    }

    fn list_dir<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Vec<FileEntry>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn delete<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(unix)]
#[test]
fn upload_dir_refuses_a_non_utf8_name_before_writing() {
    use std::os::unix::ffi::OsStrExt;

    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("ok.txt"), b"x").unwrap();
    let bad = std::ffi::OsStr::from_bytes(b"caf\xe9");
    if std::fs::write(temp.path().join(bad), b"y").is_err() {
        return; // this filesystem itself refuses non-UTF-8 names
    }
    let probe = UploadProbe::default();
    let error = rt()
        .block_on(probe.upload_dir("id", temp.path(), "/w"))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("not valid UTF-8"),
        "{error:#}"
    );
    assert!(probe.writes.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn upload_dir_surfaces_an_unreadable_directory_before_writing() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let locked = temp.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("inner.txt"), b"x").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        return; // running as root: permissions do not stop the walk
    }
    let probe = UploadProbe::default();
    let result = rt().block_on(probe.upload_dir("id", temp.path(), "/w"));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains("locked"), "{error:#}");
    assert!(probe.writes.lock().unwrap().is_empty());
}

#[test]
fn upload_dir_fails_on_a_nested_gitignore_parse_error_before_writing() {
    let temp = tempfile::tempdir().unwrap();
    let affected = temp.path().join("affected");
    std::fs::create_dir(&affected).unwrap();
    std::fs::write(affected.join(".gitignore"), "{\n").unwrap();
    std::fs::write(affected.join("secret.txt"), b"secret").unwrap();
    let probe = UploadProbe::default();

    let error = rt()
        .block_on(probe.upload_dir("id", temp.path(), "/w"))
        .unwrap_err();

    let rendered = format!("{error:#}");
    assert!(rendered.contains("affected"), "{rendered}");
    assert!(probe.writes.lock().unwrap().is_empty());
}

/// A minimal mock that answers `DELETE` with `500` for the first `fail_first`
/// calls, then `204` — purpose-built for the transient-teardown retry (the
/// observed "sprites destroy failed (500)" that leaked a paid sandbox). Returns
/// the base URL and a shared counter of DELETEs seen, so tests can assert the
/// retry budget is exactly what the code intends (bounded, not infinite).
fn start_delete_mock(fail_first: usize) -> (String, Arc<Mutex<usize>>) {
    start_delete_mock_get(fail_first, "404 Not Found")
}

/// Like `start_delete_mock`, but answers the read-only existence probe with
/// `get_status` until an accepted DELETE, then answers 404 like the real API.
fn start_delete_mock_get(
    fail_first: usize,
    get_status: &'static str,
) -> (String, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let deletes = Arc::new(Mutex::new(0usize));
    let d = deletes.clone();
    thread::spawn(move || serve_delete_mock(listener, fail_first, get_status, d));
    (format!("http://127.0.0.1:{port}/v1"), deletes)
}

/// A port nothing listens on (bound, then released): a connection to it is
/// refused, which reqwest reports as a transient connect error.
fn dead_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Reset the first DELETE after the request reaches the server, then answer
/// the retry with 204 and the confirmation GET with 404.
fn start_reset_delete_mock() -> (String, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let deletes = Arc::new(Mutex::new(0usize));
    let d = deletes.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut writer = stream.try_clone().unwrap();
            let mut reader = stream;
            let mut line = String::new();
            if read_line(&mut reader, &mut line).is_none() {
                continue;
            }
            let method = line.split_whitespace().next().unwrap_or("");
            loop {
                let mut header = String::new();
                if read_line(&mut reader, &mut header).is_none() || header.trim_end().is_empty() {
                    break;
                }
            }
            let status = if method == "DELETE" {
                let mut count = d.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    continue; // drop the accepted connection without an HTTP response
                }
                "204 No Content"
            } else {
                "404 Not Found"
            };
            let head =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = writer.write_all(head.as_bytes());
            let _ = writer.flush();
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), deletes)
}

/// Return one paginated sprites response, then reset the continuation request.
/// The captured request target proves the sentinel token reached the controlled
/// transport failure.
fn start_reset_continuation_mock() -> (String, Arc<Mutex<Option<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let continuation = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&continuation);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut writer = stream.try_clone().unwrap();
            let mut reader = stream;
            let mut line = String::new();
            if read_line(&mut reader, &mut line).is_none() {
                continue;
            }
            let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
            loop {
                let mut header = String::new();
                if read_line(&mut reader, &mut header).is_none() || header.trim_end().is_empty() {
                    break;
                }
            }
            if target.contains("continuation_token=") {
                *seen.lock().unwrap() = Some(target);
                continue; // reset after connect; no HTTP response
            }
            let body = br#"{"sprites":[],"has_more":true,"next_continuation_token":"sentinel-secret-token"}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = writer.write_all(head.as_bytes());
            let _ = writer.write_all(body);
            let _ = writer.flush();
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), continuation)
}

fn serve_delete_mock(
    listener: TcpListener,
    fail_first: usize,
    get_status: &'static str,
    d: Arc<Mutex<usize>>,
) {
    let a = Arc::new(Mutex::new(false));
    for stream in listener.incoming().flatten() {
        let d = d.clone();
        let a = a.clone();
        thread::spawn(move || {
            let mut writer = stream.try_clone().unwrap();
            let mut reader = stream;
            let mut line = String::new();
            if read_line(&mut reader, &mut line).is_none() {
                return;
            }
            let method = line.split_whitespace().next().unwrap_or("").to_string();
            // No creation marker on these sprites.
            let marker_read = line.contains("/fs/read");
            // Drain the headers so the client's request completes cleanly.
            loop {
                let mut h = String::new();
                if read_line(&mut reader, &mut h).is_none() {
                    break;
                }
                if h.trim_end().is_empty() {
                    break;
                }
            }
            let (status, body): (&str, &[u8]) = if method == "DELETE" {
                let mut n = d.lock().unwrap();
                *n += 1;
                if *n <= fail_first {
                    ("500 Internal Server Error", b"boom")
                } else {
                    *a.lock().unwrap() = true;
                    ("204 No Content", b"")
                }
            } else if marker_read || *a.lock().unwrap() {
                ("404 Not Found", b"no route")
            } else if get_status.starts_with("200") {
                (get_status, b"{}")
            } else {
                (get_status, b"no route")
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = writer.write_all(head.as_bytes()); // best-effort: client may have disconnected
            let _ = writer.write_all(body); // best-effort: client may have disconnected
            let _ = writer.flush(); // best-effort: client may have disconnected
        });
    }
}

/// A mock for destroy-without-proof: `GET /v1/sprites/<name>` answers
/// `get_status`, every `DELETE` answers `204`. GETs and DELETEs are counted
/// separately, so a test can assert the probe ran and the delete never did.
fn start_probe_delete_mock(
    get_status: &'static str,
) -> (String, Arc<Mutex<usize>>, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let gets = Arc::new(Mutex::new(0usize));
    let deletes = Arc::new(Mutex::new(0usize));
    let (g, d) = (gets.clone(), deletes.clone());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (g, d) = (g.clone(), d.clone());
            thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = stream;
                let mut line = String::new();
                if read_line(&mut reader, &mut line).is_none() {
                    return;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                loop {
                    let mut h = String::new();
                    if read_line(&mut reader, &mut h).is_none() {
                        break;
                    }
                    if h.trim_end().is_empty() {
                        break;
                    }
                }
                let (status, body): (&str, &[u8]) = match method.as_str() {
                    "GET" if path.starts_with("/v1/sprites/") => {
                        *g.lock().unwrap() += 1;
                        (get_status, b"{}")
                    }
                    "DELETE" => {
                        *d.lock().unwrap() += 1;
                        ("204 No Content", b"")
                    }
                    _ => ("404 Not Found", b"no route"),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = writer.write_all(head.as_bytes()); // best-effort: client may have disconnected
                let _ = writer.write_all(body); // best-effort: client may have disconnected
                let _ = writer.flush(); // best-effort: client may have disconnected
            });
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), gets, deletes)
}

/// A mock that answers `POST /sprites` (create) with `500` for the first
/// `fail_first` calls, then a valid create body — the create analogue of
/// [`start_delete_mock`], for the transient-create retry (a cold-booting control
/// plane can 5xx before it settles; an unretried create strands provisioning).
/// Returns the base URL, a create-POST counter, and a total-request counter.
fn start_create_mock(fail_first: usize) -> (String, Arc<Mutex<usize>>, Arc<Mutex<usize>>) {
    start_create_mock_with_echo(fail_first, "newone")
}

fn start_create_mock_with_echo(
    fail_first: usize,
    echoed_name: &'static str,
) -> (String, Arc<Mutex<usize>>, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let posts = Arc::new(Mutex::new(0usize));
    let requests = Arc::new(Mutex::new(0usize));
    let p = posts.clone();
    let r = requests.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let p = p.clone();
            let r = r.clone();
            thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = stream;
                let mut line = String::new();
                if read_line(&mut reader, &mut line).is_none() {
                    return;
                }
                let method = line.split_whitespace().next().unwrap_or("").to_string();
                *r.lock().unwrap() += 1;
                let mut content_length = 0usize;
                loop {
                    let mut h = String::new();
                    if read_line(&mut reader, &mut h).is_none() {
                        break;
                    }
                    let t = h.trim_end();
                    if t.is_empty() {
                        break;
                    }
                    if let Some(v) = t.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body); // best-effort: client may have disconnected
                }
                let (status, resp): (&str, &[u8]) = if method == "POST" {
                    let mut n = p.lock().unwrap();
                    *n += 1;
                    if *n <= fail_first {
                        ("500 Internal Server Error", b"boom")
                    } else {
                        let response: &'static [u8] = match echoed_name {
                            "newone" => br#"{"id":"x","name":"newone","status":"cold"}"#,
                            "other" => br#"{"id":"x","name":"other","status":"cold"}"#,
                            _ => br#"{"id":"x","name":"unexpected","status":"cold"}"#,
                        };
                        ("200 OK", response)
                    }
                } else {
                    ("404 Not Found", b"no route")
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.len()
                );
                let _ = writer.write_all(head.as_bytes()); // best-effort: client may have disconnected
                let _ = writer.write_all(resp); // best-effort: client may have disconnected
                let _ = writer.flush(); // best-effort: client may have disconnected
            });
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), posts, requests)
}

fn start_blocked_create_rejection(
    status: &'static str,
) -> (
    String,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut writer = stream.try_clone().unwrap();
            let mut line = String::new();
            if read_line(&mut stream, &mut line).is_none() {
                return;
            }
            loop {
                let mut header = String::new();
                if read_line(&mut stream, &mut header).is_none() || header.trim_end().is_empty() {
                    break;
                }
            }
            reached_tx.send(()).unwrap();
            if release_rx.recv().is_err() {
                return;
            }
            let body = b"rejected";
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = writer.write_all(head.as_bytes());
            let _ = writer.write_all(body);
            let _ = writer.flush();
        }
    });
    (
        format!("http://127.0.0.1:{port}/v1"),
        reached_rx,
        release_tx,
    )
}

/// A mock that answers `GET /fs/list` with `404` for the first `fail_first`
/// calls, then a valid listing — for the post-create readiness probe
/// ([`Provider::wait_ready`]): a cold-booting sprite's guest fs API is absent for
/// a beat, and `wait_ready` must poll past that rather than fail on the first miss.
fn start_flaky_list_mock(fail_first: usize) -> (String, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let lists = Arc::new(Mutex::new(0usize));
    let l = lists.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let l = l.clone();
            thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = stream;
                let mut line = String::new();
                if read_line(&mut reader, &mut line).is_none() {
                    return;
                }
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                loop {
                    let mut h = String::new();
                    if read_line(&mut reader, &mut h).is_none() {
                        break;
                    }
                    if h.trim_end().is_empty() {
                        break;
                    }
                }
                let (status, ctype, resp): (&str, &str, Vec<u8>) = if target.contains("/fs/list") {
                    let mut n = l.lock().unwrap();
                    *n += 1;
                    if *n <= fail_first {
                        ("404 Not Found", "text/plain", b"booting".to_vec())
                    } else {
                        (
                            "200 OK",
                            "application/json",
                            br#"{"path":"/","entries":[],"count":0}"#.to_vec(),
                        )
                    }
                } else {
                    ("404 Not Found", "text/plain", b"no route".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.len()
                );
                let _ = writer.write_all(head.as_bytes()); // best-effort: client may have disconnected
                let _ = writer.write_all(&resp); // best-effort: client may have disconnected
                let _ = writer.flush(); // best-effort: client may have disconnected
            });
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), lists)
}

#[test]
fn create_retries_transient_500_then_succeeds() {
    // 500 twice, then 200: create must ride out the transient errors (a cold
    // control plane) and succeed — hitting POST /sprites exactly 3×.
    let (base, posts, _) = start_create_mock(2);
    let (p, _ledger) = scoped(&base, "newone");
    let h = rt().block_on(p.create()).unwrap();
    assert_eq!(h.id, "newone");
    assert_eq!(
        *posts.lock().unwrap(),
        3,
        "two failures then a success = three create attempts"
    );
}

#[test]
fn create_gives_up_bounded_on_persistent_500() {
    // Always 500: create errors after a BOUNDED attempt budget (never hangs the
    // provisioning thread) and surfaces the status.
    let (base, posts, _) = start_create_mock(usize::MAX);
    let (p, _ledger) = scoped(&base, "newone");
    let err = rt().block_on(p.create()).unwrap_err();
    assert!(err.to_string().contains("500"), "surfaced status: {err}");
    assert_eq!(
        *posts.lock().unwrap(),
        3,
        "exactly the bounded number of attempts, then give up"
    );
}

#[test]
fn rejected_create_does_not_remove_a_replacement_reserved_during_post() {
    let (base, reached, release) = start_blocked_create_rejection("400 Bad Request");
    let (provider, ledger) = scoped(&base, "newone");
    let runtime = rt();
    let create = runtime.spawn(async move { provider.create().await });
    reached
        .recv_timeout(Duration::from_secs(5))
        .expect("create POST should reach the mock");

    thegn_svc::sprites::ledger::reserve_at(ledger.path(), &scope(), "newone", 0)
        .unwrap()
        .preserve();
    release.send(()).unwrap();
    let error = runtime.block_on(create).unwrap().unwrap_err();
    assert!(format!("{error:#}").contains("400"), "{error:#}");
    let record = thegn_svc::sprites::ledger::scoped_record_at(ledger.path(), &scope(), "newone")
        .unwrap()
        .expect("replacement reservation must survive delayed rejection cleanup");
    assert_eq!(record.state, "creating");
}

#[test]
fn rejected_retry_preserves_inherited_ownership_evidence() {
    let (base, reached, release) = start_blocked_create_rejection("400 Bad Request");
    let (provider, ledger) = scoped(&base, "newone");
    thegn_svc::sprites::ledger::reserve_at(ledger.path(), &scope(), "newone", 0)
        .unwrap()
        .preserve();
    thegn_svc::sprites::ledger::commit_at(ledger.path(), &scope(), "newone").unwrap();

    let runtime = rt();
    let create = runtime.spawn(async move { provider.create().await });
    reached
        .recv_timeout(Duration::from_secs(5))
        .expect("retry POST should reach the mock");
    release.send(()).unwrap();
    let error = runtime.block_on(create).unwrap().unwrap_err();
    assert!(format!("{error:#}").contains("400"), "{error:#}");
    let record = thegn_svc::sprites::ledger::scoped_record_at(ledger.path(), &scope(), "newone")
        .unwrap()
        .expect("rejected retry must preserve existing ownership evidence");
    assert_eq!(record.state, "creating");
}

#[test]
fn create_without_a_scope_is_refused_before_any_request() {
    // No controller id ⇒ no ledger record ⇒ no create: refused with zero HTTP
    // requests, so an unrecorded (unreapable, undeletable) sprite never exists.
    let (base, posts, _) = start_create_mock(0);
    let unscoped = SpritesProvider::new(&base, "tok", "newone");
    let err = rt().block_on(unscoped.create()).unwrap_err();
    assert!(
        err.to_string()
            .contains("no controller id; refusing to create an unrecorded sprite"),
        "{err}"
    );
    assert_eq!(*posts.lock().unwrap(), 0, "refused before any request");
}

#[test]
fn create_refused_at_concurrent_cap_without_api_call() {
    let (base, posts, requests) = start_create_mock(0);
    let (provider, ledger) = scoped(&base, "newone");
    thegn_svc::sprites::ledger::reserve_at(ledger.path(), &scope(), "existing", 1)
        .unwrap()
        .preserve();

    let error = rt()
        .block_on(provider.with_max_instances(1).create())
        .unwrap_err();

    assert!(format!("{error:#}").contains("max_instances"), "{error:#}");
    assert_eq!(*posts.lock().unwrap(), 0, "refused before POST /sprites");
    assert_eq!(
        *requests.lock().unwrap(),
        0,
        "refused before any HTTP request"
    );
    let ledger_view = thegn_svc::sprites::ledger::owned_at(ledger.path(), &scope()).unwrap();
    assert!(
        !ledger_view
            .recorded
            .iter()
            .any(|record| record.name == "newone"),
        "refusal must not leave a reservation"
    );
}

#[test]
fn limits_message_names_the_cap() {
    let (base, posts, _) = start_create_mock(0);
    let (provider, ledger) = scoped(&base, "newone");
    thegn_svc::sprites::ledger::reserve_at(ledger.path(), &scope(), "existing", 1)
        .unwrap()
        .preserve();

    let error = rt()
        .block_on(provider.with_max_instances(1).create())
        .unwrap_err();
    let message = format!("{error:#}");

    assert!(message.contains("cap 1"), "{message}");
    assert!(message.contains("refusing to create newone"), "{message}");
    assert_eq!(*posts.lock().unwrap(), 0, "refused before POST /sprites");
}

#[test]
fn create_with_a_scope_sends_exactly_one_post() {
    let (base, posts, _) = start_create_mock(0);
    let (p, _ledger) = scoped(&base, "newone");
    let handle = rt().block_on(p.create()).unwrap();
    assert_eq!(handle.id, "newone");
    assert_eq!(*posts.lock().unwrap(), 1, "one POST /sprites");
}

#[test]
fn destroy_without_a_scope_is_refused_before_any_request() {
    // No scope ⇒ no ownership proof ⇒ no DELETE.
    let (base, deletes) = start_delete_mock(0);
    let unscoped = SpritesProvider::new(&base, "tok", "tgtest1");
    let err = rt().block_on(unscoped.destroy("tgtest1")).unwrap_err();
    assert!(
        err.to_string().contains("refusing to delete tgtest1"),
        "{err}"
    );
    assert_eq!(*deletes.lock().unwrap(), 0, "refused before any request");
}

#[test]
fn wait_ready_returns_ok_when_fs_answers() {
    // The recorded mock answers GET /fs/list with a listing ⇒ the guest fs API is
    // up ⇒ readiness resolves on the first probe.
    let mock = start_mock();
    let prov = Provider::Sprites(SpritesProvider::new(&mock.base_url, "tok", "tgtest1"));
    rt().block_on(prov.wait_ready("tgtest1", Duration::from_secs(5)))
        .expect("fs answering ⇒ ready");
}

#[test]
fn wait_ready_errors_on_deadline() {
    // An unknown sprite name never resolves a listing (404) ⇒ with a zero budget,
    // readiness does exactly one probe then fails with a clear deadline message —
    // bounded, never an infinite wait.
    let mock = start_mock();
    let prov = Provider::Sprites(SpritesProvider::new(&mock.base_url, "tok", "ghost"));
    let err = rt()
        .block_on(prov.wait_ready("ghost", Duration::ZERO))
        .unwrap_err();
    assert!(
        err.to_string().contains("did not become ready"),
        "clear deadline error: {err}"
    );
}

#[test]
fn wait_ready_polls_past_a_transient_failure() {
    // 404 once (still booting) then a listing: readiness must poll past the miss
    // and succeed, hitting GET /fs/list at least twice.
    let (base, lists) = start_flaky_list_mock(1);
    let prov = Provider::Sprites(SpritesProvider::new(&base, "tok", "tgtest1"));
    rt().block_on(prov.wait_ready("tgtest1", Duration::from_secs(10)))
        .expect("polls past the transient miss");
    assert!(
        *lists.lock().unwrap() >= 2,
        "probed again after the first failure"
    );
}

#[test]
fn destroy_of_an_unrecorded_sprite_that_is_gone_is_ok_without_a_delete() {
    // No ownership proof, but the sprite is already gone (404): teardown stays
    // idempotent and returns Ok, after one GET and zero DELETEs.
    let (base, gets, deletes) = start_probe_delete_mock("404 Not Found");
    let (p, _ledger) = scoped(&base, "unrecorded");
    rt().block_on(p.destroy("unrecorded"))
        .expect("an already-gone unrecorded sprite is not an error");
    assert_eq!(*gets.lock().unwrap(), 1, "one non-mutating probe");
    assert_eq!(*deletes.lock().unwrap(), 0, "never DELETE without proof");
}

#[test]
fn destroy_of_an_unrecorded_sprite_that_exists_is_refused_without_a_delete() {
    // No ownership proof and the sprite exists (200): refused, zero DELETEs.
    let (base, gets, deletes) = start_probe_delete_mock("200 OK");
    let (p, _ledger) = scoped(&base, "unrecorded");
    let err = rt().block_on(p.destroy("unrecorded")).unwrap_err();
    assert!(
        format!("{err:#}").contains("refusing to delete unrecorded"),
        "{err:#}"
    );
    assert_eq!(*gets.lock().unwrap(), 1, "one non-mutating probe");
    assert_eq!(*deletes.lock().unwrap(), 0, "never DELETE without proof");
}

#[test]
fn destroy_retries_transient_500_then_succeeds() {
    // 500 twice, then 204: the teardown retry must ride out the transient errors
    // and succeed rather than leaking the sandbox — hitting DELETE exactly 3×.
    let (base, deletes) = start_delete_mock(2);
    let (p, _ledger) = recorded(&base, "tgtest1");
    rt().block_on(p.destroy("tgtest1")).unwrap();
    assert_eq!(
        *deletes.lock().unwrap(),
        3,
        "two failures then a success = three DELETE attempts"
    );
}

#[test]
fn destroy_gives_up_bounded_on_persistent_500() {
    // Always 500: teardown errors after a BOUNDED attempt budget (never loops
    // forever, which would wedge the off-loop delete thread) and surfaces the
    // status so the warn is actionable.
    let (base, deletes) = start_delete_mock(usize::MAX);
    let (p, _ledger) = recorded(&base, "tgtest1");
    let err = rt().block_on(p.destroy("tgtest1")).unwrap_err();
    assert!(
        err.to_string().contains("500"),
        "the surfaced error names the status: {err}"
    );
    assert_eq!(
        *deletes.lock().unwrap(),
        3,
        "exactly the bounded number of attempts, then give up"
    );
}

#[test]
fn destroy_retries_a_transient_transport_error_on_delete() {
    // THE-3344: the first accepted DELETE is reset after connect. The retry
    // reaches the server, succeeds, confirms deletion and retires the ledger.
    let (base, deletes) = start_reset_delete_mock();
    let (p, ledger) = recorded(&base, "tgtest1");
    rt().block_on(p.destroy("tgtest1"))
        .expect("a reset first DELETE is retried");
    assert_eq!(
        *deletes.lock().unwrap(),
        2,
        "the reset first request and successful retry both reached the server"
    );
    assert!(
        thegn_svc::sprites::ledger::prove_owned_at(ledger.path(), &scope(), "tgtest1", &[],)
            .is_err()
    );
}

#[test]
fn continuation_transport_failure_is_redacted_with_a_positive_control() {
    let (base, continuation) = start_reset_continuation_mock();
    let p = SpritesProvider::new(&base, "tok", "unused");
    let error = rt().block_on(p.list()).unwrap_err();
    let rendered = format!("{error:#}");
    assert!(
        continuation
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|target| target.contains("sentinel-secret-token")),
        "the mock observed the sentinel continuation request"
    );
    assert!(rendered.contains("GET /sprites"), "{rendered}");
    assert!(rendered.contains("request failed"), "{rendered}");
    assert!(!rendered.contains("sentinel-secret-token"), "{rendered}");
}

#[test]
fn transport_errors_never_echo_the_endpoint_url() {
    // THE-3344: reqwest's Display names the full request URL (query included:
    // continuation tokens, fs `path=` values). Provider errors keep only a
    // value-free category, whichever operation failed and however rendered.
    let base = format!("http://127.0.0.1:{}/v1", dead_port());
    let rt = rt();
    let (p, _ledger) = recorded(&base, "tgtest1");
    let errors = [
        (
            "read",
            rt.block_on(p.read("tgtest1", "/workspace/secret-name.txt"))
                .unwrap_err(),
        ),
        (
            "list_dir",
            rt.block_on(p.list_dir("tgtest1", "/workspace/secret-dir"))
                .unwrap_err(),
        ),
        (
            "delete",
            rt.block_on(ProviderFiles::delete(
                &p,
                "tgtest1",
                "/workspace/secret-name.txt",
            ))
            .unwrap_err(),
        ),
        // Refused on the unreadable creation marker, then forced past it.
        ("destroy", rt.block_on(p.destroy("tgtest1")).unwrap_err()),
        (
            "forced destroy",
            rt.block_on(p.destroy_forced("tgtest1")).unwrap_err(),
        ),
    ];
    let (fresh, _fresh_ledger) = scoped(&base, "newone");
    let create = rt.block_on(fresh.create()).unwrap_err();
    for (operation, error) in errors.iter().chain([("create", create)].iter()) {
        for rendered in [format!("{error:#}"), format!("{error:?}")] {
            assert!(
                !rendered.contains("127.0.0.1") && !rendered.contains("path="),
                "{operation} leaked the endpoint: {rendered}"
            );
        }
    }
}

#[test]
fn full_provider_flow_against_recorded_api() {
    let mock = start_mock();
    let (p, _ledger) = scoped(&mock.base_url, "tgtest1");
    let rt = rt();

    // ---- response parsing (real fixtures) ----
    assert_eq!(rt.block_on(p.create()).unwrap().id, "tgtest1");
    assert_eq!(rt.block_on(p.list()).unwrap(), vec!["tgtest1"]);

    rt.block_on(p.set_network_policy("tgtest1", &["github.com".into()], &["evil.com".into()]))
        .unwrap();
    let rules = rt.block_on(p.get_network_policy("tgtest1")).unwrap();
    assert!(
        rules
            .iter()
            .any(|r| r.domain == "github.com" && r.action == "allow")
    );

    rt.block_on(p.write("tgtest1", "/workspace/a.txt", b"hello"))
        .unwrap();
    assert_eq!(
        rt.block_on(p.read("tgtest1", "/workspace/a.txt")).unwrap(),
        b"hello"
    );
    let entries = rt.block_on(p.list_dir("tgtest1", "/workspace")).unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.name == "a.txt" && !e.is_dir && e.size == 5)
    );

    assert_eq!(
        rt.block_on(p.checkpoint("tgtest1", Some("t"))).unwrap(),
        "v1"
    );
    let cps = rt.block_on(p.list_checkpoints("tgtest1")).unwrap();
    assert!(cps.iter().any(|c| c.id == "v1"));
    rt.block_on(p.restore("tgtest1", "v1")).unwrap();
    rt.block_on(p.destroy("tgtest1")).unwrap();

    // ---- request encoding (from recordings) ----
    let reqs = mock.recorded.lock().unwrap().clone();
    let find = |m: &str, sub: &str| {
        reqs.iter()
            .find(|r| r.method == m && r.path.contains(sub))
            .unwrap_or_else(|| panic!("no {m} request matching {sub} in {reqs:?}"))
    };

    // Every request carries the bearer token.
    assert!(
        reqs.iter().all(|r| r.auth == "Bearer tok"),
        "auth: {reqs:?}"
    );

    // Egress: deny-first, then allow, then default-deny — in the POST body.
    let pol = find("POST", "/policy/network");
    let body = String::from_utf8_lossy(&pol.body);
    let evil = body.find("evil.com").expect("block rule");
    let gh = body.find("github.com").expect("allow rule");
    let star = body.find(r#""domain":"*""#).expect("default-deny rule");
    assert!(evil < gh && gh < star, "rule order wrong: {body}");

    // fs write is PUT with the path + both mkdir query params, body = bytes.
    let w = find("PUT", "/fs/write");
    assert!(w.path.contains("mkdir=true"), "write query: {}", w.path);
    assert!(
        w.path.contains("mkdirParents=true"),
        "write query: {}",
        w.path
    );
    assert!(w.path.contains("workspace"), "write path query: {}", w.path);
    assert_eq!(w.body, b"hello");

    // fs read/list are GET with a query path (not path-in-URL).
    assert!(find("GET", "/fs/read").path.contains("path="));
    assert!(find("GET", "/fs/list").path.contains("path="));

    // Checkpoint create hits the SINGULAR endpoint (not /checkpoints).
    let cp = find("POST", "/v1/sprites/tgtest1/checkpoint");
    assert!(
        !cp.path
            .trim_end_matches(|c| c != '/')
            .ends_with("checkpoints/"),
        "create must be singular /checkpoint, got {}",
        cp.path
    );
    assert_eq!(
        cp.path.split('?').next().unwrap(),
        "/v1/sprites/tgtest1/checkpoint"
    );
}

#[test]
fn restore_reports_a_stream_error() {
    let mock = start_mock_with_restore_error(true);
    let (p, _ledger) = recorded(&mock.base_url, "tgtest1");
    let err = rt().block_on(p.restore("tgtest1", "v1")).unwrap_err();
    assert!(err.to_string().contains("boom"), "{err:#}");
}

/// A tokio mock (so the paused clock drives it) whose checkpoint and restore
/// streams send one event, then complete after `gap`, or never when `None`.
/// The receiver gets one message per stream opened.
async fn start_slow_stream_mock(
    gap: Option<Duration>,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (opened_tx, opened_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let opened = opened_tx.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            break;
                        }
                    }
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
                stream.write_all(head.as_bytes()).await.unwrap();
                if request.starts_with(b"GET ") {
                    let listing = String::from_utf8_lossy(&request)
                        .lines()
                        .next()
                        .is_some_and(|line| line.contains("/checkpoints HTTP/"));
                    let body: &[u8] = if listing { b"[]" } else { br#"{"id":"v1"}"# };
                    stream.write_all(body).await.unwrap();
                } else {
                    let info = concat!(r#"{"type":"info","data":"ID: v1"}"#, "\n");
                    stream.write_all(info.as_bytes()).await.unwrap();
                    // Only the starvation test listens.
                    opened.send(()).ok();
                    match gap {
                        Some(gap) => tokio::time::sleep(gap).await,
                        None => std::future::pending().await,
                    }
                    let complete = concat!(r#"{"type":"complete"}"#, "\n");
                    stream.write_all(complete.as_bytes()).await.unwrap();
                }
                stream.shutdown().await.unwrap();
            });
        }
    });
    (base, opened_rx)
}

#[tokio::test(start_paused = true)]
async fn open_checkpoint_streams_do_not_starve_control_calls() {
    let (base, mut opened) = start_slow_stream_mock(None).await;
    let (p, _ledger) = recorded(&base, "tgtest1");

    let streams = futures_util::future::join_all((0..4).map(|_| p.checkpoint("tgtest1", None)));
    let control = async {
        for _ in 0..4 {
            opened.recv().await.unwrap();
        }
        p.list_checkpoints("tgtest1").await
    };
    tokio::select! {
        _ = streams => panic!("the control call waited for the checkpoint streams"),
        listed = control => assert!(listed.unwrap().is_empty()),
    }
}

#[tokio::test(start_paused = true)]
async fn checkpoint_and_restore_outlast_the_control_timeout() {
    let (base, _opened) = start_slow_stream_mock(Some(Duration::from_secs(40))).await;
    let (p, _ledger) = recorded(&base, "tgtest1");
    let started = tokio::time::Instant::now();
    assert_eq!(p.checkpoint("tgtest1", None).await.unwrap(), "v1");
    p.restore("tgtest1", "v1").await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(80));
}

#[tokio::test(start_paused = true)]
async fn a_silent_checkpoint_or_restore_stream_hits_the_idle_limit() {
    let (base, _opened) = start_slow_stream_mock(None).await;
    let (p, _ledger) = recorded(&base, "tgtest1");

    let checkpoint = p.checkpoint("tgtest1", None).await.unwrap_err();
    assert!(
        checkpoint.to_string().contains("no stream event"),
        "{checkpoint:#}"
    );
    let restore = p.restore("tgtest1", "v1").await.unwrap_err();
    assert!(
        restore
            .downcast_ref::<thegn_svc::provider::RestoreOutcomeUnknown>()
            .is_some(),
        "{restore:#}"
    );
    assert!(
        restore.to_string().contains("no stream event"),
        "{restore:#}"
    );
}

#[test]
fn restore_refuses_an_unhealthy_checkpoint() {
    let mock = start_mock();
    let (p, _ledger) = recorded(&mock.base_url, "tgtest1");
    let err = rt().block_on(p.restore("tgtest1", "bad")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "sprites: checkpoint bad is unhealthy (mount_failed); not restoring it"
    );
    let requests = mock.recorded.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.method != "POST" || !request.path.ends_with("/restore")),
        "unhealthy checkpoint must not be restored: {requests:?}"
    );
}

#[test]
fn restore_refuses_a_missing_checkpoint() {
    let mock = start_mock();
    let (p, _ledger) = recorded(&mock.base_url, "tgtest1");
    let err = rt().block_on(p.restore("tgtest1", "missing")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "sprites: no checkpoint missing on tgtest1; not restoring"
    );
    let requests = mock.recorded.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.method != "POST" || !request.path.ends_with("/restore")),
        "missing checkpoint must not be restored: {requests:?}"
    );
}

#[test]
fn checkpoint_and_restore_refuse_an_unrecorded_sprite() {
    let mock = start_mock();
    let (p, _ledger) = scoped(&mock.base_url, "tgtest1");
    let checkpoint = rt().block_on(p.checkpoint("tgtest1", None)).unwrap_err();
    assert!(
        checkpoint.to_string().contains("thegn env adopt"),
        "{checkpoint:#}"
    );
    let restore = rt().block_on(p.restore("tgtest1", "v1")).unwrap_err();
    assert!(
        restore.to_string().contains("thegn env adopt"),
        "{restore:#}"
    );
    let requests = mock.recorded.lock().unwrap();
    assert!(
        requests.iter().all(|request| request.method != "POST"),
        "ownership refusal must send no POST: {requests:?}"
    );
}

#[test]
fn fs_delete_sends_the_documented_json_body() {
    let mock = start_mock();
    let p = SpritesProvider::new(&mock.base_url, "tok", "tgtest1");
    rt().block_on(p.delete("tgtest1", "/workspace/a.txt"))
        .unwrap();
    let requests = mock.recorded.lock().unwrap();
    let delete = requests
        .iter()
        .find(|request| {
            request.method == "DELETE" && request.path.contains("/v1/sprites/tgtest1/fs/delete")
        })
        .unwrap_or_else(|| panic!("no documented fs delete request: {requests:?}"));
    let body: serde_json::Value = serde_json::from_slice(&delete.body).unwrap();
    assert_eq!(body["recursive"], true);
    assert_eq!(body["asRoot"], false);
    assert!(
        delete.path.contains("path="),
        "query path missing: {}",
        delete.path
    );
    assert!(
        delete.path.contains("workingDir="),
        "query workingDir missing: {}",
        delete.path
    );
    assert!(
        delete.path.contains("recursive=true"),
        "query recursive missing: {}",
        delete.path
    );
}

#[test]
fn sprites_api_generation_is_asserted_on_wire_and_v1_keeps_its_headers() {
    let mock = start_mock();
    let p = SpritesProvider::new(&mock.base_url, "tok", "unused").with_api_version(2);
    rt().block_on(p.list()).unwrap();
    let requests = mock.recorded.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.sprites_api_version.as_deref() == Some("2026-12-01")),
        "every Sprites 2 request carries the wire header: {requests:?}"
    );
    drop(requests);

    let mock = start_mock();
    let p = SpritesProvider::new(&mock.base_url, "tok", "unused");
    rt().block_on(p.list()).unwrap();
    let requests = mock.recorded.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.sprites_api_version.is_none()),
        "Sprites 1 requests keep their existing headers: {requests:?}"
    );
}

#[test]
fn sprites2_core_create_exec_and_write_use_the_versioned_contract() {
    let mock = start_mock();
    let (provider, _ledger) = scoped(&mock.base_url, "tgtest1");
    let provider = provider.with_api_version(2);
    assert_eq!(rt().block_on(provider.create()).unwrap().id, "tgtest1");
    let (code, output) = rt()
        .block_on(provider.run_exec(
            "tgtest1",
            &["printf".into(), "hello".into()],
            Some("/workspace"),
            &[("MODE".into(), "test".into())],
        ))
        .unwrap();
    assert_eq!(code, 7);
    assert_eq!(output, "v2 output\n");
    rt().block_on(provider.write_exec("tgtest1", "/workspace/run", b"script"))
        .unwrap();
    // The mock's exec answers every marker read with an unrelated failure, so
    // only the rollback of this new create may delete it.
    rt().block_on(
        provider
            .with_destroy_confirm(Duration::from_secs(1), Duration::from_millis(1))
            .destroy_new_create("tgtest1"),
    )
    .unwrap();

    let requests = mock.recorded.lock().unwrap();
    let create = requests
        .iter()
        .find(|request| request.method == "POST" && request.path == "/v1/sprites")
        .unwrap();
    let create_body: serde_json::Value = serde_json::from_slice(&create.body).unwrap();
    assert_eq!(create_body["start"], true);
    let exec = requests
        .iter()
        .find(|request| request.method == "POST" && request.path == "/v1/sprites/tgtest1/exec")
        .unwrap();
    let exec_body: serde_json::Value = serde_json::from_slice(&exec.body).unwrap();
    assert_eq!(exec_body["argv"], serde_json::json!(["printf", "hello"]));
    assert_eq!(exec_body["dir"], "/workspace");
    assert_eq!(exec_body["env"]["MODE"], "test");
    assert!(
        exec_body["timeout_ms"]
            .as_u64()
            .is_some_and(|ms| ms <= 600_000)
    );
    let write = requests
        .iter()
        .find(|request| request.method == "PUT" && request.path.contains("/fs/write"))
        .unwrap();
    assert!(write.path.contains("mode=0755"), "{}", write.path);
    assert!(write.path.contains("mkdirParents=true"), "{}", write.path);
    assert!(!write.path.contains("mkdir=true"), "{}", write.path);
    assert!(
        requests
            .iter()
            .any(|request| { request.method == "DELETE" && request.path == "/v1/sprites/tgtest1" })
    );
    assert!(
        requests
            .iter()
            .all(|request| request.sprites_api_version.as_deref() == Some("2026-12-01")),
        "all v2 core requests carry the version header: {requests:?}"
    );
}

#[test]
fn sprites2_missing_operations_are_typed_and_send_no_request() {
    let mock = start_mock();
    let p = SpritesProvider::new(&mock.base_url, "tok", "unused").with_api_version(2);
    let errors = [
        rt().block_on(p.delete("tgtest1", "/tmp/file")).unwrap_err(),
        // ProxyStream is not Debug, so map the success arm away first.
        rt().block_on(p.open_proxy("tgtest1", "127.0.0.1", 22))
            .map(|_| ())
            .unwrap_err(),
    ];
    for error in errors {
        let unsupported = error.downcast_ref::<thegn_svc::provider::SpritesUnsupportedError>();
        assert!(
            unsupported.is_some(),
            "expected typed unsupported error: {error:#}"
        );
        assert!(error.to_string().contains("not available on Sprites 2 yet"));
    }
    assert!(
        mock.recorded.lock().unwrap().is_empty(),
        "no missing endpoint is requested"
    );
}

#[test]
fn sprites2_list_rate_limit_returns_retry_after_without_retrying() {
    use std::io::{BufRead, BufReader};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        recorded.lock().unwrap().push(line);
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or_default() == 0 || header.trim().is_empty() {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 9\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let base = format!("http://127.0.0.1:{port}/v1");
    let p = SpritesProvider::new(&base, "tok", "unused").with_api_version(2);
    let error = rt().block_on(p.list()).unwrap_err();
    let rate = error
        .downcast_ref::<thegn_svc::provider::SpritesRateLimitError>()
        .unwrap();
    assert_eq!(rate.retry_after, Duration::from_secs(9));
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the client did not retry before Retry-After"
    );
}

#[test]
fn provider_enum_dispatch_against_mock() {
    let mock = start_mock();
    let (sprites, _ledger) = recorded(&mock.base_url, "tgtest1");
    let prov = Provider::Sprites(sprites);
    let rt = rt();
    // The generic enum dispatch reaches the same Sprites impls.
    assert_eq!(rt.block_on(prov.create()).unwrap().id, "tgtest1");
    assert_eq!(rt.block_on(prov.list()).unwrap(), vec!["tgtest1"]);
    rt.block_on(prov.set_network_policy("tgtest1", &[], &["x.com".into()]))
        .unwrap();
    assert_eq!(rt.block_on(prov.checkpoint("tgtest1", None)).unwrap(), "v1");
    rt.block_on(prov.upload_dir(
        "tgtest1",
        std::path::Path::new("/nonexistent-dir-xyz"),
        "/workspace",
    ))
    .unwrap_err(); // local dir missing → error, but the dispatch path is exercised
}

#[test]
fn ensure_exists_skips_when_present_creates_when_absent() {
    let mock = start_mock();
    let rt = rt();
    // The list fixture returns ["tgtest1"], so seed the matching ledger record
    // before ensure_exists proves it and treats it as a no-op…
    let (present, ledger) = scoped(&mock.base_url, "tgtest1");
    let mut intent =
        thegn_svc::sprites::ledger::reserve_at(ledger.path(), &scope(), "tgtest1", 0).unwrap();
    thegn_svc::sprites::ledger::commit_at(ledger.path(), &scope(), "tgtest1").unwrap();
    intent.preserve();
    let present = Provider::Sprites(present);
    assert!(
        !rt.block_on(present.ensure_exists("tgtest1")).unwrap(),
        "present ⇒ no create"
    );
    // …and for an unknown name it creates (the create fixture).
    let (newone, _ledger) = scoped(&mock.base_url, "newone");
    let absent = Provider::Sprites(newone);
    assert!(
        rt.block_on(absent.ensure_exists("newone")).unwrap(),
        "absent ⇒ create"
    );
    // The create endpoint was hit exactly once (only for the absent case).
    let reqs = mock.recorded.lock().unwrap().clone();
    let creates = reqs
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/v1/sprites")
        .count();
    assert_eq!(creates, 1, "create only for the absent sprite: {reqs:?}");
}

#[test]
fn ensure_exists_refuses_a_listed_unrecorded_sprite() {
    let mock = start_mock();
    let (provider, _ledger) = scoped(&mock.base_url, "tgtest1");
    let err = rt()
        .block_on(Provider::Sprites(provider).ensure_exists("tgtest1"))
        .unwrap_err();
    assert!(format!("{err:#}").contains("thegn env adopt"), "{err:#}");

    // The inventory GET and the creation-marker read are the only requests.
    let reqs = mock.recorded.lock().unwrap().clone();
    assert!(
        reqs.iter().all(|r| r.method == "GET"),
        "a refusal must not mutate: {reqs:?}"
    );
    assert_eq!(reqs[0].path, "/v1/sprites");
}

/// Stamp `name`'s creation marker on the mock as `owner` at time `at`.
fn stamp_marker(base: &str, name: &str, owner: &str, at: i64) {
    let other = OwnerScope {
        owner: owner.into(),
        account: scope().account,
    };
    let writer = SpritesProvider::new(base, "tok", name);
    let bytes = thegn_svc::sprites::marker::encode(&other, name, at);
    rt().block_on(ProviderFiles::write(
        &writer,
        name,
        thegn_svc::sprites::marker::MARKER_PATH,
        &bytes,
    ))
    .unwrap();
}

#[test]
fn ensure_exists_adopts_a_sprite_marked_by_another_instance_once_its_lease_lapsed() {
    let mock = start_mock();
    stamp_marker(&mock.base_url, "tgtest1", "ctl-other-instance", 0);
    let (provider, ledger) = scoped(&mock.base_url, "tgtest1");
    let created = rt()
        .block_on(Provider::Sprites(provider).ensure_exists("tgtest1"))
        .unwrap();
    assert!(!created, "reattach, never a create");
    assert!(
        thegn_svc::sprites::ledger::prove_owned_at(ledger.path(), &scope(), "tgtest1", &[]).is_ok(),
        "the sprite is now recorded as ours"
    );
    let reqs = mock.recorded.lock().unwrap().clone();
    assert!(
        reqs.iter()
            .all(|r| r.method != "POST" && r.method != "DELETE"),
        "{reqs:?}"
    );
}

#[test]
fn ensure_exists_refuses_a_sprite_whose_marker_lease_is_live() {
    let mock = start_mock();
    stamp_marker(
        &mock.base_url,
        "tgtest1",
        "ctl-other-instance",
        thegn_core::util::now(),
    );
    let (provider, ledger) = scoped(&mock.base_url, "tgtest1");
    let err = rt()
        .block_on(Provider::Sprites(provider).ensure_exists("tgtest1"))
        .unwrap_err();
    assert!(format!("{err:#}").contains("thegn env adopt"), "{err:#}");
    assert!(
        thegn_svc::sprites::ledger::prove_owned_at(ledger.path(), &scope(), "tgtest1", &[])
            .is_err(),
        "nothing was recorded"
    );
}

#[test]
fn ensure_exists_refuses_without_scope() {
    let mock = start_mock();
    let provider = SpritesProvider::new(&mock.base_url, "tok", "tgtest1");
    let err = rt()
        .block_on(Provider::Sprites(provider).ensure_exists("tgtest1"))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("no controller id; refusing to use sprite tgtest1"),
        "{err:#}"
    );

    let reqs = mock.recorded.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "only the inventory GET is allowed: {reqs:?}");
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, "/v1/sprites");
}

#[test]
fn write_exec_uses_0755_mode() {
    let mock = start_mock();
    let p = SpritesProvider::new(&mock.base_url, "tok", "tgtest1");
    rt().block_on(p.write_exec("tgtest1", "/workspace/.tg/thegn", b"ELF"))
        .unwrap();
    let reqs = mock.recorded.lock().unwrap().clone();
    let w = reqs
        .iter()
        .find(|r| r.method == "PUT" && r.path.contains("/fs/write"))
        .expect("a write request");
    assert!(
        w.path.contains("mode=0755"),
        "exec write must be 0755: {}",
        w.path
    );
    assert_eq!(w.body, b"ELF");
}

#[test]
fn ensure_executable_pushes_once_then_idempotent() {
    let mock = start_mock();
    let prov = Provider::Sprites(SpritesProvider::new(&mock.base_url, "tok", "tgtest1"));
    let rt = rt();
    let bin = b"fake-thegn-musl-binary";
    let path = "/workspace/.tg/thegn";

    // First install: missing remote binary → stages, verifies, and publishes it.
    assert!(
        rt.block_on(prov.ensure_executable("tgtest1", path, bin))
            .unwrap(),
        "first ensure should push"
    );
    // Second with identical bytes: the verified remote SHA-256 matches, so no upload.
    assert!(
        !rt.block_on(prov.ensure_executable("tgtest1", path, bin))
            .unwrap(),
        "second ensure (same bytes) should be a no-op"
    );
    // Changed bytes → SHA-256 mismatch → re-stages and publishes.
    assert!(
        rt.block_on(prov.ensure_executable("tgtest1", path, b"different-bytes"))
            .unwrap(),
        "changed bytes should re-push"
    );

    // The 0755 staged binary write happened exactly twice (first + after
    // change), never on the idempotent no-op.
    let reqs = mock.recorded.lock().unwrap().clone();
    let exec_writes = reqs
        .iter()
        .filter(|r| {
            r.method == "PUT" && r.path.contains("/fs/write") && r.path.contains("mode=0755")
        })
        .count();
    assert_eq!(
        exec_writes, 2,
        "binary should push twice, not on the no-op: {reqs:?}"
    );
}

// ---- b160 sx-ledger-reap: the ownership ledger around create/destroy ----

/// [`scoped`], with a `ready` ledger record for `name` already written (a
/// sprite this host created), so destroy has its proof.
fn recorded(base: &str, name: &str) -> (SpritesProvider, tempfile::TempDir) {
    let (provider, ledger) = scoped(base, name);
    thegn_svc::sprites::ledger::reserve_at(ledger.path(), &scope(), name, 0)
        .unwrap()
        .preserve();
    thegn_svc::sprites::ledger::commit_at(ledger.path(), &scope(), name).unwrap();
    (provider, ledger)
}

/// How the scripted create mock answers `POST /sprites`.
#[derive(Clone, Copy)]
enum CreateReply {
    Created,
    BadRequest,
    /// Close the connection without answering (an ambiguous outcome).
    Drop,
}

/// What the scripted create mock saw: POSTs, and the ledger state of the
/// sprite's record at the moment each POST arrived (`None` = no record file).
#[derive(Default)]
struct CreateSeen {
    posts: usize,
    states_at_post: Vec<Option<String>>,
}

/// A create mock that, on each `POST /sprites`, reads `ledger/<name>.json`
/// (so the test proves the intent was written **before** the request) and
/// then answers per `reply`.
fn start_ledger_create_mock(
    ledger: std::path::PathBuf,
    name: &'static str,
    reply: CreateReply,
) -> (String, Arc<Mutex<CreateSeen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(CreateSeen::default()));
    let shared = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let shared = shared.clone();
            let ledger = ledger.clone();
            thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = stream;
                let mut line = String::new();
                if read_line(&mut reader, &mut line).is_none() {
                    return;
                }
                let method = line.split_whitespace().next().unwrap_or("").to_string();
                let mut content_length = 0usize;
                loop {
                    let mut h = String::new();
                    if read_line(&mut reader, &mut h).is_none() {
                        break;
                    }
                    let t = h.trim_end();
                    if t.is_empty() {
                        break;
                    }
                    if let Some(v) = t.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body); // best-effort: client may have disconnected
                }
                let (status, resp): (&str, Vec<u8>) = if method == "POST" {
                    let state = std::fs::read(ledger.join(format!("{name}.json")))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                        .and_then(|v| v["state"].as_str().map(str::to_string));
                    {
                        let mut seen = shared.lock().unwrap();
                        seen.posts += 1;
                        seen.states_at_post.push(state);
                    }
                    match reply {
                        CreateReply::Created => (
                            "200 OK",
                            format!(r#"{{"id":"x","name":"{name}","status":"cold"}}"#).into_bytes(),
                        ),
                        CreateReply::BadRequest => {
                            ("400 Bad Request", br#"{"error":"bad name"}"#.to_vec())
                        }
                        CreateReply::Drop => return, // close without a response
                    }
                } else {
                    ("404 Not Found", b"no route".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.len()
                );
                let _ = writer.write_all(head.as_bytes()); // best-effort: client may have disconnected
                let _ = writer.write_all(&resp); // best-effort: client may have disconnected
                let _ = writer.flush(); // best-effort: client may have disconnected
            });
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), seen)
}

fn ledger_state(ledger: &tempfile::TempDir, name: &str) -> Option<String> {
    thegn_svc::vps::registry::read_checked_at(ledger.path(), name)
        .unwrap()
        .map(|record| record.state)
}

#[test]
fn destroy_of_a_recorded_sprite_deletes_and_forgets_the_record() {
    let (base, deletes) = start_delete_mock(0);
    let (p, ledger) = recorded(&base, "tgtest1");
    rt().block_on(p.destroy("tgtest1")).unwrap();
    assert_eq!(*deletes.lock().unwrap(), 1);
    assert_eq!(ledger_state(&ledger, "tgtest1"), None, "record forgotten");
}

#[test]
fn create_writes_the_creating_record_before_the_post() {
    let ledger = tempfile::tempdir().unwrap();
    let (base, seen) =
        start_ledger_create_mock(ledger.path().to_path_buf(), "sx-new", CreateReply::Created);
    let p = SpritesProvider::new(&base, "tok", "sx-new")
        .with_scope(scope())
        .with_ledger_dir(ledger.path().to_path_buf());
    assert_eq!(rt().block_on(p.create()).unwrap().id, "sx-new");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.posts, 1);
    assert_eq!(
        seen.states_at_post,
        [Some("creating".to_string())],
        "the intent existed when the POST arrived"
    );
    assert_eq!(ledger_state(&ledger, "sx-new").as_deref(), Some("ready"));
}

#[test]
fn create_refused_with_400_leaves_no_record() {
    let ledger = tempfile::tempdir().unwrap();
    let (base, seen) = start_ledger_create_mock(
        ledger.path().to_path_buf(),
        "sx-new",
        CreateReply::BadRequest,
    );
    let p = SpritesProvider::new(&base, "tok", "sx-new")
        .with_scope(scope())
        .with_ledger_dir(ledger.path().to_path_buf());
    let err = rt().block_on(p.create()).unwrap_err();
    assert!(err.to_string().contains("400"), "{err}");
    assert_eq!(
        seen.lock().unwrap().posts,
        1,
        "a definite 4xx is not retried"
    );
    assert_eq!(ledger_state(&ledger, "sx-new"), None, "no record left");
}

#[test]
fn create_with_a_dropped_connection_keeps_the_creating_record() {
    let ledger = tempfile::tempdir().unwrap();
    let (base, seen) =
        start_ledger_create_mock(ledger.path().to_path_buf(), "sx-new", CreateReply::Drop);
    let p = SpritesProvider::new(&base, "tok", "sx-new")
        .with_scope(scope())
        .with_ledger_dir(ledger.path().to_path_buf());
    rt().block_on(p.create()).unwrap_err();
    assert!(seen.lock().unwrap().posts >= 1);
    assert_eq!(
        ledger_state(&ledger, "sx-new").as_deref(),
        Some("creating"),
        "an ambiguous create keeps its intent for the reaper"
    );
}

#[test]
fn create_refuses_an_echoed_name_that_differs() {
    let ledger = tempfile::tempdir().unwrap();
    let (base, _posts, _) = start_create_mock_with_echo(0, "other");
    let p = SpritesProvider::new(&base, "tok", "newone")
        .with_scope(scope())
        .with_ledger_dir(ledger.path().to_path_buf());
    let err = rt().block_on(p.create()).unwrap_err();
    assert!(err.to_string().contains("not the requested"), "{err:#}");
    assert_eq!(ledger_state(&ledger, "newone"), None);
}

/// The account API version 2 has when `scope()`'s is the one without a version.
fn versioned_scope() -> OwnerScope {
    OwnerScope {
        owner: scope().owner,
        account: "acct1-sprites-mock-v2".into(),
    }
}

/// Write `name`'s record as a build from before the account named the API
/// version did, and return it.
fn write_older_record(ledger: &std::path::Path, name: &str) -> thegn_svc::vps::registry::VpsRecord {
    use thegn_svc::vps::registry;
    thegn_svc::sprites::ledger::adopt_at(ledger, &scope(), name, 0).unwrap();
    let mut record = registry::read_checked_at(ledger, name).unwrap().unwrap();
    record.intent_id = None;
    registry::write_at(ledger, &record).unwrap();
    assert!(thegn_svc::sprites::ledger::is_unresolved(&record));
    record
}

/// THE-4682: a record written before the account named the API version moves to
/// version 2's account on the sprite's own creation marker, and only then.
///
/// The mock serves files over version 1's endpoints only; the decision depends
/// on the scope, not on the transport.
#[test]
fn api_version_2_claims_its_older_record_only_on_the_sprites_own_marker() {
    // Another controller's marker is no proof even once its lease has lapsed.
    let own = scope().owner;
    for (marker, claimed) in [
        (Some(own.as_str()), true),
        (Some("ctl-other-instance"), false),
        (None, false),
    ] {
        let mock = start_mock();
        if let Some(owner) = marker {
            stamp_marker(&mock.base_url, "tgtest1", owner, 0);
        }
        let (older, ledger) = scoped(&mock.base_url, "tgtest1");
        let record = write_older_record(ledger.path(), "tgtest1");
        let provider = older
            .with_scope(versioned_scope())
            .with_unversioned_account(scope().account);
        let result = rt().block_on(Provider::Sprites(provider).ensure_exists("tgtest1"));
        assert_eq!(result.is_ok(), claimed, "{marker:?}: {result:?}");
        let after = thegn_svc::vps::registry::read_checked_at(ledger.path(), "tgtest1")
            .unwrap()
            .unwrap();
        if claimed {
            assert_eq!(after.account, versioned_scope().account);
        } else {
            assert_eq!(after, record, "{marker:?}: the record stays put");
        }
    }
}

/// THE-4682: version 2 has an unrelated sprite of the recorded name. Destroying
/// it through version 2 is refused and the record is not touched.
#[test]
fn api_version_2_never_deletes_a_same_name_sprite_on_an_older_record() {
    let (base_url, deletes) = start_delete_mock_get(0, "200 OK");
    let (older, ledger) = scoped(&base_url, "sx-v1");
    let record = write_older_record(ledger.path(), "sx-v1");
    let provider = older
        .with_api_version(2)
        .with_scope(versioned_scope())
        .with_unversioned_account(scope().account);
    rt().block_on(provider.destroy("sx-v1"))
        .expect_err("a name is no proof of ownership");
    assert_eq!(*deletes.lock().unwrap(), 0, "no DELETE without proof");
    assert_eq!(
        thegn_svc::vps::registry::read_checked_at(ledger.path(), "sx-v1").unwrap(),
        Some(record)
    );
}

/// THE-4682: reusing a sprite on an older record alone must not stamp it, or
/// the stamp would later pass for proof of the record's API version.
#[test]
fn reuse_on_an_unresolved_record_writes_no_marker() {
    let mock = start_mock();
    let (provider, ledger) = scoped(&mock.base_url, "tgtest1");
    let record = write_older_record(ledger.path(), "tgtest1");
    rt().block_on(Provider::Sprites(provider).ensure_exists("tgtest1"))
        .unwrap();
    let requests = mock.recorded.lock().unwrap().clone();
    assert!(
        requests.iter().all(|request| request.method == "GET"),
        "{requests:?}"
    );
    assert_eq!(
        thegn_svc::vps::registry::read_checked_at(ledger.path(), "tgtest1").unwrap(),
        Some(record)
    );
}

/// THE-4682: markers stamped before the account named the API version still
/// recover a sprite for version 2, and other accounts' markers still refuse.
#[test]
fn api_version_2_accepts_its_older_creation_marker() {
    for (base, adopted) in [(scope().account, true), ("acct1-unrelated".into(), false)] {
        let mock = start_mock();
        stamp_marker(&mock.base_url, "tgtest1", "ctl-other-instance", 0);
        let (older, ledger) = scoped(&mock.base_url, "tgtest1");
        let versioned = versioned_scope();
        let provider = older
            .with_scope(versioned.clone())
            .with_unversioned_account(base);
        let result = rt().block_on(Provider::Sprites(provider).ensure_exists("tgtest1"));
        assert_eq!(result.is_ok(), adopted, "{result:?}");
        assert_eq!(
            thegn_svc::sprites::ledger::prove_owned_at(ledger.path(), &versioned, "tgtest1", &[])
                .is_ok(),
            adopted
        );
    }
}

/// THE-4682: a version 1 record is not taken by version 2 on the name alone.
#[test]
fn api_version_2_leaves_an_older_record_whose_sprite_it_lacks() {
    let (base_url, deletes) = start_delete_mock_get(0, "404 Not Found");
    let (older, ledger) = scoped(&base_url, "sx-v1");
    write_older_record(ledger.path(), "sx-v1");
    let provider = older
        .with_api_version(2)
        .with_scope(versioned_scope())
        .with_unversioned_account(scope().account);
    rt().block_on(provider.destroy("sx-v1")).unwrap();
    assert_eq!(*deletes.lock().unwrap(), 0, "no DELETE without proof");
    thegn_svc::sprites::ledger::prove_owned_at(ledger.path(), &scope(), "sx-v1", &[])
        .expect("the version 1 record survives");
}

#[test]
fn destroy_of_an_adopted_sprite_sends_one_delete() {
    // The sprite exists (probe GET answers 200) but is not ours until adopted.
    let (base, deletes) = start_delete_mock_get(0, "200 OK");
    let (p, ledger) = scoped(&base, "sx-adopted");
    // Not ours until adopted: no DELETE.
    rt().block_on(p.destroy("sx-adopted")).unwrap_err();
    assert_eq!(*deletes.lock().unwrap(), 0);
    assert_eq!(
        thegn_svc::sprites::ledger::adopt_at(ledger.path(), &scope(), "sx-adopted", 0).unwrap(),
        thegn_svc::sprites::ledger::AdoptOutcome::Adopted
    );
    assert_eq!(
        ledger_state(&ledger, "sx-adopted").as_deref(),
        Some("ready")
    );
    rt().block_on(p.destroy("sx-adopted")).unwrap();
    assert_eq!(*deletes.lock().unwrap(), 1, "exactly one DELETE");
    assert_eq!(
        ledger_state(&ledger, "sx-adopted"),
        None,
        "record forgotten"
    );
}

#[test]
fn write_private_uses_0600_mode() {
    // b162 credential custody: an agent login file lands owner-only.
    let mock = start_mock();
    let p = Provider::Sprites(SpritesProvider::new(&mock.base_url, "tok", "tgtest1"));
    rt().block_on(p.write_private("tgtest1", "/root/.codex/auth.json", b"{}"))
        .unwrap();
    let reqs = mock.recorded.lock().unwrap().clone();
    let w = reqs
        .iter()
        .find(|r| r.method == "PUT" && r.path.contains("/fs/write"))
        .expect("a write request");
    assert!(
        w.path.contains("mode=0600"),
        "a private write must be 0600: {}",
        w.path
    );
    assert!(!w.path.contains("mode=0644"), "{}", w.path);
    assert_eq!(w.body, b"{}");
}
