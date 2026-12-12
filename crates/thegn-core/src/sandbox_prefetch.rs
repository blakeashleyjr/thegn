//! Image prefetch for OCI sandboxes — split out of the (ratchet-capped)
//! `sandbox.rs`. Ensures the sandbox image is present on the runtime that will
//! actually run the container BEFORE `run -d`, so container-create is pure
//! namespace/cgroup setup (fast, `RUN_TIMEOUT`) rather than a network pull.
//!
//! Two runtime-shape subtleties this handles that a naive `podman image exists`
//! got wrong:
//!   * **docker has no `image exists` subcommand** — it must use `image
//!     inspect` (same 0/1 semantics). A podman-hardcoded probe makes docker
//!     always miss and fall through to a pull, which fails for a locally-loaded
//!     `localhost/…` image (the host-provisioning flow's delivered base image).
//!   * **a transport-wrapped remote runtime** (an ssh-placed `[host.*]` with no
//!     local `oci_host` daemon to drive) can't be probed from here at all — a
//!     local `status_with_timeout` would answer for the WRONG machine. The host
//!     flow already delivered + verified the image there, and `run` auto-pulls
//!     a registry ref, so we skip the local probe entirely.
//!
//! Pulls stream their runtime's per-layer output through
//! [`crate::pull_progress::PullParser`] and emit throttled
//! [`SandboxPhase::PullProgress`] events, so the loading screen can draw a
//! live byte bar for the one legitimately slow phase.

use std::time::Duration;

use crate::progress::{self, SandboxPhase};
use crate::pull_progress::PullParser;
use crate::sandbox::{
    Backend, PROBE_TIMEOUT, PULL_TIMEOUT, SandboxSpec, effective_image, oci_prefix,
    status_with_timeout,
};

/// The `<runtime> image <sub> <ref>` existence-probe subcommand for `backend`:
/// podman has the `image exists` sugar (exit 0/1); docker has no such
/// subcommand, so `image inspect` (also exit 0/1) is the portable spelling.
///
/// Apple's `container` is in docker's camp — `container image exists` exits 64
/// (EX_USAGE, "not a subcommand"), which the caller reads as "image missing" and
/// turns into a pull. `container image inspect` is the real verb.
fn image_exists_subcmd(backend: Backend) -> &'static str {
    match backend {
        Backend::Docker | Backend::Apple => "inspect",
        _ => "exists",
    }
}

/// The pull verb for `backend`, appended to [`crate::sandbox::oci_prefix`] ahead
/// of the image ref.
///
/// podman/docker take a top-level `pull`; Apple's `container` puts every image
/// operation under the `image` noun, so a bare `container pull <ref>` exits 64
/// and the backend fails out of the chain on **every** launch — which is what
/// made the macOS-native backend unusable despite being in the default
/// `backend_chain`.
fn pull_verb(backend: Backend) -> &'static [&'static str] {
    match backend {
        Backend::Apple => &["image", "pull"],
        _ => &["pull"],
    }
}

/// Whether the local prefetch probe is meaningless and must be skipped: a
/// remote placement with no local daemon to drive (`oci_host` unset) runs its
/// runtime on another machine, so probing locally would query the wrong host.
fn skip_local_probe(is_local: bool, has_oci_host: bool) -> bool {
    !is_local && !has_oci_host
}

/// Ensure `spec`'s image is present on the target runtime (a no-op for non-OCI
/// backends and for transport-wrapped remotes the host flow already provisioned).
pub fn prefetch_image(spec: &SandboxSpec) -> anyhow::Result<()> {
    // Non-OCI backends have no image; a reserved kind (smol) is never created.
    if !spec.backend.is_oci() || spec.backend.is_reserved() {
        return Ok(());
    }
    if skip_local_probe(spec.placement.is_local(), spec.oci_host.is_some()) {
        return Ok(());
    }
    let img = effective_image(spec);
    let rt = spec.backend.binary();
    // Probe/pull through `oci_prefix` so we target the RIGHT daemon (rootful
    // podman's `sudo -n podman`, or an `oci_host` remote daemon), not a bare
    // binary — and spell the existence check per runtime (see helpers).
    let mut exists_argv = oci_prefix(spec);
    exists_argv.extend([
        "image".into(),
        image_exists_subcmd(spec.backend).into(),
        img.clone(),
    ]);
    progress::emit(SandboxPhase::ImageProbe { image: img.clone() });
    match status_with_timeout(&exists_argv, PROBE_TIMEOUT) {
        Some(true) => progress::emit(SandboxPhase::PhaseDone),
        Some(false) => {
            let mut pull_argv = oci_prefix(spec);
            pull_argv.extend(pull_verb(spec.backend).iter().map(|s| (*s).to_string()));
            pull_argv.push(img.clone());
            progress::emit(SandboxPhase::ImagePull { image: img.clone() });
            if !pull_streaming(&pull_argv, PULL_TIMEOUT) {
                let err = format!("{rt} pull {img} failed or timed out");
                progress::emit(SandboxPhase::PhaseFailed { err: err.clone() });
                anyhow::bail!(err);
            }
            progress::emit(SandboxPhase::PhaseDone);
        }
        // The probe itself wedged: the runtime is unhealthy (stuck machine,
        // broken storage) — fail the candidate so the backend chain falls
        // through instead of trusting a pull to behave.
        None => {
            let err = format!("{rt} not responding (image probe timed out)");
            progress::emit(SandboxPhase::PhaseFailed { err: err.clone() });
            anyhow::bail!(err);
        }
    }
    Ok(())
}

/// Run a pull for its exit status with a hard deadline, streaming stdout +
/// stderr lines through the pull parser and emitting throttled
/// [`SandboxPhase::PullProgress`] events as they arrive. `false` on spawn
/// failure, non-zero exit, or timeout (the child is killed and reaped) —
/// matching the `status_with_timeout` contract the caller had before.
/// Subprocess seam (cov_ignore); the parsing it drives is unit-tested in
/// [`crate::pull_progress`].
fn pull_streaming(argv: &[String], timeout: Duration) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    let mut command = std::process::Command::new(program);
    command.args(&argv[1..]);
    let limits = thegn_proc::Limits {
        // A pull should not leave helpers running after its leader exits.
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::ZERO,
        kill_settle: Duration::from_millis(250),
        reader_grace: READER_GRACE,
        stdout: thegn_proc::Stream::Consume,
        stderr: thegn_proc::Stream::Consume,
        ..thegn_proc::Limits::silent(timeout)
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut parser = PullParser::new();
    let mut stdout_line = Vec::new();
    let mut stderr_line = Vec::new();
    let mut consume = |which: thegn_proc::Which, bytes: &[u8]| {
        let line = match which {
            thegn_proc::Which::Stdout => &mut stdout_line,
            thegn_proc::Which::Stderr => &mut stderr_line,
        };
        line.extend_from_slice(bytes);
        while let Some(end) = line.iter().position(|byte| *byte == b'\n') {
            let text = String::from_utf8_lossy(&line[..end]);
            if let Some(snap) = parser.feed_line(text.trim_end_matches('\r')) {
                progress::emit(SandboxPhase::PullProgress(snap));
            }
            line.drain(..=end);
        }
    };
    let run = thegn_proc::run_consuming_streams(&mut command, &limits, &cancel, &mut consume);
    drop(consume);
    for line in [&stdout_line, &stderr_line] {
        if !line.is_empty() {
            let text = String::from_utf8_lossy(line);
            if let Some(snap) = parser.feed_line(text.trim_end_matches('\r')) {
                progress::emit(SandboxPhase::PullProgress(snap));
            }
        }
    }
    run.success()
}

/// Maximum time to drain pipes after the process group is terminated.
const READER_GRACE: Duration = Duration::from_millis(500);

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn docker_probes_with_inspect_podman_with_exists() {
        // The crux of docker support: `docker image exists` is not a command.
        assert_eq!(image_exists_subcmd(Backend::Docker), "inspect");
        assert_eq!(image_exists_subcmd(Backend::Podman), "exists");
        assert_eq!(image_exists_subcmd(Backend::PodmanRootful), "exists");
    }

    #[test]
    fn apple_uses_the_image_noun_for_both_probe_and_pull() {
        // Verified against `container` 1.2.2 on macOS 26: `container image
        // exists` and `container pull` both exit 64 (EX_USAGE) — an argument
        // parse failure, so it holds whether or not the service is running.
        // Getting either wrong fails the backend out of the chain on every
        // single launch, which is why `apple` never actually ran.
        assert_eq!(image_exists_subcmd(Backend::Apple), "inspect");
        assert_eq!(pull_verb(Backend::Apple), &["image", "pull"]);
        // Everyone else keeps the top-level `pull`.
        for b in [Backend::Podman, Backend::PodmanRootful, Backend::Docker] {
            assert_eq!(pull_verb(b), &["pull"], "{b:?}");
        }
    }

    #[test]
    fn prefetch_skips_smol() {
        // Reserved: returns before any probe or pull is spawned.
        let spec = SandboxSpec {
            backend: Backend::Smol,
            image: Some("img:latest".into()),
            ..SandboxSpec::default()
        };
        assert!(prefetch_image(&spec).is_ok());
    }

    #[test]
    fn local_probe_skipped_only_for_transport_wrapped_remotes() {
        // Local (any oci_host) → probe here.
        assert!(!skip_local_probe(true, false));
        assert!(!skip_local_probe(true, true));
        // Remote driving a local `oci_host` daemon (`docker -H`) → probe here.
        assert!(!skip_local_probe(false, true));
        // Remote, transport-wrapped (ssh placement, no oci_host) → skip.
        assert!(skip_local_probe(false, false));
    }

    #[cfg(unix)]
    #[test]
    fn pull_streaming_timeout_is_not_held_open_by_a_grandchild() {
        // The child spawns a descendant that inherits stdout/stderr and
        // outlives it (rootful podman under `sudo -n`). The deadline must
        // still return promptly instead of joining readers that wait for the
        // descendant to close the pipes, and the descendant must be killed.
        let td = tempfile::tempdir().unwrap();
        let marker_dir = td.path().join("shell's path");
        std::fs::create_dir(&marker_dir).unwrap();
        let started_marker = marker_dir.join("started marker");
        let marker = marker_dir.join("survived");
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "(touch \"$1\"; sleep 2; touch \"$2\") & sleep 10".to_string(),
            "sh".to_string(),
            started_marker.to_string_lossy().into_owned(),
            marker.to_string_lossy().into_owned(),
        ];
        let started = Instant::now();
        assert!(!pull_streaming(&argv, Duration::from_millis(300)));
        assert!(
            started_marker.exists(),
            "descendant did not start and inherit the pipes"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1500),
            "timeout held open by a grandchild for {elapsed:?}"
        );
        std::thread::sleep(Duration::from_secs(3));
        assert!(!marker.exists(), "grandchild survived the deadline kill");
    }

    #[cfg(unix)]
    #[test]
    fn pull_streaming_cleans_up_descendant_after_leader_exits() {
        // Wait until the descendant has started with inherited stdout/stderr,
        // then let the leader exit successfully while the descendant holds the
        // pipes open. Cleanup must still terminate it and return within bounds.
        let td = tempfile::tempdir().unwrap();
        let marker_dir = td.path().join("shell's path");
        std::fs::create_dir(&marker_dir).unwrap();
        let started_marker = marker_dir.join("started marker");
        let survived_marker = marker_dir.join("survived");
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "(touch \"$1\"; sleep 2; touch \"$2\") & while [ ! -e \"$1\" ]; do sleep 0.01; done; exit 0".to_string(),
            "sh".to_string(),
            started_marker.to_string_lossy().into_owned(),
            survived_marker.to_string_lossy().into_owned(),
        ];
        let started = Instant::now();
        assert!(pull_streaming(&argv, Duration::from_secs(5)));
        assert!(
            started_marker.exists(),
            "descendant did not start and inherit the pipes"
        );
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(2), "cleanup took {elapsed:?}");
        std::thread::sleep(Duration::from_secs(3));
        assert!(
            !survived_marker.exists(),
            "descendant survived leader-exit cleanup"
        );
    }

    #[test]
    fn pull_streaming_reports_exit_and_streams_lines() {
        use crate::progress::{SandboxPhase, scoped};
        use std::sync::{Arc, Mutex};
        // A stand-in "runtime" that prints one parseable podman progress line
        // on stderr and exits 0 — exercises the spawn/stream/reap seam without
        // a container runtime.
        let seen: Arc<Mutex<Vec<SandboxPhase>>> = Arc::default();
        let sink_seen = seen.clone();
        let _g = scoped(Box::new(move |ev| sink_seen.lock().unwrap().push(ev)));
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo 'Copying blob abc123 [=>--] 1.0MiB / 2.0MiB' >&2".to_string(),
        ];
        assert!(pull_streaming(&argv, Duration::from_secs(10)));
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|e| matches!(e, SandboxPhase::PullProgress(_))),
            "progress event from a parseable line: {seen:?}"
        );
        // Non-zero exit → false.
        assert!(!pull_streaming(
            &["false".to_string()],
            Duration::from_secs(10)
        ));
        // Spawn failure → false.
        assert!(!pull_streaming(
            &["/nonexistent-runtime-zz".to_string()],
            Duration::from_secs(1)
        ));
    }
}
