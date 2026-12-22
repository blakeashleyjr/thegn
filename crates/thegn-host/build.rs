use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Git runner with the repository-selector scrub computed once (THE-3818).
///
/// A hook may export repository selectors for a different checkout. Every
/// metadata query must use the same scrubbed environment as the identity query.
struct Git {
    scrubbed: Vec<OsString>,
}

impl Git {
    fn new() -> Self {
        let scrubbed = std::env::vars_os()
            .map(|(key, _)| key)
            // Windows environment names are case-insensitive, so scrub every case
            // spelling of a Git selector rather than only the uppercase form.
            .filter(|key| {
                key.to_string_lossy()
                    .get(..4)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GIT_"))
            })
            .collect();
        Self { scrubbed }
    }

    #[allow(clippy::disallowed_methods)]
    fn run(&self, args: &[&str]) -> Option<String> {
        let mut command = std::process::Command::new("git");
        for key in &self.scrubbed {
            command.env_remove(key);
        }
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("GIT_NO_REPLACE_OBJECTS", "1");
        let output = command.args(args).output().ok()?;
        output.status.success().then_some(())?;
        let stdout = String::from_utf8(output.stdout).ok()?;
        // Preserve significant whitespace (a Git directory may end in a space).
        Some(
            stdout
                .trim_end_matches(|c| c == '\r' || c == '\n')
                .to_owned(),
        )
    }
}

#[allow(clippy::disallowed_macros)]
fn watch(path: &Path) {
    // Cargo build-script directives are line-oriented. A repository path
    // containing a line break could otherwise inject arbitrary directives on
    // the `cargo:rerun-if-changed` line.
    let display = path.to_string_lossy();
    if display.contains(['\n', '\r']) {
        return;
    }
    // Cargo treats a permanently missing watch as dirty on every invocation.
    if path.exists() {
        println!("cargo:rerun-if-changed={display}");
    }
}

fn watch_git_identity(git: &Git) {
    // Resolve the reference first so its path can join the batched query and
    // Git itself resolves branch, per-worktree and non-branch refs alike.
    let reference = git.run(&["symbolic-ref", "-q", "HEAD"]);
    let mut args = vec![
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "HEAD",
        "--git-path",
        "packed-refs",
    ];
    if let Some(reference) = reference.as_deref() {
        args.push("--git-path");
        args.push(reference);
    }
    // One `rev-parse` resolves every path we need, for ordinary and linked
    // worktrees alike; output lines follow argument order.
    let Some(paths) = git.run(&args) else {
        return;
    };
    let mut lines = paths.lines().map(PathBuf::from);
    let (Some(head), Some(packed)) = (lines.next(), lines.next()) else {
        return;
    };
    watch(&head);
    if let Some(path) = lines.next() {
        // A packed ref has no loose file. Watch the nearest existing refs
        // directory for its creation, without watching objects/logs/index.
        let mut existing = path.as_path();
        while !existing.exists() {
            let Some(parent) = existing.parent() else {
                break;
            };
            existing = parent;
        }
        watch(existing);
    }
    watch(&packed);
}

fn main() {
    // `voice_native`: the `voice-native` feature AND a target that can link the
    // native engine (Linux glibc, macOS). On musl static and Windows builds the
    // feature is a no-op and voice reports "not built into this binary". Keep
    // the predicate in sync with crates/thegn-voice.
    #[allow(clippy::disallowed_macros)]
    {
        println!("cargo:rustc-check-cfg=cfg(voice_native)");
        println!("cargo:rustc-check-cfg=cfg(voice_metal)");
        let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
        let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
        let supported = os == "macos" || (os == "linux" && env == "gnu");
        if std::env::var_os("CARGO_FEATURE_VOICE_NATIVE").is_some() && supported {
            println!("cargo:rustc-cfg=voice_native");
            // thegn-voice links whisper.cpp with Metal on every macOS build and
            // uses the GPU (CPU fallback), so `voice_metal` follows the target.
            if os == "macos" {
                println!("cargo:rustc-cfg=voice_metal");
            }
        }
    }
    // These are cargo build script directives - they MUST use println!; the git
    // sha probe runs at build time (not on the event loop), so the disallowed
    // `Command::output` lint does not apply here.
    #[allow(clippy::disallowed_macros, clippy::disallowed_methods)]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        println!("cargo:rustc-env=THEGN_BUILD_TIME={now}");

        // Best-effort short git sha for crash reports / doctor identification.
        // Absent (empty) when git or the repo is unavailable (e.g. a source
        // tarball build) — the report then records just the version.
        // Scrub the repo-targeting env by hand (the `util::git_cmd` seam is in
        // thegn-core, which a build script cannot depend on): building from
        // inside a git hook — the merge-queue fold gate does exactly that —
        // exports GIT_DIR/GIT_WORK_TREE and would stamp the OUTER repo's sha.
        // `--short` puts rev-parse in verify mode, so the sha cannot share the
        // path query below; the scrubbed environment is still built once.
        let git = Git::new();
        let sha = git
            .run(&["rev-parse", "--short", "HEAD"])
            .unwrap_or_default();
        println!("cargo:rustc-env=THEGN_GIT_SHA={sha}");

        // Resolve Git paths for both ordinary and linked worktrees (THE-575).
        println!("cargo:rerun-if-changed=src");
        println!("cargo:rerun-if-changed=build.rs");
        watch_git_identity(&git);
    }
}
