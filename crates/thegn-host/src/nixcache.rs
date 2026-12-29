//! Embedded host Nix binary cache.
//!
//! Serves the HOST `/nix/store` as a live HTTP binary cache (the standard
//! narinfo + NAR protocol) from a background task in the thegn process. A sprite
//! reaches it over the per-worktree reverse tunnel (a sandbox loopback port →
//! this server) and adds it as a nix substituter, so an in-sprite `nix develop`
//! *substitutes* prebuilt store paths from the host instead of building from
//! source. It generalizes the one-shot, per-devShell `file://` push (the removed
//! host-side devShell transfer) into a substituter for deliberately signed host
//! store closures.
//!
//! Trust: only store paths carrying this installation's exact signing-key name
//! are served. Narinfos include the matching `Sig:` line copied from the host
//! store, and sandboxes trust the installation public key while keeping Nix
//! signature verification enabled. Unsigned host objects are not reachable by
//! hash. The key is loaded lazily on the first cache request.
//!
//! Everything is async (`tokio::process` + streamed bodies) so a multi-GB NAR
//! never blocks the event loop; concurrent dumps are bounded by a semaphore.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::Stream;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::io::ReaderStream;

const STORE_DIR: &str = "/nix/store";
/// The loopback port the reverse tunnel binds INSIDE the sandbox for the host
/// cache; the sprite nix.conf substituter points at `http://127.0.0.1:<this>`.
/// Distinct from the llm-proxy tunnel port. The host side binds an ephemeral port
/// and the tunnel maps sandbox `SANDBOX_PORT` → that host port.
pub const SANDBOX_PORT: u16 = 8484;
/// Bound concurrent `nix-store --dump` subprocesses so a burst of substitutions
/// can't fork-bomb the host. Each held permit rides its NAR stream's lifetime.
static NAR_SEM: Semaphore = Semaphore::const_new(8);
/// How long a dump may linger after closing stdout before the stream errors
/// and the child is killed (dropped), freeing its `NAR_SEM` permit.
const NAR_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a client may accept no NAR bytes before the dump is killed and its
/// `NAR_SEM` permit freed. Well past the 30s `stalled-download-timeout` the
/// sandbox nix.conf sets, so only a client that is already gone hits it.
// mechanism: only frees resources held for a client that is already gone
const NAR_CLIENT_STALL: std::time::Duration = std::time::Duration::from_secs(120);
/// Bound concurrent `nix path-info` admission probes. The capability lane they
/// run on refuses (never queues) past its eight process-wide slots, while Nix
/// sends dozens of narinfo queries at once; waiting here keeps a query burst
/// from failing with 503s and leaves slots for the host's other probes.
static ADMISSION_SEM: Semaphore = Semaphore::const_new(ADMISSION_PROBES);
const ADMISSION_PROBES: usize = 6;

#[derive(Default)]
struct CacheTrust {
    install_key_name: Mutex<CacheTrustState>,
}

#[derive(Default)]
struct CacheTrustState {
    install_key_name: Option<String>,
    retry_after: Option<tokio::time::Instant>,
}

impl CacheTrust {
    async fn install_key_name(&self) -> Option<String> {
        self.install_key_name_with(|| async {
            let key_result =
                tokio::task::spawn_blocking(crate::nix_signing::ensure_install_key).await;
            match key_result {
                Ok(Ok(key)) => crate::nix_signing::install_key_name(&key).ok_or_else(|| {
                    tracing::warn!(target: "thegn::nixcache", "installation signing key has no valid key name; host cache is closed");
                }),
                Ok(Err(error)) => {
                    tracing::warn!(target: "thegn::nixcache", %error, "installation signing key unavailable; host cache is closed");
                    Err(())
                }
                Err(error) => {
                    tracing::warn!(target: "thegn::nixcache", %error, "installation signing key worker failed; host cache is closed");
                    Err(())
                }
            }
        })
        .await
    }

    async fn install_key_name_with<F, Fut>(&self, initialize: F) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, ()>>,
    {
        let mut state = self.install_key_name.lock().await;
        if let Some(name) = &state.install_key_name {
            return Some(name.clone());
        }
        if state
            .retry_after
            .is_some_and(|until| tokio::time::Instant::now() < until)
        {
            return None;
        }
        match initialize().await {
            Ok(name) => {
                state.install_key_name = Some(name.clone());
                state.retry_after = None;
                Some(name)
            }
            Err(()) => {
                state.retry_after =
                    Some(tokio::time::Instant::now() + std::time::Duration::from_millis(250));
                None
            }
        }
    }
}

/// A running cache server. Holding it keeps the background task alive; the bound
/// `port` is wired into the per-sprite reverse tunnel as the host target.
pub struct NixCacheHandle {
    pub port: u16,
    _task: tokio::task::JoinHandle<()>,
}

/// Bind `addr` (use port 0 for an ephemeral loopback port) and serve the cache in
/// a detached background task. Returns the actually-bound port.
pub async fn serve(addr: SocketAddr) -> anyhow::Result<NixCacheHandle> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let port = listener.local_addr()?.port();
    // host_cache only reaches a sprite over the resident musl bridge's reverse
    // tunnel. With no bridge binary resolvable, `agent` neither pushes the bridge
    // nor injects the :8484 substituter — this server binds but is unreachable
    // in-sprite, so the devShell silently builds FROM SOURCE. Warn loudly at the
    // one place that proves host_cache is on. (Fix: `just bridge`, or install
    // `.#default`, which now bundles `thegn-musl` beside the binary.)
    if crate::bridge_sup::bridge_binary_path().is_none() {
        tracing::warn!(
            target: "thegn::startup",
            "host_cache enabled but no `thegn-musl` bridge found (THEGN_BRIDGE_BINARY \
             unset and none beside the thegn binary) — the in-sprite :8484 cache \
             tunnel won't bind, so sprites build the devShell from source"
        );
    }
    let task = tokio::spawn(async move {
        if let Err(e) =
            axum::serve(listener, router(std::sync::Arc::new(CacheTrust::default()))).await
        {
            tracing::warn!(target: "thegn::nixcache", error = %e, "nix cache server exited");
        }
    });
    tracing::info!(target: "thegn::nixcache", port, "embedded host nix cache serving signed paths from {STORE_DIR}");
    Ok(NixCacheHandle { port, _task: task })
}

fn router(trust: std::sync::Arc<CacheTrust>) -> Router {
    // One root handler dispatches `nix-cache-info` + `<hash>.narinfo` (avoids any
    // static-vs-param route conflict); `/nar/{name}` is a deeper path, no overlap.
    Router::new()
        .route("/{file}", get(root_file))
        .route("/nar/{name}", get(nar))
        .with_state(trust)
}

/// Advertise the store + a priority BELOW cache.nixos.org (40) so nix prefers the
/// host only for paths it actually has, falling through to public caches otherwise.
fn nix_cache_info() -> Response {
    (
        [(header::CONTENT_TYPE, "text/x-nix-cache-info")],
        format!("StoreDir: {STORE_DIR}\nWantMassQuery: 1\nPriority: 30\n"),
    )
        .into_response()
}

/// Validate a 32-char Nix base32 store-path hash (alphabet omits e,o,t,u) before
/// touching the filesystem — defends the `<hash>-*` lookup against traversal/junk.
fn valid_hash(h: &str) -> bool {
    h.len() == 32
        && h.bytes().all(
            |b| matches!(b, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z'),
        )
}

fn hash_candidates_in(store_dir: &std::path::Path, hash: &str) -> Option<Vec<PathBuf>> {
    if !valid_hash(hash) {
        return None;
    }
    let prefix = format!("{hash}-");
    let entries = std::fs::read_dir(store_dir).ok()?;
    Some(
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                (name.starts_with(&prefix) && !name.ends_with(".drv")).then(|| entry.path())
            })
            .collect(),
    )
}

/// Scan off the async runtime, then ask Nix to validate every matching name.
/// Store siblings such as `.lock` can share a hash prefix with a real path.
async fn admitted_path(hash: &str, key_name: &str) -> anyhow::Result<Option<(PathBuf, String)>> {
    let (_, candidates) = scan_candidates(PathBuf::from(STORE_DIR), hash.to_string()).await?;
    admitted_candidate(candidates, |path| async move {
        narinfo_text(hash, &path, key_name)
            .await
            .map(|text| text.map(|text| (path, text)))
    })
    .await
}

async fn scan_candidates(
    store_dir: PathBuf,
    hash: String,
) -> anyhow::Result<(std::thread::ThreadId, Vec<PathBuf>)> {
    tokio::task::spawn_blocking(move || {
        let thread = std::thread::current().id();
        hash_candidates_in(&store_dir, &hash).map(|paths| (thread, paths))
    })
    .await
    .map_err(|error| anyhow::anyhow!("store scan worker failed: {error}"))?
    .ok_or_else(|| anyhow::anyhow!("store directory scan failed"))
}

async fn admitted_candidate<F, Fut>(
    candidates: Vec<PathBuf>,
    mut probe: F,
) -> anyhow::Result<Option<(PathBuf, String)>>
where
    F: FnMut(PathBuf) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<(PathBuf, String)>>>,
{
    for path in candidates {
        if let Some(admission) = probe(path).await? {
            return Ok(Some(admission));
        }
    }
    Ok(None)
}

/// The signing key could not be loaded right now. This must not be a 404: Nix
/// caches a missing narinfo on disk (an hour by default), so one failed load
/// would hide the path long after the key load is retried. The sandbox
/// nix.conf sets `fallback = true`, so a 503 still degrades to other sources.
fn key_unavailable() -> Response {
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

/// Root dispatch: `GET /nix-cache-info` or `GET /{hash}.narinfo`.
async fn root_file(
    State(trust): State<std::sync::Arc<CacheTrust>>,
    AxumPath(file): AxumPath<String>,
) -> Response {
    if file == "nix-cache-info" {
        return nix_cache_info();
    }
    let Some(hash) = file.strip_suffix(".narinfo") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !valid_hash(hash) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(key_name) = trust.install_key_name().await else {
        return key_unavailable();
    };
    let admission = match admitted_path(hash, &key_name).await {
        Ok(Some(admission)) => admission,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::warn!(target: "thegn::nixcache", %error, "store-path admission probe failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let (_, text) = admission;
    ([(header::CONTENT_TYPE, "text/x-nix-narinfo")], text).into_response()
}

/// Build a signed narinfo from `nix path-info --json`. Only signatures whose
/// key name exactly matches the installation key are emitted.
async fn narinfo_text(
    hash: &str,
    path: &std::path::Path,
    key_name: &str,
) -> anyhow::Result<Option<String>> {
    let path = path.to_path_buf();
    let mut command = std::process::Command::new("nix");
    command
        .args(["--extra-experimental-features", "nix-command"])
        .arg("path-info")
        .arg("--json")
        .arg(&path);
    narinfo_text_with_command(hash, path, key_name, command).await
}

async fn narinfo_text_with_command(
    hash: &str,
    path: PathBuf,
    key_name: &str,
    command: std::process::Command,
) -> anyhow::Result<Option<String>> {
    let out = admission_probe(move || {
        crate::bounded_git_probe::capture_capability(
            command,
            std::time::Duration::from_secs(5),
            1024 * 1024,
        )
    })
    .await??;
    if !out.status.success() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Ok(None);
    };
    Ok(narinfo_for(&path, hash, &v, key_name).ok())
}

/// Run one blocking admission probe off the runtime, queueing for a slot. The
/// probe itself owns the slot, so giving up on a slow one never frees it early.
async fn admission_probe<T: Send + 'static>(
    probe: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    let permit = ADMISSION_SEM.acquire().await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(6),
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            probe()
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("nix path-info probe queue timed out"))?
    .map_err(anyhow::Error::from)
}

#[derive(Debug, PartialEq, Eq)]
enum NarinfoRefusal {
    NotSigned,
    Malformed(&'static str),
}

impl std::fmt::Display for NarinfoRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSigned => {
                formatter.write_str("path has no signature from the installation key")
            }
            Self::Malformed(field) => write!(formatter, "path-info record has no valid {field}"),
        }
    }
}

fn narinfo_for(
    path: &std::path::Path,
    hash: &str,
    info: &serde_json::Value,
    key_name: &str,
) -> Result<String, NarinfoRefusal> {
    // Newer nix returns an object keyed by path; older returns a single-element
    // array. Take the one record either way.
    let rec = match info {
        serde_json::Value::Object(m) => m.values().next(),
        serde_json::Value::Array(a) => a.first(),
        _ => None,
    }
    .ok_or(NarinfoRefusal::Malformed("record"))?;

    let nar_hash = rec
        .get("narHash")
        .and_then(|x| x.as_str())
        .ok_or(NarinfoRefusal::Malformed("narHash"))?;
    let nar_size = rec
        .get("narSize")
        .and_then(serde_json::Value::as_u64)
        .ok_or(NarinfoRefusal::Malformed("narSize"))?;
    let signatures: Vec<&str> = rec
        .get("signatures")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter(|signature| {
            signature
                .split_once(':')
                .is_some_and(|(name, _)| name == key_name)
        })
        .collect();
    if signatures.is_empty() {
        return Err(NarinfoRefusal::NotSigned);
    }
    let basename = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let refs: Vec<String> = rec
        .get("references")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|r| r.as_str()).map(basename).collect())
        .unwrap_or_default();

    let mut s = String::new();
    writeln!(s, "StorePath: {}", path.display()).expect("writing to String cannot fail");
    writeln!(s, "URL: nar/{hash}.nar").expect("writing to String cannot fail");
    s.push_str("Compression: none\n");
    writeln!(s, "NarHash: {nar_hash}").expect("writing to String cannot fail");
    writeln!(s, "NarSize: {nar_size}").expect("writing to String cannot fail");
    writeln!(s, "References: {}", refs.join(" ")).expect("writing to String cannot fail");
    if let Some(d) = rec
        .get("deriver")
        .and_then(|x| x.as_str())
        .filter(|d| !d.is_empty())
    {
        writeln!(s, "Deriver: {}", basename(d)).expect("writing to String cannot fail");
    }
    for signature in signatures {
        writeln!(s, "Sig: {signature}").expect("writing to String cannot fail");
    }
    Ok(s)
}

/// `GET /nar/{hash}.nar` — stream an admitted NAR via `nix-store --dump`, with
/// constant memory (the tunnel applies backpressure).
async fn nar(
    State(trust): State<std::sync::Arc<CacheTrust>>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let hash = name.strip_suffix(".nar").unwrap_or(&name);
    if !valid_hash(hash) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(key_name) = trust.install_key_name().await else {
        return key_unavailable();
    };
    let (path, _) = match admitted_path(hash, &key_name).await {
        Ok(Some(admission)) => admission,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::warn!(target: "thegn::nixcache", %error, "store-path admission probe failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    // Bound concurrent dumps; the permit lives as long as the stream.
    let Ok(permit) = NAR_SEM.acquire().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut child = match Command::new("nix-store")
        .arg("--dump")
        .arg(&path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true) // client disconnect drops the stream → kills the dump
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(target: "thegn::nixcache", error = %e, "nix-store --dump spawn failed");
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let Some(stdout) = child.stdout.take() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        [(header::CONTENT_TYPE, "application/x-nix-nar")],
        Body::from_stream(stall_bounded(
            nar_stream(stdout, child, permit, NAR_EXIT_WAIT),
            NAR_CLIENT_STALL,
        )),
    )
        .into_response()
}

/// A NAR byte stream that owns the `nix-store --dump` child (so it's killed on
/// client disconnect via `kill_on_drop`) and the concurrency permit (released
/// when streaming ends). At stdout EOF it reaps the child: a dump that exited
/// unsuccessfully yields a final error, so the response aborts instead of
/// ending cleanly with a truncated NAR.
fn nar_stream(
    stdout: tokio::process::ChildStdout,
    child: Child,
    permit: tokio::sync::SemaphorePermit<'static>,
    exit_wait: std::time::Duration,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    use futures::StreamExt as _;
    futures::stream::unfold(
        Some((ReaderStream::new(stdout), child, permit)),
        move |state| async move {
            let (mut inner, mut child, permit) = state?;
            match inner.next().await {
                Some(item) => Some((item, Some((inner, child, permit)))),
                None => match tokio::time::timeout(exit_wait, child.wait()).await {
                    Err(_) => Some((
                        Err(std::io::Error::other(
                            "nix-store --dump did not exit after closing stdout",
                        )),
                        None,
                    )),
                    Ok(Ok(status)) if status.success() => None,
                    Ok(Ok(status)) => Some((
                        Err(std::io::Error::other(format!(
                            "nix-store --dump exited unsuccessfully: {status}"
                        ))),
                        None,
                    )),
                    Ok(Err(error)) => Some((Err(error), None)),
                },
            }
        },
    )
}

/// Drive `stream` from its own task so it is dropped once the client accepts
/// nothing for `stall`. A body is not polled while its socket is blocked, so a
/// half-open tunnel (a sandbox suspended mid-download) would otherwise hold the
/// dump and its `NAR_SEM` permit until eight of them wedge every later NAR.
/// A stalled body ends in an error, never as a complete response.
fn stall_bounded(
    stream: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    stall: std::time::Duration,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    use futures::StreamExt as _;
    use tokio::sync::mpsc::error::SendTimeoutError;
    // `None` marks a clean end; a channel closed without it was cut short.
    let (tx, rx) = tokio::sync::mpsc::channel::<Option<std::io::Result<Bytes>>>(1);
    tokio::spawn(async move {
        let mut stream = std::pin::pin!(stream);
        loop {
            let item = tokio::select! {
                item = stream.next() => item,
                () = tx.closed() => return,
            };
            let ended = item.is_none();
            match tx.send_timeout(item, stall).await {
                Ok(()) if !ended => {}
                Ok(()) | Err(SendTimeoutError::Closed(_)) => return,
                Err(SendTimeoutError::Timeout(_)) => {
                    tracing::warn!(target: "thegn::nixcache", "client stopped reading a NAR; dropping the dump");
                    return;
                }
            }
        }
    });
    futures::stream::unfold(Some(rx), |rx| async move {
        let mut rx = rx?;
        match rx.recv().await {
            Some(Some(item)) => Some((item, Some(rx))),
            Some(None) => None,
            None => Some((
                Err(std::io::Error::other(
                    "NAR transfer stalled and was dropped",
                )),
                None,
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTALL_KEY_NAME: &str = "thegn-0123456789abcdef-1";

    fn signed_record() -> serde_json::Value {
        serde_json::json!({
            "narHash": "sha256-raw-hash-from-fixture",
            "narSize": 42,
            "references": ["/nix/store/11111111111111111111111111111111-reference"],
            "signatures": [
                "cache.nixos.org-1:AAAA",
                "thegn-0123456789abcdef-1:BBBB"
            ]
        })
    }

    fn narinfo(info: serde_json::Value) -> Result<String, NarinfoRefusal> {
        narinfo_for(
            std::path::Path::new("/nix/store/0123456789abcdef0123456789abcdef-package"),
            "0123456789abcdef0123456789abcdef",
            &info,
            INSTALL_KEY_NAME,
        )
    }

    #[test]
    fn narinfo_carries_only_the_install_key_signature() {
        let info = serde_json::json!({
            "/nix/store/0123456789abcdef0123456789abcdef-package": signed_record()
        });
        let text = narinfo(info).unwrap();
        for line in [
            "StorePath: /nix/store/0123456789abcdef0123456789abcdef-package\n",
            "NarHash: sha256-raw-hash-from-fixture\n",
            "NarSize: 42\n",
            "References: 11111111111111111111111111111111-reference\n",
            "Sig: thegn-0123456789abcdef-1:BBBB\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in {text}");
        }
        assert!(
            !text.contains("cache.nixos.org-1"),
            "foreign signature leaked: {text}"
        );
    }

    #[test]
    fn narinfo_refuses_a_path_without_the_install_key_signature() {
        for signatures in [
            None,
            Some(vec![]),
            Some(vec!["cache.nixos.org-1:AAAA"]),
            Some(vec!["thegn-0123456789abcdef-1x:CCCC"]),
        ] {
            let mut record = serde_json::json!({
                "narHash": "sha256-raw-hash-from-fixture",
                "narSize": 42
            });
            if let Some(signatures) = signatures {
                record["signatures"] = serde_json::json!(signatures);
            }
            let info = serde_json::json!({
                "/nix/store/0123456789abcdef0123456789abcdef-package": record
            });
            assert_eq!(narinfo(info), Err(NarinfoRefusal::NotSigned));
        }
    }

    #[test]
    fn narinfo_accepts_both_path_info_shapes() {
        let object = serde_json::json!({
            "/nix/store/0123456789abcdef0123456789abcdef-package": signed_record()
        });
        let array = serde_json::json!([signed_record()]);
        assert_eq!(narinfo(object).unwrap(), narinfo(array).unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn production_capture_admits_signed_path_info_json() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = directory.path().join("path-info-fixture");
        let json = serde_json::json!({
            "/nix/store/0123456789abcdef0123456789abcdef-package": signed_record()
        })
        .to_string();
        std::fs::write(&fixture, format!("#!/bin/sh\nprintf '%s' '{}'\n", json)).unwrap();
        fn make_executable(path: &std::path::Path) {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(path, permissions).unwrap();
        }
        make_executable(&fixture);
        let command = std::process::Command::new(&fixture);
        let text = narinfo_text_with_command(
            "0123456789abcdef0123456789abcdef",
            PathBuf::from("/nix/store/0123456789abcdef0123456789abcdef-package"),
            INSTALL_KEY_NAME,
            command,
        )
        .await
        .unwrap()
        .expect("signed narinfo");
        assert!(text.contains("Sig: thegn-0123456789abcdef-1:BBBB\n"));
    }

    #[test]
    fn narinfo_accepts_signed_records_with_large_reference_lists() {
        let mut record = signed_record();
        record["references"] = serde_json::json!(
            (0..600)
                .map(|i| { format!("/nix/store/{i:032x}-reference-name-that-adds-bytes") })
                .collect::<Vec<_>>()
        );
        let input = serde_json::to_vec(&record).unwrap();
        assert!(input.len() > 16 * 1024);
        assert!(
            narinfo(serde_json::json!([record]))
                .unwrap()
                .contains("References:")
        );
    }

    #[test]
    fn narinfo_refuses_malformed_records() {
        let missing_hash =
            serde_json::json!({"narSize": 42, "signatures": ["thegn-0123456789abcdef-1:BBBB"]});
        let missing_size = serde_json::json!({"narHash": "sha256-raw-hash-from-fixture", "signatures": ["thegn-0123456789abcdef-1:BBBB"]});
        let missing_hash = serde_json::json!({
            "/nix/store/0123456789abcdef0123456789abcdef-package": missing_hash
        });
        let missing_size = serde_json::json!({
            "/nix/store/0123456789abcdef0123456789abcdef-package": missing_size
        });
        assert_eq!(
            narinfo(missing_hash),
            Err(NarinfoRefusal::Malformed("narHash"))
        );
        assert_eq!(
            narinfo(missing_size),
            Err(NarinfoRefusal::Malformed("narSize"))
        );
    }

    #[test]
    fn valid_hash_accepts_real_and_rejects_junk() {
        // 32-char nix base32 (real-looking).
        assert!(valid_hash("0i6vphsl4f9i9zjy9p0gp2bgrza8b8gz"));
        assert!(!valid_hash("short"));
        assert!(!valid_hash("0123456789abcdefghijklmnopqrstuv")); // contains e,o
        assert!(!valid_hash("../../etc/passwd"));
        assert!(!valid_hash(&"a".repeat(33)));
    }

    #[tokio::test]
    async fn hash_candidates_keep_valid_store_names_while_exposing_prefix_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "0i6vphsl4f9i9zjy9p0gp2bgrza8b8gz";
        for name in [format!("{hash}-Cargo.lock"), format!("{hash}-package.lock")] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let candidates = hash_candidates_in(dir.path(), hash).unwrap();
        assert_eq!(candidates.len(), 2);
        let accepted = dir.path().join(format!("{hash}-Cargo.lock"));
        let rejected = dir.path().join(format!("{hash}-package.lock"));
        let admitted = admitted_candidate(vec![rejected.clone(), accepted.clone()], |path| {
            let accepted = accepted.clone();
            async move {
                if path == accepted {
                    Ok(Some((path, "narinfo".to_string())))
                } else {
                    Ok(None)
                }
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            admitted.0.file_name().unwrap().to_str().unwrap(),
            format!("{hash}-Cargo.lock")
        );
        assert_eq!(admitted.1, "narinfo");
    }

    #[tokio::test]
    async fn store_candidate_scan_runs_on_blocking_worker() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "0i6vphsl4f9i9zjy9p0gp2bgrza8b8gz";
        let path = dir.path().join(format!("{hash}-package"));
        std::fs::write(&path, b"").unwrap();
        let caller = std::thread::current().id();
        let (worker, candidates) = scan_candidates(dir.path().to_path_buf(), hash.to_string())
            .await
            .unwrap();
        assert_ne!(worker, caller);
        assert_eq!(candidates, vec![path]);
    }

    #[tokio::test]
    async fn cache_trust_retries_after_a_failed_key_load() {
        let trust = std::sync::Arc::new(CacheTrust::default());
        let loads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut callers = Vec::new();
        for _ in 0..8 {
            let trust = std::sync::Arc::clone(&trust);
            let loads = std::sync::Arc::clone(&loads);
            callers.push(tokio::spawn(async move {
                trust
                    .install_key_name_with(|| async move {
                        loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        Err(())
                    })
                    .await
            }));
        }
        for caller in callers {
            assert_eq!(caller.await.unwrap(), None);
        }
        assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            trust
                .install_key_name_with(|| async { Ok("unused".to_string()) })
                .await,
            None,
            "cooldown rejects a retry promptly"
        );
        tokio::time::sleep(std::time::Duration::from_millis(260)).await;
        assert_eq!(
            trust
                .install_key_name_with(|| async { Ok("thegn-test-1".to_string()) })
                .await
                .as_deref(),
            Some("thegn-test-1")
        );
        assert_eq!(
            trust
                .install_key_name_with(|| async { Ok("unexpected-key".to_string()) })
                .await
                .as_deref(),
            Some("thegn-test-1")
        );
    }

    /// Regression: a failed key load answered 404, which Nix caches as "path
    /// absent" for an hour, defeating the 250ms key-load retry.
    #[tokio::test]
    async fn an_unavailable_signing_key_is_a_retryable_error_not_a_miss() {
        let trust = std::sync::Arc::new(CacheTrust::default());
        // In cooldown after a failed load, so no real key is touched.
        trust.install_key_name.lock().await.retry_after =
            Some(tokio::time::Instant::now() + std::time::Duration::from_secs(600));
        let hash = "0i6vphsl4f9i9zjy9p0gp2bgrza8b8gz";
        let narinfo = root_file(
            State(std::sync::Arc::clone(&trust)),
            AxumPath(format!("{hash}.narinfo")),
        )
        .await;
        assert_eq!(narinfo.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = nar(State(trust), AxumPath(format!("{hash}.nar"))).await;
        assert_eq!(body.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Regression: admission probes ran unbounded into the eight-slot
    /// capability lane, which refuses the ninth, so a normal Nix query burst
    /// got 503s for paths the host has.
    #[tokio::test]
    async fn a_query_burst_queues_for_admission_probe_slots() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);
        let probes = (0..24).map(|i| {
            admission_probe(move || {
                PEAK.fetch_max(ACTIVE.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
                ACTIVE.fetch_sub(1, Ordering::SeqCst);
                i
            })
        });
        let done: Vec<i32> = futures::future::try_join_all(probes).await.unwrap();
        assert_eq!(done, (0..24).collect::<Vec<_>>());
        let peak = PEAK.load(Ordering::SeqCst);
        assert!(peak <= ADMISSION_PROBES, "{peak} probes ran at once");
    }

    /// Regression: a client that stopped reading without closing pinned the
    /// dump and its permit forever.
    #[tokio::test]
    async fn a_stalled_client_releases_the_dump_and_sees_an_error() {
        use futures::StreamExt as _;
        let held = std::sync::Arc::new(());
        let guard = std::sync::Arc::clone(&held);
        let endless = futures::stream::repeat_with(move || {
            let _dump = &guard;
            Ok(Bytes::from_static(b"nar"))
        });
        let body = stall_bounded(endless, std::time::Duration::from_millis(50));
        // Never poll `body`: the socket is blocked.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while std::sync::Arc::strong_count(&held) > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the stalled stream is dropped");
        let items: Vec<_> = body.collect().await;
        assert!(items.last().expect("stream yields items").is_err());
    }

    /// The client going away drops an idle dump without waiting for the stall.
    #[tokio::test]
    async fn a_disconnected_client_releases_an_idle_dump() {
        let held = std::sync::Arc::new(());
        let guard = std::sync::Arc::clone(&held);
        let idle = futures::stream::poll_fn(move |_| {
            let _dump = &guard;
            std::task::Poll::Pending
        });
        drop(stall_bounded(idle, std::time::Duration::from_secs(600)));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while std::sync::Arc::strong_count(&held) > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the abandoned stream is dropped");
    }

    #[cfg(unix)]
    async fn collect_nar(script: &str) -> Vec<std::io::Result<Bytes>> {
        collect_nar_with(script, NAR_EXIT_WAIT).await
    }

    #[cfg(unix)]
    async fn collect_nar_with(
        script: &str,
        exit_wait: std::time::Duration,
    ) -> Vec<std::io::Result<Bytes>> {
        use futures::StreamExt as _;
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let permit = NAR_SEM.acquire().await.unwrap();
        stall_bounded(
            nar_stream(stdout, child, permit, exit_wait),
            NAR_CLIENT_STALL,
        )
        .collect()
        .await
    }

    /// Regression: the NAR body used to end cleanly at stdout EOF whatever the
    /// dump's exit status, serving a truncated NAR as a complete 200 response.
    #[cfg(unix)]
    #[tokio::test]
    async fn nar_stream_reports_a_failed_dump_as_a_stream_error() {
        let items = collect_nar("printf partial; exit 3").await;
        let data: Vec<u8> = items
            .iter()
            .filter_map(|item| item.as_ref().ok())
            .flat_map(|bytes| bytes.iter().copied())
            .collect();
        assert_eq!(data, b"partial");
        let last = items.last().expect("stream yields items");
        assert!(last.is_err(), "a failed dump must end in an error");
    }

    /// A dump that closes stdout but keeps running must not pin the stream
    /// (and its `NAR_SEM` permit) forever.
    #[cfg(unix)]
    #[tokio::test]
    async fn nar_stream_errors_when_the_dump_hangs_after_closing_stdout() {
        let items = collect_nar_with(
            "printf partial; exec 1>&-; exec sleep 60",
            std::time::Duration::from_millis(200),
        )
        .await;
        let last = items.last().expect("stream yields items");
        assert!(last.is_err(), "a hung dump must end in an error");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nar_stream_ends_cleanly_after_a_successful_dump() {
        let items = collect_nar("printf whole").await;
        assert!(items.iter().all(Result::is_ok));
        let data: Vec<u8> = items
            .into_iter()
            .flat_map(|item| item.unwrap().to_vec())
            .collect();
        assert_eq!(data, b"whole");
    }

    #[test]
    fn cache_info_responds_ok() {
        // Priority 30 < cache.nixos.org's 40 → host preferred only for what it has.
        assert_eq!(nix_cache_info().status(), StatusCode::OK);
    }

    async fn curl_status(url: &str) -> String {
        let output = Command::new("curl")
            .args(["-sS", "-o", "/dev/null", "-w", "%{http_code}", url])
            .output()
            .await
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    /// End-to-end against the REAL host /nix/store (needs nix + curl). Manual:
    /// `cargo test -p thegn-host serves_real_store_path -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs the host nix store + curl"]
    async fn serves_real_store_path() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let h = serve("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let base = format!("http://127.0.0.1:{}", h.port);

        assert_eq!(curl_status(&format!("{base}/nix-cache-info")).await, "200");

        let key_name = crate::nix_signing::install_key_name(
            &crate::nix_signing::ensure_install_key().unwrap(),
        )
        .unwrap();
        // Pick a real store entry that is not signed by this installation key.
        let entries = std::fs::read_dir(STORE_DIR)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| {
                n.as_bytes().get(32) == Some(&b'-') && valid_hash(&n[..32]) && !n.ends_with(".drv")
            })
            .collect::<Vec<_>>();
        let mut unsigned_entry = None;
        for candidate in entries {
            let hash = &candidate[..32];
            let path = PathBuf::from(format!("{STORE_DIR}/{candidate}"));
            let output = Command::new("nix")
                .args([
                    "--extra-experimental-features",
                    "nix-command",
                    "path-info",
                    "--json",
                ])
                .arg(&path)
                .output()
                .await
                .unwrap();
            if !output.status.success() {
                continue;
            }
            let Ok(info) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
                continue;
            };
            if matches!(
                narinfo_for(&path, hash, &info, &key_name),
                Err(NarinfoRefusal::NotSigned)
            ) {
                unsigned_entry = Some(candidate);
                break;
            }
        }
        let entry = unsigned_entry.expect("an unsigned host store entry");
        let hash = &entry[..32];
        assert_eq!(curl_status(&format!("{base}/{hash}.narinfo")).await, "404");
        assert_eq!(curl_status(&format!("{base}/nar/{hash}.nar")).await, "404");
    }
}
