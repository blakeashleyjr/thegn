//! Fail-closed identity and no-force removal for automatic merge collection.
//! A queue row is evidence to investigate, never authority to delete a path.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use thegn_core::util;

const OCI_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const OCI_PROBE_OUTPUT_LIMIT: usize = 16 * 1024;
const OCI_INSPECT_FORMAT: &str =
    r#"{{range .Mounts}}{{printf "mount:%x\n" .Source}}{{end}}{{printf "end\n"}}"#;

/// Settled admission for the only automatic teardown currently supported:
/// local worktrees with no observed resource attachment and no queried OCI
/// runtime ownership. This is conservative eligibility, not global historical
/// absence.
/// Never reload configuration or guess provider ownership from a worktree name.
pub(crate) struct LocalResources {
    selected: (Option<String>, Option<String>),
    _environment: thegn_core::env::Environment,
}
impl LocalResources {
    pub(crate) fn settle(
        cfg: &thegn_core::config::Config,
        db: &thegn_core::db::Db,
        root: &Path,
        path: &str,
    ) -> Result<Self, String> {
        use thegn_core::config::{DataMode, SandboxBackend};
        let selected = Self::selection(db, root, path)?;
        let environment = cfg.resolve_env(
            root,
            &thegn_core::remote::GitLoc::Local(path.into()),
            Path::new(path),
            &thegn_core::sandbox_pin::EnvSelection {
                name: selected.0.clone().or(selected.1.clone()),
                profile: None,
            },
        );
        if environment.unresolved_selection
            || !environment.placement.is_local()
            || !matches!(environment.data, DataMode::InEnv | DataMode::LocalExec)
            || environment.sandbox.vpn.is_enabled()
            || cfg.env.get(&environment.name).is_some_and(|env| {
                let provider = &env.provider;
                !provider.provider.is_empty()
                    || !provider.id.is_empty()
                    || !provider.exec_command.is_empty()
                    || !provider.interactive_command.is_empty()
                    || !provider.up_command.is_empty()
                    || !provider.down_command.is_empty()
                    || provider.auto_checkpoint
                    || provider.auto_provision
            })
            || cfg.placement.enabled
            || (environment.sandbox.enabled
                && !matches!(
                    environment.sandbox.backend,
                    SandboxBackend::None | SandboxBackend::Bwrap
                ))
        {
            return Err("managed or unresolved runtime requires explicit owned cleanup".into());
        }
        let value = Self {
            selected,
            _environment: environment,
        };
        value.revalidate(db, root, path)?;
        Ok(value)
    }

    fn selection(
        db: &thegn_core::db::Db,
        root: &Path,
        path: &str,
    ) -> Result<(Option<String>, Option<String>), String> {
        use thegn_core::store::WorkspaceStore;
        Ok((
            db.worktree_env(path).map_err(|e| e.to_string())?,
            db.workspace_env(&root.to_string_lossy())
                .map_err(|e| e.to_string())?,
        ))
    }

    pub(crate) fn revalidate(
        &self,
        db: &thegn_core::db::Db,
        root: &Path,
        path: &str,
    ) -> Result<(), String> {
        use thegn_core::store::{NotificationStore, PlacementStore};
        if Self::selection(db, root, path)? != self.selected {
            return Err("selected worktree/workspace environment changed during cleanup".into());
        }
        if db.has_cleanup_tenancy(path).map_err(|e| e.to_string())?
            || db.has_cleanup_dispatch(path).map_err(|e| e.to_string())?
        {
            return Err("runtime tenancy or dispatch ownership requires explicit cleanup".into());
        }
        crate::agent::automatic_cleanup_resources_absent(path)?;
        crate::bridge_sup::automatic_cleanup_resources_absent(path)?;
        crate::worktree_lifecycle::automatic_cleanup_session_absent(Path::new(path))?;
        #[cfg(not(test))]
        let search = std::env::var_os("PATH");
        // Under `cfg(test)` the search set is whatever the fixture chose, and it
        // NEVER falls back to the host's PATH. Falling back made the outcome
        // depend on whether the developer happens to have docker or podman
        // installed — the exact coupling THE-690 exists to remove — and it broke
        // five merge_lifecycle/merge_sweep tests on a machine that has both.
        // Tests that mean to exercise the probe call `oci_resources_absent`
        // directly with a shim directory.
        #[cfg(test)]
        let search = TEST_GIT_CONFIG
            .with(|slot| {
                slot.borrow()
                    .as_ref()
                    .and_then(|p| p.parent())
                    .map(|p| p.as_os_str().to_owned())
            })
            .or_else(|| Some(oci_free_test_search().as_os_str().to_owned()));
        oci_resources_absent(search.as_deref(), Path::new(path))
    }
}

fn oci_resources_absent(search: Option<&std::ffi::OsStr>, target: &Path) -> Result<(), String> {
    let search = search.ok_or("OCI availability unknown: PATH missing")?;
    if search.len() > 64 * 1024 {
        return Err("OCI availability search exceeds bound".into());
    }
    let paths: Vec<_> = std::env::split_paths(search).take(257).collect();
    if paths.is_empty() || paths.len() > 256 || paths.iter().any(|p| !p.is_absolute()) {
        return Err(
            "OCI availability unknown: PATH must contain bounded absolute directories".into(),
        );
    }
    let target = match target.canonicalize() {
        Ok(target) => target,
        // A path that does not exist cannot be held by a container, and there is
        // nothing left for the sweep to delete either. `revalidate` legitimately
        // runs after removal and on already-collected rows, so treating an absent
        // target as an unknown turned a missing worktree into a hard refusal.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "OCI ownership could not be queried: worktree path is unreadable: {error}"
            ));
        }
    };
    let mut seen = BTreeSet::new();
    for backend in thegn_core::sandbox::Backend::all_oci() {
        let binary = backend.binary();
        if !seen.insert(binary) {
            continue;
        }
        let Some(candidate) = find_runtime(&paths, binary)? else {
            continue;
        };
        if !matches!(binary, "docker" | "podman") {
            return Err(format!(
                "OCI runtime '{binary}' could not be queried: unsupported runtime kind"
            ));
        }
        query_oci_runtime(&candidate, binary, &target)?;
    }
    Ok(())
}

fn find_runtime(paths: &[PathBuf], binary: &str) -> Result<Option<PathBuf>, String> {
    for dir in paths {
        for suffix in ["", ".exe", ".cmd", ".bat"] {
            let candidate = dir.join(format!("{binary}{suffix}"));
            match std::fs::symlink_metadata(&candidate) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "OCI runtime '{binary}' could not be queried: PATH entry {} is unreadable: {error}",
                        candidate.display()
                    ));
                }
                Ok(_) => return Ok(Some(candidate)),
            }
        }
    }
    Ok(None)
}

fn query_oci_runtime(binary: &Path, name: &str, target: &Path) -> Result<(), String> {
    let mut ps = std::process::Command::new(binary);
    ps.args(["ps", "-a", "-q"]);
    let output = run_oci_command(ps, name, "ps")?;
    if !output.status.success() {
        return Err(oci_command_refusal(name, "ps", &output));
    }
    let ids = parse_container_ids(&output.stdout).map_err(|reason| {
        format!("OCI runtime '{name}' could not be queried: malformed ps output: {reason}")
    })?;
    if ids.is_empty() {
        return Ok(());
    }

    let mut inspect = std::process::Command::new(binary);
    inspect
        .arg("inspect")
        .args(["--format", OCI_INSPECT_FORMAT]);
    inspect.args(&ids);
    let output = run_oci_command(inspect, name, "inspect")?;
    if !output.status.success() {
        return Err(oci_command_refusal(name, "inspect", &output));
    }
    let sources = parse_mount_sources(&output.stdout, ids.len()).map_err(|reason| {
        format!("OCI runtime '{name}' could not be queried: malformed inspect output: {reason}")
    })?;
    for source in sources {
        if mount_source_may_own(&source, target) {
            return Err(format!(
                "OCI runtime '{name}' reports a mount source that may own the worktree"
            ));
        }
    }
    Ok(())
}

fn mount_source_may_own(source: &Path, target: &Path) -> bool {
    source.canonicalize().map_or(true, |source| {
        source == target || source.starts_with(target)
    })
}

fn run_oci_command(
    command: std::process::Command,
    name: &str,
    operation: &str,
) -> Result<std::process::Output, String> {
    crate::bounded_git_probe::capture_capability(command, OCI_PROBE_TIMEOUT, OCI_PROBE_OUTPUT_LIMIT)
        .map_err(|error| {
            let detail = error.to_string();
            if error.kind() == crate::bounded_git_probe::ProbeErrorKind::Timeout {
                format!(
                    "OCI runtime '{name}' could not be queried: {operation} timed out after {} seconds",
                    OCI_PROBE_TIMEOUT.as_secs()
                )
            } else {
                format!("OCI runtime '{name}' could not be queried: {operation} failed: {detail}")
            }
        })
}

fn oci_command_refusal(name: &str, operation: &str, output: &std::process::Output) -> String {
    let detail = String::from_utf8_lossy(&output.stderr)
        .trim()
        .chars()
        .take(512)
        .collect::<String>();
    if detail.is_empty() {
        format!(
            "OCI runtime '{name}' could not be queried: {operation} exited with {}",
            output.status
        )
    } else {
        format!(
            "OCI runtime '{name}' could not be queried: {operation} exited with {}: {detail}",
            output.status
        )
    }
}

/// Split output that is known to end in `\n` into its records, rejecting any
/// blank line. Skipping blanks would be a fail-OPEN reading of truncated or
/// mangled output — the one direction this guard must never take.
fn oci_records(bytes: &[u8]) -> Result<Vec<&[u8]>, &'static str> {
    if !bytes.ends_with(b"\n") {
        return Err("output did not end with a newline");
    }
    let mut records = Vec::new();
    // The element after the final `\n` is always empty and is not a record.
    let body = &bytes[..bytes.len() - 1];
    for record in body.split(|byte| *byte == b'\n') {
        let record = record.strip_suffix(b"\r").unwrap_or(record);
        if record.is_empty() {
            return Err("output contained a blank record");
        }
        records.push(record);
    }
    Ok(records)
}

fn parse_container_ids(bytes: &[u8]) -> Result<Vec<String>, &'static str> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for record in oci_records(bytes)? {
        if record.len() > 64 || !record.iter().all(u8::is_ascii_hexdigit) {
            return Err("container id was not hexadecimal");
        }
        ids.push(String::from_utf8(record.to_vec()).map_err(|_| "container id was not UTF-8")?);
    }
    Ok(ids)
}

/// Parse the batched `inspect` output.
///
/// The format template runs **once per inspected container**, so a batch of N
/// containers emits N `end` markers, each terminating that container's mount
/// records. Treating `end` as a single terminator for the whole batch made any
/// host with two or more containers refuse every worktree — including unrelated
/// mounts — which would have left this issue's own symptom in place on a machine
/// running so much as two containers.
/// A blank line is legitimate ONLY directly after an `end` marker. Docker's
/// docker-compat CLI emits one there as a per-container separator — measured
/// against the real binary, which prints `…\nend\n\n` per container while
/// podman's native CLI prints no separator at all. A blank anywhere else is
/// truncated or mangled output and must refuse, so this cannot become the
/// fail-open "skip every blank" reading.
fn parse_mount_sources(
    bytes: &[u8],
    expected_containers: usize,
) -> Result<Vec<PathBuf>, &'static str> {
    if !bytes.ends_with(b"\n") {
        return Err("output did not end with a newline");
    }
    let mut sources = Vec::new();
    let mut containers = 0usize;
    let mut after_end = false;
    // The element after the final `\n` is always empty and is not a record.
    for record in bytes[..bytes.len() - 1].split(|byte| *byte == b'\n') {
        let record = record.strip_suffix(b"\r").unwrap_or(record);
        if record.is_empty() {
            if !after_end {
                return Err("output contained a blank record");
            }
            continue;
        }
        if record == b"end" {
            containers += 1;
            after_end = true;
            continue;
        }
        after_end = false;
        let Some(source) = record.strip_prefix(b"mount:") else {
            return Err("missing mount record prefix");
        };
        if source.is_empty() {
            // An anonymous volume has no host path, so it cannot hold the
            // worktree. Recorded explicitly rather than silently skipped.
            continue;
        }
        let (pairs, remainder) = source.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err("mount source was not valid hex");
        }
        let decoded = pairs
            .iter()
            .map(|pair| {
                let high = hex_digit(pair[0]).ok_or("mount source was not valid hex")?;
                let low = hex_digit(pair[1]).ok_or("mount source was not valid hex")?;
                Ok((high << 4) | low)
            })
            .collect::<Result<Vec<_>, &str>>()?;
        let source = std::str::from_utf8(&decoded).map_err(|_| "mount source was not UTF-8")?;
        sources.push(PathBuf::from(source));
    }
    if containers != expected_containers {
        return Err("container count did not match inspect request");
    }
    // Every container's records must be terminated, so the batch ends with one.
    if !after_end {
        return Err("data followed the final end marker");
    }
    Ok(sources)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Dirty,
    ManagedChanged(String),
    UnrecognizedToolState(String),
    Changed,
    Unsafe(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dirty => f.write_str("edited since landing"),
            Self::ManagedChanged(path) => write!(f, "managed tool file was modified: {path}"),
            Self::UnrecognizedToolState(path) => {
                write!(f, "unrecognized generated file requires review: {path}")
            }
            Self::Changed => f.write_str("changed during cleanup"),
            Self::Unsafe(reason) => f.write_str(reason),
        }
    }
}

fn unsafe_reason(message: impl Into<String>) -> Refusal {
    Refusal::Unsafe(message.into())
}

#[derive(Clone, Copy)]
enum IdentityKind {
    File,
    Directory,
}

/// Open the identity itself without following its final component. Unix's
/// nonblocking platform open prevents FIFO substitution from wedging cleanup.
/// Platforms unable to open a directory this way conservatively refuse.
fn identity(path: &Path, kind: IdentityKind) -> Result<same_file::Handle, Refusal> {
    let file = match kind {
        IdentityKind::File => crate::platform::open_nofollow(path),
        IdentityKind::Directory => crate::platform::open_directory_nofollow(path),
    }
    .map_err(|e| unsafe_reason(format!("identity handle unavailable: {e}")))?;
    let metadata = file.metadata().map_err(|e| unsafe_reason(e.to_string()))?;
    let accepted = match kind {
        IdentityKind::File => metadata.is_file(),
        IdentityKind::Directory => metadata.is_dir(),
    };
    if !accepted {
        return Err(unsafe_reason(
            "identity object has an unexpected filesystem type",
        ));
    }
    same_file::Handle::from_file(file).map_err(|e| unsafe_reason(e.to_string()))
}

/// Fixed local Git operations; output errors never mean a clean tree. Pipe
/// buffers and completion waits are bounded. OS spawn/filesystem calls are not
/// an atomic or interruptible filesystem boundary.
fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, Refusal> {
    git_input(root, args, None)
}

fn git_input(root: &Path, args: &[&str], input: Option<String>) -> Result<Vec<u8>, Refusal> {
    git_input_with_pathspec_mode(root, args, input, false)
}

fn git_pathspec(root: &Path, args: &[&str]) -> Result<Vec<u8>, Refusal> {
    git_input_with_pathspec_mode(root, args, None, true)
}

fn git_input_with_pathspec_mode(
    root: &Path,
    args: &[&str],
    input: Option<String>,
    disable_literal_pathspecs: bool,
) -> Result<Vec<u8>, Refusal> {
    git_probe(root, args, input, disable_literal_pathspecs)
        .map_err(|error| unsafe_reason(error.to_string()))
}

fn git_probe(
    root: &Path,
    args: &[&str],
    input: Option<String>,
    disable_literal_pathspecs: bool,
) -> Result<Vec<u8>, crate::bounded_git_probe::ProbeError> {
    let mut command = util::git_cmd(root);
    #[cfg(test)]
    TEST_GIT_CALLS.with(|calls| {
        calls
            .borrow_mut()
            .push(args.iter().map(|arg| (*arg).to_owned()).collect());
    });
    #[cfg(test)]
    TEST_GIT_CONFIG.with(|config| {
        if let Some(path) = config.borrow().as_ref() {
            command
                .env("GIT_CONFIG_GLOBAL", path)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .env_remove("GIT_TEMPLATE_DIR");
        }
    });
    command
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ])
        .args(args);
    if disable_literal_pathspecs {
        command.env_remove("GIT_LITERAL_PATHSPECS");
    }
    crate::bounded_git_probe::capture(command, input, args.first().copied().unwrap_or("probe"))
}

fn text(root: &Path, args: &[&str]) -> Result<String, Refusal> {
    String::from_utf8(git(root, args)?)
        .map(|s| s.trim_end_matches('\n').to_string())
        .map_err(|_| unsafe_reason("Git identity is not valid UTF-8"))
}

fn canonical(path: &Path) -> Result<PathBuf, Refusal> {
    path.canonicalize()
        .map_err(|e| unsafe_reason(format!("unreadable path {}: {e}", path.display())))
}

pub(crate) fn common(root: &Path) -> Result<PathBuf, Refusal> {
    canonical(Path::new(&text(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?))
}

fn oid(root: &Path, reference: &str) -> Result<String, Refusal> {
    let value = text(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )?;
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unsafe_reason("invalid commit identity"));
    }
    Ok(value)
}

fn direct_ref(root: &Path, reference: &str) -> Result<(), Refusal> {
    let out = git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "--",
            reference,
        ],
    )?;
    if out != format!("{reference}\0\n").as_bytes() {
        return Err(unsafe_reason(
            "source and target must remain direct local branch refs",
        ));
    }
    Ok(())
}

/// Names of filter drivers that could actually execute here, i.e. those with a
/// `clean` or `process` command configured. `smudge`/`required` cannot run
/// during the `status` this module performs.
///
/// Config is data-only: only the driver NAME (a key fragment) is retained, and
/// no configured value is ever read into the returned set or logged.
fn configured_filter_drivers(path: &Path) -> Result<BTreeSet<String>, Refusal> {
    let config = git(path, &["config", "--null", "--includes", "--list"])?;
    let mut names = BTreeSet::new();
    for entry in config.split(|b| *b == 0) {
        let key = entry.split(|b| *b == b'\n').next().unwrap_or_default();
        let key = String::from_utf8_lossy(key);
        // Section and variable names are case-insensitive, but the subsection
        // — the driver name a `filter=<name>` attribute selects — is
        // case-sensitive. Lowercasing it made `filter.MyDriver.clean` look up
        // `:(attr:filter=mydriver)`, find nothing, and let `status` run the
        // real driver.
        let Some(rest) = key
            .get(.."filter.".len())
            .filter(|prefix| prefix.eq_ignore_ascii_case("filter."))
            .map(|_| &key["filter.".len()..])
        else {
            continue;
        };
        let Some(name) = [".clean", ".process"].iter().find_map(|suffix| {
            let split = rest.len().checked_sub(suffix.len())?;
            let tail = rest.get(split..)?;
            tail.eq_ignore_ascii_case(suffix).then(|| &rest[..split])
        }) else {
            continue;
        };
        names.insert(name.to_string());
    }
    Ok(names)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusObservation {
    bytes: Vec<u8>,
    ignored_only: bool,
    seeded_paths: Vec<PathBuf>,
}

/// Classify a porcelain-v1 `-z` status. Only `!! <path>` records — ignored
/// build state — and exact `??` records for files proven to be seeded by thegn
/// are admissible. Every tracked record, ordinary untracked path, modified
/// managed path, or unknown path below a managed root remains protected. The
/// whole batch is classified before it is accepted; seeing one seeded record
/// must never make a later user record disappear from consideration.
/// Test-only convenience over `observe_status_with_authority` with no seeded
/// authority. Only fixtures call it; production always passes the authority.
#[cfg(test)]
fn observe_status(bytes: Vec<u8>) -> Result<StatusObservation, Refusal> {
    observe_status_with_authority(bytes, Path::new("."), None)
}

fn observe_status_with_authority(
    bytes: Vec<u8>,
    root: &Path,
    authority: Option<&crate::skill_seed::ManagedSeedFiles>,
) -> Result<StatusObservation, Refusal> {
    let mut saw_ignored = false;
    let mut saw_seeded = false;
    let mut seeded_paths = Vec::new();
    let mut refusal = None;
    for record in bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        // `XY <path>`: two status bytes, a space, then a non-empty path. A
        // rename's trailing bare-path field fails this and is refused too,
        // which is correct — a rename is a tracked modification.
        if record.len() < 4 || record[2] != b' ' {
            refusal.get_or_insert_with(|| unsafe_reason("unparseable git status record"));
            continue;
        }
        if record.starts_with(b"!! ") {
            saw_ignored = true;
        } else if record.starts_with(b"?? ") {
            let relative = match crate::platform::os_path_from_git_bytes(&record[3..]) {
                Ok(relative) => relative,
                Err(error) => {
                    refusal.get_or_insert_with(|| {
                        unsafe_reason(format!("unparseable seeded path: {error}"))
                    });
                    continue;
                }
            };
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
            {
                refusal.get_or_insert_with(|| unsafe_reason("unparseable seeded path"));
                continue;
            }
            let Some(authority) = authority else {
                refusal.get_or_insert(Refusal::Dirty);
                continue;
            };
            if let Some(expected) = authority.expected(&relative) {
                match seeded_file_matches(root, &relative, expected) {
                    Ok(true) => {
                        saw_seeded = true;
                        seeded_paths.push(relative);
                    }
                    Ok(false) => {
                        refusal.get_or_insert(Refusal::ManagedChanged(
                            relative.to_string_lossy().into_owned(),
                        ));
                    }
                    Err(error) => {
                        refusal.get_or_insert(error);
                    }
                }
            } else if authority.is_managed_root(&relative) {
                refusal.get_or_insert(Refusal::UnrecognizedToolState(
                    relative.to_string_lossy().into_owned(),
                ));
            } else {
                refusal.get_or_insert(Refusal::Dirty);
            }
        } else {
            refusal.get_or_insert(Refusal::Dirty);
        }
    }
    if let Some(refusal) = refusal {
        return Err(refusal);
    }
    let ignored_only = saw_ignored && !saw_seeded;
    Ok(StatusObservation {
        bytes,
        ignored_only,
        seeded_paths,
    })
}

/// Test-only convenience over `clean_with_authority` with no seeded
/// authority. Only fixtures call it; production always passes the authority.
#[cfg(test)]
pub(crate) fn clean(path: &Path) -> Result<StatusObservation, Refusal> {
    clean_with_authority(path, None)
}

fn clean_with_authority(
    path: &Path,
    authority: Option<&crate::skill_seed::ManagedSeedFiles>,
) -> Result<StatusObservation, Refusal> {
    // status may run clean/process drivers while refreshing index content, and
    // fsmonitor=false alone cannot make that safe — so an APPLICABLE driver is
    // still a hard refusal.
    //
    // But a driver only runs when BOTH a `filter=<name>` attribute selects it
    // AND that driver is configured. The old check tested configuration alone
    // (THE-685), and `git config --list` includes global/system scope: one
    // machine-wide git-lfs install therefore disabled merged-worktree cleanup
    // in EVERY repository, including repositories with no LFS content at all.
    // Measured here: 35 merged worktrees stuck, the oldest 9 days past its TTL,
    // in a tree with no `.gitattributes` whatsoever.
    for driver in configured_filter_drivers(path)? {
        // The driver name is interpolated into a pathspec below, so only accept
        // names that cannot change how that pathspec parses. Anything stranger
        // keeps the old conservative refusal rather than being trusted.
        if !driver
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(unsafe_reason(
                "a Git filter driver with an unexpected name is configured; cleanup requires explicit review",
            ));
        }
        // Attribute lookup only — reads the index and .gitattributes, and
        // cannot itself invoke a driver the way `status`/`add` would.
        let applied = git_pathspec(
            path,
            &["ls-files", "-z", "--", &format!(":(attr:filter={driver})")],
        )?;
        if applied.split(|b| *b == 0).any(|entry| !entry.is_empty()) {
            return Err(unsafe_reason(format!(
                "tracked paths use the {driver:?} Git clean/process filter; cleanup requires explicit review"
            )));
        }
    }
    // One index read answers both questions: `-v` prefixes each `--stage`
    // record with its one-letter tag (`<tag> <mode> <oid> <stage>\t<path>`).
    // Two separate `ls-files` children re-read the whole index on every one of
    // the several cleanliness observations a single cleanup makes. The tag adds
    // two bytes per record, so near the capture bound fall back to the two
    // original probes rather than refuse an index that used to be admissible.
    let combined = ["ls-files", "-v", "--stage", "-z"];
    match git_probe(path, &combined, None, false) {
        Ok(index) => {
            let entries = || index.split(|b| *b == 0).filter(|entry| !entry.is_empty());
            refuse_hidden_index_entries(entries().filter_map(|entry| entry.first().copied()))?;
            refuse_gitlinks(entries().filter_map(|entry| entry.get(2..)))?;
        }
        Err(error) if error.kind() == crate::bounded_git_probe::ProbeErrorKind::OutputLimit => {
            let flags = git(path, &["ls-files", "-v", "-z"])?;
            refuse_hidden_index_entries(
                flags
                    .split(|b| *b == 0)
                    .filter_map(|entry| entry.first().copied()),
            )?;
            let index = git(path, &["ls-files", "--stage", "-z"])?;
            refuse_gitlinks(index.split(|b| *b == 0))?;
        }
        Err(error) => return Err(unsafe_reason(error.to_string())),
    }
    let status = git(
        path,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ],
    )?;
    observe_status_with_authority(status, path, authority)
}

fn refuse_hidden_index_entries(tags: impl IntoIterator<Item = u8>) -> Result<(), Refusal> {
    if tags
        .into_iter()
        .any(|tag| tag == b'S' || tag.is_ascii_lowercase())
    {
        return Err(unsafe_reason(
            "skip-worktree/assume-unchanged entries make cleanliness unverified",
        ));
    }
    Ok(())
}

/// Each item is one `--stage` record without any `-v` tag prefix.
fn refuse_gitlinks<'a>(records: impl IntoIterator<Item = &'a [u8]>) -> Result<(), Refusal> {
    if records
        .into_iter()
        .any(|record| record.starts_with(b"160000 "))
    {
        return Err(unsafe_reason(
            "submodule worktrees require explicit cleanup",
        ));
    }
    Ok(())
}

fn seeded_file_matches(
    root: &Path,
    relative: &Path,
    expected: &std::collections::BTreeSet<Vec<u8>>,
) -> Result<bool, Refusal> {
    let path = root.join(relative);
    let file = crate::platform::open_nofollow(&path)
        .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
    let metadata = file
        .metadata()
        .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
    if !metadata.is_file() {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    file.take((thegn_core::skills::MAX_DOCUMENT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
    if bytes.len() > thegn_core::skills::MAX_DOCUMENT_BYTES {
        return Ok(false);
    }
    Ok(expected.iter().any(|candidate| candidate == &bytes))
}

fn remove_seeded_files(
    root: &Path,
    paths: &[PathBuf],
    authority: Option<&crate::skill_seed::ManagedSeedFiles>,
) -> Result<(), Refusal> {
    remove_seeded_files_with_hook(root, paths, authority, &|| {})
}

fn remove_seeded_files_with_hook(
    root: &Path,
    paths: &[PathBuf],
    authority: Option<&crate::skill_seed::ManagedSeedFiles>,
    before_unlink: &dyn Fn(),
) -> Result<(), Refusal> {
    let Some(authority) = authority else {
        return Ok(());
    };
    for relative in paths {
        let Some(expected) = authority.expected(relative) else {
            return Err(Refusal::UnrecognizedToolState(
                relative.to_string_lossy().into_owned(),
            ));
        };
        let path = root.join(relative);
        let parent_path = path
            .parent()
            .ok_or_else(|| unsafe_reason("seeded path has no parent directory"))?;
        let name = path
            .file_name()
            .ok_or_else(|| unsafe_reason("seeded path has no file name"))?;
        // Pin the parent once. Unix opens and unlinks through this descriptor;
        // Windows retains it while the validated leaf handle is deleted.
        let parent = crate::platform::open_directory_nofollow(parent_path)
            .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
        let file = crate::platform::open_cleanup_file_at(&parent, parent_path, name)
            .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
        let identity = crate::platform::cleanup_file_identity(&file)
            .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
        if !file
            .metadata()
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
            || !cleanup_file_matches(&file, expected)?
        {
            return Err(Refusal::ManagedChanged(
                relative.to_string_lossy().into_owned(),
            ));
        }

        // Deterministic tests use this seam to replace the pathname here. The
        // real operation has no callback and proceeds directly to the second
        // descriptor-relative observation.
        before_unlink();
        let current = crate::platform::open_cleanup_file_at(&parent, parent_path, name)
            .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
        let current_identity = crate::platform::cleanup_file_identity(&current)
            .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;
        // Re-verify device, inode, link count, and exact bytes immediately
        // before unlinking. A replacement is a refusal, never a deletion.
        if current_identity != identity || !cleanup_file_matches(&current, expected)? {
            return Err(Refusal::ManagedChanged(
                relative.to_string_lossy().into_owned(),
            ));
        }

        crate::platform::unlink_cleanup_file_at(&parent, parent_path, name, &current)
            .map_err(|_| Refusal::ManagedChanged(relative.to_string_lossy().into_owned()))?;

        // Drop every descriptor before pruning the directory they point into, so
        // Windows is not asked to remove a directory with live handles beneath it.
        drop(current);
        drop(file);
        drop(parent);
        // best-effort: `remove_dir` only ever succeeds on an empty directory, so
        // this reaps a seed directory we just emptied and silently declines on
        // anything else. Keep it: without it `.claude/skills/<name>/` survives as
        // an empty leftover, which is how a later observation comes to find
        // "state" in a worktree the tool itself created.
        let _ = std::fs::remove_dir(parent_path);
    }
    Ok(())
}

fn cleanup_file_matches(
    file: &std::fs::File,
    expected: &std::collections::BTreeSet<Vec<u8>>,
) -> Result<bool, Refusal> {
    let mut bytes = Vec::new();
    file.try_clone()
        .map_err(|_| Refusal::Changed)?
        .take((thegn_core::skills::MAX_DOCUMENT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::Changed)?;
    if bytes.len() > thegn_core::skills::MAX_DOCUMENT_BYTES {
        return Ok(false);
    }
    Ok(expected.iter().any(|candidate| candidate == &bytes))
}

#[derive(Debug, PartialEq, Eq)]
struct Registration {
    path: PathBuf,
    branch: String,
    head: String,
    protected: bool,
}

fn registrations(root: &Path) -> Result<Vec<Registration>, Refusal> {
    let bytes = git(root, &["worktree", "list", "--porcelain", "-z"])?;
    let text = String::from_utf8(bytes).map_err(|_| unsafe_reason("non-UTF8 worktree registry"))?;
    let mut rows = Vec::new();
    for record in text.split("\0\0").filter(|s| !s.is_empty()) {
        let fields: Vec<_> = record.split('\0').filter(|s| !s.is_empty()).collect();
        let path = fields
            .first()
            .and_then(|s| s.strip_prefix("worktree "))
            .ok_or_else(|| unsafe_reason("malformed Git worktree registry"))?;
        rows.push(Registration {
            path: PathBuf::from(path),
            branch: fields
                .iter()
                .find_map(|s| s.strip_prefix("branch "))
                .unwrap_or("")
                .to_string(),
            head: fields
                .iter()
                .find_map(|s| s.strip_prefix("HEAD "))
                .unwrap_or("")
                .to_string(),
            protected: rows.is_empty()
                || fields.iter().any(|s| {
                    *s == "bare"
                        || *s == "detached"
                        || s.starts_with("locked")
                        || s.starts_with("prunable")
                }),
        });
    }
    if rows.is_empty() {
        return Err(unsafe_reason("empty Git worktree registry"));
    }
    Ok(rows)
}

/// Whether git's worktree registry lists `path`. `Err` means the registry
/// could not be read, which callers must treat as "unknown", never "absent".
pub(crate) fn path_is_registered(root: &Path, path: &Path) -> Result<bool, Refusal> {
    let rows = registrations(root)?;
    // The checkout is gone, so it cannot be canonicalised; canonicalise the
    // parent so a symlinked prefix still compares equal to git's own spelling.
    let canonical = path
        .parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok())
        .zip(path.file_name())
        .map(|(parent, name)| parent.join(name));
    Ok(rows
        .iter()
        .any(|row| row.path == path || canonical.as_deref() == Some(row.path.as_path())))
}

/// A private snapshot held only across the synchronous, claimed transaction.
pub(crate) struct Verified {
    history: crate::canonical_history::CanonicalHistory,
    root: PathBuf,
    path: PathBuf,
    common: PathBuf,
    gitdir: PathBuf,
    branch: String,
    target: String,
    head: String,
    landed: Option<String>,
    status: StatusObservation,
    managed_seed_files: Option<crate::skill_seed::ManagedSeedFiles>,
    identities: Vec<same_file::Handle>,
}

impl Verified {
    /// Test-only convenience over `Self::probe_inner` with no seeded
    /// authority. Only fixtures call it.
    #[cfg(test)]
    pub(crate) fn probe(
        root: &Path,
        worktree: &str,
        branch: &str,
        target: &str,
        landed: Option<&str>,
    ) -> Result<Self, Refusal> {
        Self::probe_inner(root, worktree, branch, target, landed, None)
    }

    pub(crate) fn probe_with_config(
        root: &Path,
        worktree: &str,
        branch: &str,
        target: &str,
        landed: Option<&str>,
        cfg: &thegn_core::config::Config,
    ) -> Result<Self, Refusal> {
        let managed_seed_files = crate::skill_seed::managed_seed_files(cfg).map_err(|error| {
            unsafe_reason(format!("seeded-state authority unavailable: {error}"))
        })?;
        Self::probe_inner(
            root,
            worktree,
            branch,
            target,
            landed,
            Some(managed_seed_files),
        )
    }

    fn probe_inner(
        root: &Path,
        worktree: &str,
        branch: &str,
        target: &str,
        landed: Option<&str>,
        managed_seed_files: Option<crate::skill_seed::ManagedSeedFiles>,
    ) -> Result<Self, Refusal> {
        let root = canonical(root)?;
        let history = crate::canonical_history::CanonicalHistory::capture(&root)
            .map_err(|error| unsafe_reason(error.to_string()))?;
        let path = canonical(Path::new(worktree))?;
        if path != Path::new(worktree) || path == root {
            return Err(unsafe_reason(
                "main checkout or noncanonical/symlink worktree path",
            ));
        }
        let common_dir = common(&root)?;
        if common(&path)? != common_dir {
            return Err(unsafe_reason("worktree belongs to a different repository"));
        }
        if let Some(reason) = thegn_core::worktree_owner::refusal(&root, &path) {
            return Err(unsafe_reason(reason));
        }
        if canonical(Path::new(&text(&path, &["rev-parse", "--show-toplevel"])?))? != path {
            return Err(unsafe_reason(
                "Git working directory is redirected or not a root",
            ));
        }
        let branch_ref = format!("refs/heads/{branch}");
        let target_ref = format!("refs/heads/{target}");
        if branch_ref.len() > 1024 || target_ref.len() > 1024 {
            return Err(unsafe_reason("branch identity exceeds cleanup bounds"));
        }
        for reference in [&branch_ref, &target_ref] {
            git(&root, &["check-ref-format", reference])?;
        }
        if branch == target || branch.is_empty() || target.is_empty() {
            return Err(unsafe_reason(
                "target branch cannot be automatically removed",
            ));
        }
        let rows = registrations(&root)?;
        let row = rows
            .iter()
            .find(|r| r.path == path)
            .ok_or_else(|| unsafe_reason("path is not an exact registered worktree"))?;
        if row.protected || row.branch != branch_ref {
            return Err(unsafe_reason(
                "main, locked, detached or mismatched worktree identity",
            ));
        }
        if text(&path, &["symbolic-ref", "--quiet", "HEAD"])? != branch_ref {
            return Err(unsafe_reason("worktree branch changed"));
        }
        let head = oid(&root, &branch_ref)?;
        direct_ref(&root, &branch_ref)?;
        direct_ref(&root, &target_ref)?;
        if oid(&path, "HEAD")? != head || row.head != head {
            return Err(unsafe_reason(
                "worktree and branch commit identities disagree",
            ));
        }
        let target_oid = oid(&root, &target_ref)?;
        git(&root, &["merge-base", "--is-ancestor", &head, &target_oid])?;
        if let Some(landed) = landed {
            if oid(&root, landed)? != landed {
                return Err(unsafe_reason("invalid landed commit identity"));
            }
            git(&root, &["merge-base", "--is-ancestor", landed, &target_oid])?;
        }
        let gitdir = canonical(Path::new(&text(
            &path,
            &["rev-parse", "--absolute-git-dir"],
        )?))?;
        if gitdir == common_dir
            || !gitdir.starts_with(common_dir.join("worktrees"))
            || !std::fs::symlink_metadata(path.join(".git"))
                .map_err(|e| unsafe_reason(e.to_string()))?
                .is_file()
        {
            return Err(unsafe_reason(
                "not a verified linked-worktree metadata directory",
            ));
        }
        let status = clean_with_authority(&path, managed_seed_files.as_ref())?;
        let identities = [
            (&path, IdentityKind::Directory),
            (&common_dir, IdentityKind::Directory),
            (&gitdir, IdentityKind::Directory),
            (&path.join(".git"), IdentityKind::File),
            (&root, IdentityKind::Directory),
        ]
        .into_iter()
        .map(|(path, kind)| identity(path, kind))
        .collect::<Result<Vec<_>, _>>()?;
        history
            .revalidate()
            .map_err(|error| unsafe_reason(error.to_string()))?;
        Ok(Self {
            history,
            root,
            path,
            common: common_dir,
            gitdir,
            branch: branch.into(),
            target: target.into(),
            head,
            landed: landed.map(str::to_owned),
            status,
            managed_seed_files,
            identities,
        })
    }

    pub(crate) fn revalidate(&self) -> Result<(), Refusal> {
        self.history
            .revalidate()
            .map_err(|error| unsafe_reason(error.to_string()))?;
        let now = Self::probe_inner(
            &self.root,
            self.path
                .to_str()
                .ok_or_else(|| unsafe_reason("non-UTF8 path"))?,
            &self.branch,
            &self.target,
            self.landed.as_deref(),
            self.managed_seed_files.clone(),
        )?;
        if self.status.bytes != now.status.bytes {
            return Err(Refusal::Changed);
        }
        if self.common != now.common
            || self.gitdir != now.gitdir
            || self.head != now.head
            || self.identities != now.identities
        {
            return Err(unsafe_reason("worktree identity changed during cleanup"));
        }
        Ok(())
    }

    pub(crate) fn discarded_build_state(&self) -> bool {
        self.status.ignored_only
    }

    pub(crate) fn discarded_tool_state(&self) -> bool {
        !self.status.seeded_paths.is_empty()
    }

    pub(crate) fn verify_cached_repository(&self, path: &Path) -> Result<(), Refusal> {
        if common(path)? != self.common {
            return Err(unsafe_reason(
                "cached repository belongs to a different Git repository",
            ));
        }
        self.verify_repository()
    }

    #[cfg(test)]
    fn remove(&self) -> Result<(), Refusal> {
        self.remove_checked(&|| Ok(()))
    }

    pub(crate) fn remove_checked(
        &self,
        final_guard: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), Refusal> {
        let _lock = self.mutation_lock()?;
        self.revalidate()?;
        final_guard().map_err(unsafe_reason)?;
        // Re-observe as late as possible. `final_guard` re-checks the queue and
        // can take arbitrary time. Seeded files are then removed through a
        // pinned parent descriptor with identity and byte revalidation.
        // A same-UID process can still replace an exact-match file inside the
        // remaining validation-to-unlink window; closing that residual requires
        // a filesystem lease, which this operation deliberately does not claim.
        //
        // Real user work is protected twice over regardless: the probe refuses
        // it here, exact seeded files are removed only after a final byte check,
        // and `git worktree remove` WITHOUT `--force` independently refuses a
        // worktree with modified or untracked files (verified against git 2.54:
        // ignored-only is removed, tracked-modified and untracked-non-ignored
        // are refused). Never add `--force` below.
        let final_status = clean_with_authority(&self.path, self.managed_seed_files.as_ref())?;
        if final_status.bytes != self.status.bytes {
            return Err(Refusal::Changed);
        }
        remove_seeded_files(
            &self.path,
            &final_status.seeded_paths,
            self.managed_seed_files.as_ref(),
        )?;
        git(
            &self.root,
            &[
                "worktree",
                "remove",
                "--",
                self.path
                    .to_str()
                    .ok_or_else(|| unsafe_reason("non-UTF8 path"))?,
            ],
        )?;
        self.verify_removed()
    }

    pub(crate) fn verify_removed(&self) -> Result<(), Refusal> {
        self.verify_repository()?;
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(unsafe_reason("physical removal could not be verified")),
        }
        if registrations(&self.root)?
            .iter()
            .any(|r| r.path == self.path)
        {
            return Err(unsafe_reason("Git still registers the removed path"));
        }
        Ok(())
    }

    fn verify_repository(&self) -> Result<(), Refusal> {
        self.history
            .revalidate()
            .map_err(|error| unsafe_reason(error.to_string()))?;
        let root = identity(&self.root, IdentityKind::Directory)?;
        let common_handle = identity(&self.common, IdentityKind::Directory)?;
        if root != self.identities[4]
            || common_handle != self.identities[1]
            || common(&self.root)? != self.common
        {
            return Err(unsafe_reason("repository object identity changed"));
        }
        Ok(())
    }

    fn mutation_lock(&self) -> Result<std::fs::File, Refusal> {
        self.verify_repository()?;
        let path = self.common.join("thegn-git.lock");
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(unsafe_reason("mutation lock is not a regular file")),
        }
        let file = match std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                crate::platform::open_nofollow(&path)
                    .map_err(|e| unsafe_reason(format!("mutation lock unavailable: {e}")))?
            }
            Err(error) => return Err(unsafe_reason(format!("mutation lock unavailable: {error}"))),
        };
        if !file
            .metadata()
            .map_err(|e| unsafe_reason(e.to_string()))?
            .is_file()
            || !std::fs::symlink_metadata(&path)
                .map_err(|e| unsafe_reason(e.to_string()))?
                .is_file()
            || same_file::Handle::from_file(
                file.try_clone().map_err(|e| unsafe_reason(e.to_string()))?,
            )
            .map_err(|e| unsafe_reason(e.to_string()))?
                != identity(&path, IdentityKind::File)?
        {
            return Err(unsafe_reason("mutation lock identity changed"));
        }
        file.try_lock()
            .map_err(|e| unsafe_reason(format!("repository mutation is busy: {e}")))?;
        self.verify_repository()?;
        Ok(file)
    }
}

#[cfg(test)]
#[path = "merge_cleanup_tests.rs"]
mod tests;

#[cfg(test)]
thread_local! {
    static TEST_GIT_CONFIG: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    /// Argument vectors of every Git child this module spawned on this thread,
    /// so tests can pin how many probes one observation costs.
    static TEST_GIT_CALLS: std::cell::RefCell<Vec<Vec<String>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// An empty, absolute directory used as the default `cfg(test)` PATH so no test
/// can discover a container runtime that merely happens to be installed on the
/// developer's machine. Created once per test binary and intentionally left
/// empty; a fixture that wants a runtime supplies its own shim directory.
#[cfg(test)]
fn oci_free_test_search() -> &'static Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        tempfile::Builder::new()
            .prefix("thegn-oci-free-")
            .tempdir()
            .expect("private empty OCI search directory")
    })
    .path()
}

/// Test-only ambient state isolation. Commands are constructed on the owning
/// test thread; pipe workers do not construct Git commands or inherit this slot.
#[cfg(test)]
pub(crate) struct TestIsolation {
    previous: Option<PathBuf>,
    _env: thegn_core::testenv::EnvGuard,
    state: tempfile::TempDir,
}
#[cfg(test)]
impl TestIsolation {
    pub(crate) fn new() -> Self {
        Self::new_with_literal_pathspecs(false)
    }

    fn with_literal_pathspecs() -> Self {
        Self::new_with_literal_pathspecs(true)
    }

    fn new_with_literal_pathspecs(literal_pathspecs: bool) -> Self {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().to_str().unwrap();
        let config = state.path().join("absent.gitconfig");
        let env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("XDG_STATE_HOME", Some(path)),
            ("XDG_CONFIG_HOME", Some(path)),
            ("LOCALAPPDATA", Some(path)),
            ("APPDATA", Some(path)),
            ("THEGN_DIR", Some(path)),
            ("TMPDIR", Some(path)),
            ("TMP", Some(path)),
            ("TEMP", Some(path)),
            ("THEGN_SANDBOX_ENABLED", Some("false")),
            ("THEGN_SANDBOX_BACKEND", Some("none")),
            ("THEGN_PROFILE", Some("")),
            ("GIT_CONFIG_GLOBAL", Some(config.to_str().unwrap())),
            ("GIT_CONFIG_NOSYSTEM", Some("1")),
            ("GIT_CONFIG_COUNT", None),
            ("GIT_CONFIG_PARAMETERS", None),
            ("GIT_TEMPLATE_DIR", None),
            ("GIT_LITERAL_PATHSPECS", literal_pathspecs.then_some("1")),
            ("GIT_DIR", None),
            ("GIT_COMMON_DIR", None),
            ("GIT_WORK_TREE", None),
            ("GIT_INDEX_FILE", None),
            ("GIT_OBJECT_DIRECTORY", None),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", None),
        ]);
        let previous = TEST_GIT_CONFIG.with(|slot| slot.replace(Some(config)));
        Self {
            previous,
            _env: env,
            state,
        }
    }

    pub(crate) fn git(&self, root: &Path) -> std::process::Command {
        let mut command = util::git_cmd(root);
        command
            .env(
                "GIT_CONFIG_GLOBAL",
                self.state.path().join("absent.gitconfig"),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_TEMPLATE_DIR");
        command
    }
}

#[cfg(test)]
pub(crate) fn test_git(root: &Path) -> std::process::Command {
    let mut command = util::git_cmd(root);
    TEST_GIT_CONFIG.with(|slot| {
        command
            .env(
                "GIT_CONFIG_GLOBAL",
                slot.borrow().as_ref().expect("private Git test scope"),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_TEMPLATE_DIR");
    });
    command
}
#[cfg(test)]
impl Drop for TestIsolation {
    fn drop(&mut self) {
        TEST_GIT_CONFIG.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}
