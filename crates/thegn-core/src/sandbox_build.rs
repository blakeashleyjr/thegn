//! Dockerfile image builds for OCI sandboxes — split out of the (ratchet-capped)
//! `sandbox.rs`. A devcontainer `build` block (or any future `[sandbox] build`)
//! becomes a synchronous `<runtime> build -t <tag> …` run *before* the container
//! is created, driven through the same `oci_prefix` as every other runtime call
//! so it targets the right daemon (rootful podman, an `oci_host` remote, …).
//!
//! The tag binds the build declaration, safely-read Dockerfile bytes, and a
//! bounded digest of the build context. `.dockerignore` is not interpreted, so
//! ignored files can cause an extra rebuild. File mode bits are not included,
//! so a chmod-only change does not change the tag. The argv + tag
//! construction are unit-tested here; only [`build_image`] touches a
//! subprocess (a `cov_ignore` seam exercised by `test/smoke.sh`).

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::sandbox::{SandboxSpec, oci_prefix};

/// A Dockerfile build request. Paths are **already resolved to absolute** by the
/// caller (e.g. the devcontainer overlay resolves them against the
/// `.devcontainer` directory), so this module treats them verbatim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxBuild {
    /// Absolute path to the Dockerfile.
    pub dockerfile: String,
    /// Absolute path to the build context directory.
    pub context: String,
    /// `--build-arg` values (stable order for a deterministic argv/tag).
    pub args: BTreeMap<String, String>,
    /// `--target` stage, if any.
    pub target: Option<String>,
}

/// Hash a Dockerfile without following a symlink or blocking on a FIFO.
pub fn dockerfile_sha256(path: &Path) -> io::Result<String> {
    let mut file = crate::fsperm::open_regular_file_nofollow(path)?;
    let mut hasher = Sha256::new();
    hash_reader(&mut file, &mut hasher)?;
    Ok(crate::util::hex_lower(hasher.finalize()))
}

/// Maximum build-context entries visited when computing an image tag.
pub const CONTEXT_DIGEST_MAX_ENTRIES: usize = 2048;
/// Maximum regular-file bytes read when computing an image tag.
pub const CONTEXT_DIGEST_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Why a build context could not be digested safely within its bounds.
#[derive(Debug)]
pub enum ContextDigestError {
    TooManyEntries { limit: usize },
    TooManyBytes { limit: u64 },
    TooDeep { limit: usize },
    Io { path: PathBuf, error: io::Error },
}

impl std::fmt::Display for ContextDigestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyEntries { limit } => write!(f, "more than {limit} entries"),
            Self::TooManyBytes { limit } => write!(f, "more than {limit} bytes of files"),
            Self::TooDeep { limit } => {
                write!(f, "build context is deeper than {limit} directories")
            }
            Self::Io { path, error } => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for ContextDigestError {}

struct ContextDigestState {
    hasher: Sha256,
    entries: usize,
    bytes: u64,
    max_entries: usize,
    max_bytes: u64,
}

fn check_context_file_size(
    path: &Path,
    initial_len: u64,
    bytes_read: u64,
) -> Result<(), ContextDigestError> {
    if bytes_read != initial_len {
        return Err(ContextDigestError::Io {
            path: path.to_path_buf(),
            error: io::Error::new(
                io::ErrorKind::InvalidData,
                "file changed while computing the build-context digest",
            ),
        });
    }
    Ok(())
}

/// Hash a bounded build context without following entry symlinks. `.dockerignore` is
/// not interpreted, so an ignored file may cause an extra rebuild. File mode bits
/// are not included, so a chmod-only change does not change the digest.
pub fn context_sha256(root: &Path) -> Result<String, ContextDigestError> {
    context_sha256_bounded(root, CONTEXT_DIGEST_MAX_ENTRIES, CONTEXT_DIGEST_MAX_BYTES)
}

pub(crate) fn context_sha256_bounded(
    root: &Path,
    max_entries: usize,
    max_bytes: u64,
) -> Result<String, ContextDigestError> {
    const MAX_DEPTH: usize = 32;
    fn walk(
        dir: &Path,
        relative: &Path,
        depth: usize,
        state: &mut ContextDigestState,
    ) -> Result<(), ContextDigestError> {
        if depth > MAX_DEPTH {
            return Err(ContextDigestError::TooDeep { limit: MAX_DEPTH });
        }
        let entries = std::fs::read_dir(dir).map_err(|error| ContextDigestError::Io {
            path: dir.to_path_buf(),
            error,
        })?;
        let mut sorted_entries = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| ContextDigestError::Io {
                path: dir.to_path_buf(),
                error,
            })?;
            let name = entry.file_name();
            if depth == 0 && name == ".git" {
                continue;
            }
            state.entries += 1;
            if state.entries > state.max_entries {
                return Err(ContextDigestError::TooManyEntries {
                    limit: state.max_entries,
                });
            }
            sorted_entries.push((name, entry.path()));
        }
        sorted_entries
            .sort_by(|left, right| left.0.as_encoded_bytes().cmp(right.0.as_encoded_bytes()));

        for (name, path) in sorted_entries {
            let relative_path = relative.join(name);
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|error| ContextDigestError::Io {
                    path: path.clone(),
                    error,
                })?;
            let relative_bytes = relative_path.as_os_str().as_encoded_bytes();
            if metadata.file_type().is_dir() {
                state.hasher.update(*b"d");
                hash_field(&mut state.hasher, relative_bytes);
                walk(&path, &relative_path, depth + 1, state)?;
            } else if metadata.file_type().is_file() {
                state.hasher.update(*b"f");
                hash_field(&mut state.hasher, relative_bytes);
                let remaining = state.max_bytes.saturating_sub(state.bytes);
                let mut file =
                    crate::fsperm::open_regular_file_nofollow(&path).map_err(|error| {
                        ContextDigestError::Io {
                            path: path.clone(),
                            error,
                        }
                    })?;
                let initial_len = file
                    .metadata()
                    .map_err(|error| ContextDigestError::Io {
                        path: path.clone(),
                        error,
                    })?
                    .len();
                let mut file_hasher = Sha256::new();
                let mut bounded = (&mut file).take(remaining.saturating_add(1));
                let read = hash_reader(&mut bounded, &mut file_hasher).map_err(|error| {
                    ContextDigestError::Io {
                        path: path.clone(),
                        error,
                    }
                })?;
                if read > remaining {
                    return Err(ContextDigestError::TooManyBytes {
                        limit: state.max_bytes,
                    });
                }
                check_context_file_size(&path, initial_len, read)?;
                state.bytes += read;
                state.hasher.update(read.to_be_bytes());
                hash_field(
                    &mut state.hasher,
                    crate::util::hex_lower(file_hasher.finalize()).as_bytes(),
                );
            } else if metadata.file_type().is_symlink() {
                state.hasher.update(*b"l");
                hash_field(&mut state.hasher, relative_bytes);
                let target = std::fs::read_link(&path).map_err(|error| ContextDigestError::Io {
                    path: path.clone(),
                    error,
                })?;
                hash_field(&mut state.hasher, target.as_os_str().as_encoded_bytes());
            } else {
                state.hasher.update(*b"o");
                hash_field(&mut state.hasher, relative_bytes);
            }
        }
        Ok(())
    }

    let mut state = ContextDigestState {
        hasher: Sha256::new(),
        entries: 0,
        bytes: 0,
        max_entries,
        max_bytes,
    };
    state.hasher.update(b"thegn.dc-build-context.v1\0");
    // The context path comes from trusted devcontainer configuration. Resolve
    // the root once so a configured symlink-to-directory is accepted, while
    // all entries below it remain no-follow.
    let canonical_root = root
        .canonicalize()
        .map_err(|error| ContextDigestError::Io {
            path: root.to_path_buf(),
            error,
        })?;
    let root_metadata =
        std::fs::symlink_metadata(&canonical_root).map_err(|error| ContextDigestError::Io {
            path: canonical_root.clone(),
            error,
        })?;
    if !root_metadata.file_type().is_dir() {
        return Err(ContextDigestError::Io {
            path: canonical_root.clone(),
            error: io::Error::new(
                io::ErrorKind::InvalidInput,
                "build context is not a directory",
            ),
        });
    }
    walk(&canonical_root, Path::new(""), 0, &mut state)?;
    Ok(crate::util::hex_lower(state.hasher.finalize()))
}

/// Longest basename slug [`content_tag`] keeps, reserving room for Docker's
/// `docker.io/library/` normalization before the OCI name limit is checked.
const CONTENT_TAG_SLUG_MAX: usize = 255 - "docker.io/library/thegn-dc-".len();

/// A stable, local image tag for a build. The versioned SHA-256 covers the
/// build declaration, Dockerfile bytes, and bounded build-context digest when
/// safely available. If both digests are absent, the tag covers only the build
/// declaration. The v3 domain causes one rebuild after upgrading from v2.
/// `basename` is a human hint (e.g. the repo name); it is slugified.
pub fn content_tag(
    basename: &str,
    b: &SandboxBuild,
    dockerfile_sha256: Option<&str>,
    context_sha256: Option<&str>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"thegn.dc-build-tag.v3\0");
    hash_field(&mut hasher, b.dockerfile.as_bytes());
    hash_field(&mut hasher, b.context.as_bytes());
    hasher.update((b.args.len() as u64).to_be_bytes());
    for (key, value) in &b.args {
        hash_field(&mut hasher, key.as_bytes());
        hash_field(&mut hasher, value.as_bytes());
    }
    hash_optional_field(&mut hasher, b.target.as_deref());
    hash_optional_field(&mut hasher, dockerfile_sha256);
    hash_optional_field(&mut hasher, context_sha256);
    let digest = hasher.finalize();
    let slug: String = basename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    // Docker validates the normalized `docker.io/library/<name>` repository,
    // so reserve room for that prefix as well as our own. The slug is ASCII,
    // making byte slicing char-safe.
    let slug = slug.trim_matches('-');
    let slug = slug[..slug.len().min(CONTENT_TAG_SLUG_MAX)].trim_end_matches('-');
    let slug = if slug.is_empty() { "img" } else { slug };
    format!(
        "thegn-dc-{slug}:{digest_hex}",
        digest_hex = crate::util::hex_lower(digest)
    )
}

fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

fn hash_reader(reader: &mut impl Read, hasher: &mut Sha256) -> io::Result<u64> {
    let mut buffer = [0; 8192];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(total);
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
}

fn hash_optional_field(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hash_field(hasher, value.as_bytes());
        }
        None => hasher.update([0]),
    }
}

/// The `build …` subcommand argv (the runtime binary + any daemon flags come
/// from `oci_prefix`, so this starts at `build`). Pure.
pub fn build_argv(tag: &str, b: &SandboxBuild) -> Vec<String> {
    let mut argv = vec![
        "build".into(),
        "-t".into(),
        tag.to_string(),
        "-f".into(),
        b.dockerfile.clone(),
    ];
    for (k, v) in &b.args {
        argv.push("--build-arg".into());
        argv.push(format!("{k}={v}"));
    }
    if let Some(t) = &b.target {
        argv.push("--target".into());
        argv.push(t.clone());
    }
    argv.push(b.context.clone());
    argv
}

/// Longest stderr line [`build_image`] keeps for a failed build's message.
const BUILD_ERROR_LINE_MAX: usize = 4096;
/// Suffix added when a kept diagnostic line was truncated.
const TRUNCATION_MARKER: &str = "…";

/// One input line's bounded diagnostic bytes and complete-line metadata.
#[derive(Default)]
struct DiagnosticLine {
    retained: Vec<u8>,
    truncated: bool,
    last_byte: Option<u8>,
    nonblank: bool,
    pending: [u8; 4],
    pending_len: usize,
}

impl DiagnosticLine {
    fn clear(&mut self) {
        self.retained.clear();
        self.truncated = false;
        self.last_byte = None;
        self.nonblank = false;
        self.pending_len = 0;
    }

    fn feed(&mut self, body: &[u8], max: usize) {
        if let Some(&byte) = body.last() {
            self.last_byte = Some(byte);
        }
        let room = max.saturating_sub(self.retained.len());
        let keep = body.len().min(room);
        self.retained.extend_from_slice(&body[..keep]);
        if keep < body.len() {
            self.truncated = true;
        }
        self.note_blankness(body);
    }

    /// Track whether the complete line, decoded like `from_utf8_lossy`, holds
    /// any non-whitespace character. Pending bytes are an incomplete UTF-8
    /// sequence carried across read and line-piece boundaries.
    fn note_blankness(&mut self, body: &[u8]) {
        if self.nonblank {
            return;
        }
        for &byte in body {
            if byte < 0x80 {
                if self.pending_len > 0 || !char::from(byte).is_whitespace() {
                    self.nonblank = true;
                    return;
                }
                continue;
            }
            if self.pending_len == self.pending.len() {
                self.nonblank = true;
                return;
            }
            self.pending[self.pending_len] = byte;
            self.pending_len += 1;
            match std::str::from_utf8(&self.pending[..self.pending_len]) {
                Ok(text) => {
                    if !text.chars().all(char::is_whitespace) {
                        self.nonblank = true;
                        return;
                    }
                    self.pending_len = 0;
                }
                Err(error) if error.error_len().is_none() => {}
                Err(_) => {
                    self.nonblank = true;
                    return;
                }
            }
        }
    }

    fn is_blank(&mut self) -> bool {
        let incomplete = self.pending_len > 0;
        self.pending_len = 0;
        !self.nonblank && !incomplete
    }

    fn finish(&mut self, last: &mut Option<Vec<u8>>, last_truncated: &mut bool, ended: bool) {
        if ended && !self.truncated && self.last_byte == Some(b'\r') {
            self.retained.pop();
        }
        if self.is_blank() {
            self.clear();
            return;
        }
        let mut recycled = last.take().unwrap_or_default();
        recycled.clear();
        let retained = std::mem::replace(&mut self.retained, recycled);
        *last = Some(retained);
        *last_truncated = self.truncated;
        self.clear();
    }
}

/// Convert a finished diagnostic line to text. A truncated line ends at a valid
/// UTF-8 boundary and carries the truncation marker.
fn diagnostic_line_text(bytes: &[u8], truncated: bool) -> String {
    if !truncated {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut text = String::new();
    let mut remaining = bytes;
    loop {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                text.push_str(valid);
                break;
            }
            Err(error) => {
                let valid = &remaining[..error.valid_up_to()];
                if let Ok(valid) = std::str::from_utf8(valid) {
                    text.push_str(valid);
                }
                let Some(error_len) = error.error_len() else {
                    break;
                };
                text.push('\u{fffd}');
                remaining = &remaining[error.valid_up_to() + error_len..];
            }
        }
    }
    text.push_str(TRUNCATION_MARKER);
    text
}

/// The last non-blank line of `reader`, read to the end. Only the line being
/// read and the last non-blank one are retained, each capped at `max` bytes, so
/// memory stays bounded however much a build writes. Blankness and the line
/// terminator are judged on the complete input line; a line longer than `max`
/// bytes keeps its first `max` bytes at a UTF-8 boundary and ends with the
/// truncation marker. Lines split on `\n` with one trailing `\r` removed,
/// matching `str::lines`.
fn last_nonblank_line(mut reader: impl Read, max: usize) -> io::Result<Option<String>> {
    let mut buffer = [0u8; 8192];
    let mut line = DiagnosticLine::default();
    let mut last = None;
    let mut last_truncated = false;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        for piece in buffer[..read].split_inclusive(|byte| *byte == b'\n') {
            let (body, ended) = match piece.split_last() {
                Some((b'\n', body)) => (body, true),
                _ => (piece, false),
            };
            line.feed(body, max);
            if ended {
                line.finish(&mut last, &mut last_truncated, true);
            }
        }
    }
    line.finish(&mut last, &mut last_truncated, false);
    Ok(last.map(|bytes| diagnostic_line_text(&bytes, last_truncated)))
}

/// Build `spec`'s image synchronously (no-op when `spec.build` is `None` or the
/// backend isn't OCI). The tag is `spec.image` — the overlay sets it to
/// [`content_tag`] so the subsequent `image exists` probe hits the freshly-built
/// image instead of attempting a registry pull. Subprocess seam (cov_ignore).
pub fn build_image(spec: &SandboxSpec) -> anyhow::Result<()> {
    let Some(build) = &spec.build else {
        return Ok(());
    };
    if !spec.backend.is_oci() {
        return Ok(());
    }
    let tag = spec
        .image
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("devcontainer build: no image tag on spec"))?;
    let rt = spec.backend.binary();
    // A placement without a control transport (agent-only, or a provider with
    // no exec prefix) has nowhere to run the build: its control argv is empty
    // (an index panic below) or a bare host `/bin/sh` (the build would run on
    // this machine instead of the placement). Refuse before spawning.
    if let Some(reason) = spec.placement.transport_refusal() {
        anyhow::bail!("{rt} build of {tag} refused: {reason}");
    }
    let mut argv = oci_prefix(spec);
    argv.extend(build_argv(tag, build));
    let argv = spec.placement.control_argv(&argv);
    crate::progress::emit(crate::progress::SandboxPhase::ImageBuild {
        tag: tag.to_string(),
    });
    // Stdout is discarded and stderr is drained to the end while keeping only its
    // last non-blank line (capped at BUILD_ERROR_LINE_MAX and marked when
    // truncated), so a verbose build neither deadlocks a fixed-size pipe nor
    // holds its whole log in memory (which is why we don't reuse the
    // timeout-based `run_control_owned` here). Builds are legitimately slow; no
    // artificial timeout.
    let fail = |err: String| {
        crate::progress::emit(crate::progress::SandboxPhase::PhaseFailed { err: err.clone() });
        anyhow::anyhow!(err)
    };
    let mut command = std::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    crate::secret_env::hand_to_self_bridge(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| fail(format!("{rt} build spawn failed: {e}")))?;
    // A stderr read error is reported with the failure; the child is still waited.
    let last_stderr = child
        .stderr
        .take()
        .map(|stderr| last_nonblank_line(stderr, BUILD_ERROR_LINE_MAX));
    let status = child
        .wait()
        .map_err(|e| fail(format!("{rt} build wait failed: {e}")))?;
    if !status.success() {
        let last = match last_stderr {
            Some(Ok(Some(line))) => line,
            Some(Ok(None)) | None => "build failed".to_string(),
            Some(Err(error)) => format!("build failed (stderr read failed: {error})"),
        };
        crate::progress::emit(crate::progress::SandboxPhase::PhaseFailed {
            err: last.clone(),
        });
        anyhow::bail!("{rt} build of {tag} failed: {last}");
    }
    crate::progress::emit(crate::progress::SandboxPhase::PhaseDone);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_spawn_failure_closes_progress_phase() {
        use crate::placement::{Placement, ProviderPlacement};
        use crate::progress::{SandboxPhase, scoped};
        use crate::sandbox::Backend;
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let missing_executable = temp_dir.path().join("missing-container");
        let missing_executable = missing_executable.to_string_lossy().into_owned();
        let events: Arc<Mutex<Vec<SandboxPhase>>> = Arc::default();
        let sink_events = events.clone();
        let _guard = scoped(Box::new(move |event| {
            sink_events.lock().unwrap().push(event);
        }));
        let spec = SandboxSpec {
            backend: Backend::Podman,
            placement: Placement::Provider(ProviderPlacement {
                provider: "test".into(),
                id: "sandbox".into(),
                interactive_prefix: vec![missing_executable.clone()],
                control_prefix: vec![missing_executable],
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            image: Some("test:latest".into()),
            build: Some(build()),
            ..SandboxSpec::default()
        };

        assert!(build_image(&spec).is_err());
        let seen = events.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0],
            SandboxPhase::ImageBuild {
                tag: "test:latest".into(),
            }
        );
        assert!(matches!(
            &seen[1],
            SandboxPhase::PhaseFailed { err } if err.contains("build spawn failed")
        ));
    }

    /// A reader that yields at most `chunk` bytes per `read`, to exercise
    /// boundaries inside a line, the cap, and a CRLF terminator.
    struct ChunkedReader<'a> {
        bytes: &'a [u8],
        chunk: usize,
    }

    impl std::io::Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.bytes.is_empty() || buf.is_empty() {
                return Ok(0);
            }
            let take = self.chunk.min(buf.len()).min(self.bytes.len());
            buf[..take].copy_from_slice(&self.bytes[..take]);
            self.bytes = &self.bytes[take..];
            Ok(take)
        }
    }

    #[test]
    fn last_nonblank_line_matches_str_lines_and_stays_bounded() {
        let last = |input: &[u8], max: usize| last_nonblank_line(input, max).unwrap();
        assert_eq!(last(b"", 64), None);
        assert_eq!(last(b"\n \r\n\t\n", 64), None);
        assert_eq!(last(b"one\ntwo\r\n\n  \n", 64).as_deref(), Some("two"));
        assert_eq!(last(b"one\ntail", 64).as_deref(), Some("tail"));
        // A bare `\r` that ends the stream is not a line ending (`str::lines`).
        assert_eq!(last(b"one\ntail\r", 64).as_deref(), Some("tail\r"));
        // A line longer than the cap keeps its first `max` bytes and marks the
        // truncation.
        let long = format!("{}\n", "x".repeat(10_000));
        assert_eq!(
            last(long.as_bytes(), 16),
            Some(format!("{}{TRUNCATION_MARKER}", "x".repeat(16)))
        );

        // The last non-blank line is chosen from the complete line, not from
        // its retained prefix.
        let spaces_then_cause = format!(
            "previous error\n{}{}\n",
            " ".repeat(BUILD_ERROR_LINE_MAX),
            "real cause"
        );
        let long_nonblank = last(spaces_then_cause.as_bytes(), BUILD_ERROR_LINE_MAX)
            .expect("the final line is non-blank");
        assert_ne!(long_nonblank, "previous error");
        assert!(long_nonblank.starts_with(&" ".repeat(BUILD_ERROR_LINE_MAX)));
        assert!(long_nonblank.ends_with(TRUNCATION_MARKER));

        // A whitespace-only line cut inside a multi-byte whitespace character
        // stays blank and does not displace the earlier error.
        let mut blank_after_error = String::from("previous error\n");
        blank_after_error.push_str(&" ".repeat(BUILD_ERROR_LINE_MAX - 1));
        blank_after_error.push('\u{00A0}');
        blank_after_error.push('\n');
        assert_eq!(
            last(blank_after_error.as_bytes(), BUILD_ERROR_LINE_MAX).as_deref(),
            Some("previous error")
        );

        // A retained `\r` inside a longer line is data, not the CR of a CRLF
        // terminator.
        let mut long_with_cr = String::from("previous error\n");
        long_with_cr.push_str(&"x".repeat(BUILD_ERROR_LINE_MAX - 1));
        long_with_cr.push('\r');
        long_with_cr.push_str("still on the same line\r\n");
        assert_eq!(
            last(long_with_cr.as_bytes(), BUILD_ERROR_LINE_MAX),
            Some(format!(
                "{}\r{TRUNCATION_MARKER}",
                "x".repeat(BUILD_ERROR_LINE_MAX - 1)
            ))
        );

        // Deliberately split reads at the cap and CRLF boundary.
        assert_eq!(
            last_nonblank_line(
                ChunkedReader {
                    bytes: b"previous\n1234567\r\n",
                    chunk: 1,
                },
                8,
            )
            .unwrap(),
            Some("1234567".to_string())
        );
        assert_eq!(
            last_nonblank_line(
                ChunkedReader {
                    bytes: b"1234567\rTRAIL\n",
                    chunk: 1,
                },
                8,
            )
            .unwrap(),
            Some(format!("1234567\r{TRUNCATION_MARKER}"))
        );

        // Megabytes of log, read in 8 KiB chunks, retain at most the cap: the
        // answer is the final non-blank line, split across chunk boundaries.
        let mut log = String::new();
        for step in 0..100_000 {
            log.push_str(&format!("step {step}: noise\n"));
        }
        log.push_str("error: the real cause\n\n");
        assert!(log.len() > 1024 * 1024);
        assert_eq!(
            last(log.as_bytes(), BUILD_ERROR_LINE_MAX).as_deref(),
            Some("error: the real cause")
        );
    }

    /// The build must not capture stdout (a verbose build's whole log used to be
    /// held in memory) and must report stderr's last non-blank line.
    #[cfg(target_os = "linux")]
    #[test]
    fn build_failure_reports_last_stderr_line_without_capturing_stdout() {
        use crate::placement::{Placement, ProviderPlacement};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("runtime-shim");
        std::fs::write(
            &shim,
            "#!/bin/sh\n\
             i=0\n\
             while [ $i -lt 2000 ]; do echo \"step $i: noise\"; echo \"step $i: noise\" >&2; i=$((i+1)); done\n\
             echo 'error: the real cause' >&2\n\
             echo '' >&2\n\
             [ \"$(readlink /proc/$$/fd/1)\" = /dev/null ] || echo 'stdout was captured' >&2\n\
             exit 1\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&shim, permissions).unwrap();
        let shim = shim.to_string_lossy().into_owned();
        let spec = SandboxSpec {
            backend: crate::sandbox::Backend::Podman,
            placement: Placement::Provider(ProviderPlacement {
                provider: "test".into(),
                id: "sandbox".into(),
                interactive_prefix: vec![shim.clone()],
                control_prefix: vec![shim],
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            image: Some("test:latest".into()),
            build: Some(build()),
            ..SandboxSpec::default()
        };

        let error = build_image(&spec).expect_err("the shim build fails");
        assert!(
            error.to_string().ends_with("failed: error: the real cause"),
            "{error}"
        );
    }

    /// An oversized stderr line on the build path is reported as the truncated
    /// final non-blank line, not dropped or retained whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn build_failure_bounds_oversized_stderr_line() {
        use crate::placement::{Placement, ProviderPlacement};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("runtime-shim");
        let long_line = format!("error: {}", "x".repeat(BUILD_ERROR_LINE_MAX * 2));
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\n\
                 echo 'previous error' >&2\n\
                 printf '%s\\n' '{long_line}' >&2\n\
                 exit 1\n"
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&shim, permissions).unwrap();
        let shim = shim.to_string_lossy().into_owned();
        let spec = SandboxSpec {
            backend: crate::sandbox::Backend::Podman,
            placement: Placement::Provider(ProviderPlacement {
                provider: "test".into(),
                id: "sandbox".into(),
                interactive_prefix: vec![shim.clone()],
                control_prefix: vec![shim],
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            image: Some("test:latest".into()),
            build: Some(build()),
            ..SandboxSpec::default()
        };

        let error = build_image(&spec).expect_err("the shim build fails");
        let expected = format!(
            "failed: error: {}{TRUNCATION_MARKER}",
            "x".repeat(BUILD_ERROR_LINE_MAX - "error: ".len())
        );
        assert!(error.to_string().ends_with(&expected), "{error}");
    }

    fn build() -> SandboxBuild {
        SandboxBuild {
            dockerfile: "/w/.devcontainer/Dockerfile".into(),
            context: "/w/.devcontainer".into(),
            args: BTreeMap::from([("VARIANT".into(), "20".into()), ("A".into(), "b".into())]),
            target: Some("dev".into()),
        }
    }

    #[test]
    fn argv_is_ordered_and_complete() {
        // No leading binary — `oci_prefix` supplies it (a doubled binary is the
        // bug this guards against).
        let argv = build_argv("tag:1", &build());
        assert_eq!(
            argv,
            vec![
                "build",
                "-t",
                "tag:1",
                "-f",
                "/w/.devcontainer/Dockerfile",
                // BTreeMap order: A before VARIANT
                "--build-arg",
                "A=b",
                "--build-arg",
                "VARIANT=20",
                "--target",
                "dev",
                "/w/.devcontainer",
            ]
        );
    }

    #[test]
    fn argv_without_args_or_target() {
        let b = SandboxBuild {
            dockerfile: "/w/Dockerfile".into(),
            context: "/w".into(),
            ..Default::default()
        };
        let argv = build_argv("t", &b);
        assert_eq!(argv, vec!["build", "-t", "t", "-f", "/w/Dockerfile", "/w"]);
    }

    #[test]
    fn tag_is_stable_and_declaration_sensitive() {
        let t1 = content_tag("my-repo", &build(), Some("dockerfile-digest"), None);
        assert_eq!(
            t1,
            content_tag("my-repo", &build(), Some("dockerfile-digest"), None)
        );
        assert!(t1.starts_with("thegn-dc-my-repo:"));

        // A changed arg → different tag.
        let mut b2 = build();
        b2.args.insert("VARIANT".into(), "22".into());
        assert_ne!(
            t1,
            content_tag("my-repo", &b2, Some("dockerfile-digest"), None)
        );

        // A changed target → different tag.
        let mut b3 = build();
        b3.target = Some("prod".into());
        assert_ne!(
            t1,
            content_tag("my-repo", &b3, Some("dockerfile-digest"), None)
        );

        let mut b4 = build();
        b4.dockerfile.push_str(".changed");
        assert_ne!(
            t1,
            content_tag("my-repo", &b4, Some("dockerfile-digest"), None)
        );
        let mut b5 = build();
        b5.context.push_str("-changed");
        assert_ne!(
            t1,
            content_tag("my-repo", &b5, Some("dockerfile-digest"), None)
        );
    }

    #[test]
    fn tag_slugifies_basename() {
        let t = content_tag("My Repo/App!", &build(), Some("dockerfile-digest"), None);
        // Only the tag prefix is slugified; the ':' + hash follow.
        let prefix = t.split(':').next().unwrap();
        assert_eq!(prefix, "thegn-dc-my-repo-app");
        // Empty/garbage basename falls back to a placeholder.
        assert!(
            content_tag("///", &build(), Some("dockerfile-digest"), None)
                .starts_with("thegn-dc-img:")
        );
    }

    #[test]
    fn tag_name_stays_within_the_image_name_limit_for_a_long_basename() {
        // Docker normalizes an unqualified repository with `docker.io/library/`
        // before applying its 255-character limit.
        let long = "a".repeat(255);
        let tag = content_tag(&long, &build(), Some("dockerfile-digest"), None);
        let (name, digest) = tag.split_once(':').unwrap();
        let normalized_name = format!("docker.io/library/{name}");
        assert!(
            normalized_name.len() <= 255,
            "normalized image name is {} chars",
            normalized_name.len()
        );
        assert_eq!(normalized_name.len(), 255);
        assert!(name.starts_with("thegn-dc-aaaa"));
        assert_eq!(digest.len(), 64);
        // A separator exactly at the truncation boundary is trimmed.
        let dashed = format!("{}-b", "a".repeat(CONTENT_TAG_SLUG_MAX - 1));
        let name = content_tag(&dashed, &build(), None, None);
        let name = name.split_once(':').unwrap().0;
        assert!(!name.ends_with('-'), "{name}");
        assert!(format!("docker.io/library/{name}").len() <= 255);
        // Short basenames are unchanged.
        assert!(content_tag("repo", &build(), None, None).starts_with("thegn-dc-repo:"));
    }

    #[test]
    fn build_image_refuses_a_placement_without_control_transport() {
        // An agent-only placement's control argv is empty: indexing it panicked.
        // A provider without a control prefix wraps as a bare host `/bin/sh`,
        // which would have run the build on this machine.
        let provider = crate::placement::Placement::Provider(crate::placement::ProviderPlacement {
            provider: "build-host-1".into(),
            id: "thegn-test".into(),
            interactive_prefix: vec![],
            control_prefix: vec![],
            up_command: vec![],
            down_command: vec![],
        });
        let agent_only = crate::placement::Placement::AgentOnly {
            provider: "build-host-1".into(),
            environment: "env".into(),
        };
        for placement in [agent_only, provider] {
            let spec = SandboxSpec {
                backend: crate::sandbox::Backend::Podman,
                placement,
                image: Some("thegn-dc-x:abc".into()),
                build: Some(build()),
                ..SandboxSpec::default()
            };
            let error = build_image(&spec).expect_err("no transport must refuse the build");
            assert!(error.to_string().contains("refused"), "{error}");
        }
    }

    #[test]
    fn dockerfile_bytes_change_the_tag() {
        let declaration = build();
        let first = content_tag("my-repo", &declaration, Some("sha256-one"), None);
        let tag_digest = first.split_once(':').unwrap().1;
        assert_eq!(tag_digest.len(), 64, "tag must contain a full SHA-256");
        assert!(tag_digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(
            first,
            content_tag("my-repo", &declaration, Some("sha256-two"), None)
        );
        assert_eq!(
            first,
            content_tag("my-repo", &declaration, Some("sha256-one"), None)
        );
        assert_ne!(
            first,
            content_tag("my-repo", &declaration, None, None),
            "unhashed declaration-only tags must be distinct"
        );
    }

    #[test]
    fn dockerfile_sha256_streams_regular_files_and_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let dockerfile = dir.path().join("Dockerfile");
        let bytes = b"FROM scratch\n";
        std::fs::write(&dockerfile, bytes).unwrap();
        assert_eq!(
            dockerfile_sha256(&dockerfile).unwrap(),
            crate::util::hex_lower(Sha256::digest(bytes))
        );

        if !cfg!(unix) {
            return;
        }
        let link = dir.path().join("Dockerfile-link");
        crate::fsperm::create_symlink(&dockerfile, &link, false).unwrap();
        let result = dockerfile_sha256(&link);
        assert!(result.is_err(), "a symlinked Dockerfile must be refused");
    }

    #[test]
    fn context_digest_changes_when_a_file_body_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let first = context_sha256(dir.path()).unwrap();
        std::fs::write(&file, "two").unwrap();
        let second = context_sha256(dir.path()).unwrap();
        assert_ne!(
            first, second,
            "file contents must affect the context digest"
        );
        std::fs::write(&file, "two").unwrap();
        assert_eq!(second, context_sha256(dir.path()).unwrap());
    }

    #[test]
    fn context_digest_changes_when_a_file_is_added_or_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let first_file = dir.path().join("a.txt");
        std::fs::write(&first_file, "same bytes").unwrap();
        let first = context_sha256(dir.path()).unwrap();
        std::fs::write(dir.path().join("b.txt"), "new file").unwrap();
        assert_ne!(first, context_sha256(dir.path()).unwrap());
        std::fs::remove_file(dir.path().join("b.txt")).unwrap();
        std::fs::rename(&first_file, dir.path().join("c.txt")).unwrap();
        assert_ne!(first, context_sha256(dir.path()).unwrap());
    }

    #[test]
    fn context_digest_is_independent_of_creation_order() {
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();
        for (name, contents) in [("a", "one"), ("b", "two")] {
            std::fs::write(first_dir.path().join(name), contents).unwrap();
        }
        for (name, contents) in [("b", "two"), ("a", "one")] {
            std::fs::write(second_dir.path().join(name), contents).unwrap();
        }
        assert_eq!(
            context_sha256(first_dir.path()).unwrap(),
            context_sha256(second_dir.path()).unwrap()
        );
    }

    #[test]
    fn context_digest_skips_only_the_top_level_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "content").unwrap();
        let first = context_sha256(dir.path()).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "top-level").unwrap();
        assert_eq!(first, context_sha256(dir.path()).unwrap());
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::create_dir(dir.path().join("sub/.git")).unwrap();
        std::fs::write(dir.path().join("sub/.git/HEAD"), "nested").unwrap();
        assert_ne!(first, context_sha256(dir.path()).unwrap());
    }

    #[test]
    fn context_digest_records_a_symlink_without_following_it() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("context");
        std::fs::create_dir(&context).unwrap();
        let outside_a = dir.path().join("outside-a");
        let outside_b = dir.path().join("outside-b");
        std::fs::write(&outside_a, "one").unwrap();
        std::fs::write(&outside_b, "two").unwrap();
        let link = context.join("link");
        crate::fsperm::create_symlink(&outside_a, &link, false).unwrap();
        let first = context_sha256(&context).unwrap();
        std::fs::write(&outside_a, "changed outside").unwrap();
        assert_eq!(first, context_sha256(&context).unwrap());
        std::fs::remove_file(&link).unwrap();
        crate::fsperm::create_symlink(&outside_b, &link, false).unwrap();
        assert_ne!(first, context_sha256(&context).unwrap());
    }

    #[test]
    fn context_digest_refuses_over_the_entry_bound() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..4 {
            std::fs::write(dir.path().join(format!("file-{index}")), "").unwrap();
        }
        assert!(matches!(
            context_sha256_bounded(dir.path(), 3, 1024),
            Err(ContextDigestError::TooManyEntries { limit: 3 })
        ));
    }

    #[test]
    fn context_digest_refuses_over_the_byte_bound() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "123456789").unwrap();
        assert!(matches!(
            context_sha256_bounded(dir.path(), 4, 8),
            Err(ContextDigestError::TooManyBytes { limit: 8 })
        ));
        std::fs::write(&file, "12345678").unwrap();
        assert!(context_sha256_bounded(dir.path(), 4, 8).is_ok());
    }

    #[test]
    fn context_digest_error_for_a_missing_root_is_io() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            context_sha256(&dir.path().join("missing")),
            Err(ContextDigestError::Io { .. })
        ));
    }

    #[test]
    fn context_digest_reports_excessive_depth() {
        let dir = tempfile::tempdir().unwrap();
        let mut nested = dir.path().to_path_buf();
        for _ in 0..34 {
            nested.push("d");
            std::fs::create_dir(&nested).unwrap();
        }

        assert!(matches!(
            context_sha256(dir.path()),
            Err(ContextDigestError::TooDeep { limit: 32 })
        ));
        assert_eq!(
            ContextDigestError::TooDeep { limit: 32 }.to_string(),
            "build context is deeper than 32 directories"
        );
    }

    #[test]
    fn context_digest_accepts_a_symlinked_root_directory() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("context");
        std::fs::create_dir(&context).unwrap();
        std::fs::write(context.join("file"), "contents").unwrap();
        let context_link = dir.path().join("context-link");
        crate::fsperm::create_symlink(&context, &context_link, true).unwrap();

        assert_eq!(
            context_sha256(&context).unwrap(),
            context_sha256(&context_link).unwrap()
        );
    }

    #[test]
    fn context_digest_changes_the_content_tag() {
        let declaration = build();
        let first = content_tag("r", &declaration, Some("d"), Some("c1"));
        assert_ne!(first, content_tag("r", &declaration, Some("d"), Some("c2")));
        assert_ne!(first, content_tag("r", &declaration, Some("d"), None));
        assert_eq!(first, content_tag("r", &declaration, Some("d"), Some("c1")));
    }

    #[test]
    fn context_digest_refuses_file_size_change_during_hashing() {
        let file = Path::new("context/file");
        assert!(matches!(
            check_context_file_size(file, 9, 8),
            Err(ContextDigestError::Io { error, .. })
                if error.kind() == io::ErrorKind::InvalidData
        ));
        assert!(check_context_file_size(file, 8, 8).is_ok());
    }
}
