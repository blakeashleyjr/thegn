//! Pure builders/parsers for mirroring worktree state across the host↔sandbox
//! boundary. Both directions move the same artifact triple:
//!
//! - `bundle` — commits not on any remote (`git bundle create … HEAD --not --remotes`)
//! - `patch`  — uncommitted tracked changes (`git diff HEAD --binary`; against
//!   the empty tree on an unborn branch, so staged-but-uncommitted files survive)
//! - `tar`    — untracked, non-ignored files
//!
//! Local→remote ("local parity", provision-time) captures on the host and
//! replays in the sandbox; remote→durable ("hibernate", reverse capture)
//! captures IN the sandbox via [`capture_script_staged`], whose output is parsed
//! with [`parse_capture_output`] so the host can verify sizes/checksums before
//! it trusts the download. Capture artifacts never touch a predictable path:
//! both directions stage them in a per-operation directory the caller creates
//! private (`umask 077`) and exclusive (`mkdir` fails if it already exists) via
//! [`stage_dir_script`], and removes on every path. Everything here is pure
//! string work — no I/O — so it sits in core under the coverage gate.

use crate::snapshot_meta::ArtifactMeta;
use crate::util::sh_quote;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// The artifact short-names, in capture/replay order. These are the `<name>`
/// in `<staging dir>/<name>` (or the legacy `/tmp/<stem>.<name>`) on the
/// sandbox side and the `TG-ART <name> …`
/// trailer lines a capture emits.
pub const ARTIFACT_NAMES: [&str; 3] = ["bundle", "patch", "tar"];

/// Sandbox-side path of one artifact for a given file stem.
pub fn artifact_path(stem: &str, name: &str) -> String {
    format!("/tmp/{stem}.{name}")
}

/// Sandbox-side path for an artifact in a per-operation staging directory.
pub fn staged_artifact_path(dir: &str, name: &str) -> String {
    format!("{dir}/{name}")
}

/// Create a private, exclusive sandbox staging directory.
pub fn stage_dir_script(dir: &str) -> String {
    format!("umask 077; mkdir -- {}", sh_quote(dir))
}

/// One artifact reported by a remote capture: its short name plus the size and
/// sha256 the REMOTE computed — the host re-hashes after download and refuses
/// a mismatch (integrity across the ssh/WSS hop).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureArtifact {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Parsed result of running [`capture_script_staged`] in a sandbox worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureReport {
    /// `HEAD` at capture time; `None` for an unborn branch (no commits yet).
    pub head: Option<String>,
    /// `git symbolic-ref --short HEAD` — `"HEAD"` when detached. An unborn
    /// branch still reports its name.
    pub branch: String,
    /// Only the artifacts that came out non-empty.
    pub artifacts: Vec<CaptureArtifact>,
}

impl CaptureReport {
    pub fn artifact(&self, name: &str) -> Option<&CaptureArtifact> {
        self.artifacts.iter().find(|a| a.name == name)
    }
    /// Nothing to persist: clean tree, nothing unpushed, nothing untracked.
    pub fn is_empty(&self) -> bool {
        self.artifacts.is_empty()
    }
}

/// Convert snapshot-store metadata into the manifest shape consumed by the
/// verified replay script.
pub fn manifest_for_snapshot(artifacts: &[ArtifactMeta]) -> Vec<CaptureArtifact> {
    artifacts
        .iter()
        .map(|artifact| CaptureArtifact {
            name: artifact.name.clone(),
            bytes: artifact.bytes,
            sha256: artifact.sha256.clone(),
        })
        .collect()
}

/// Build capture metadata for host-side bytes before uploading them to a
/// sandbox.
pub fn manifest_for_bytes(artifacts: &[(String, Vec<u8>)]) -> Vec<CaptureArtifact> {
    artifacts
        .iter()
        .map(|(name, bytes)| CaptureArtifact {
            name: name.clone(),
            bytes: bytes.len() as u64,
            sha256: crate::util::hex_lower(Sha256::digest(bytes)),
        })
        .collect()
}

/// A stage reported by a replay script's machine-readable failure marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayStage {
    Exec,
    Checkout,
    ArtifactValidation,
    Fetch,
    Reset,
    Patch,
    Extraction,
    Cleanup,
    /// The checkout is not the one the caller expected; nothing was touched.
    Changed,
}

impl ReplayStage {
    /// Find the first known `TG-PARITY-ERROR:<stage>` marker in command output.
    pub fn from_marker(output: &str) -> Option<Self> {
        output.lines().find_map(|line| match line.trim() {
            "TG-PARITY-ERROR:checkout" => Some(Self::Checkout),
            "TG-PARITY-ERROR:artifact_validation" => Some(Self::ArtifactValidation),
            "TG-PARITY-ERROR:fetch" => Some(Self::Fetch),
            "TG-PARITY-ERROR:reset" => Some(Self::Reset),
            "TG-PARITY-ERROR:patch" => Some(Self::Patch),
            "TG-PARITY-ERROR:extraction" => Some(Self::Extraction),
            "TG-PARITY-ERROR:cleanup" => Some(Self::Cleanup),
            "TG-PARITY-ERROR:changed" => Some(Self::Changed),
            _ => None,
        })
    }
}

impl std::fmt::Display for ReplayStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

/// Build the sh script that captures the artifact triple INSIDE a sandbox
/// worktree into the per-operation staging directory `dir` (`<dir>/bundle`,
/// `<dir>/patch`, `<dir>/tar`, plus the transient `<dir>/list`) and prints a
/// machine-readable trailer:
///
/// ```text
/// TG-HEAD <sha|none>
/// TG-BRANCH <name>
/// TG-ART <name> <bytes> <sha256>     (one line per non-empty artifact)
/// TG-CAPTURE-OK
/// ```
///
/// The script never creates `dir`: the caller first runs
/// [`stage_dir_script`] (private, exclusive `mkdir`) and fails closed when that
/// fails, so no artifact ever touches a predictable or pre-planted path.
/// Every required capture stage must succeed. The completion marker prevents
/// the host from trusting a partial artifact report.
pub fn capture_script_staged(workdir: &str, dir: &str) -> String {
    let wd = sh_quote(workdir);
    let bundle = sh_quote(&staged_artifact_path(dir, "bundle"));
    let patch = sh_quote(&staged_artifact_path(dir, "patch"));
    let tar = sh_quote(&staged_artifact_path(dir, "tar"));
    let list = sh_quote(&staged_artifact_path(dir, "list"));
    let qdir = sh_quote(dir);
    format!(
        "cd {wd} || exit 1; git rev-parse --git-dir >/dev/null 2>&1 || exit 1; \
         if git rev-parse --verify HEAD >/dev/null 2>&1; then \
           git bundle create {bundle} HEAD --not --remotes >/dev/null 2>&1 || exit 1; \
           tg_base=HEAD; \
           head=$(git rev-parse HEAD 2>/dev/null) || exit 1; \
           branch=$(git symbolic-ref --short HEAD 2>/dev/null) || branch=HEAD; \
         else \
           head=none; branch=$(git symbolic-ref --short HEAD 2>/dev/null) || exit 1; \
           tg_base=$(git hash-object -t tree /dev/null 2>/dev/null) || exit 1; \
         fi; \
         git -c diff.noprefix=false -c diff.mnemonicPrefix=false diff --binary --no-color --no-ext-diff --no-textconv \"$tg_base\" -- > {patch} 2>/dev/null || exit 1; \
         git ls-files --others --exclude-standard -z > {list} 2>/dev/null || exit 1; \
         if [ -s {list} ]; then tar -C {wd} --null -T {list} -czf {tar} 2>/dev/null || exit 1; fi; \
         rm -f -- {list} || exit 1; \
         echo \"TG-HEAD $head\"; \
         echo \"TG-BRANCH $branch\"; \
         for n in bundle patch tar; do \
           p={qdir}/$n; \
           if [ -s \"$p\" ]; then \
             bytes=$(wc -c < \"$p\") || exit 1; bytes=$(printf '%s' \"$bytes\" | tr -d ' ') || exit 1; \
             sha=$(sha256sum \"$p\") || exit 1; sha=${{sha%% *}}; \
             echo \"TG-ART $n $bytes $sha\"; \
           fi; \
         done; echo TG-CAPTURE-OK"
    )
}

/// Parse the trailer printed by [`capture_script_staged`]. Tolerates arbitrary noise
/// before/between the `TG-*` lines (git chatter), but every `TG-ART` line must
/// be well-formed — a malformed report is an error, never a silent skip: the
/// caller is about to destroy the VM on the strength of this report.
pub fn parse_capture_output(out: &str) -> Result<CaptureReport, String> {
    let mut head = None;
    let mut branch = None;
    let mut artifacts = Vec::new();
    let mut complete = false;
    for line in out.lines() {
        let line = line.trim();
        if line == "TG-CAPTURE-OK" {
            complete = true;
        } else if let Some(rest) = line.strip_prefix("TG-HEAD ") {
            if head.is_some() {
                return Err(format!("duplicate TG-HEAD line: {line:?}"));
            }
            let h = rest.trim();
            if h == "none" {
                head = Some(None);
            } else if is_hex_oid(h) {
                head = Some(Some(h.to_ascii_lowercase()));
            } else {
                return Err(format!("bad HEAD in capture report: {line:?}"));
            }
        } else if let Some(rest) = line.strip_prefix("TG-BRANCH ") {
            if branch.is_some() {
                return Err(format!("duplicate TG-BRANCH line: {line:?}"));
            }
            branch = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("TG-ART ") {
            let mut parts = rest.split_whitespace();
            let (name, bytes, sha) = (parts.next(), parts.next(), parts.next());
            let (Some(name), Some(bytes), Some(sha)) = (name, bytes, sha) else {
                return Err(format!("malformed TG-ART line: {line:?}"));
            };
            if parts.next().is_some() {
                return Err(format!("malformed TG-ART line: {line:?}"));
            }
            if !ARTIFACT_NAMES.contains(&name) {
                return Err(format!("unknown artifact {name:?} in capture report"));
            }
            if artifacts.iter().any(|a: &CaptureArtifact| a.name == name) {
                return Err(format!("duplicate artifact {name:?} in capture report"));
            }
            let bytes: u64 = bytes
                .parse()
                .map_err(|_| format!("bad artifact size in {line:?}"))?;
            if bytes == 0 {
                return Err(format!("empty artifact in capture report: {line:?}"));
            }
            if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("bad sha256 in {line:?}"));
            }
            artifacts.push(CaptureArtifact {
                name: name.to_string(),
                bytes,
                sha256: sha.to_ascii_lowercase(),
            });
        }
    }
    if !complete {
        return Err("capture report missing TG-CAPTURE-OK (capture was incomplete)".into());
    }
    let head = head.ok_or("capture report missing TG-HEAD (script did not run to completion)")?;
    Ok(CaptureReport {
        head,
        branch: branch.unwrap_or_else(|| "HEAD".into()),
        artifacts,
    })
}

/// The commit and branch a sandbox checkout was on, as reported by
/// [`checkout_state_script`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckoutState {
    /// `None` for an unborn branch.
    pub head: Option<String>,
    /// The full symbolic ref, or `detached`.
    pub branch: String,
}

/// Shell that sets `tg_head`, `tg_branch` and `tg_dirty` for the current
/// directory, running `fail` when any of them cannot be read.
fn read_checkout_state(fail: &str) -> String {
    format!(
        "git rev-parse --git-dir >/dev/null 2>&1 || {fail}; \
         tg_head=$(git rev-parse -q --verify HEAD 2>/dev/null) || tg_head=none; \
         tg_branch=$(git symbolic-ref -q HEAD 2>/dev/null) || tg_branch=detached; \
         tg_dirty=$(git status --porcelain --untracked-files=all --ignore-submodules=none 2>/dev/null) || {fail}; "
    )
}

/// Build the sh script that reports the checkout at `workdir`: `TG-HEAD`,
/// `TG-BRANCH`, `TG-TREE clean|dirty`, then `TG-STATE-OK`.
pub fn checkout_state_script(workdir: &str) -> String {
    format!(
        "cd {} || exit 1; {}\
         echo \"TG-HEAD $tg_head\"; echo \"TG-BRANCH $tg_branch\"; \
         if [ -z \"$tg_dirty\" ]; then echo 'TG-TREE clean'; else echo 'TG-TREE dirty'; fi; \
         echo TG-STATE-OK",
        sh_quote(workdir),
        read_checkout_state("exit 1")
    )
}

/// Parse [`checkout_state_script`] output. `Ok(None)` means the working tree
/// has changes; an incomplete or malformed report is an error.
pub fn parse_checkout_state(out: &str) -> Result<Option<CheckoutState>, String> {
    let field = |prefix: &str| {
        out.lines()
            .find_map(|line| line.trim().strip_prefix(prefix))
            .map(str::trim)
            .ok_or_else(|| format!("checkout report missing {}", prefix.trim()))
    };
    if !out.lines().any(|line| line.trim() == "TG-STATE-OK") {
        return Err("checkout report missing TG-STATE-OK (the check was incomplete)".into());
    }
    let head = match field("TG-HEAD ")? {
        "none" => None,
        oid if is_hex_oid(oid) => Some(oid.to_ascii_lowercase()),
        other => return Err(format!("bad HEAD in checkout report: {other:?}")),
    };
    let branch = field("TG-BRANCH ")?.to_string();
    match field("TG-TREE ")? {
        "clean" => Ok(Some(CheckoutState { head, branch })),
        "dirty" => Ok(None),
        other => Err(format!("bad tree state in checkout report: {other:?}")),
    }
}

/// Prefix `replay` with a check that the checkout at `workdir` is still clean
/// and on `expected`. A mismatch, or a checkout that cannot be read, exits with
/// `TG-PARITY-ERROR:changed` before the replay runs, so the check and the
/// overwrite share one remote command.
pub fn guard_replay(workdir: &str, expected: &CheckoutState, replay: &str) -> String {
    let changed = "{ echo 'TG-PARITY-ERROR:changed'; exit 70; }";
    format!(
        "cd {} || {changed}; {}\
         if [ -n \"$tg_dirty\" ] || [ \"$tg_head\" != {} ] || [ \"$tg_branch\" != {} ]; then {changed}; fi; \
         {replay}",
        sh_quote(workdir),
        read_checkout_state(changed),
        sh_quote(expected.head.as_deref().unwrap_or("none")),
        sh_quote(&expected.branch),
    )
}

/// Build the sh script that replays a previously-uploaded artifact triple over
/// the clone at `workdir`: fetch the bundle + hard-reset to `reset_head` (when
/// a bundle was carried), apply the patch (3-way fallback), untar the
/// untracked files (`tar xf` auto-detects gzip). A failed stage exits with a
/// `TG-PARITY-ERROR:<stage>` marker and leaves artifacts in place. Artifacts
/// are removed and completion is printed only after every requested stage passes.
pub fn replay_script(
    workdir: &str,
    stem: &str,
    reset_head: Option<&str>,
    has_patch: bool,
    has_tar: bool,
    done_msg: &str,
) -> String {
    replay_script_builder(
        workdir,
        ReplayArtifacts {
            bundle: artifact_path(stem, "bundle"),
            patch: artifact_path(stem, "patch"),
            tar: artifact_path(stem, "tar"),
            dir: None,
        },
        ReplayOptions {
            reset_head,
            has_patch,
            has_tar,
            done_msg,
            validation: String::new(),
        },
    )
}

/// Build a replay that verifies all carried artifacts against their captured
/// SHA-256 manifest before any checkout mutation.
pub fn replay_script_verified(
    workdir: &str,
    dir: &str,
    manifest: &[CaptureArtifact],
    reset_head: Option<&str>,
    has_patch: bool,
    has_tar: bool,
    done_msg: &str,
) -> String {
    let mut validation = String::new();
    let mut valid_names = Vec::new();
    for artifact in manifest {
        if !ARTIFACT_NAMES.contains(&artifact.name.as_str())
            || valid_names.contains(&artifact.name.as_str())
        {
            validation.push_str("fail artifact_validation; ");
            continue;
        }
        valid_names.push(artifact.name.as_str());
        let path = sh_quote(&staged_artifact_path(dir, &artifact.name));
        write!(
            validation,
            "printf '%s  %s\\n' {} {path} | sha256sum -c - >/dev/null 2>&1 || fail artifact_validation; ",
            sh_quote(&artifact.sha256)
        )
        .expect("writing to String cannot fail");
    }
    for (name, carried) in [
        ("bundle", reset_head.is_some()),
        ("patch", has_patch),
        ("tar", has_tar),
    ] {
        if carried && !valid_names.contains(&name) {
            validation.push_str("fail artifact_validation; ");
        }
    }

    replay_script_builder(
        workdir,
        ReplayArtifacts {
            bundle: staged_artifact_path(dir, "bundle"),
            patch: staged_artifact_path(dir, "patch"),
            tar: staged_artifact_path(dir, "tar"),
            dir: Some(dir.to_string()),
        },
        ReplayOptions {
            reset_head,
            has_patch,
            has_tar,
            done_msg,
            validation,
        },
    )
}

struct ReplayArtifacts {
    bundle: String,
    patch: String,
    tar: String,
    dir: Option<String>,
}

struct ReplayOptions<'a> {
    reset_head: Option<&'a str>,
    has_patch: bool,
    has_tar: bool,
    done_msg: &'a str,
    validation: String,
}

fn replay_script_builder(
    workdir: &str,
    artifacts: ReplayArtifacts,
    options: ReplayOptions<'_>,
) -> String {
    let wd = sh_quote(workdir);
    let bundle = sh_quote(&artifacts.bundle);
    let patch = sh_quote(&artifacts.patch);
    let tar = sh_quote(&artifacts.tar);
    let reset = match options.reset_head {
        Some(h) => format!(
            "if [ ! -s {bundle} ]; then fail artifact_validation; fi; \
             if ! git fetch {bundle} HEAD 2>&1; then \
               if ! git fetch {bundle} 2>&1; then fail fetch; fi; \
             fi; \
             if ! git reset --hard {} 2>&1; then fail reset; fi; ",
            sh_quote(h)
        ),
        None => String::new(),
    };
    let apply_patch = if options.has_patch {
        format!(
            "if [ ! -s {patch} ]; then fail artifact_validation; fi; \
             if ! git apply --whitespace=nowarn {patch} 2>&1; then \
               if ! git apply --3way --whitespace=nowarn {patch} 2>&1; then fail patch; fi; \
             fi; "
        )
    } else {
        String::new()
    };
    let untar = if options.has_tar {
        format!(
            "if [ ! -s {tar} ]; then fail artifact_validation; fi; \
             if ! tar xf {tar} -C {wd} 2>&1; then fail extraction; fi; "
        )
    } else {
        String::new()
    };
    let cleanup = match artifacts.dir {
        Some(dir) => format!(
            "if ! rm -f {bundle} {patch} {tar}; then fail cleanup; fi; \
             if ! rmdir {}; then fail cleanup; fi; ",
            sh_quote(&dir)
        ),
        None => format!("if ! rm -f {bundle} {patch} {tar}; then fail cleanup; fi; "),
    };
    format!(
        "fail() {{ printf 'TG-PARITY-ERROR:%s\\n' \"$1\"; exit 70; }}; \
         cd {wd} || fail checkout; {}{reset}{apply_patch}{untar}\
         {cleanup}\
         echo {}",
        options.validation,
        sh_quote(options.done_msg)
    )
}

/// Build the sh script that seeds the sandbox repository at `workdir` from a
/// staged `git bundle` of the host branch (THE-2021: no in-sandbox credential).
///
/// Idempotent: when `workdir` is already a repository whose `HEAD` is
/// `expected_oid` or a descendant of it, the staged bundle is removed and the
/// script exits 0. Otherwise an empty (or missing) workdir is cloned from the
/// bundle (`git clone --no-checkout`, then `checkout`, then the bundle-path
/// `origin` is removed); a non-empty workdir is `git init`ed if needed and the
/// branch is fetched into a scratch ref and fast-forwarded (never forced, so a
/// diverged sandbox branch fails instead of losing work). Every exit path
/// verifies `HEAD` contains `expected_oid` and a failure prints a
/// `TG-SEED-ERROR:<stage>` marker with exit 70.
pub fn bundle_seed_script(
    workdir: &str,
    staged_bundle: &str,
    branch: &str,
    expected_oid: &str,
) -> String {
    let wd = sh_quote(workdir);
    let bundle = sh_quote(staged_bundle);
    let br = sh_quote(branch);
    let oid = sh_quote(expected_oid);
    let src = sh_quote(&format!("refs/heads/{branch}:{SEED_SCRATCH_REF}"));
    let remote_ref = sh_quote(&format!("refs/remotes/origin/{branch}"));
    let local_ref = sh_quote(&format!("refs/heads/{branch}"));
    format!(
        "fail() {{ printf 'TG-SEED-ERROR:%s\\n' \"$1\"; exit 70; }}; \
         contains() {{ git -C {wd} merge-base --is-ancestor {oid} HEAD >/dev/null 2>&1; }}; \
         cleanup() {{ rm -f -- {bundle} || fail cleanup; rmdir -- \"$(dirname -- {bundle})\" 2>/dev/null || :; }}; \
         if [ -e {wd}/.git ] && contains && git -C {wd} diff-index --quiet HEAD -- 2>/dev/null; then cleanup; echo 'TG-SEED-OK present'; exit 0; fi; \
         [ -s {bundle} ] || fail bundle; \
         mkdir -p -- {wd} || fail workdir; \
         if [ -z \"$(ls -A -- {wd} 2>/dev/null)\" ]; then \
           git clone -q --no-checkout -- {bundle} {wd} 2>&1 || fail clone; \
           git -C {wd} checkout -q -f -B {br} {remote_ref} -- 2>&1 || fail checkout; \
           git -C {wd} remote remove origin 2>&1 || fail remote; \
         else \
           if [ ! -e {wd}/.git ]; then \
             [ -z \"$(ls -A -- {wd} 2>/dev/null)\" ] || fail workdir; \
             git -C {wd} init -q 2>&1 || fail init; \
           fi; \
           git -C {wd} fetch -q {bundle} {src} 2>&1 || fail fetch; \
           if git -C {wd} rev-parse -q --verify {local_ref} >/dev/null 2>&1; then \
             git -C {wd} checkout -q {br} -- 2>&1 || fail checkout; \
           else \
             git -C {wd} checkout -q -b {br} {SEED_SCRATCH_REF} -- 2>&1 || fail checkout; \
           fi; \
           git -C {wd} merge -q --ff-only {SEED_SCRATCH_REF} 2>&1 || fail diverged; \
           git -C {wd} update-ref -d {SEED_SCRATCH_REF} 2>&1 || fail cleanup; \
         fi; \
         contains || fail verify; \
         cleanup; \
         echo 'TG-SEED-OK seeded'"
    )
}

/// Seed an empty sandbox from a pack plus its shallow-boundary file. Git
/// bundles cannot represent the boundary of a shallow source clone.
pub fn shallow_seed_script(
    workdir: &str,
    staged_pack: &str,
    staged_shallow: &str,
    branch: &str,
    expected_oid: &str,
) -> String {
    let wd = sh_quote(workdir);
    let pack = sh_quote(staged_pack);
    let shallow = sh_quote(staged_shallow);
    let br = sh_quote(branch);
    let oid = sh_quote(expected_oid);
    let local_ref = sh_quote(&format!("refs/heads/{branch}"));
    format!(
        "fail() {{ printf 'TG-SEED-ERROR:%s\\n' \"$1\"; exit 70; }}; \
         cleanup() {{ rm -f -- {pack} {shallow} || fail cleanup; rmdir -- \"$(dirname -- {pack})\" 2>/dev/null || :; }}; \
         contains() {{ git -C {wd} merge-base --is-ancestor {oid} HEAD >/dev/null 2>&1; }}; \
         if [ -e {wd}/.git ] && git -C {wd} rev-parse --verify HEAD >/dev/null 2>&1 && contains; then cleanup; echo 'TG-SEED-OK present'; exit 0; fi; \
         [ -s {pack} ] && [ -f {shallow} ] || fail artifact_validation; \
         mkdir -p -- {wd} || fail workdir; \
         had_head=0; \
         if [ ! -e {wd}/.git ]; then \
           [ -z \"$(ls -A -- {wd} 2>/dev/null)\" ] || fail workdir; \
           git -C {wd} init -q 2>&1 || fail init; \
         elif git -C {wd} rev-parse --verify HEAD >/dev/null 2>&1; then \
           git -C {wd} diff-index --quiet HEAD -- 2>/dev/null || fail existing_checkout; \
           had_head=1; \
         else \
           [ \"$(ls -A -- {wd} 2>/dev/null)\" = .git ] || fail workdir; \
         fi; \
         if [ \"$had_head\" = 0 ] && [ -s {shallow} ]; then cp -- {shallow} {wd}/.git/shallow || fail boundary; fi; \
         git -C {wd} index-pack --stdin < {pack} 2>&1 || fail index; \
         if [ \"$had_head\" = 1 ]; then \
           git -C {wd} merge-base --is-ancestor HEAD {oid} >/dev/null 2>&1 || fail existing_checkout; \
           if [ \"$(git -C {wd} symbolic-ref -q HEAD 2>/dev/null)\" = {local_ref} ]; then \
             git -C {wd} merge -q --ff-only {oid} 2>&1 || fail checkout; \
           else \
             git -C {wd} checkout -q -B {br} {oid} -- 2>&1 || fail checkout; \
           fi; \
           if [ -s {shallow} ]; then cp -- {shallow} {wd}/.git/shallow || fail boundary; fi; \
         else \
           git -C {wd} update-ref {local_ref} {oid} 2>&1 || fail ref; \
           git -C {wd} checkout -q {br} 2>&1 || fail checkout; \
         fi; \
         [ \"$(git -C {wd} rev-parse HEAD 2>/dev/null)\" = {oid} ] || fail verify; \
         cleanup; echo 'TG-SEED-OK seeded'"
    )
}

/// Scratch ref a non-empty sandbox workdir fetches the seed bundle into before
/// fast-forwarding the branch.
pub const SEED_SCRATCH_REF: &str = "refs/thegn/seed";

/// Build the sh script that bundles the commits made inside the sandbox
/// repository at `workdir` for the host to pull back. Prints:
///
/// ```text
/// TG-PULL-HEAD <oid>
/// TG-PULL-DIRTY <n>|?      (uncommitted or untracked paths, or unknown)
/// TG-PULL-NONE              (HEAD is host_tip, or behind it: nothing new)
/// TG-PULL-BUNDLE <bytes>    (a bundle of HEAD was written to out_path)
/// ```
///
/// The bundle is thin (`HEAD ^<host_tip>`) when the sandbox has `host_tip`,
/// otherwise a full `HEAD` bundle. Failures print `TG-PULL-ERROR:<stage>`.
pub fn pull_back_script(workdir: &str, host_tip: &str, out_path: &str) -> String {
    let wd = sh_quote(workdir);
    let tip = sh_quote(host_tip);
    let tip_commit = sh_quote(&format!("{host_tip}^{{commit}}"));
    let exclude = sh_quote(&format!("^{host_tip}"));
    let out = sh_quote(out_path);
    format!(
        "fail() {{ printf 'TG-PULL-ERROR:%s\\n' \"$1\"; exit 70; }}; \
         cd {wd} || fail checkout; \
         h=$(git rev-parse -q --verify HEAD) || fail head; \
         echo \"TG-PULL-HEAD $h\"; \
         if d=$(git status --porcelain 2>/dev/null); then n=0; [ -z \"$d\" ] || n=$(printf '%s\\n' \"$d\" | wc -l | tr -d ' '); echo \"TG-PULL-DIRTY $n\"; else echo 'TG-PULL-DIRTY ?'; fi; \
         if [ \"$h\" = {tip} ]; then echo TG-PULL-NONE; exit 0; fi; \
         rm -f -- {out}; \
         if git cat-file -e {tip_commit} 2>/dev/null; then \
           if git merge-base --is-ancestor HEAD {tip} 2>/dev/null; then echo TG-PULL-NONE; exit 0; fi; \
           git bundle create {out} HEAD {exclude} >/dev/null 2>&1 || fail bundle; \
         else \
           git bundle create {out} HEAD >/dev/null 2>&1 || fail bundle; \
         fi; \
         [ -s {out} ] || fail bundle; \
         echo \"TG-PULL-BUNDLE $(wc -c < {out} | tr -d ' ')\""
    )
}

/// What [`pull_back_script`] reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullMarkers {
    /// The sandbox `HEAD`.
    pub head: String,
    /// The number of uncommitted or untracked paths, or None when unknown.
    pub dirty: Option<u64>,
    /// `Some(bytes)` when a bundle was written; `None` for `TG-PULL-NONE`.
    pub bundle_bytes: Option<u64>,
}

/// Parse the `TG-PULL-*` markers printed by [`pull_back_script`]. Tolerates
/// noise around the markers; a `TG-PULL-ERROR:<stage>`, a missing head, a
/// malformed oid or size, or neither `NONE` nor `BUNDLE` is an error.
pub fn parse_pull_markers(out: &str) -> Result<PullMarkers, String> {
    let mut head = None;
    let mut dirty = None;
    let mut none = false;
    let mut bytes = None;
    for line in out.lines() {
        let line = line.trim();
        if let Some(stage) = line.strip_prefix("TG-PULL-ERROR:") {
            // The sandbox writes this text and the host shows it: only a plain
            // stage token passes, never escape sequences or other bytes.
            let stage = stage.trim();
            let stage = if !stage.is_empty()
                && stage.len() <= 32
                && stage
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                stage
            } else {
                "an unrecognized stage"
            };
            return Err(format!("pull-back failed in the sandbox at {stage}"));
        } else if let Some(rest) = line.strip_prefix("TG-PULL-HEAD ") {
            let oid = rest.trim();
            if !is_hex_oid(oid) {
                return Err(format!("bad sandbox HEAD in {line:?}"));
            }
            head = Some(oid.to_ascii_lowercase());
        } else if let Some(rest) = line.strip_prefix("TG-PULL-DIRTY ") {
            let rest = rest.trim();
            dirty = if rest == "?" {
                None
            } else {
                Some(
                    rest.parse()
                        .map_err(|_| format!("bad dirty count in {line:?}"))?,
                )
            };
        } else if line == "TG-PULL-NONE" {
            none = true;
        } else if let Some(rest) = line.strip_prefix("TG-PULL-BUNDLE ") {
            let n: u64 = rest
                .trim()
                .parse()
                .map_err(|_| format!("bad bundle size in {line:?}"))?;
            bytes = Some(n);
        }
    }
    let head = head.ok_or("pull-back report missing TG-PULL-HEAD")?;
    match (none, bytes) {
        (true, None) => Ok(PullMarkers {
            head,
            dirty,
            bundle_bytes: None,
        }),
        (false, Some(n)) => Ok(PullMarkers {
            head,
            dirty,
            bundle_bytes: Some(n),
        }),
        (true, Some(_)) => Err("pull-back report has both TG-PULL-NONE and TG-PULL-BUNDLE".into()),
        (false, None) => Err("pull-back report has neither TG-PULL-NONE nor TG-PULL-BUNDLE".into()),
    }
}

/// A full SHA-1 or SHA-256 hex object id.
fn is_hex_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn bundle_seed_script_quotes_and_has_its_verbs() {
        let s = bundle_seed_script("/work/it's here", "/tmp/st g/bundle", "feat/x", OID);
        assert!(s.contains("'/work/it'\\''s here'"), "{s}");
        assert!(s.contains("'/tmp/st g/bundle'"), "{s}");
        // Idempotence guard first: present-and-contains exits 0 before any clone.
        let guard = s.find("TG-SEED-OK present").expect("guard");
        let clone = s.find("git clone -q --no-checkout").expect("clone");
        assert!(guard < clone);
        assert!(s.contains(&format!("merge-base --is-ancestor {OID} HEAD")));
        assert!(s.contains("init -q"));
        assert!(s.contains("fetch -q '/tmp/st g/bundle' refs/heads/feat/x:refs/thegn/seed"));
        assert!(s.contains("checkout -q -f -B feat/x refs/remotes/origin/feat/x"));
        assert!(s.contains("remote remove origin"));
        assert!(s.contains("merge -q --ff-only refs/thegn/seed"));
        assert!(s.contains("contains || fail verify"));
        assert!(s.contains("diff-index --quiet HEAD --"));
        assert!(s.contains("if [ ! -e '/work/it'\\''s here'/.git ]; then"));
        assert!(s.contains("rm -f -- '/tmp/st g/bundle'"));
        assert!(
            !s.contains("--force") && !s.contains("+refs/"),
            "never forced"
        );
    }

    #[test]
    fn shallow_seed_script_preserves_boundary_and_checks_tip() {
        let script = shallow_seed_script(
            "/work/it's here",
            "/tmp/st g/seed.pack",
            "/tmp/st g/seed.shallow",
            "feat/x",
            OID,
        );
        assert!(script.contains("index-pack --stdin"));
        assert!(script.contains("cp -- '/tmp/st g/seed.shallow'"));
        assert!(script.contains("update-ref refs/heads/feat/x"));
        assert!(script.contains("fail checkout"));
        assert!(script.contains(OID));
        assert!(script.contains("diff-index --quiet HEAD --"));
        assert!(script.contains("if [ ! -e '/work/it'\\''s here'/.git ]; then"));
        assert!(script.contains("merge -q --ff-only"));
        assert!(script.contains("fail existing_checkout"));
    }

    #[test]
    fn shallow_seed_fast_forwards_an_existing_checkout_and_preserves_a_descendant() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let probe = Command::new("sh")
            .arg("-c")
            .arg("command -v git >/dev/null 2>&1")
            .status();
        if !probe.is_ok_and(|status| status.success()) {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        let run = |cwd: &std::path::Path, args: &[&str]| {
            crate::util::git_cmd(cwd)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };
        assert!(run(&host, &["init", "-q", "-b", "lane"]).status.success());
        assert!(
            run(&host, &["config", "user.name", "Seed Test"])
                .status
                .success()
        );
        assert!(
            run(&host, &["config", "user.email", "seed@example.invalid"])
                .status
                .success()
        );
        std::fs::write(host.join("seed.txt"), "first\n").unwrap();
        assert!(run(&host, &["add", "seed.txt"]).status.success());
        assert!(
            run(&host, &["commit", "-q", "-m", "first"])
                .status
                .success()
        );
        let first = String::from_utf8(run(&host, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        std::fs::write(host.join("seed.txt"), "second\n").unwrap();
        assert!(
            run(&host, &["commit", "-q", "-am", "second"])
                .status
                .success()
        );
        let second = String::from_utf8(run(&host, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();

        let pack_for = |tip: &str| -> Vec<u8> {
            let mut child = crate::util::git_cmd(&host)
                .args(["pack-objects", "--stdout", "--revs"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(format!("{tip}\n").as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            out.stdout
        };
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script);
            for var in crate::util::GIT_ENV_VARS {
                cmd.env_remove(var);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };
        let sandbox = root.path().join("sandbox");
        let stage = |name: &str, pack: &[u8]| -> (std::path::PathBuf, std::path::PathBuf) {
            let dir = root.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            let pack_path = dir.join("seed.pack");
            let shallow_path = dir.join("seed.shallow");
            std::fs::write(&pack_path, pack).unwrap();
            std::fs::write(&shallow_path, b"").unwrap();
            (pack_path, shallow_path)
        };

        let (pack, shallow) = stage("stage-first", &pack_for(&first));
        let out = sh(&shallow_seed_script(
            sandbox.to_str().unwrap(),
            pack.to_str().unwrap(),
            shallow.to_str().unwrap(),
            "lane",
            &first,
        ));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(sandbox.join("seed.txt")).unwrap(),
            "first\n"
        );

        let (pack, shallow) = stage("stage-second", &pack_for(&second));
        let out = sh(&shallow_seed_script(
            sandbox.to_str().unwrap(),
            pack.to_str().unwrap(),
            shallow.to_str().unwrap(),
            "lane",
            &second,
        ));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8(run(&sandbox, &["rev-parse", "HEAD"]).stdout)
                .unwrap()
                .trim(),
            second
        );
        assert_eq!(
            std::fs::read_to_string(sandbox.join("seed.txt")).unwrap(),
            "second\n",
            "re-seeding an existing branch must move the checkout, not only the ref"
        );

        // A descendant commit in the sandbox survives a repeat seed of the older tip.
        std::fs::write(sandbox.join("local.txt"), "local\n").unwrap();
        assert!(run(&sandbox, &["add", "local.txt"]).status.success());
        for (key, value) in [("user.name", "t"), ("user.email", "t@example.invalid")] {
            assert!(run(&sandbox, &["config", key, value]).status.success());
        }
        assert!(
            run(&sandbox, &["commit", "-q", "-m", "local"])
                .status
                .success()
        );
        let local_head = String::from_utf8(run(&sandbox, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        let (pack, shallow) = stage("stage-present", &pack_for(&second));
        let out = sh(&shallow_seed_script(
            sandbox.to_str().unwrap(),
            pack.to_str().unwrap(),
            shallow.to_str().unwrap(),
            "lane",
            &second,
        ));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8(run(&sandbox, &["rev-parse", "HEAD"]).stdout)
                .unwrap()
                .trim(),
            local_head
        );
    }

    #[test]
    fn pull_back_script_quotes_excludes_and_falls_back() {
        let s = pull_back_script("/work/it's here", OID, "/tmp/p d/out.bundle");
        assert!(
            s.contains("cd '/work/it'\\''s here' || fail checkout"),
            "{s}"
        );
        assert!(s.contains("TG-PULL-HEAD"));
        assert!(s.contains("TG-PULL-DIRTY"));
        assert!(s.contains(&format!("\"$h\" = {OID}")));
        assert!(s.contains("TG-PULL-NONE"));
        assert!(
            s.contains(&format!("git cat-file -e '{OID}^{{commit}}'")),
            "{s}"
        );
        assert!(s.contains(&format!(
            "git bundle create '/tmp/p d/out.bundle' HEAD '^{OID}'"
        )));
        assert!(
            s.contains("else git bundle create '/tmp/p d/out.bundle' HEAD >/dev/null"),
            "full-bundle fallback: {s}"
        );
        assert!(s.contains("TG-PULL-BUNDLE $(wc -c"));
    }

    #[test]
    fn parse_pull_markers_pretty_and_noisy() {
        let pretty = format!("TG-PULL-HEAD {OID}\nTG-PULL-BUNDLE 2048\n");
        assert_eq!(
            parse_pull_markers(&pretty).unwrap(),
            PullMarkers {
                head: OID.into(),
                dirty: None,
                bundle_bytes: Some(2048)
            }
        );
        let noisy = format!(
            "Welcome to the box\r\n  TG-PULL-HEAD {}  \r\nwarning: x\n TG-PULL-NONE\n",
            OID.to_ascii_uppercase()
        );
        assert_eq!(
            parse_pull_markers(&noisy).unwrap(),
            PullMarkers {
                head: OID.into(),
                dirty: None,
                bundle_bytes: None
            }
        );
    }

    #[test]
    fn parse_pull_markers_rejects_bad_reports() {
        assert!(parse_pull_markers("TG-PULL-NONE\n").is_err(), "no head");
        assert!(parse_pull_markers(&format!("TG-PULL-HEAD {OID}\n")).is_err());
        assert!(parse_pull_markers("TG-PULL-HEAD nothex\nTG-PULL-NONE\n").is_err());
        assert!(parse_pull_markers(&format!("TG-PULL-HEAD {OID}\nTG-PULL-BUNDLE x\n")).is_err());
        assert!(
            parse_pull_markers(&format!(
                "TG-PULL-HEAD {OID}\nTG-PULL-NONE\nTG-PULL-BUNDLE 1\n"
            ))
            .is_err()
        );
        let err = parse_pull_markers("TG-PULL-ERROR:bundle\n").unwrap_err();
        assert!(err.contains("bundle"), "{err}");
    }

    #[test]
    fn parse_pull_markers_never_echoes_sandbox_control_bytes() {
        // A hostile sandbox controls this output; the error reaches the
        // host's terminal and logs, so escape sequences must not pass through.
        let err = parse_pull_markers("TG-PULL-ERROR:\u{1b}]0;owned\u{7}\u{1b}[2J\n").unwrap_err();
        assert!(!err.contains('\u{1b}') && !err.contains('\u{7}'), "{err:?}");
        assert!(err.contains("an unrecognized stage"), "{err}");
        let err = parse_pull_markers("TG-PULL-ERROR:head\n").unwrap_err();
        assert!(err.ends_with("at head"), "{err}");
    }

    #[test]
    fn parse_pull_markers_reads_dirty_counts() {
        let base = format!("TG-PULL-HEAD {OID}\nTG-PULL-NONE\n");
        assert_eq!(
            parse_pull_markers(&format!("TG-PULL-DIRTY 3\n{base}"))
                .unwrap()
                .dirty,
            Some(3)
        );
        assert_eq!(
            parse_pull_markers(&format!("TG-PULL-DIRTY ?\n{base}"))
                .unwrap()
                .dirty,
            None
        );
        let error = parse_pull_markers(&format!("TG-PULL-DIRTY x\n{base}")).unwrap_err();
        assert!(error.contains("bad dirty count"), "{error}");
    }

    #[test]
    fn staged_capture_script_stages_are_guarded_and_trailer_is_emitted() {
        // sh_quote passes safe paths through bare and quotes the rest.
        let s = capture_script_staged("/work/tree", "/tmp/tg-parity-op");
        assert!(s.starts_with("cd /work/tree || exit 1;"));
        assert!(s.contains("git bundle create /tmp/tg-parity-op/bundle HEAD --not --remotes"));
        assert!(s.contains(
            "-c diff.noprefix=false -c diff.mnemonicPrefix=false diff --binary --no-color --no-ext-diff --no-textconv \"$tg_base\" -- > /tmp/tg-parity-op/patch"
        ));
        assert!(s.contains(
            "diff --binary --no-color --no-ext-diff --no-textconv \"$tg_base\" -- > /tmp/tg-parity-op/patch 2>/dev/null || exit 1"
        ));
        assert!(s.contains("git ls-files --others --exclude-standard -z > /tmp/tg-parity-op/list"));
        assert!(s.contains(
            "tar -C /work/tree --null -T /tmp/tg-parity-op/list -czf /tmp/tg-parity-op/tar"
        ));
        assert!(s.contains("rm -f -- /tmp/tg-parity-op/list"));
        assert!(s.contains("TG-HEAD"));
        assert!(s.contains("TG-BRANCH"));
        assert!(s.contains("sha256sum"));
        // The trailer loop reads the artifacts back out of the staging dir.
        assert!(s.contains("for n in bundle patch tar; do p=/tmp/tg-parity-op/$n;"));
        // No predictable shared-/tmp path remains, and the script never creates
        // (or pre-deletes) the staging dir itself: the caller's exclusive mkdir
        // owns that.
        assert!(!s.contains("tg-hib"));
        assert!(!s.contains("/tmp/tg-parity-op."));
        assert!(!s.contains("mkdir"));
        assert!(!s.contains("rm -rf"));
        let odd = capture_script_staged("/work/my tree", "/tmp/tg-parity-op");
        assert!(odd.starts_with("cd '/work/my tree' || exit 1;"));
    }

    #[test]
    fn staged_capture_ignores_color_and_prefix_config() {
        use std::process::Command;

        let probe = Command::new("sh")
            .arg("-c")
            .arg("command -v git >/dev/null 2>&1 && command -v sha256sum >/dev/null 2>&1 && command -v tar >/dev/null 2>&1")
            .status();
        if !probe.is_ok_and(|status| status.success()) {
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            crate::util::git_cmd(repo.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Capture Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "capture@example.invalid"])
                .status
                .success()
        );
        assert!(run_git(&["config", "color.ui", "always"]).status.success());
        assert!(
            run_git(&["config", "diff.noprefix", "true"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-q", "-m", "initial"]).status.success());
        std::fs::write(repo.path().join("tracked.txt"), "two\n").unwrap();

        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("stage");
        let dir = dir.to_str().unwrap();
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script);
            for var in crate::util::GIT_ENV_VARS {
                cmd.env_remove(var);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };
        assert!(sh(&stage_dir_script(dir)).status.success());
        let out = sh(&capture_script_staged(repo.path().to_str().unwrap(), dir));
        assert!(out.status.success(), "{out:?}");
        let patch = std::fs::read(staged_artifact_path(dir, "patch")).unwrap();
        let patch = String::from_utf8_lossy(&patch);
        assert!(
            patch.contains("diff --git a/tracked.txt b/tracked.txt"),
            "{patch}"
        );
        assert!(patch.contains("--- a/tracked.txt"), "{patch}");
        assert!(patch.contains("+++ b/tracked.txt"), "{patch}");
        assert!(
            !patch.contains('\u{1b}'),
            "ANSI color leaked into captured patch: {patch:?}"
        );
    }

    #[test]
    fn staged_capture_script_quotes_every_staged_path() {
        let s = capture_script_staged("/wd", "/tmp/stage dir");
        for name in ["bundle", "patch", "tar", "list"] {
            assert!(
                s.contains(&format!("'/tmp/stage dir/{name}'")),
                "{name} unquoted in: {s}"
            );
        }
        assert!(s.contains("p='/tmp/stage dir'/$n;"), "{s}");
        // Every occurrence of the dir is inside a quoted word.
        assert_eq!(
            s.matches("/tmp/stage dir").count(),
            s.matches("'/tmp/stage dir").count()
        );
    }

    #[test]
    fn staged_capture_script_runs_and_its_trailer_parses() {
        use std::process::Command;

        let probe = Command::new("sh")
            .arg("-c")
            .arg("command -v git >/dev/null 2>&1 && command -v sha256sum >/dev/null 2>&1 && command -v tar >/dev/null 2>&1")
            .status();
        let Ok(available) = probe else {
            return;
        };
        if !available.success() {
            return;
        }

        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            crate::util::git_cmd(repo.path())
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Capture Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "capture@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-q", "-m", "initial"]).status.success());
        let head = String::from_utf8(run_git(&["rev-parse", "HEAD"]).stdout).unwrap();
        std::fs::write(repo.path().join("tracked.txt"), "two\n").unwrap();
        std::fs::write(repo.path().join("untracked.txt"), "new\n").unwrap();

        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("stage dir");
        let dir = dir.to_str().unwrap();
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script);
            for var in crate::util::GIT_ENV_VARS {
                cmd.env_remove(var);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };
        assert!(sh(&stage_dir_script(dir)).status.success());
        // The staging mkdir is exclusive: a second attempt fails closed.
        assert!(!sh(&stage_dir_script(dir)).status.success());

        let out = sh(&capture_script_staged(repo.path().to_str().unwrap(), dir));
        assert!(out.status.success(), "{out:?}");
        let report = parse_capture_output(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert_eq!(report.head.as_deref(), Some(head.trim()));
        for name in ARTIFACT_NAMES {
            let artifact = report.artifact(name).unwrap_or_else(|| panic!("{name}"));
            let data = std::fs::read(staged_artifact_path(dir, name)).unwrap();
            assert_eq!(artifact.bytes, data.len() as u64, "{name}");
            assert_eq!(
                artifact.sha256,
                crate::util::hex_lower(Sha256::digest(&data))
            );
        }
        // The transient untracked list is removed after the tar stage.
        assert!(!std::path::Path::new(&staged_artifact_path(dir, "list")).exists());
    }

    #[test]
    fn staged_capture_handles_a_file_named_after_head_oid() {
        use std::process::Command;

        let probe = Command::new("sh")
            .arg("-c")
            .arg("command -v git >/dev/null 2>&1 && command -v sha256sum >/dev/null 2>&1 && command -v tar >/dev/null 2>&1")
            .status();
        if !probe.is_ok_and(|status| status.success()) {
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            crate::util::git_cmd(repo.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Capture Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "capture@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "before\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-q", "-m", "initial"]).status.success());
        let oid = String::from_utf8(run_git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        std::fs::write(repo.path().join(oid.as_str()), "oid-named file\n").unwrap();
        std::fs::write(repo.path().join("tracked.txt"), "after\n").unwrap();

        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("stage");
        let dir = dir.to_str().unwrap();
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script);
            for var in crate::util::GIT_ENV_VARS {
                cmd.env_remove(var);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };
        assert!(sh(&stage_dir_script(dir)).status.success());
        let out = sh(&capture_script_staged(repo.path().to_str().unwrap(), dir));
        assert!(out.status.success(), "{out:?}");
        let report = parse_capture_output(&String::from_utf8_lossy(&out.stdout)).unwrap();
        let patch = report.artifact("patch").expect("patch artifact");
        let data = std::fs::read(staged_artifact_path(dir, "patch")).unwrap();
        assert_eq!(patch.bytes, data.len() as u64);
        assert!(
            String::from_utf8_lossy(&data).contains("+after"),
            "{}",
            String::from_utf8_lossy(&data)
        );
    }

    #[test]
    fn staged_capture_on_unborn_branch_keeps_staged_files_and_reports_no_head() {
        use std::process::Command;

        let probe = Command::new("sh")
            .arg("-c")
            .arg("command -v git >/dev/null 2>&1 && command -v sha256sum >/dev/null 2>&1")
            .status();
        if !probe.is_ok_and(|status| status.success()) {
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        let init = crate::util::git_cmd(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "-q", "-b", "trunk"])
            .output()
            .unwrap();
        assert!(init.status.success(), "{init:?}");
        std::fs::write(repo.path().join("staged.txt"), "staged only\n").unwrap();
        let add = crate::util::git_cmd(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["add", "staged.txt"])
            .output()
            .unwrap();
        assert!(add.status.success(), "{add:?}");

        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("stage");
        let dir = dir.to_str().unwrap();
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script);
            for var in crate::util::GIT_ENV_VARS {
                cmd.env_remove(var);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };
        assert!(sh(&stage_dir_script(dir)).status.success());
        let out = sh(&capture_script_staged(repo.path().to_str().unwrap(), dir));
        assert!(out.status.success(), "{out:?}");
        let report = parse_capture_output(&String::from_utf8_lossy(&out.stdout)).unwrap();
        // An unborn branch has no HEAD commit; `git rev-parse HEAD` would have
        // printed the literal "HEAD" and been recorded as the snapshot head.
        assert_eq!(report.head, None);
        assert_eq!(report.branch, "trunk");
        // The staged-but-uncommitted file is neither untracked nor in a
        // `git diff HEAD` (which fails without HEAD); it must be in the patch.
        let patch = report.artifact("patch").expect("patch artifact");
        let data = std::fs::read(staged_artifact_path(dir, "patch")).unwrap();
        assert_eq!(patch.bytes, data.len() as u64);
        assert!(
            String::from_utf8_lossy(&data).contains("+staged only"),
            "{}",
            String::from_utf8_lossy(&data)
        );
    }

    #[test]
    fn parse_rejects_a_non_oid_head_and_duplicate_artifacts() {
        // The literal `HEAD` git prints for an unborn branch is not an oid.
        assert!(parse_capture_output("TG-HEAD HEAD\nnone\nTG-BRANCH HEAD\n").is_err());
        let head = format!("TG-HEAD {}\n", "c".repeat(40));
        let sha = "d".repeat(64);
        let dup = format!("{head}TG-ART patch 12 {sha}\nTG-ART patch 12 {sha}\n");
        let err = parse_capture_output(&dup).unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn parse_roundtrips_a_full_report_amid_noise() {
        let out = "warning: some git chatter\n\
                   TG-HEAD 0123456789abcdef0123456789abcdef01234567\n\
                   TG-BRANCH feature/x\n\
                   TG-ART bundle 1024 "
            .to_string()
            + &"a".repeat(64)
            + "\nTG-ART tar 99 "
            + &"B".repeat(64)
            + "\nTG-CAPTURE-OK\n";
        let r = parse_capture_output(&out).unwrap();
        assert_eq!(
            r.head.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(r.branch, "feature/x");
        assert_eq!(r.artifacts.len(), 2);
        assert_eq!(r.artifact("bundle").unwrap().bytes, 1024);
        // Hashes normalize to lowercase for host-side comparison.
        assert_eq!(r.artifact("tar").unwrap().sha256, "b".repeat(64));
        assert!(r.artifact("patch").is_none());
        assert!(!r.is_empty());
    }

    #[test]
    fn parse_maps_unborn_head_to_none_and_no_artifacts_to_empty() {
        let out = "TG-HEAD none\nTG-BRANCH HEAD\nTG-CAPTURE-OK\n";
        let r = parse_capture_output(out).unwrap();
        assert_eq!(r.head, None);
        assert!(r.is_empty());
    }

    #[test]
    fn parse_rejects_malformed_reports() {
        // Missing the HEAD line entirely (script died early).
        assert!(parse_capture_output("TG-BRANCH main\n").is_err());
        let head = format!("TG-HEAD {}\n", "c".repeat(40));
        // Truncated TG-ART line.
        assert!(parse_capture_output(&format!("{head}TG-ART bundle 12\n")).is_err());
        // Unknown artifact name.
        let sha = "d".repeat(64);
        assert!(parse_capture_output(&format!("{head}TG-ART exe 12 {sha}\n")).is_err());
        // Non-numeric size.
        assert!(parse_capture_output(&format!("{head}TG-ART tar big {sha}\n")).is_err());
        // Bad hash (wrong length / non-hex).
        assert!(parse_capture_output(&format!("{head}TG-ART tar 12 abc\n")).is_err());
        assert!(parse_capture_output("TG-HEAD none\nTG-BRANCH HEAD\n").is_err());
        let bad = "z".repeat(64);
        assert!(parse_capture_output(&format!("{head}TG-ART tar 12 {bad}\n")).is_err());
        // Duplicate header lines, trailing TG-ART fields and zero-size artifacts
        // are malformed even with a completion marker present.
        let second_head = "e".repeat(40);
        assert!(
            parse_capture_output(&format!("{head}TG-HEAD {second_head}\nTG-CAPTURE-OK\n")).is_err()
        );
        assert!(
            parse_capture_output(&format!(
                "{head}TG-BRANCH main\nTG-BRANCH dev\nTG-CAPTURE-OK\n"
            ))
            .is_err()
        );
        assert!(
            parse_capture_output(&format!(
                "{head}TG-ART patch 12 {sha} extra\nTG-CAPTURE-OK\n"
            ))
            .is_err()
        );
        assert!(
            parse_capture_output(&format!("{head}TG-ART patch 0 {sha}\nTG-CAPTURE-OK\n")).is_err()
        );
    }

    #[test]
    fn replay_script_includes_only_carried_stages() {
        let full = replay_script("/wd", "tg-parity", Some("abc123"), true, true, "done");
        assert!(full.contains("git fetch /tmp/tg-parity.bundle HEAD"));
        assert!(full.contains("git reset --hard abc123"));
        assert!(full.contains("git apply --whitespace=nowarn /tmp/tg-parity.patch"));
        assert!(full.contains("git apply --3way"));
        assert!(full.contains("tar xf /tmp/tg-parity.tar -C /wd"));
        assert!(full.contains("fail fetch;"));
        assert!(full.contains("fail reset;"));
        assert!(full.contains("fail patch;"));
        assert!(full.contains("fail extraction;"));
        assert!(full.contains("TG-PARITY-ERROR:%s\\n"));
        assert!(!full.contains("|| true"));
        assert!(full.contains("exit 70;"));
        assert!(!full.contains("\" >&2"));
        assert!(
            full.contains("rm -f /tmp/tg-parity.bundle /tmp/tg-parity.patch /tmp/tg-parity.tar")
        );
        assert!(full.find("rm -f").unwrap() < full.find("echo done").unwrap());
        assert!(full.ends_with("echo done"));

        let none = replay_script("/wd", "tg-parity", None, false, false, "noop");
        assert!(!none.contains("git fetch"));
        assert!(!none.contains("git apply"));
        assert!(!none.contains("tar xf"));
        // Artifacts are still consumed even when nothing replays.
        assert!(none.contains("rm -f /tmp/tg-parity.bundle"));
    }

    #[test]
    fn replay_script_output_is_unchanged() {
        assert_eq!(
            replay_script("/wd", "tg-parity", Some("abc123"), true, true, "done"),
            "fail() { printf 'TG-PARITY-ERROR:%s\\n' \"$1\"; exit 70; }; cd /wd || fail checkout; if [ ! -s /tmp/tg-parity.bundle ]; then fail artifact_validation; fi; if ! git fetch /tmp/tg-parity.bundle HEAD 2>&1; then if ! git fetch /tmp/tg-parity.bundle 2>&1; then fail fetch; fi; fi; if ! git reset --hard abc123 2>&1; then fail reset; fi; if [ ! -s /tmp/tg-parity.patch ]; then fail artifact_validation; fi; if ! git apply --whitespace=nowarn /tmp/tg-parity.patch 2>&1; then if ! git apply --3way --whitespace=nowarn /tmp/tg-parity.patch 2>&1; then fail patch; fi; fi; if [ ! -s /tmp/tg-parity.tar ]; then fail artifact_validation; fi; if ! tar xf /tmp/tg-parity.tar -C /wd 2>&1; then fail extraction; fi; if ! rm -f /tmp/tg-parity.bundle /tmp/tg-parity.patch /tmp/tg-parity.tar; then fail cleanup; fi; echo done"
        );
    }

    #[test]
    fn verified_replay_checks_digests_before_any_mutation() {
        let manifest = [
            CaptureArtifact {
                name: "bundle".into(),
                bytes: 11,
                sha256: "b9c72134b48cdc15e7a47f2476a41612d2084b763bea0575f5600b22041db7dc".into(),
            },
            CaptureArtifact {
                name: "patch".into(),
                bytes: 10,
                sha256: "50d39ba6ed2bd5b854b405fcc2189e9f5f9fbe637f107a7cf31408207d5f6499".into(),
            },
            CaptureArtifact {
                name: "tar".into(),
                bytes: 8,
                sha256: "52232c0fe139f6b5168632a400c4b67dbc80c112edf952aa7c67bccec57f1dbd".into(),
            },
        ];
        let script = replay_script_verified(
            "/work tree",
            "/tmp/tg-parity-operation",
            &manifest,
            Some("head"),
            true,
            true,
            "done",
        );
        let first_mutation = script.find("git fetch").unwrap();
        assert_eq!(script.matches("sha256sum -c - >/dev/null 2>&1").count(), 3);
        for digest in [
            "b9c72134b48cdc15e7a47f2476a41612d2084b763bea0575f5600b22041db7dc",
            "50d39ba6ed2bd5b854b405fcc2189e9f5f9fbe637f107a7cf31408207d5f6499",
            "52232c0fe139f6b5168632a400c4b67dbc80c112edf952aa7c67bccec57f1dbd",
        ] {
            assert!(script.contains(digest));
            assert!(script.find(digest).unwrap() < first_mutation);
        }
        for mutation in ["git fetch", "git apply", "tar xf"] {
            assert!(
                script.find("sha256sum -c - >/dev/null 2>&1").unwrap()
                    < script.find(mutation).unwrap()
            );
        }
        assert!(script.contains("/tmp/tg-parity-operation/bundle"));
        assert!(script.contains("/tmp/tg-parity-operation/patch"));
        assert!(script.contains("/tmp/tg-parity-operation/tar"));
    }

    #[test]
    fn verified_replay_refuses_a_carried_stage_without_a_manifest_entry() {
        let script = replay_script_verified("/wd", "/tmp/op", &[], None, true, false, "done");
        assert!(script.contains("cd /wd || fail checkout; fail artifact_validation; "));
    }

    #[test]
    fn verified_replay_refuses_a_missing_manifest_entry_before_stage_file_checks() {
        let manifest = [CaptureArtifact {
            name: "patch".into(),
            bytes: 5,
            sha256: "a4895eb44afc336fecbba6e520cd67e178dace0276655d102fceffa8e5f70570".into(),
        }];
        let script = replay_script_verified("/wd", "/tmp/op", &manifest, None, true, true, "done");
        let manifest_failure = script.find("fail artifact_validation; if [ ! -s").unwrap();
        let first_file_check = script.find("[ ! -s").unwrap();
        assert!(manifest_failure < first_file_check);
    }

    #[test]
    fn verified_replay_digest_mismatch_reports_validation_and_preserves_staging_dir() {
        use std::process::Command;

        let sh_check = Command::new("sh")
            .arg("-c")
            .arg("command -v sha256sum >/dev/null 2>&1")
            .status();
        let Ok(available) = sh_check else {
            return;
        };
        if !available.success() {
            return;
        }

        let workdir = tempfile::tempdir().unwrap();
        let staging_dir = workdir.path().join("staging");
        std::fs::create_dir(&staging_dir).unwrap();
        let artifact = staging_dir.join("patch");
        std::fs::write(&artifact, b"real patch bytes").unwrap();
        let manifest = [CaptureArtifact {
            name: "patch".into(),
            bytes: 16,
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".into(),
        }];
        let script = replay_script_verified(
            workdir.path().to_str().unwrap(),
            staging_dir.to_str().unwrap(),
            &manifest,
            None,
            true,
            false,
            "done",
        );
        let output = Command::new("sh").arg("-c").arg(script).output().unwrap();
        assert_eq!(output.status.code(), Some(70));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("TG-PARITY-ERROR:artifact_validation"),
            "stdout: {stdout}"
        );
        assert!(artifact.exists());
        assert!(staging_dir.exists());
    }

    #[test]
    fn verified_replay_uses_the_staging_dir_and_removes_it() {
        let manifest = [CaptureArtifact {
            name: "patch".into(),
            bytes: 5,
            sha256: "a4895eb44afc336fecbba6e520cd67e178dace0276655d102fceffa8e5f70570".into(),
        }];
        let script = replay_script_verified("/wd", "/tmp/op", &manifest, None, true, false, "done");
        assert!(script.contains("/tmp/op/patch"));
        assert!(script.contains("rmdir /tmp/op"));
        assert!(
            script
                .find("rm -f /tmp/op/bundle /tmp/op/patch /tmp/op/tar")
                .unwrap()
                < script.find("rmdir /tmp/op").unwrap()
        );
    }

    #[test]
    fn verified_replay_rejects_unknown_and_duplicate_manifest_names() {
        let unknown = [CaptureArtifact {
            name: "other".into(),
            bytes: 0,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        }];
        let unknown_script =
            replay_script_verified("/wd", "/tmp/op", &unknown, None, false, false, "done");
        assert!(unknown_script.contains("fail artifact_validation;"));

        let duplicate = [
            CaptureArtifact {
                name: "patch".into(),
                bytes: 5,
                sha256: "a4895eb44afc336fecbba6e520cd67e178dace0276655d102fceffa8e5f70570".into(),
            },
            CaptureArtifact {
                name: "patch".into(),
                bytes: 5,
                sha256: "a4895eb44afc336fecbba6e520cd67e178dace0276655d102fceffa8e5f70570".into(),
            },
        ];
        let duplicate_script =
            replay_script_verified("/wd", "/tmp/op", &duplicate, None, false, false, "done");
        assert!(duplicate_script.contains("fail artifact_validation;"));
    }

    #[test]
    fn stage_dir_script_is_private_and_exclusive() {
        let script = stage_dir_script("/tmp/tg-parity-op");
        assert!(script.starts_with("umask 077; mkdir -- "));
        assert!(!script.contains("mkdir -p"));
        assert!(script.ends_with("/tmp/tg-parity-op"));
        assert_eq!(
            staged_artifact_path("/tmp/tg-parity-op", "patch"),
            "/tmp/tg-parity-op/patch"
        );
    }

    #[test]
    fn patch_failure_reports_on_stdout_and_preserves_artifact() {
        use std::process::Command;
        use std::time::{SystemTime, UNIX_EPOCH};

        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            crate::util::git_cmd(repo.path())
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "parity@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "actual\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "initial"]).status.success());

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let stem = format!("tg-parity-test-{}-{nanos}", std::process::id());
        let bundle_path = artifact_path(&stem, "bundle");
        let patch_path = artifact_path(&stem, "patch");
        let tar_path = artifact_path(&stem, "tar");
        let bad_patch = "diff --git a/tracked.txt b/tracked.txt\n\
            index 1234567..89abcde 100644\n\
            --- a/tracked.txt\n\
            +++ b/tracked.txt\n\
            @@ -1 +1 @@\n\
            -old\n\
            +new\n";
        std::fs::write(&patch_path, bad_patch).unwrap();
        std::fs::write(&bundle_path, "unused bundle artifact").unwrap();
        std::fs::write(&tar_path, "unused tar artifact").unwrap();

        let script = replay_script(
            repo.path().to_str().unwrap(),
            &stem,
            None,
            true,
            false,
            "done",
        );
        let output = Command::new("sh").arg("-c").arg(script).output().unwrap();
        assert_eq!(output.status.code(), Some(70));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("TG-PARITY-ERROR:patch"), "stdout: {stdout}");
        assert!(std::path::Path::new(&bundle_path).exists());
        assert!(std::path::Path::new(&patch_path).exists());
        assert!(std::path::Path::new(&tar_path).exists());
        std::fs::remove_file(bundle_path).unwrap();
        std::fs::remove_file(patch_path).unwrap();
        std::fs::remove_file(tar_path).unwrap();
    }

    #[test]
    fn artifact_paths_follow_the_stem() {
        assert_eq!(artifact_path("tg-snap", "bundle"), "/tmp/tg-snap.bundle");
        for n in ARTIFACT_NAMES {
            assert!(artifact_path("s", n).starts_with("/tmp/s."));
        }
    }

    #[test]
    fn snapshot_manifest_conversion_preserves_name_size_and_digest() {
        let artifacts = [ArtifactMeta {
            name: "patch".into(),
            bytes: 42,
            sha256: "a".repeat(64),
        }];
        assert_eq!(
            manifest_for_snapshot(&artifacts),
            vec![CaptureArtifact {
                name: "patch".into(),
                bytes: 42,
                sha256: "a".repeat(64),
            }]
        );
    }

    #[test]
    fn replay_stage_parser_names_a_patch_failure() {
        for (marker, stage) in [
            ("checkout", ReplayStage::Checkout),
            ("artifact_validation", ReplayStage::ArtifactValidation),
            ("fetch", ReplayStage::Fetch),
            ("reset", ReplayStage::Reset),
            ("patch", ReplayStage::Patch),
            ("extraction", ReplayStage::Extraction),
            ("cleanup", ReplayStage::Cleanup),
        ] {
            assert_eq!(
                ReplayStage::from_marker(&format!("x\nTG-PARITY-ERROR:{marker}\n")),
                Some(stage)
            );
        }
        assert_eq!(ReplayStage::Patch.to_string(), "Patch");
        assert_eq!(ReplayStage::from_marker("noise\n"), None);
    }

    #[test]
    fn manifest_for_bytes_hashes_and_sizes() {
        assert_eq!(
            manifest_for_bytes(&[("patch".into(), b"abc".to_vec())]),
            vec![CaptureArtifact {
                name: "patch".into(),
                bytes: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
            }]
        );
    }

    #[test]
    fn checkout_state_parses_clean_dirty_and_refuses_partial_reports() {
        let oid = "a".repeat(40);
        let clean = format!(
            "noise\nTG-HEAD {oid}\nTG-BRANCH refs/heads/main\nTG-TREE clean\nTG-STATE-OK\n"
        );
        assert_eq!(
            parse_checkout_state(&clean).unwrap(),
            Some(CheckoutState {
                head: Some(oid),
                branch: "refs/heads/main".into()
            })
        );
        assert_eq!(
            parse_checkout_state(&clean.replace("TREE clean", "TREE dirty")).unwrap(),
            None
        );
        assert!(parse_checkout_state(&clean.replace("TG-STATE-OK", "")).is_err());
        assert!(parse_checkout_state(&clean.replace("TREE clean", "TREE ?")).is_err());
        assert!(
            parse_checkout_state("TG-HEAD zz\nTG-BRANCH x\nTG-TREE clean\nTG-STATE-OK").is_err()
        );
    }

    #[test]
    fn guarded_replay_fails_closed_when_the_checkout_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let expected = CheckoutState {
            head: None,
            branch: "refs/heads/main".into(),
        };
        for workdir in [dir.path().join("missing"), dir.path().to_path_buf()] {
            let script = guard_replay(workdir.to_str().unwrap(), &expected, "echo REPLAYED");
            let mut command = std::process::Command::new("/bin/sh");
            command.arg("-c").arg(&script);
            for var in crate::util::GIT_ENV_VARS {
                command.env_remove(var);
            }
            // Keep git from finding a repository above the temp dir.
            let output = command
                .env("GIT_CEILING_DIRECTORIES", dir.path().parent().unwrap())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert_eq!(output.status.code(), Some(70), "{text}");
            assert_eq!(ReplayStage::from_marker(&text), Some(ReplayStage::Changed));
            assert!(!text.contains("REPLAYED"), "{text}");
        }
    }
}
