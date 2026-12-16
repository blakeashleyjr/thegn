//! Off-loop rasterization of document previews to RGBA (AF 775 graphics path).
//!
//! Called only from `spawn_blocking` (all of these read files and, for PDF /
//! Mermaid, shell out to an external renderer). The pixels are handed to
//! [`crate::graphics::kitty_image`] for display. Every path degrades to a text
//! fallback upstream when it errors, so a missing `pdftoppm` / `mmdc` (or a
//! terminal without graphics) never breaks the preview — it just shows text.
//! PDF renderers run under bwrap when a usable installation is available.
//! No AI/agent dependency anywhere.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

/// A decoded raster ready for [`crate::graphics::kitty_image`].
pub struct Raster {
    /// Original pixels for the fallback encoder; empty when `kitty` is prepared.
    pub rgba: Vec<u8>,
    pub w: u32,
    pub h: u32,
    pub kitty: Option<std::sync::Arc<crate::graphics::KittyPayload>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    Run,
    Refuse,
}

/// Select the renderer action without consulting the host platform at compile
/// time. Every platform refuses an uncontained renderer.
pub(crate) const fn containment_policy(os_is_linux: bool, contained: bool) -> Policy {
    match (os_is_linux, contained) {
        (_, true) => Policy::Run,
        (_, false) => Policy::Refuse,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RendererRefusal {
    ContainmentUnavailable,
}

impl RendererRefusal {
    pub(crate) const fn note(self) -> &'static str {
        match self {
            Self::ContainmentUnavailable => "containment unavailable",
        }
    }
}

impl std::fmt::Display for RendererRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.note())
    }
}

pub(crate) struct RenderedRaster {
    pub(crate) raster: Raster,
    pub(crate) uncontained: bool,
}

pub(crate) struct RenderedText {
    pub(crate) text: String,
    pub(crate) uncontained: bool,
}

/// Cap the longest visible raster side so the kitty payload (and base64 of it)
/// stays bounded — a preview pane is a few hundred pixels at most. This display
/// cap is separate from the source decode budget in [`PREVIEW_LIMITS`].
const MAX_DIM: u32 = 800;

/// Hard bounds on the SOURCE image, checked from the header before any pixel
/// buffer is allocated. [`MAX_DIM`] only caps the final raster; without these a
/// tiny compressed file declaring enormous dimensions would still be fully
/// decoded first.
#[derive(Clone, Copy)]
pub(crate) struct DecodeLimits {
    max_dim: u32,
    max_pixels: u64,
    max_alloc: u64,
}

/// Keep player supplied cover art to a modest decode budget.
pub(crate) const MEDIA_ART_LIMITS: DecodeLimits = DecodeLimits {
    max_dim: 8192,
    max_pixels: 32 * 1024 * 1024,
    max_alloc: 192 * 1024 * 1024,
};
/// Bound preview source dimensions while allowing high resolution photos. This
/// decode budget is separate from [`MAX_DIM`], which only caps visible output.
const MAX_PREVIEW_INPUT_DIM: u32 = 16384;
/// Bound preview pixel count to 256 MP before decoder allocation.
const MAX_PREVIEW_INPUT_PIXELS: u64 = 256 * 1024 * 1024;
/// Larger camera images remain previewable while the pixel buffer stays bounded to 1 GiB.
const PREVIEW_LIMITS: DecodeLimits = DecodeLimits {
    max_dim: MAX_PREVIEW_INPUT_DIM,
    max_pixels: MAX_PREVIEW_INPUT_PIXELS,
    max_alloc: 1024 * 1024 * 1024,
};
/// Bound preview file reads to 256 MiB while covering large camera JPEGs.
const MAX_PREVIEW_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Mirrors the 2 MiB text-preview cap in `preview_pane.rs::read_capped`, which
/// is what users see when Mermaid rendering fails.
const MAX_MERMAID_INPUT_BYTES: u64 = 2 * 1024 * 1024;
/// Bound generated Mermaid PNGs independently of the decoder's pixel budget.
const MAX_MERMAID_OUTPUT_BYTES: u64 = 32 * 1024 * 1024;
/// Bound how many linked-worktree admin entries renderer resolution inspects.
const MAX_WORKTREE_ADMIN_ENTRIES: usize = 4096;
/// Bound `.git`, `commondir`, and linked-worktree `gitdir` pointer files.
const MAX_GIT_POINTER_BYTES: u64 = 4096;

/// Owns all files visible to one renderer process. A random child directory is
/// created atomically with owner-only permissions and removed after the job.
struct RenderStage {
    _dir: tempfile::TempDir,
    stage: PathBuf,
    identity: StageIdentity,
    private: thegn_core::fsperm::PrivateDir,
}

#[derive(Clone, Copy)]
struct StageIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl StageIdentity {
    fn read(path: &Path) -> Result<Self, String> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|e| format!("preview staging failed: {e}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("preview staging failed: stage is not a directory".to_string());
        }
        if !thegn_core::fsperm::owned_by_current_user(&metadata) {
            return Err(
                "preview staging failed: stage is not owned by the current user".to_string(),
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.mode() & 0o077 != 0 {
                return Err("preview staging failed: stage is not owner-only".to_string());
            }
            Ok(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    fn matches(self, path: &Path) -> bool {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            metadata.dev() == self.device && metadata.ino() == self.inode
        }
        #[cfg(not(unix))]
        {
            true
        }
    }
}

impl RenderStage {
    fn new() -> Result<Self, String> {
        let dir = tempfile::Builder::new()
            .prefix("thegn-preview-")
            .tempdir()
            .map_err(|e| format!("preview staging failed: {e}"))?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|e| format!("preview staging failed: random name: {e}"))?;
        let name = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let stage = dir.path().join(format!("stage-{name}"));
        thegn_core::fsperm::create_owner_only_dir_exclusive(&stage)
            .map_err(|e| format!("preview staging failed: {e}"))?;
        let identity = StageIdentity::read(&stage)?;
        let private = thegn_core::fsperm::open_private_dir(&stage)
            .map_err(|e| format!("preview staging failed: {e}"))?;
        std::fs::create_dir(stage.join("home"))
            .map_err(|e| format!("preview staging failed: {e}"))?;
        std::fs::create_dir(stage.join("tmp"))
            .map_err(|e| format!("preview staging failed: {e}"))?;
        Ok(Self {
            _dir: dir,
            stage,
            identity,
            private,
        })
    }

    fn path(&self) -> &Path {
        &self.stage
    }

    fn verify(&self) -> Result<(), String> {
        if self.identity.matches(&self.stage) {
            Ok(())
        } else {
            Err("preview staging failed: stage directory identity changed".to_string())
        }
    }
}

impl Drop for RenderStage {
    fn drop(&mut self) {
        if !self.identity.matches(&self.stage) {
            tracing::error!(
                path = %self.stage.display(),
                "preview stage identity changed; refusing path-based cleanup"
            );
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.stage) {
            tracing::error!(%error, path = %self.stage.display(), "preview stage cleanup failed");
        }
    }
}

/// Copy a previously opened, bounded regular input into a fresh staging file.
fn stage_input(
    stage: &RenderStage,
    source: &Path,
    name: &str,
    cap: u64,
) -> Result<PathBuf, String> {
    use std::io::Read;

    stage.verify()?;
    let file = open_renderer_input(source)?;
    let metadata = file.metadata().map_err(|e| format!("read failed: {e}"))?;
    if metadata.len() > cap {
        return Err(format!("file exceeds the {cap} byte preview cap"));
    }

    let staged = stage.path().join(name);
    let mut destination = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|e| format!("staged input create failed: {e}"))?;
    let copied = std::io::copy(&mut file.take(cap.saturating_add(1)), &mut destination)
        .map_err(|e| format!("staged input copy failed: {e}"))?;
    if copied > cap {
        drop(destination);
        if let Err(error) = std::fs::remove_file(&staged) {
            tracing::debug!(%error, path = %staged.display(), "failed to remove over-cap staged input");
        }
        return Err(format!(
            "file exceeds the {cap} byte preview cap (more than {cap} bytes)"
        ));
    }
    Ok(staged)
}

/// Open renderer input without following a workspace symlink or accepting a
/// hardlinked inode that may also name data outside the selected entry.
fn open_renderer_input(path: &Path) -> Result<std::fs::File, String> {
    let file = crate::platform::open_read_nonblocking_nofollow(path)
        .map_err(|e| format!("read failed: {e}"))?;
    let metadata = file.metadata().map_err(|e| format!("read failed: {e}"))?;
    if !metadata.is_file() {
        return Err("not a regular file".to_string());
    }
    thegn_core::fsperm::ensure_single_link_regular_file(&metadata)
        .map_err(|e| format!("renderer input refused: {e}"))?;
    Ok(file)
}

/// Keep only renderer inputs that are safe and needed. PATH entries must be
/// absolute so the renderer cannot resolve tools relative to a workspace.
fn renderer_env<I>(host: I, stage: &Path) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut allowed = Vec::new();
    for (key, value) in host {
        let key_text = key.to_string_lossy().into_owned();
        if key_text.eq_ignore_ascii_case("PATH") {
            let absolute: Vec<_> = std::env::split_paths(&value)
                .filter(|entry| entry.is_absolute())
                .collect();
            allowed.push((
                OsString::from("PATH"),
                std::env::join_paths(absolute).unwrap_or_default(),
            ));
        } else if key_text.eq_ignore_ascii_case("LANG")
            || key_text.eq_ignore_ascii_case("TZ")
            || key_text.to_ascii_uppercase().starts_with("LC_")
        {
            allowed.push((key, value));
        } else if key_text.eq_ignore_ascii_case("SYSTEMROOT") {
            allowed.push((OsString::from("SystemRoot"), value));
        } else if key_text.eq_ignore_ascii_case("PATHEXT") {
            allowed.push((OsString::from("PATHEXT"), value));
        } else if key_text.eq_ignore_ascii_case("COMSPEC") {
            allowed.push((OsString::from("COMSPEC"), value));
        }
    }

    let home = stage.join("home");
    allowed.extend([
        (OsString::from("HOME"), home.clone().into_os_string()),
        (
            OsString::from("XDG_CONFIG_HOME"),
            home.join(".config").into_os_string(),
        ),
        (
            OsString::from("XDG_CACHE_HOME"),
            home.join(".cache").into_os_string(),
        ),
        (
            OsString::from("XDG_DATA_HOME"),
            home.join(".local/share").into_os_string(),
        ),
        (OsString::from("TMPDIR"), stage.join("tmp").into_os_string()),
        (
            OsString::from("PUPPETEER_CACHE_DIR"),
            home.join(".cache/puppeteer").into_os_string(),
        ),
    ]);
    allowed
}

/// Why a renderer binary was not used.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RendererLookup {
    /// No absolute PATH entry holds the program.
    Missing,
    /// Every candidate lives inside the previewed repository or one of its worktrees (first refused candidate kept for the message).
    Shadowed(PathBuf),
    /// The previewed repository's worktree set could not be established, so no candidate can be cleared.
    Unverifiable(String),
}

impl RendererLookup {
    fn describe(&self, program: &str) -> String {
        match self {
            RendererLookup::Missing => format!("{program} not found on PATH"),
            RendererLookup::Shadowed(path) => format!(
                "{program} at {} is inside the previewed repository or one of its worktrees; refusing to run it",
                path.display()
            ),
            RendererLookup::Unverifiable(reason) => format!(
                "cannot verify {program}: the previewed repository's worktrees are unreadable ({reason}); refusing to run it"
            ),
        }
    }
}

/// The nearest ancestor of `previewed` that holds a `.git` entry (directory or gitfile): the
/// repository or worktree whose content is being previewed. A directory `previewed` (the doctor's
/// working-directory fallback) is itself a candidate. `None` outside any repository.
fn untrusted_root_for(previewed: &Path) -> Option<PathBuf> {
    let start = previewed.canonicalize().ok()?;
    let dir = if start.is_dir() {
        start.as_path()
    } else {
        start.parent()?
    };
    dir.ancestors()
        .find(|ancestor| ancestor.join(".git").symlink_metadata().is_ok())
        .map(Path::to_path_buf)
}

/// The checkout containing the path as supplied by the preview caller. Unlike
/// `untrusted_root_for`, this preserves the source side of a symlink.
fn source_untrusted_root_for(previewed: &Path) -> Option<PathBuf> {
    let dir = if previewed.is_dir() {
        previewed
    } else {
        previewed.parent()?
    };
    dir.ancestors()
        .find(|ancestor| ancestor.join(".git").symlink_metadata().is_ok())
        .map(Path::to_path_buf)
}

fn read_git_pointer(path: &Path) -> Result<String, String> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > MAX_GIT_POINTER_BYTES {
        return Err(format!(
            "{} exceeds the {MAX_GIT_POINTER_BYTES} byte limit",
            path.display()
        ));
    }
    let mut content =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if content.ends_with('\n') {
        content.pop();
        if content.ends_with('\r') {
            content.pop();
        }
    }
    if content.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    Ok(content)
}

fn repository_common_dir(root: &Path) -> Result<PathBuf, String> {
    let dot_git = root.join(".git");
    if std::fs::metadata(&dot_git).is_ok_and(|metadata| metadata.is_dir()) {
        return std::fs::canonicalize(&dot_git)
            .map_err(|error| format!("{}: {error}", dot_git.display()));
    }

    let pointer = read_git_pointer(&dot_git)?;
    let gitdir_value = pointer
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{} has no gitdir: pointer", dot_git.display()))?;
    let gitdir_path = Path::new(gitdir_value);
    let gitdir = if gitdir_path.is_absolute() {
        gitdir_path.to_path_buf()
    } else {
        root.join(gitdir_path)
    };
    let gitdir =
        std::fs::canonicalize(&gitdir).map_err(|error| format!("{}: {error}", gitdir.display()))?;
    if !std::fs::metadata(&gitdir).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(format!("gitdir {} is not a directory", gitdir.display()));
    }

    let commondir_file = gitdir.join("commondir");
    match std::fs::symlink_metadata(&commondir_file) {
        Ok(_) => {
            let pointer = read_git_pointer(&commondir_file)?;
            let common_path = Path::new(&pointer);
            let common = if common_path.is_absolute() {
                common_path.to_path_buf()
            } else {
                gitdir.join(common_path)
            };
            let common = std::fs::canonicalize(&common)
                .map_err(|error| format!("{}: {error}", common.display()))?;
            if !std::fs::metadata(&common).is_ok_and(|metadata| metadata.is_dir()) {
                return Err(format!("commondir {} is not a directory", common.display()));
            }
            Ok(common)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(gitdir),
        Err(error) => Err(format!("{}: {error}", commondir_file.display())),
    }
}

fn untrusted_roots_for(previewed: &Path) -> Result<Vec<PathBuf>, RendererLookup> {
    let mut candidates = Vec::new();
    if let Some(source) = source_untrusted_root_for(previewed) {
        candidates.push(source);
    }
    if let Some(target) = untrusted_root_for(previewed) {
        if !candidates.contains(&target) {
            candidates.push(target);
        }
    }
    let mut roots = Vec::new();
    for nearest in candidates {
        let common = repository_common_dir(&nearest).map_err(RendererLookup::Unverifiable)?;
        roots.push(nearest);
        roots.push(common.clone());
        if common.file_name() == Some(OsStr::new(".git"))
            && let Some(main_worktree) = common.parent()
        {
            roots.push(main_worktree.to_path_buf());
        }

        let admin = common.join("worktrees");
        let entries = match std::fs::read_dir(&admin) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(RendererLookup::Unverifiable(format!(
                    "{}: {error}",
                    admin.display()
                )));
            }
        };
        let mut seen: usize = 0;
        for entry in entries {
            seen += 1;
            if seen > MAX_WORKTREE_ADMIN_ENTRIES {
                return Err(RendererLookup::Unverifiable(format!(
                    "more than {MAX_WORKTREE_ADMIN_ENTRIES} worktree entries"
                )));
            }
            let entry = entry.map_err(|error| {
                RendererLookup::Unverifiable(format!("{}: {error}", admin.display()))
            })?;
            if !entry
                .file_type()
                .map_err(|error| {
                    RendererLookup::Unverifiable(format!("{}: {error}", entry.path().display()))
                })?
                .is_dir()
            {
                continue;
            }
            let admin_entry = entry.path();
            let gitdir_file = admin_entry.join("gitdir");
            match std::fs::symlink_metadata(&gitdir_file) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(RendererLookup::Unverifiable(format!(
                        "{}: {error}",
                        gitdir_file.display()
                    )));
                }
                Ok(_) => {}
            }
            let pointer = read_git_pointer(&gitdir_file).map_err(RendererLookup::Unverifiable)?;
            let gitdir_path = Path::new(&pointer);
            let gitdir = if gitdir_path.is_absolute() {
                gitdir_path.to_path_buf()
            } else {
                admin_entry.join(gitdir_path)
            };
            let gitdir = gitdir.canonicalize().unwrap_or(gitdir);
            let worktree = gitdir.parent().ok_or_else(|| {
                RendererLookup::Unverifiable(format!(
                    "{} does not name a worktree git directory",
                    gitdir_file.display()
                ))
            })?;
            roots.push(worktree.to_path_buf());
        }
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

/// Resolve `program` through absolute PATH entries, skipping candidates in any untrusted worktree.
fn resolve_renderer(
    program: &str,
    path_var: Option<&OsStr>,
    untrusted_roots: &[PathBuf],
) -> Result<PathBuf, RendererLookup> {
    let Some(path_var) = path_var else {
        return Err(RendererLookup::Missing);
    };
    let roots: Vec<PathBuf> = untrusted_roots
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
        .collect();
    let mut first_shadowed = None;
    for entry in std::env::split_paths(path_var).filter(|entry| entry.is_absolute()) {
        let candidate = entry.join(program);
        let Ok(metadata) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file()
            || crate::platform::gate_path::executable_bit(&metadata) == Some(false)
        {
            continue;
        }
        let Ok(canonical) = candidate.canonicalize() else {
            continue;
        };
        let entry_canon = entry.canonicalize().unwrap_or_else(|_| entry.clone());
        let is_shadowed = roots
            .iter()
            .any(|root| canonical.starts_with(root) || entry_canon.starts_with(root));
        if is_shadowed {
            first_shadowed.get_or_insert(candidate);
            continue;
        }
        return Ok(candidate);
    }
    match first_shadowed {
        Some(path) => Err(RendererLookup::Shadowed(path)),
        None => Err(RendererLookup::Missing),
    }
}

fn renderer_for(program: &str, previewed: &Path) -> Result<PathBuf, RendererLookup> {
    let roots = untrusted_roots_for(previewed)?;
    resolve_renderer(program, std::env::var_os("PATH").as_deref(), &roots)
}

/// `program` is resolved by `renderer_for`, which refuses a renderer inside any worktree of the previewed repository.
fn renderer_command(program: &Path, stage: &RenderStage) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(renderer_env(std::env::vars_os(), stage.path()))
        .current_dir(stage.path());
    command
}

fn renderer_bwrap_argv(
    stage: &Path,
    host_home: Option<&Path>,
    hide: &[PathBuf],
    program_ro: &[PathBuf],
    inner: &[OsString],
) -> Vec<OsString> {
    // `--die-with-parent` and the pid namespace from `--unshare-all` ensure
    // preview_jobs' process-group kill also tears down this sandbox, even
    // though `--new-session` moves the renderer into its own session.
    let mut argv: Vec<OsString> = [
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    for dir in hide {
        argv.push(OsString::from("--tmpfs"));
        argv.push(dir.as_os_str().to_owned());
    }
    if let Some(home) = host_home {
        argv.push(OsString::from("--tmpfs"));
        argv.push(home.as_os_str().to_owned());
    }
    for program_ro in program_ro {
        argv.extend([
            OsString::from("--ro-bind"),
            program_ro.as_os_str().to_owned(),
            program_ro.as_os_str().to_owned(),
        ]);
    }
    argv.extend([
        OsString::from("--bind"),
        stage.as_os_str().to_owned(),
        stage.as_os_str().to_owned(),
        OsString::from("--chdir"),
        stage.as_os_str().to_owned(),
        OsString::from("--"),
    ]);
    argv.extend(inner.iter().cloned());
    argv
}

fn renderer_hidden_dirs() -> Vec<PathBuf> {
    let mut hidden = vec![PathBuf::from("/tmp")];
    for dir in [PathBuf::from("/var/tmp"), PathBuf::from("/run")] {
        if dir.is_dir() {
            hidden.push(dir);
        }
    }
    hidden
}

/// Library and data directories, relative to an install prefix, that a
/// contained poppler renderer may need from a prefix under HOME. Everything
/// else in the prefix (`~/.local/share` keyrings, app data, state) stays
/// hidden behind the HOME tmpfs.
const RENDERER_PREFIX_DIRS: [&str; 3] = ["lib", "lib64", "share/poppler"];

/// The read-only binds that expose a renderer installed under HOME inside the
/// sandbox: the binary's own directory plus the prefix's library directories
/// that exist and resolve within their intended subtrees. Never HOME itself
/// and never the whole prefix, so symlinks cannot expose unrelated home data.
fn renderer_binds_under_home(
    home: Option<&Path>,
    canonical_program: &Path,
    is_dir: impl Fn(&Path) -> bool,
    canonicalize_dir: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<PathBuf> {
    let Some(home) = home.filter(|home| *home != Path::new("/")) else {
        return Vec::new();
    };
    let Some(parent) = canonical_program.parent() else {
        return Vec::new();
    };
    // A binary directly in HOME cannot be exposed without rebinding the whole
    // home directory, which is intentionally hidden by the sandbox.
    if !parent.starts_with(home) || parent == home {
        return Vec::new();
    }
    let mut binds = vec![parent.to_path_buf()];
    if let Some(prefix) = parent
        .parent()
        .filter(|prefix| prefix.starts_with(home) && *prefix != home)
    {
        binds.extend(
            RENDERER_PREFIX_DIRS
                .iter()
                .map(|dir| prefix.join(dir))
                .filter(|dir| !dir.starts_with(parent) && is_dir(dir))
                .filter_map(|dir| {
                    let resolved = canonicalize_dir(&dir)?;
                    // Keep the intended path lexical after the canonical
                    // prefix. Canonicalizing `dir` alone would bless a `lib`
                    // symlink into `share`, exactly the broad bind this
                    // allowlist is meant to prevent.
                    let intended = prefix.join(dir.strip_prefix(prefix).ok()?);
                    resolved.starts_with(&intended).then_some(resolved)
                }),
        );
    }
    binds
}

fn canonical_renderer_home(home: Option<PathBuf>) -> Option<PathBuf> {
    home.filter(|home| !home.as_os_str().is_empty() && home != Path::new("/"))
        .map(|home| {
            let canonical = home.canonicalize();
            canonical_home_or_lexical(home, canonical.ok())
        })
}

fn canonical_home_or_lexical(lexical: PathBuf, canonical: Option<PathBuf>) -> PathBuf {
    canonical.unwrap_or(lexical)
}

static BWRAP_PROBES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<(PathBuf, bool), bool>>,
> = std::sync::OnceLock::new();
static BWRAP_PROBE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

/// Transient probe outcomes retained only for one preview request.
#[derive(Default)]
pub(crate) struct PreviewProbeState {
    timed_out: std::collections::HashSet<(PathBuf, bool)>,
}

fn bwrap_usable(
    bwrap: &Path,
    stage: &RenderStage,
    host_home: Option<&Path>,
    cancel: &AtomicBool,
    preview_probe: &mut PreviewProbeState,
) -> bool {
    bwrap_usable_with_probe(bwrap, host_home, cancel, preview_probe, || {
        let mut command = Command::new(bwrap);
        command
            .args(renderer_bwrap_argv(
                stage.path(),
                host_home,
                &renderer_hidden_dirs(),
                &[],
                &[OsString::from("true")],
            ))
            .env_clear()
            .envs(renderer_env(std::env::vars_os(), stage.path()));
        crate::preview_jobs::run_renderer_quiet(&mut command, cancel)
    })
}

fn bwrap_usable_with_probe(
    bwrap: &Path,
    host_home: Option<&Path>,
    cancel: &AtomicBool,
    preview_probe: &mut PreviewProbeState,
    probe: impl FnOnce() -> Result<(), crate::preview_jobs::CaptureError>,
) -> bool {
    let probes = BWRAP_PROBES.get_or_init(Default::default);
    let probe_key = (bwrap.to_path_buf(), host_home.is_some());
    if preview_probe.timed_out.contains(&probe_key) {
        return false;
    }
    if let Some(usable) = probes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&probe_key)
        .copied()
    {
        return usable;
    }

    // Serialize misses, then recheck so concurrent preview jobs spawn at most
    // one namespace probe for each bwrap path and HOME shape in this process.
    let probe_lock = BWRAP_PROBE_LOCK.get_or_init(Default::default);
    let _probe_guard = loop {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        match probe_lock.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
        }
    };
    if let Some(usable) = probes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&probe_key)
        .copied()
    {
        return usable;
    }

    let result = probe();
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let Some(usable) = cacheable_probe_verdict(&result) else {
        if matches!(result, Err(crate::preview_jobs::CaptureError::Timeout)) {
            preview_probe.timed_out.insert(probe_key);
        }
        return false;
    };
    probes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(probe_key, usable);
    usable
}

/// The process-lifetime verdict a bwrap probe outcome supports. A cancelled or
/// timed-out probe (a loaded machine) says nothing about bwrap itself, so it is
/// not cached: caching it would refuse every Linux PDF preview until restart.
fn cacheable_probe_verdict(result: &Result<(), crate::preview_jobs::CaptureError>) -> Option<bool> {
    use crate::preview_jobs::CaptureError as C;
    match result {
        Ok(()) => Some(true),
        Err(C::Cancelled | C::Timeout) => None,
        Err(C::Spawn(_) | C::Failed | C::Capped(_)) => Some(false),
    }
}

fn renderer_launch(
    program: &Path,
    stage: &RenderStage,
    bwrap: Option<&Path>,
    host_home: Option<&Path>,
    hide: &[PathBuf],
) -> Command {
    let Some(bwrap) = bwrap else {
        return renderer_command(program, stage);
    };
    let canonical = program
        .canonicalize()
        .unwrap_or_else(|_| program.to_path_buf());
    let mut command = Command::new(bwrap);
    command
        .args(renderer_bwrap_argv(
            stage.path(),
            host_home,
            hide,
            &renderer_binds_under_home(host_home, &canonical, Path::is_dir, |dir| {
                dir.canonicalize().ok()
            }),
            &[canonical.into_os_string()],
        ))
        .env_clear()
        .envs(renderer_env(std::env::vars_os(), stage.path()))
        .current_dir(stage.path());
    command
}

fn renderer_command_for_policy(
    program: &Path,
    stage: &RenderStage,
    bwrap: Option<&Path>,
    host_home: Option<&Path>,
    os_is_linux: bool,
) -> Result<Command, RendererRefusal> {
    stage
        .verify()
        .map_err(|_| RendererRefusal::ContainmentUnavailable)?;
    match containment_policy(os_is_linux, bwrap.is_some()) {
        Policy::Run => Ok(renderer_launch(
            program,
            stage,
            bwrap,
            host_home,
            &renderer_hidden_dirs(),
        )),
        Policy::Refuse => Err(RendererRefusal::ContainmentUnavailable),
    }
}

fn contained_renderer_command_with_cancel(
    program: &Path,
    stage: &RenderStage,
    previewed: &Path,
    cancel: &AtomicBool,
    preview_probe: &mut PreviewProbeState,
) -> Result<Command, RendererRefusal> {
    stage
        .verify()
        .map_err(|_| RendererRefusal::ContainmentUnavailable)?;
    let host_home = canonical_renderer_home(std::env::var_os("HOME").map(PathBuf::from));
    let bwrap = renderer_for("bwrap", previewed)
        .ok()
        .filter(|bwrap| {
            bwrap_usable(
                bwrap,
                stage,
                host_home.as_deref(),
                cancel,
                preview_probe,
            )
        });
    renderer_command_for_policy(
        program,
        stage,
        bwrap.as_deref(),
        host_home.as_deref(),
        std::env::consts::OS == "linux",
    )
}

/// Doctor view of one document-preview renderer (THE-364): where it resolves
/// and whether a preview would run it contained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RendererDoctorRow {
    pub(crate) program: &'static str,
    /// "ready" | "missing" | "shadowed" | "unverifiable"
    pub(crate) state: &'static str,
    pub(crate) path: Option<PathBuf>,
    /// `RendererLookup::describe` text when not ready.
    pub(crate) detail: Option<String>,
    pub(crate) contained: bool,
    /// "bwrap" | "refused: containment unavailable" | "not run"
    pub(crate) containment: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RendererDoctorReport {
    pub(crate) bwrap: Option<PathBuf>,
    pub(crate) bwrap_usable: bool,
    pub(crate) rows: Vec<RendererDoctorRow>,
}

/// Pure: classify resolved lookups. Order of `lookups` is kept. On Linux an
/// uncontained renderer is refused (see `containment_policy`), so the row
/// says so instead of implying the preview would run uncontained.
fn renderer_doctor_rows(
    lookups: Vec<(&'static str, Result<PathBuf, RendererLookup>)>,
    bwrap_usable: bool,
) -> Vec<RendererDoctorRow> {
    lookups
        .into_iter()
        .map(|(program, lookup)| match lookup {
            Ok(path) => {
                let (contained, containment) = if bwrap_usable {
                    (true, "bwrap")
                } else {
                    (false, "refused: containment unavailable")
                };
                RendererDoctorRow {
                    program,
                    state: "ready",
                    path: Some(path),
                    detail: None,
                    contained,
                    containment,
                }
            }
            Err(lookup) => {
                let state = match &lookup {
                    RendererLookup::Missing => "missing",
                    RendererLookup::Shadowed(_) => "shadowed",
                    RendererLookup::Unverifiable(_) => "unverifiable",
                };
                RendererDoctorRow {
                    program,
                    state,
                    path: None,
                    detail: Some(lookup.describe(program)),
                    contained: false,
                    containment: "not run",
                }
            }
        })
        .collect()
}

/// Effectful (spawns at most the one cached bwrap probe): resolve pdftoppm,
/// pdftotext, and mmdc in that order for `previewed`.
pub(crate) fn renderer_doctor_report(previewed: &Path) -> RendererDoctorReport {
    let stage = match RenderStage::new() {
        Ok(stage) => Some(stage),
        Err(error) => {
            tracing::debug!(target: "thegn::preview", %error, "renderer doctor staging unavailable");
            None
        }
    };
    let bwrap = renderer_for("bwrap", previewed);
    let host_home = canonical_renderer_home(std::env::var_os("HOME").map(PathBuf::from));
    let cancel = AtomicBool::new(false);
    let mut preview_probe = PreviewProbeState::default();
    let usable = stage.as_ref().is_some_and(|stage| {
        bwrap
            .as_deref()
            .is_ok_and(|path| {
                bwrap_usable(path, stage, host_home.as_deref(), &cancel, &mut preview_probe)
            })
    });
    let lookups = ["pdftoppm", "pdftotext", "mmdc"]
        .into_iter()
        .map(|program| (program, renderer_for(program, previewed)))
        .collect();
    RendererDoctorReport {
        bwrap: bwrap.ok(),
        bwrap_usable: usable,
        rows: renderer_doctor_rows(lookups, usable),
    }
}

/// Whether declared source dimensions are within the decode budget. Pure.
fn check_dimensions(w: u32, h: u32, limits: DecodeLimits) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("image has no pixels".to_string());
    }
    if w > limits.max_dim || h > limits.max_dim {
        return Err(format!("image dimensions {w}x{h} exceed the decode limit"));
    }
    if u64::from(w) * u64::from(h) > limits.max_pixels {
        return Err(format!("image {w}x{h} exceeds the pixel limit"));
    }
    Ok(())
}

/// Decode encoded image `bytes` to RGBA, downscaling to fit [`MAX_DIM`]. The
/// header dimensions are validated and decoder limits installed first.
fn decode_and_fit(bytes: &[u8], limits: DecodeLimits) -> Result<Raster, String> {
    let reader = || {
        image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| format!("image decode failed: {e}"))
    };
    let (w, h) = reader()?
        .into_dimensions()
        .map_err(|e| format!("image decode failed: {e}"))?;
    check_dimensions(w, h, limits)?;
    let mut r = reader()?;
    let mut decoder_limits = image::Limits::default();
    decoder_limits.max_image_width = Some(limits.max_dim);
    decoder_limits.max_image_height = Some(limits.max_dim);
    decoder_limits.max_alloc = Some(limits.max_alloc);
    r.limits(decoder_limits);
    let img = r
        .decode()
        .map_err(|e| format!("image decode failed: {e}"))?;
    let img = if img.width() > MAX_DIM || img.height() > MAX_DIM {
        img.thumbnail(MAX_DIM, MAX_DIM)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok(Raster {
        rgba: rgba.into_raw(),
        w,
        h,
        kitty: None,
    })
}

/// Renderer invocations request PNG explicitly; do not accept a different
/// decoder format if a compromised or misconfigured renderer returns one.
fn decode_png_and_fit(bytes: &[u8], limits: DecodeLimits) -> Result<Raster, String> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("renderer output is not PNG".to_string());
    }
    decode_and_fit(bytes, limits)
}

/// Read at most `cap` bytes from a REGULAR file. The kind is verified on the
/// opened handle (not just the path), the resolved final target is opened
/// without following a symlink, the open cannot block on a FIFO, and `take`
/// bounds a file that grows mid-read.
pub(crate) fn read_regular_capped(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let file = open_regular_nonblocking(path)?;
    read_open_regular_capped(file, cap)
}

pub(crate) fn read_open_regular_capped(file: std::fs::File, cap: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let meta = file.metadata().map_err(|e| format!("read failed: {e}"))?;
    if !meta.is_file() {
        return Err("not a regular file".to_string());
    }
    if meta.len() > cap {
        return Err(format!(
            "file exceeds the {cap} byte preview cap ({} bytes)",
            meta.len()
        ));
    }
    let mut buf = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    if buf.len() as u64 > cap {
        return Err(format!(
            "file exceeds the {cap} byte preview cap (more than {cap} bytes)"
        ));
    }
    Ok(buf)
}

/// Resolve a caller path (allowing a final symlink), then open the resolved
/// path without following a final symlink. Validate the opened handle too.
/// Nonblocking open prevents a path swapped to a FIFO from parking the caller.
pub(crate) fn open_regular_nonblocking(path: &Path) -> Result<std::fs::File, String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("read failed: {e}"))?;
    match std::fs::metadata(&canonical) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("not a regular file".to_string()),
        Err(e) => return Err(format!("read failed: {e}")),
    }
    let file = crate::platform::open_read_nonblocking_nofollow(&canonical)
        .map_err(|e| format!("read failed: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("read failed: {e}"))?
        .is_file()
    {
        return Err("not a regular file".to_string());
    }
    Ok(file)
}

/// Read a small prefix from the opened regular file. Used only for
/// extension-less content sniffing.
pub(crate) fn read_regular_prefix(path: &Path, cap: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let file = open_regular_nonblocking(path)?;
    let mut prefix = Vec::with_capacity(cap);
    file.take(cap as u64)
        .read_to_end(&mut prefix)
        .map_err(|e| format!("read failed: {e}"))?;
    Ok(prefix)
}

/// Rasterize an image file (PNG/JPEG) to RGBA. Blocking.
pub fn image_file(path: &Path) -> Result<Raster, String> {
    image_file_with_limits(path, MAX_PREVIEW_FILE_BYTES, PREVIEW_LIMITS)
}

/// Rasterize a file with caller-chosen byte and decode limits. Blocking.
pub(crate) fn image_file_with_limits(
    path: &Path,
    cap: u64,
    limits: DecodeLimits,
) -> Result<Raster, String> {
    let bytes = read_regular_capped(path, cap)?;
    decode_and_fit(&bytes, limits)
}

/// Decode bytes with caller-chosen limits (cover art uses the tighter budget).
pub(crate) fn image_bytes_with_limits(
    bytes: &[u8],
    limits: DecodeLimits,
) -> Result<Raster, String> {
    decode_and_fit(bytes, limits)
}

/// Rasterize page 1 of a PDF via `pdftoppm` (poppler) → PNG on stdout → RGBA.
/// Errs (→ text fallback) when the tool is absent, fails, exceeds the renderer
/// deadline or `cancel` is raised; the whole process group is killed and
/// reaped on every path. Blocking.
#[cfg(test)]
pub fn pdf_page1(path: &Path, cancel: &AtomicBool) -> Result<Raster, String> {
    let mut preview_probe = PreviewProbeState::default();
    pdf_page1_with_status_for_preview(path, cancel, &mut preview_probe)
        .map(|rendered| rendered.raster)
}

pub(crate) fn pdf_page1_with_status_for_preview(
    path: &Path,
    cancel: &AtomicBool,
    preview_probe: &mut PreviewProbeState,
) -> Result<RenderedRaster, String> {
    let stage = RenderStage::new()?;
    let staged = stage_input(&stage, path, "input.pdf", MAX_PREVIEW_FILE_BYTES)
        .map_err(|e| format!("preview staging failed: {e}"))?;
    let program = renderer_for("pdftoppm", path)
        .map_err(|e| format!("pdftoppm: {}", e.describe("pdftoppm")))?;
    let mut cmd = contained_renderer_command_with_cancel(
        &program,
        &stage,
        path,
        cancel,
        preview_probe,
    )
    .map_err(|error| error.to_string())?;
    let uncontained = cmd.get_program() == program.as_os_str();
    cmd.args(pdftoppm_args(&staged));
    let out = crate::preview_jobs::run_renderer(&mut cmd, cancel)
        .map_err(|e| format!("pdftoppm: {}", capture_err(&e)))?;
    Ok(RenderedRaster {
        raster: decode_png_and_fit(&out, PREVIEW_LIMITS)?,
        uncontained,
    })
}

/// Bound pdftoppm's own page bitmap allocation. The visible raster is at most
/// [`MAX_DIM`] too, but post-render decoding cannot protect the renderer's peak.
fn pdftoppm_args(path: &Path) -> Vec<OsString> {
    ["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to"]
        .into_iter()
        .map(OsString::from)
        .chain([
            OsString::from(MAX_DIM.to_string()),
            path.as_os_str().to_owned(),
            OsString::from("-"),
        ])
        .collect()
}

/// Extract a PDF's text via `pdftotext` (the no-graphics fallback). Output cut
/// at the byte cap is returned truncated (fine for text); `Err` carries a
/// truthful reason (absent tool, failure, timeout, cancel). Blocking.
#[cfg(test)]
pub fn pdf_text(path: &Path, cancel: &AtomicBool) -> Result<String, String> {
    let mut preview_probe = PreviewProbeState::default();
    pdf_text_with_status_for_preview(path, cancel, &mut preview_probe)
        .map(|rendered| rendered.text)
}

pub(crate) fn pdf_text_with_status_for_preview(
    path: &Path,
    cancel: &AtomicBool,
    preview_probe: &mut PreviewProbeState,
) -> Result<RenderedText, String> {
    use crate::preview_jobs::CaptureError as C;
    let stage = RenderStage::new()?;
    let staged = stage_input(&stage, path, "input.pdf", MAX_PREVIEW_FILE_BYTES)
        .map_err(|e| format!("preview staging failed: {e}"))?;
    let program = match renderer_for("pdftotext", path) {
        Ok(program) => program,
        Err(RendererLookup::Missing) => return Err("no text extractor available".to_string()),
        Err(error) => return Err(error.describe("pdftotext")),
    };
    let mut cmd = contained_renderer_command_with_cancel(
        &program,
        &stage,
        path,
        cancel,
        preview_probe,
    )
    .map_err(|error| error.to_string())?;
    let uncontained = cmd.get_program() == program.as_os_str();
    cmd.args(pdftotext_args(&staged));
    match crate::preview_jobs::run_renderer(&mut cmd, cancel) {
        Ok(out) | Err(C::Capped(out)) => Ok(RenderedText {
            text: String::from_utf8_lossy(&out).into_owned(),
            uncontained,
        }),
        Err(C::Spawn(_)) => Err("no text extractor available".to_string()),
        Err(e) => Err(format!("text extraction {}", capture_err(&e))),
    }
}

fn pdftotext_args(path: &Path) -> Vec<OsString> {
    [path.as_os_str().to_os_string(), OsString::from("-")].into()
}

/// Render a Mermaid file via `mmdc` (mermaid-cli) → PNG → RGBA. Errs (→ source
/// fallback) when the tool is absent, fails, times out or is cancelled; the
/// renderer's whole process tree (mmdc spawns a browser) is killed and reaped.
/// Blocking.
#[cfg(test)]
pub fn mermaid(path: &Path, cancel: &AtomicBool) -> Result<Raster, String> {
    mermaid_with_status(path, cancel).map(|rendered| rendered.raster)
}

pub(crate) fn mermaid_with_status(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<RenderedRaster, String> {
    let stage = RenderStage::new()?;
    let staged = stage_input(&stage, path, "input.mmd", MAX_MERMAID_INPUT_BYTES)
        .map_err(|e| format!("preview staging failed: {e}"))?;
    let tmp = stage.path().join("render.png");
    let program =
        renderer_for("mmdc", path).map_err(|e| format!("mmdc: {}", e.describe("mmdc")))?;
    let mut cmd = contained_renderer_command_with_cancel(&program, &stage, path, cancel)
        .map_err(|error| error.to_string())?;
    let uncontained = false;
    cmd.args(mermaid_args(&staged, &tmp));
    match crate::preview_jobs::run_renderer_quiet(&mut cmd, cancel) {
        Ok(()) => Ok(RenderedRaster {
            raster: {
                stage.verify()?;
                read_mermaid_output(&stage, "render.png", MAX_MERMAID_OUTPUT_BYTES)?
            },
            uncontained,
        }),
        Err(e) => Err(format!("mmdc: {}", capture_err(&e))),
    }
}

fn mermaid_args(input: &Path, output: &Path) -> Vec<OsString> {
    [
        OsString::from("-i"),
        input.as_os_str().to_os_string(),
        OsString::from("-o"),
        output.as_os_str().to_os_string(),
        OsString::from("-b"),
        OsString::from("transparent"),
    ]
    .into()
}

fn read_mermaid_output(stage: &RenderStage, name: &str, cap: u64) -> Result<Raster, String> {
    let file = stage
        .private
        .open_regular_nofollow(name)
        .map_err(|e| format!("mmdc output read failed: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("mmdc output read failed: {e}"))?;
    thegn_core::fsperm::ensure_single_link_regular_file(&meta)
        .map_err(|e| format!("mmdc output read failed: {e}"))?;
    if !thegn_core::fsperm::owned_by_current_user(&meta) {
        return Err("mmdc output read failed: not owned by the current user".to_string());
    }
    let bytes =
        read_open_regular_capped(file, cap).map_err(|e| format!("mmdc output read failed: {e}"))?;

    decode_png_and_fit(&bytes, PREVIEW_LIMITS)
}

fn capture_err(e: &crate::preview_jobs::CaptureError) -> String {
    use crate::preview_jobs::CaptureError as C;
    match e {
        C::Spawn(err) => format!("unavailable: {err}"),
        C::Cancelled => "cancelled".to_string(),
        C::Timeout => "timed out".to_string(),
        C::Failed => "failed".to_string(),
        C::Capped(_) => "output exceeded the size cap".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RendererFixture {
        repo: PathBuf,
        repo_bin: PathBuf,
        system: PathBuf,
        other: PathBuf,
    }

    fn renderer_fixture(root: &Path) -> RendererFixture {
        let repo = root.join("repo");
        let repo_bin = repo.join("bin");
        let system = root.join("system");
        let other = root.join("other");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&repo_bin).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(repo_bin.join("pdftoppm"), b"repo renderer").unwrap();
        std::fs::write(system.join("pdftoppm"), b"system renderer").unwrap();
        std::fs::write(other.join("pdftoppm"), b"other renderer").unwrap();
        crate::platform::set_owner_executable(&repo_bin.join("pdftoppm")).unwrap();
        crate::platform::set_owner_executable(&system.join("pdftoppm")).unwrap();
        crate::platform::set_owner_executable(&other.join("pdftoppm")).unwrap();
        std::fs::write(repo.join("doc.pdf"), b"pdf").unwrap();
        RendererFixture {
            repo,
            repo_bin,
            system,
            other,
        }
    }

    #[test]
    fn containment_policy_covers_platform_and_containment_table() {
        let cases = [
            (true, true, Policy::Run),
            (true, false, Policy::Refuse),
            (false, true, Policy::Run),
            (false, false, Policy::Refuse),
        ];
        for (os_is_linux, contained, expected) in cases {
            assert_eq!(containment_policy(os_is_linux, contained), expected);
        }
    }

    #[test]
    fn containment_refusal_never_returns_a_command_to_spawn_on_any_platform() {
        let stage = RenderStage::new().unwrap();
        for os_is_linux in [true, false] {
            let result = renderer_command_for_policy(
                Path::new("/tmp/fake-renderer-that-panics-if-run"),
                &stage,
                None,
                None,
                os_is_linux,
            );
            match result {
                Err(RendererRefusal::ContainmentUnavailable) => {}
                Ok(_) => panic!("an uncontained renderer must not be returned"),
            }
        }
    }

    fn linked_layout(t: &Path, relative: bool) -> (PathBuf, PathBuf) {
        let main = t.join("main");
        let sib = t.join("sib");
        let admin_entry = main.join(".git/worktrees/sib");
        std::fs::create_dir_all(&admin_entry).unwrap();
        std::fs::create_dir_all(&sib).unwrap();
        std::fs::write(main.join("doc.pdf"), b"pdf").unwrap();
        std::fs::write(sib.join("doc.pdf"), b"pdf").unwrap();
        std::fs::write(
            sib.join(".git"),
            format!("gitdir: {}\n", admin_entry.display()),
        )
        .unwrap();
        std::fs::write(admin_entry.join("commondir"), "../..\n").unwrap();
        let gitdir = if relative {
            "../../../../sib/.git".to_string()
        } else {
            sib.join(".git").display().to_string()
        };
        std::fs::write(admin_entry.join("gitdir"), format!("{gitdir}\n")).unwrap();
        (main, sib)
    }

    fn executable_renderer(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"renderer").unwrap();
        crate::platform::set_owner_executable(path).unwrap();
    }

    #[test]
    fn renderer_resolution_refuses_a_shadow_in_a_sibling_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let (main, sib) = linked_layout(temp.path(), false);
        let shadow_dir = sib.join("node_modules/.bin");
        let shadow = shadow_dir.join("pdftoppm");
        executable_renderer(&shadow);
        let system = temp.path().join("system");
        let system_renderer = system.join("pdftoppm");
        executable_renderer(&system_renderer);
        let roots = untrusted_roots_for(&main.join("doc.pdf")).unwrap();

        let shadow_path = std::env::join_paths([shadow_dir.as_os_str()]).unwrap();
        assert_eq!(
            resolve_renderer("pdftoppm", Some(&shadow_path), &roots),
            Err(RendererLookup::Shadowed(shadow))
        );
        let path = std::env::join_paths([shadow_dir.as_os_str(), system.as_os_str()]).unwrap();
        assert_eq!(
            resolve_renderer("pdftoppm", Some(&path), &roots),
            Ok(system_renderer)
        );
    }

    #[test]
    fn renderer_resolution_refuses_a_main_worktree_shadow_from_a_linked_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let (main, sib) = linked_layout(temp.path(), false);
        let shadow_dir = main.join("bin");
        let shadow = shadow_dir.join("pdftoppm");
        executable_renderer(&shadow);
        let roots = untrusted_roots_for(&sib.join("doc.pdf")).unwrap();
        let path = std::env::join_paths([shadow_dir.as_os_str()]).unwrap();

        assert_eq!(
            resolve_renderer("pdftoppm", Some(&path), &roots),
            Err(RendererLookup::Shadowed(shadow))
        );
    }

    #[test]
    fn renderer_resolution_accepts_a_symlinked_git_directory() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let git_dir = temp.path().join("git-dir");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(repo.join("doc.pdf"), b"pdf").unwrap();
        crate::platform::test_symlink(&git_dir, &repo.join(".git")).unwrap();

        let roots = untrusted_roots_for(&repo.join("doc.pdf")).unwrap();

        // The common dir is resolved through the symlink; a macOS temp root is
        // itself a symlink into `/private`, so compare canonical spellings.
        let git_dir = std::fs::canonicalize(&git_dir).unwrap();
        assert!(roots.iter().any(|root| root == &git_dir));
    }

    #[test]
    fn renderer_resolution_honours_a_relative_worktree_gitdir() {
        let temp = tempfile::tempdir().unwrap();
        let (main, sib) = linked_layout(temp.path(), true);
        let shadow_dir = sib.join("node_modules/.bin");
        let shadow = shadow_dir.join("pdftoppm");
        executable_renderer(&shadow);
        let roots = untrusted_roots_for(&main.join("doc.pdf")).unwrap();
        let path = std::env::join_paths([shadow_dir.as_os_str()]).unwrap();

        assert_eq!(
            resolve_renderer("pdftoppm", Some(&path), &roots),
            Err(RendererLookup::Shadowed(shadow))
        );
    }

    #[test]
    fn renderer_resolution_refuses_when_the_worktree_registry_is_unreadable() {
        let temp = tempfile::tempdir().unwrap();
        let bad_gitfile_repo = temp.path().join("missing-gitdir");
        std::fs::create_dir_all(&bad_gitfile_repo).unwrap();
        std::fs::write(
            bad_gitfile_repo.join(".git"),
            format!("gitdir: {}\n", temp.path().join("missing").display()),
        )
        .unwrap();
        let bad_gitfile_doc = bad_gitfile_repo.join("doc.pdf");
        std::fs::write(&bad_gitfile_doc, b"pdf").unwrap();
        let missing_gitdir = untrusted_roots_for(&bad_gitfile_doc);
        assert!(matches!(
            &missing_gitdir,
            Err(RendererLookup::Unverifiable(_))
        ));
        assert!(
            missing_gitdir
                .unwrap_err()
                .describe("pdftoppm")
                .contains("refusing")
        );

        let bad_admin_repo = temp.path().join("bad-admin");
        std::fs::create_dir_all(&bad_admin_repo).unwrap();
        std::fs::create_dir_all(bad_admin_repo.join(".git")).unwrap();
        std::fs::write(bad_admin_repo.join(".git/worktrees"), b"not a directory").unwrap();
        let bad_admin_doc = bad_admin_repo.join("doc.pdf");
        std::fs::write(&bad_admin_doc, b"pdf").unwrap();
        assert!(matches!(
            untrusted_roots_for(&bad_admin_doc),
            Err(RendererLookup::Unverifiable(_))
        ));

        let empty_gitdir_repo = temp.path().join("empty-gitdir");
        let admin_entry = empty_gitdir_repo.join(".git/worktrees/empty");
        std::fs::create_dir_all(&admin_entry).unwrap();
        std::fs::write(empty_gitdir_repo.join("doc.pdf"), b"pdf").unwrap();
        std::fs::write(admin_entry.join("gitdir"), b"").unwrap();
        assert!(matches!(
            untrusted_roots_for(&empty_gitdir_repo.join("doc.pdf")),
            Err(RendererLookup::Unverifiable(_))
        ));
    }

    #[test]
    fn renderer_resolution_untrusted_roots_without_linked_worktrees_are_the_repo() {
        // Positive control: repositories without linked worktrees still resolve the same way.
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let roots = untrusted_roots_for(&fixture.repo.join("doc.pdf")).unwrap();
        let repo = fixture.repo.canonicalize().unwrap();
        assert!(!roots.is_empty());
        assert!(roots.iter().all(|root| {
            root.canonicalize()
                .unwrap_or_else(|_| root.to_path_buf())
                .starts_with(&repo)
        }));
        let outside = temp.path().join("outside.pdf");
        std::fs::write(&outside, b"pdf").unwrap();
        // A file outside the fixture repository is never attributed to it (an unrelated repository higher up
        // the host filesystem, e.g. a stray `/tmp/.git`, is out of this test's control).
        assert!(
            untrusted_roots_for(&outside)
                .unwrap()
                .iter()
                .all(|root| !root.starts_with(temp.path()) && !root.starts_with(&repo))
        );
    }

    #[test]
    fn renderer_resolution_skips_a_shadow_inside_the_previewed_repo() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let path = std::env::join_paths([fixture.repo_bin.as_os_str(), fixture.system.as_os_str()])
            .unwrap();
        let roots = untrusted_roots_for(&fixture.repo.join("doc.pdf")).unwrap();
        assert_eq!(
            resolve_renderer("pdftoppm", Some(&path), &roots),
            Ok(fixture.system.join("pdftoppm"))
        );
    }

    #[test]
    fn renderer_resolution_refuses_when_only_a_repo_shadow_exists() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let path = std::env::join_paths([fixture.repo_bin.as_os_str()]).unwrap();
        let roots = untrusted_roots_for(&fixture.repo.join("doc.pdf")).unwrap();
        let result = resolve_renderer("pdftoppm", Some(&path), &roots);
        assert_eq!(
            result,
            Err(RendererLookup::Shadowed(fixture.repo_bin.join("pdftoppm")))
        );
        assert!(
            result
                .unwrap_err()
                .describe("pdftoppm")
                .contains("inside the previewed repository")
        );
    }

    #[test]
    fn renderer_resolution_refuses_a_symlink_into_the_repo() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let system = temp.path().join("symlink-bin");
        std::fs::create_dir(&system).unwrap();
        let link = system.join("pdftoppm");
        if crate::platform::test_symlink(&fixture.repo_bin.join("pdftoppm"), &link).is_err() {
            return;
        }
        let path = std::env::join_paths([system.as_os_str()]).unwrap();
        assert_eq!(
            resolve_renderer(
                "pdftoppm",
                Some(&path),
                &untrusted_roots_for(&fixture.repo.join("doc.pdf")).unwrap()
            ),
            Err(RendererLookup::Shadowed(link))
        );
    }

    #[test]
    fn renderer_resolution_untrusted_root_is_the_nearest_git_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let nested = repo.join("a/b");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let doc = nested.join("doc.pdf");
        std::fs::write(&doc, b"pdf").unwrap();
        assert_eq!(untrusted_root_for(&doc), Some(repo.canonicalize().unwrap()));

        let repo_with_gitfile = temp.path().join("repo-with-gitfile");
        std::fs::create_dir_all(&repo_with_gitfile).unwrap();
        std::fs::write(repo_with_gitfile.join(".git"), b"gitdir: /elsewhere").unwrap();
        let gitfile_doc = repo_with_gitfile.join("doc.pdf");
        std::fs::write(&gitfile_doc, b"pdf").unwrap();
        assert_eq!(
            untrusted_root_for(&gitfile_doc),
            Some(repo_with_gitfile.canonicalize().unwrap())
        );
    }

    #[test]
    fn renderer_resolution_without_a_root_uses_the_first_absolute_entry() {
        // Positive control: without a repository root, the first absolute PATH hit remains selected.
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let path = std::env::join_paths([
            std::ffi::OsStr::new("relative/bin"),
            fixture.system.as_os_str(),
            fixture.other.as_os_str(),
        ])
        .unwrap();
        assert_eq!(
            resolve_renderer("pdftoppm", Some(&path), &[]),
            Ok(fixture.system.join("pdftoppm"))
        );
        let missing_path = std::env::join_paths([temp.path().as_os_str()]).unwrap();
        assert_eq!(
            resolve_renderer("absent-renderer", Some(&missing_path), &[]),
            Err(RendererLookup::Missing)
        );
    }

    #[test]
    fn renderer_resolution_skips_a_non_executable_path_hit() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let earlier = temp.path().join("earlier");
        std::fs::create_dir(&earlier).unwrap();
        let non_executable = earlier.join("pdftoppm");
        std::fs::write(&non_executable, b"not executable").unwrap();
        let metadata = std::fs::metadata(&non_executable).unwrap();
        let path = std::env::join_paths([earlier.as_os_str(), fixture.system.as_os_str()]).unwrap();

        let expected = match crate::platform::gate_path::executable_bit(&metadata) {
            Some(false) => fixture.system.join("pdftoppm"),
            Some(true) | None => non_executable,
        };
        assert_eq!(
            resolve_renderer("pdftoppm", Some(&path), &[]),
            Ok(expected),
            "Unix PATH lookup skips a regular file without any execute bit"
        );
    }

    #[test]
    fn renderer_env_drops_credentials_and_stages_home() {
        let stage = tempfile::tempdir().unwrap();
        let absolute_path = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let host_path = std::env::join_paths([
            OsString::from("relative-bin"),
            absolute_path.clone().into_os_string(),
        ])
        .unwrap();
        let host = vec![
            (OsString::from("HOME"), OsString::from("/real/home")),
            (
                OsString::from("SSH_AUTH_SOCK"),
                OsString::from("/secret/socket"),
            ),
            (OsString::from("GH_TOKEN"), OsString::from("secret")),
            (
                OsString::from("ANTHROPIC_API_KEY"),
                OsString::from("secret"),
            ),
            (
                OsString::from("THEGN_CONTROL_SOCKET"),
                OsString::from("secret"),
            ),
            (
                OsString::from("PUPPETEER_EXECUTABLE_PATH"),
                OsString::from("/real/home/bin/chromium"),
            ),
            (
                OsString::from("PUPPETEER_CACHE_DIR"),
                OsString::from("/real/home/.cache/puppeteer"),
            ),
            (OsString::from("LD_PRELOAD"), OsString::from("evil.so")),
            (OsString::from("Path"), host_path),
            (OsString::from("LANG"), OsString::from("en_US.UTF-8")),
            (OsString::from("LC_ALL"), OsString::from("C")),
            (OsString::from("SystemRoot"), OsString::from("C:\\Windows")),
            (OsString::from("PATHEXT"), OsString::from(".COM;.EXE;.BAT")),
            (
                OsString::from("COMSPEC"),
                OsString::from("C:\\Windows\\System32\\cmd.exe"),
            ),
        ];
        let env = renderer_env(host, stage.path());
        let keys: std::collections::BTreeSet<_> = env
            .iter()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            keys,
            [
                "PATH",
                "LANG",
                "LC_ALL",
                "SystemRoot",
                "PATHEXT",
                "COMSPEC",
                "PUPPETEER_CACHE_DIR",
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_CACHE_HOME",
                "XDG_DATA_HOME",
                "TMPDIR",
            ]
            .into_iter()
            .map(str::to_string)
            .collect()
        );
        let value = |name: &str| {
            env.iter()
                .find(|(key, _)| key == std::ffi::OsStr::new(name))
                .map(|(_, value)| value)
                .expect("expected allowlisted environment value")
        };
        assert!(Path::new(value("HOME")).starts_with(stage.path()));
        assert_eq!(value("PATH").as_os_str(), absolute_path.as_os_str());
        assert_eq!(value("SystemRoot"), std::ffi::OsStr::new("C:\\Windows"));
        assert_eq!(value("PATHEXT"), std::ffi::OsStr::new(".COM;.EXE;.BAT"));
        assert_eq!(
            value("COMSPEC"),
            std::ffi::OsStr::new("C:\\Windows\\System32\\cmd.exe")
        );
        let puppeteer_cache = stage.path().join("home/.cache/puppeteer").into_os_string();
        assert_eq!(
            value("PUPPETEER_CACHE_DIR").as_os_str(),
            puppeteer_cache.as_os_str()
        );
    }

    #[test]
    fn renderer_child_sees_only_the_allowlist() {
        if cfg!(windows) {
            return;
        }
        let stage = RenderStage::new().unwrap();
        let mut command = renderer_command(Path::new("/bin/sh"), &stage);
        command.arg("-c").arg("pwd; env");
        let output =
            crate::preview_jobs::run_renderer(&mut command, &AtomicBool::new(false)).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(!output.lines().any(|line| {
            line.starts_with("SSH_AUTH_SOCK=")
                || line.starts_with("THEGN_")
                || line.split_once('=').is_some_and(|(key, _)| {
                    key.starts_with("GPG_") || key.ends_with("_TOKEN") || key.ends_with("_API_KEY")
                })
        }));
        let canonical_stage = stage.path().canonicalize().unwrap();
        assert_eq!(
            output.lines().next(),
            Some(canonical_stage.to_str().unwrap())
        );
        let home = format!("HOME={}", stage.path().join("home").display());
        assert!(output.lines().any(|line| line == home));
    }

    #[test]
    fn renderer_bwrap_argv_unshares_everything_and_binds_only_the_stage() {
        let stage = Path::new("/stage/x");
        let argv = renderer_bwrap_argv(
            stage,
            Some(Path::new("/home/u")),
            &[PathBuf::from("/tmp"), PathBuf::from("/run")],
            &[],
            &[OsString::from("/usr/bin/pdftoppm")],
        );
        let strings: Vec<_> = argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        for required in ["--unshare-all", "--die-with-parent", "--new-session"] {
            assert!(strings.iter().any(|arg| arg == required));
        }
        assert!(!strings.iter().any(|arg| arg == "--share-net"));
        assert!(!strings.iter().any(|arg| arg == "--dev-bind"));
        for pair in [
            ["--tmpfs", "/home/u"],
            ["--tmpfs", "/tmp"],
            ["--tmpfs", "/run"],
            ["--chdir", "/stage/x"],
        ] {
            assert!(strings.windows(2).any(|window| window == pair));
        }
        assert!(
            strings
                .windows(3)
                .any(|window| window == ["--bind", "/stage/x", "/stage/x"])
        );
        let bind = strings.iter().position(|arg| arg == "--bind").unwrap();
        assert_eq!(strings.iter().filter(|arg| *arg == "--bind").count(), 1);
        assert!(
            strings
                .iter()
                .enumerate()
                .filter(|(_, arg)| *arg == "--tmpfs")
                .all(|(index, _)| index < bind)
        );
        assert_eq!(strings[strings.len() - 2], "--");
        assert_eq!(strings[strings.len() - 1], "/usr/bin/pdftoppm");
    }

    #[test]
    fn renderer_bwrap_argv_rebinds_a_renderer_installed_under_home() {
        let argv = renderer_bwrap_argv(
            Path::new("/stage/x"),
            Some(Path::new("/home/u")),
            &[PathBuf::from("/tmp")],
            &[
                PathBuf::from("/home/u/.local/bin"),
                PathBuf::from("/home/u/.local/lib"),
            ],
            &[OsString::from("/home/u/.local/bin/pdftoppm")],
        );
        let strings: Vec<_> = argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let tmpfs = strings
            .windows(2)
            .position(|window| window == ["--tmpfs", "/home/u"])
            .unwrap();
        let bind = strings.iter().position(|arg| arg == "--bind").unwrap();
        for dir in ["/home/u/.local/bin", "/home/u/.local/lib"] {
            let ro_bind = strings
                .windows(3)
                .position(|window| window == ["--ro-bind", dir, dir])
                .unwrap();
            assert!(tmpfs < ro_bind && ro_bind < bind, "{dir}");
        }
        assert!(
            !strings.iter().any(|arg| arg == "/home/u/.local"),
            "the whole prefix is never bound"
        );
    }

    #[cfg(unix)]
    #[test]
    fn renderer_binds_under_home_rejects_library_symlink_to_share() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let prefix = home.join(".local");
        let bin = prefix.join("bin");
        let share = prefix.join("share");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(share.join("poppler")).unwrap();
        symlink(&share, prefix.join("lib")).unwrap();
        let program = bin.join("pdftoppm");
        std::fs::write(&program, b"renderer").unwrap();
        let canonical_program = program.canonicalize().unwrap();

        let binds = renderer_binds_under_home(
            Some(&home),
            &canonical_program,
            Path::is_dir,
            |dir| dir.canonicalize().ok(),
        );

        assert!(binds.contains(&bin.canonicalize().unwrap()));
        assert!(binds.contains(&share.join("poppler").canonicalize().unwrap()));
        // The `lib` symlink must not widen into binding the whole share
        // tree; only its poppler subtree (asserted above) is bound.
        let canonical_share = share.canonicalize().unwrap();
        assert!(!binds.iter().any(|bind| bind == &share || bind == &canonical_share));
    }

    #[test]
    fn renderer_binds_under_home_never_rebind_home_or_the_whole_prefix() {
        let present = [
            "/home/u/.local/lib",
            "/home/u/.local/share/poppler",
            "/home/u/.local/share",
            "/var/home/u/.local/lib64",
        ];
        let is_dir = |dir: &Path| present.iter().any(|known| dir == Path::new(known));
        let paths = |dirs: &[&str]| dirs.iter().map(PathBuf::from).collect::<Vec<_>>();
        let cases: [(Option<&Path>, &Path, Vec<PathBuf>); 7] = [
            // The binary's own directory plus only the existing library and
            // poppler-data directories: never `~/.local` or `~/.local/share`.
            (
                Some(Path::new("/home/u")),
                Path::new("/home/u/.local/bin/pdftoppm"),
                paths(&[
                    "/home/u/.local/bin",
                    "/home/u/.local/lib",
                    "/home/u/.local/share/poppler",
                ]),
            ),
            // A prefix equal to HOME exposes no `~/lib`-style siblings.
            (
                Some(Path::new("/home/u")),
                Path::new("/home/u/bin/pdftoppm"),
                paths(&["/home/u/bin"]),
            ),
            (
                Some(Path::new("/var/home/u")),
                Path::new("/var/home/u/.local/bin/pdftoppm"),
                paths(&["/var/home/u/.local/bin", "/var/home/u/.local/lib64"]),
            ),
            // A binary directly in HOME cannot be exposed without HOME itself.
            (
                Some(Path::new("/home/u")),
                Path::new("/home/u/pdftoppm"),
                Vec::new(),
            ),
            (
                Some(Path::new("/home/u")),
                Path::new("/usr/bin/pdftoppm"),
                Vec::new(),
            ),
            (None, Path::new("/home/u/bin/x"), Vec::new()),
            (Some(Path::new("/")), Path::new("/usr/bin/x"), Vec::new()),
        ];
        for (home, program, expected) in cases {
            let binds = renderer_binds_under_home(home, program, is_dir, |dir| {
                Some(dir.to_path_buf())
            });
            assert_eq!(binds, expected, "{program:?}");
            for bind in &binds {
                assert!(
                    !home.is_some_and(|home| bind == home)
                        && bind != Path::new("/home/u/.local")
                        && bind != Path::new("/home/u/.local/share"),
                    "{bind:?} exposes more than the renderer needs"
                );
            }
        }
    }

    #[test]
    fn renderer_bwrap_home_prefers_canonical_path_and_falls_back_to_lexical() {
        let lexical = PathBuf::from("/home/u");
        let canonical = PathBuf::from("/var/home/u");
        assert_eq!(
            canonical_home_or_lexical(lexical.clone(), Some(canonical.clone())),
            canonical
        );
        assert_eq!(canonical_home_or_lexical(lexical.clone(), None), lexical);
    }

    #[test]
    fn renderer_launch_wraps_in_bwrap_only_when_usable() {
        let stage = RenderStage::new().unwrap();
        let wrapped = renderer_launch(
            Path::new("/nonexistent/pdftoppm"),
            &stage,
            Some(Path::new("/nonexistent/bwrap")),
            None,
            &[],
        );
        assert_eq!(wrapped.get_program(), OsStr::new("/nonexistent/bwrap"));
        assert_eq!(
            wrapped.get_args().last(),
            Some(OsStr::new("/nonexistent/pdftoppm"))
        );
        assert_eq!(wrapped.get_current_dir(), Some(stage.path()));
        assert!(wrapped.get_envs().any(|(key, value)| {
            key == OsStr::new("HOME") && value == Some(stage.path().join("home").as_os_str())
        }));

        let unwrapped =
            renderer_launch(Path::new("/nonexistent/pdftoppm"), &stage, None, None, &[]);
        assert_eq!(unwrapped.get_program(), OsStr::new("/nonexistent/pdftoppm"));
        assert_eq!(unwrapped.get_args().count(), 0);
    }

    #[test]
    fn renderer_bwrap_contains_a_canary_renderer() {
        if cfg!(windows) {
            return;
        }
        let Some(bwrap) = thegn_core::util::which_path("bwrap").map(PathBuf::from) else {
            if !thegn_core::testenv::require_or_skip("bwrap on PATH", false) {
                return;
            }
            unreachable!("unavailable bwrap prerequisite was reported as available");
        };
        let stage = RenderStage::new().unwrap();
        let base = tempfile::tempdir().unwrap();
        let fake_home = base.path().join("home");
        std::fs::create_dir(&fake_home).unwrap();
        if !thegn_core::testenv::require_or_skip(
            "bwrap with user namespaces",
            bwrap_usable(
                &bwrap,
                &stage,
                None,
                &AtomicBool::new(false),
                &mut PreviewProbeState::default(),
            ),
        ) {
            return;
        }
        let secret = fake_home.join("secret.txt");
        std::fs::write(&secret, "canary-secret").unwrap();
        let outside = base.path().join("outside.txt");
        let Some(sh) = thegn_core::util::which_path("sh").map(PathBuf::from) else {
            if !thegn_core::testenv::require_or_skip("sh on PATH", false) {
                return;
            }
            unreachable!("unavailable sh prerequisite was reported as available");
        };
        let script = "cat \"$1\" > \"$3/leak\" 2>/dev/null; echo ok > \"$3/made\"; echo pwned > \"$2\" 2>/dev/null; true";
        let inner = [
            sh.as_os_str().to_owned(),
            OsString::from("-c"),
            OsString::from(script),
            OsString::from("sh"),
            secret.as_os_str().to_owned(),
            outside.as_os_str().to_owned(),
            stage.path().as_os_str().to_owned(),
        ];
        let argv = renderer_bwrap_argv(stage.path(), None, &renderer_hidden_dirs(), &[], &inner);
        let mut command = Command::new(&bwrap);
        command
            .args(argv)
            .env_clear()
            .envs(renderer_env(std::env::vars_os(), stage.path()));
        crate::preview_jobs::run_renderer(&mut command, &AtomicBool::new(false)).unwrap();
        assert!(stage.path().join("made").is_file());
        let leak = std::fs::read_to_string(stage.path().join("leak"));
        assert!(match leak {
            Ok(contents) => !contents.contains("canary-secret"),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        });
        assert!(!outside.exists());
    }

    #[test]
    fn renderer_input_is_a_staged_copy() {
        let source_dir = tempfile::tempdir().unwrap();
        let stage = RenderStage::new().unwrap();
        let source = source_dir.path().join("document.pdf");
        let canary = source_dir.path().join("canary.pdf");
        std::fs::write(&source, b"original document").unwrap();
        std::fs::write(&canary, b"canary document").unwrap();

        let staged = stage_input(&stage, &source, "input.pdf", 64).unwrap();
        let staged_os = staged.as_os_str().to_os_string();
        let source_os = source.as_os_str().to_os_string();
        let pdf_image_args = pdftoppm_args(&staged);
        let pdf_text_args = pdftotext_args(&staged);
        let mermaid_output = stage.path().join("render.png");
        let mermaid_renderer_args = mermaid_args(&staged, &mermaid_output);
        for args in [pdf_image_args, pdf_text_args, mermaid_renderer_args] {
            assert!(args.contains(&staged_os));
            assert!(!args.contains(&source_os));
        }
        std::fs::remove_file(&source).unwrap();
        if crate::platform::symlink_file_for_test(&canary, &source).is_err() {
            return;
        }
        let bytes = std::fs::read(&staged).unwrap();
        assert_eq!(bytes, b"original document");
        assert!(staged.starts_with(stage.path()));
        assert!(
            !bytes
                .windows(b"canary document".len())
                .any(|window| { window == b"canary document" })
        );
    }

    #[test]
    fn renderer_input_over_cap_is_refused() {
        let source_dir = tempfile::tempdir().unwrap();
        let stage = RenderStage::new().unwrap();
        let source = source_dir.path().join("too-large.mmd");
        std::fs::write(&source, [b'x'; 17]).unwrap();
        assert!(stage_input(&stage, &source, "input.mmd", 16).is_err());
        assert!(std::fs::read_dir(stage.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("input.")
        }));
    }

    #[test]
    fn renderer_stage_is_removed_after_drop() {
        let stage = RenderStage::new().unwrap();
        let path = stage.path().to_path_buf();
        drop(stage);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn renderer_stage_is_created_owner_only_and_refuses_path_substitution() {
        use std::os::unix::fs::PermissionsExt;

        let stage = RenderStage::new().unwrap();
        assert_eq!(
            std::fs::metadata(stage.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let path = stage.path().to_path_buf();
        let moved = path.with_extension("moved");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(stage.verify().is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::remove_dir_all(&moved).unwrap();
        drop(stage);
        assert!(!path.exists());
    }

    // Regression pins: they pass while staging keeps its guards.
    fn stage_has_no_input(stage: &RenderStage) -> bool {
        std::fs::read_dir(stage.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("input.")
        })
    }

    #[test]
    fn renderer_stage_input_refuses_a_fifo_without_blocking() {
        if !crate::platform::test_fifo_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("p.pdf");
        crate::platform::test_fifo(&fifo).unwrap();
        let stage = RenderStage::new().unwrap();

        assert!(stage_input(&stage, &fifo, "input.pdf", 64).is_err());
        assert!(stage_has_no_input(&stage));
    }

    #[test]
    fn renderer_stage_input_refuses_a_symlink_to_a_fifo() {
        if !crate::platform::test_fifo_supported() || !crate::platform::test_symlink_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("p.fifo");
        let link = dir.path().join("doc.pdf");
        crate::platform::test_fifo(&fifo).unwrap();
        crate::platform::test_symlink(&fifo, &link).unwrap();
        let stage = RenderStage::new().unwrap();

        assert!(stage_input(&stage, &link, "input.pdf", 64).is_err());
        assert!(stage_has_no_input(&stage));
    }

    #[test]
    fn renderer_stage_input_refuses_a_directory_and_a_missing_source() {
        let dir = tempfile::tempdir().unwrap();
        let stage = RenderStage::new().unwrap();
        let absent = dir.path().join("absent.pdf");

        assert!(stage_input(&stage, dir.path(), "input.pdf", 64).is_err());
        assert!(stage_has_no_input(&stage));
        assert!(stage_input(&stage, &absent, "input.pdf", 64).is_err());
        assert!(stage_has_no_input(&stage));
    }

    #[test]
    fn renderer_stage_input_never_writes_through_a_preexisting_staged_name() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host.txt");
        let source = dir.path().join("doc.pdf");
        std::fs::write(&host, b"host file").unwrap();
        std::fs::write(&source, b"document").unwrap();
        let stage = RenderStage::new().unwrap();
        let staged_name = stage.path().join("input.pdf");
        if crate::platform::test_symlink_supported() {
            crate::platform::test_symlink(&host, &staged_name).unwrap();
        } else {
            std::fs::write(&staged_name, b"planted").unwrap();
        }

        assert!(stage_input(&stage, &source, "input.pdf", 64).is_err());
        assert_eq!(std::fs::read(&host).unwrap(), b"host file");
    }

    #[test]
    fn renderer_entry_points_refuse_a_fifo_input_before_any_renderer() {
        if !crate::platform::test_fifo_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("p.fifo");
        crate::platform::test_fifo(&fifo).unwrap();
        let cancel = AtomicBool::new(false);

        for error in [
            pdf_page1(&fifo, &cancel).err(),
            pdf_text(&fifo, &cancel).err(),
            mermaid(&fifo, &cancel).err(),
        ] {
            assert!(error.is_some_and(|error| error.contains("preview staging failed")));
        }
    }

    // Renderer input must be the selected entry itself, not a symlink target.
    #[test]
    fn renderer_stage_input_refuses_a_symlinked_regular_source() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("real.pdf");
        let link = dir.path().join("link.pdf");
        std::fs::write(&source, b"real bytes").unwrap();
        crate::platform::test_symlink(&source, &link).unwrap();
        let stage = RenderStage::new().unwrap();

        assert!(stage_input(&stage, &link, "input.pdf", 64).is_err());
        assert!(stage_has_no_input(&stage));
    }

    #[test]
    fn renderer_stage_input_refuses_a_hardlinked_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("real.pdf");
        let alias = dir.path().join("selected.pdf");
        std::fs::write(&source, b"real bytes").unwrap();
        if std::fs::hard_link(&source, &alias).is_err() {
            return;
        }
        let stage = RenderStage::new().unwrap();

        assert!(stage_input(&stage, &alias, "input.pdf", 64).is_err());
        assert!(stage_has_no_input(&stage));
    }

    #[test]
    fn decodes_a_generated_png_to_rgba() {
        // Encode a 2x3 red PNG in-memory, then round-trip through decode_and_fit.
        let mut buf = std::io::Cursor::new(Vec::new());
        let img = image::RgbaImage::from_pixel(2, 3, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let r = decode_and_fit(buf.get_ref(), PREVIEW_LIMITS).unwrap();
        assert_eq!((r.w, r.h), (2, 3));
        assert_eq!(r.rgba.len(), 2 * 3 * 4);
        assert_eq!(&r.rgba[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn downscales_oversized_images_under_the_cap() {
        let img = image::RgbaImage::from_pixel(2000, 1000, image::Rgba([0, 0, 0, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let r = decode_and_fit(buf.get_ref(), PREVIEW_LIMITS).unwrap();
        assert!(r.w <= MAX_DIM && r.h <= MAX_DIM);
        assert!(
            r.w == MAX_DIM || r.h == MAX_DIM,
            "longest side hits the cap"
        );
    }

    #[test]
    fn thumbnail_preserves_extreme_non_square_aspect_ratio() {
        let img = image::RgbaImage::from_pixel(3000, 7, image::Rgba([0, 0, 0, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let raster = decode_and_fit(buf.get_ref(), PREVIEW_LIMITS).unwrap();
        assert_eq!(raster.w, MAX_DIM);
        assert!(raster.h >= 1 && raster.h <= MAX_DIM);
    }

    #[test]
    fn pdftoppm_arguments_bound_the_renderer_bitmap() {
        let path = Path::new("document.pdf");
        let args = pdftoppm_args(path);
        let args: Vec<&std::ffi::OsStr> = args.iter().map(OsString::as_os_str).collect();
        assert!(args.windows(2).any(|pair| {
            pair[0] == std::ffi::OsStr::new("-scale-to") && pair[1] == std::ffi::OsStr::new("800")
        }));
        assert!(args.windows(2).any(|pair| {
            pair[0] == std::ffi::OsStr::new("-f") && pair[1] == std::ffi::OsStr::new("1")
        }));
        assert!(args.windows(2).any(|pair| {
            pair[0] == std::ffi::OsStr::new("-l") && pair[1] == std::ffi::OsStr::new("1")
        }));
        assert!(args.contains(&std::ffi::OsStr::new("-singlefile")));
        assert!(!args.contains(&std::ffi::OsStr::new("-r")));
        assert_eq!(
            &args[args.len() - 2..],
            [path.as_os_str(), std::ffi::OsStr::new("-")]
        );
    }

    #[test]
    fn dimension_guard_bounds_width_height_and_pixels() {
        assert!(check_dimensions(800, 800, MEDIA_ART_LIMITS).is_ok());
        assert!(check_dimensions(MEDIA_ART_LIMITS.max_dim, 1, MEDIA_ART_LIMITS).is_ok());
        assert!(check_dimensions(0, 10, MEDIA_ART_LIMITS).is_err());
        assert!(check_dimensions(MEDIA_ART_LIMITS.max_dim + 1, 1, MEDIA_ART_LIMITS).is_err());
        assert!(check_dimensions(1, MEDIA_ART_LIMITS.max_dim + 1, MEDIA_ART_LIMITS).is_err());
        // Each side is legal but the area is not.
        assert!(
            check_dimensions(
                MEDIA_ART_LIMITS.max_dim,
                MEDIA_ART_LIMITS.max_dim,
                MEDIA_ART_LIMITS
            )
            .is_err()
        );
        assert!(check_dimensions(MAX_PREVIEW_INPUT_DIM, 1, PREVIEW_LIMITS).is_ok());
        for limits in [MEDIA_ART_LIMITS, PREVIEW_LIMITS] {
            assert!(check_dimensions(u32::MAX, u32::MAX, limits).is_err());
            assert!(check_dimensions(u32::MAX, 1, limits).is_err());
        }
        assert!(
            check_dimensions(
                MAX_PREVIEW_INPUT_DIM,
                MAX_PREVIEW_INPUT_PIXELS as u32 / MAX_PREVIEW_INPUT_DIM,
                PREVIEW_LIMITS
            )
            .is_ok()
        );
    }

    #[test]
    fn dimension_bomb_png_is_refused_before_decode() {
        // 1x1 PNG with the IHDR rewritten to 60000x60000: tiny file, huge claim.
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(1, 1))
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let mut png = buf.into_inner();
        png[16..20].copy_from_slice(&60000u32.to_be_bytes());
        png[20..24].copy_from_slice(&60000u32.to_be_bytes());
        let crc = crc32fast::hash(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        let err = decode_and_fit(&png, MEDIA_ART_LIMITS)
            .err()
            .expect("must refuse");
        assert!(err.contains("dimensions 60000x60000 exceed the decode limit"));
    }

    #[test]
    fn truncated_png_is_rejected() {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(2, 2))
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let mut png = buf.into_inner();
        png.truncate(33); // complete signature and IHDR, with IDAT absent
        assert!(decode_and_fit(&png, PREVIEW_LIMITS).is_err());
    }

    #[test]
    fn repeated_dimension_bomb_failures_are_stable() {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(1, 1))
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let mut png = buf.into_inner();
        png[16..20].copy_from_slice(&60000u32.to_be_bytes());
        png[20..24].copy_from_slice(&60000u32.to_be_bytes());
        let crc = crc32fast::hash(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        let first = decode_and_fit(&png, PREVIEW_LIMITS)
            .err()
            .expect("dimension bomb must be rejected");
        for _ in 0..50 {
            let error = decode_and_fit(&png, PREVIEW_LIMITS)
                .err()
                .expect("dimension bomb must be rejected");
            assert_eq!(error, first);
        }
    }

    #[test]
    fn read_regular_capped_enforces_cap_and_kind() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let f = dir.join("f.bin");
        std::fs::write(&f, [7u8; 100]).unwrap();
        assert_eq!(read_regular_capped(&f, 100).unwrap().len(), 100);
        assert!(read_regular_capped(&f, 99).is_err());
        assert!(read_regular_capped(dir, 100).is_err(), "directory refused");
        if crate::platform::test_symlink_supported() {
            let target = dir.join("target");
            let link = dir.join("link");
            std::fs::write(&target, b"secret").unwrap();
            crate::platform::test_symlink(&target, &link).unwrap();
            assert_eq!(read_regular_capped(&link, 100).unwrap(), b"secret");
        }
        if crate::platform::test_fifo_supported() {
            let fifo = dir.join("p");
            crate::platform::test_fifo(&fifo).unwrap();
            // Must return promptly instead of blocking on the FIFO.
            assert!(read_regular_capped(&fifo, 100).is_err());
        }
    }

    #[test]
    fn exact_read_refuses_a_final_symlink_while_preview_read_resolves_it() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.png");
        let inside = dir.path().join("inside.png");
        std::fs::write(&outside, b"bounded fixture").unwrap();
        crate::platform::test_symlink(&outside, &inside).unwrap();

        assert!(
            crate::platform::open_beneath::open_regular_beneath(
                dir.path(),
                Path::new("inside.png")
            )
            .is_err()
        );
        assert_eq!(
            read_regular_capped(&inside, 100).unwrap(),
            b"bounded fixture"
        );
    }

    #[test]
    fn exact_read_refuses_fifo_without_blocking() {
        if !crate::platform::test_fifo_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("cover.fifo");
        crate::platform::test_fifo(&fifo).unwrap();
        assert!(
            crate::platform::open_beneath::open_regular_beneath(
                dir.path(),
                Path::new("cover.fifo")
            )
            .is_err()
        );
    }

    #[test]
    fn mermaid_output_is_refused_at_its_byte_limit() {
        let stage = RenderStage::new().unwrap();
        let output = stage.path().join("render.png");
        std::fs::write(&output, [0u8; 33]).unwrap();
        let error = read_mermaid_output(&stage, "render.png", 32)
            .err()
            .expect("must refuse");
        assert!(error.contains("mmdc output read failed: file exceeds the 32 byte preview cap"));
    }

    #[test]
    fn mermaid_output_fifo_is_refused_without_blocking() {
        if !crate::platform::test_fifo_supported() {
            return;
        }
        let stage = RenderStage::new().unwrap();
        crate::platform::test_fifo(&stage.path().join("render.png")).unwrap();

        assert!(read_mermaid_output(&stage, "render.png", MAX_MERMAID_OUTPUT_BYTES).is_err());
    }

    fn generated_test_png() -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let img = image::RgbaImage::from_pixel(2, 3, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    #[test]
    fn mermaid_output_symlink_is_refused_and_its_target_never_read() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let stage = RenderStage::new().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("valid.png");
        std::fs::write(&target, generated_test_png()).unwrap();
        let output = stage.path().join("render.png");
        crate::platform::test_symlink(&target, &output).unwrap();

        let result = read_mermaid_output(&stage, "render.png", MAX_MERMAID_OUTPUT_BYTES);
        assert!(matches!(result, Err(error) if error.starts_with("mmdc output read failed")));
    }

    #[test]
    fn mermaid_output_hardlink_is_refused_where_link_counts_exist() {
        let stage = RenderStage::new().unwrap();
        let real = stage.path().join("real.png");
        let link = stage.path().join("render.png");
        std::fs::write(&real, generated_test_png()).unwrap();
        std::fs::hard_link(&real, &link).unwrap();

        if thegn_core::fsperm::extra_hard_links(&std::fs::metadata(&link).unwrap()) > 0 {
            let result = read_mermaid_output(&stage, "render.png", MAX_MERMAID_OUTPUT_BYTES);
            assert!(matches!(result, Err(error) if error.contains("hardlink")));
        } else {
            assert!(
                read_mermaid_output(&stage, "render.png", MAX_MERMAID_OUTPUT_BYTES).is_ok()
            );
        }
    }

    #[test]
    fn mermaid_output_slot_rejects_a_valid_jpeg() {
        let stage = RenderStage::new().unwrap();
        let output = stage.path().join("render.png");
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            2,
            2,
            image::Rgb([1, 2, 3]),
        ))
        .write_to(&mut bytes, image::ImageFormat::Jpeg)
        .unwrap();
        std::fs::write(&output, bytes.into_inner()).unwrap();

        assert!(matches!(
            read_mermaid_output(&stage, "render.png", MAX_MERMAID_OUTPUT_BYTES),
            Err(error) if error.contains("not PNG")
        ));
    }

    #[test]
    fn mermaid_output_regular_owned_png_still_decodes() {
        // Positive control: the ordinary owned, single-link output already worked before this fix.
        let stage = RenderStage::new().unwrap();
        std::fs::write(stage.path().join("render.png"), generated_test_png()).unwrap();

        let raster =
            read_mermaid_output(&stage, "render.png", MAX_MERMAID_OUTPUT_BYTES).unwrap();
        assert_eq!((raster.w, raster.h), (2, 3));
    }

    #[test]
    fn garbage_bytes_error_not_panic() {
        assert!(decode_and_fit(b"not an image", PREVIEW_LIMITS).is_err());
    }

    #[test]
    fn renderer_doctor_rows_report_mermaid_contained_only_with_bwrap() {
        let rows = renderer_doctor_rows(vec![("mmdc", Ok(PathBuf::from("/usr/bin/mmdc")))], true);
        assert!(rows[0].contained);
        assert_eq!(rows[0].containment, "bwrap");

        let rows = renderer_doctor_rows(vec![("mmdc", Ok(PathBuf::from("/usr/bin/mmdc")))], false);
        assert!(!rows[0].contained);
        assert_eq!(rows[0].containment, "refused: containment unavailable");
    }

    #[test]
    fn renderer_doctor_rows_contain_document_renderers_only_with_usable_bwrap() {
        let lookups = || {
            vec![
                ("pdftoppm", Ok(PathBuf::from("/usr/bin/pdftoppm"))),
                ("pdftotext", Ok(PathBuf::from("/usr/bin/pdftotext"))),
            ]
        };
        let contained = renderer_doctor_rows(lookups(), true);
        assert!(contained.iter().all(|row| row.contained));
        assert!(contained.iter().all(|row| row.containment == "bwrap"));

        let uncontained = renderer_doctor_rows(lookups(), false);
        assert!(uncontained.iter().all(|row| !row.contained));
        assert!(
            uncontained
                .iter()
                .all(|row| { row.containment == "refused: containment unavailable" })
        );
    }

    #[test]
    fn renderer_doctor_rows_report_missing_shadowed_and_unverifiable_as_not_run() {
        let shadowed = PathBuf::from("/repo/bin/pdftotext");
        let rows = renderer_doctor_rows(
            vec![
                ("pdftoppm", Err(RendererLookup::Missing)),
                ("pdftotext", Err(RendererLookup::Shadowed(shadowed.clone()))),
                (
                    "mmdc",
                    Err(RendererLookup::Unverifiable("fixture failure".to_string())),
                ),
            ],
            true,
        );
        assert_eq!(rows[0].state, "missing");
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("pdftoppm not found on PATH")
        );
        assert_eq!(rows[1].state, "shadowed");
        let shadowed_detail = format!(
            "pdftotext at {} is inside the previewed repository or one of its worktrees; refusing to run it",
            shadowed.display()
        );
        assert_eq!(rows[1].detail.as_deref(), Some(shadowed_detail.as_str()));
        assert_eq!(rows[2].state, "unverifiable");
        assert_eq!(
            rows[2].detail.as_deref(),
            Some(
                "cannot verify mmdc: the previewed repository's worktrees are unreadable (fixture failure); refusing to run it"
            )
        );
        assert!(
            rows.iter().all(|row| {
                row.path.is_none() && !row.contained && row.containment == "not run"
            })
        );
    }

    #[test]
    fn renderer_doctor_report_lists_the_three_renderers_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let previewed = temp.path().join("preview.md");
        std::fs::write(&previewed, "preview").unwrap();

        let report = renderer_doctor_report(&previewed);

        assert_eq!(
            report
                .rows
                .iter()
                .map(|row| row.program)
                .collect::<Vec<_>>(),
            ["pdftoppm", "pdftotext", "mmdc"]
        );
        assert!(!report.rows[2].contained);
    }

    #[test]
    fn untrusted_roots_for_a_repository_directory_include_that_repository() {
        // The doctor falls back to the working directory (a directory, not a
        // file); a repo-local renderer must still count as shadowed there.
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let repo = fixture.repo.canonicalize().unwrap();
        let roots = untrusted_roots_for(&fixture.repo).unwrap();
        assert!(roots.contains(&repo), "{roots:?}");
        let path = std::env::join_paths([fixture.repo_bin.as_os_str()]).unwrap();
        assert!(matches!(
            resolve_renderer("pdftoppm", Some(&path), &roots),
            Err(RendererLookup::Shadowed(_))
        ));
    }

    #[test]
    fn previewed_symlink_keeps_source_checkout_in_renderer_shadow_check() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = renderer_fixture(temp.path());
        let outside = temp.path().join("outside.pdf");
        std::fs::write(&outside, b"pdf").unwrap();
        let source = fixture.repo.join("linked.pdf");
        crate::platform::test_symlink(&outside, &source).unwrap();

        let roots = untrusted_roots_for(&source).unwrap();
        let repo = fixture.repo.canonicalize().unwrap();
        assert!(roots.contains(&repo), "{roots:?}");
        let path = std::env::join_paths([fixture.repo_bin.as_os_str()]).unwrap();
        assert!(matches!(
            resolve_renderer("pdftoppm", Some(&path), &roots),
            Err(RendererLookup::Shadowed(_))
        ));
    }

    #[test]
    fn pdf_fallback_reuses_probe_timeout_and_next_preview_retries() {
        use crate::preview_jobs::CaptureError as C;

        let temp = tempfile::tempdir().unwrap();
        let bwrap = temp.path().join("bwrap");
        let cancel = AtomicBool::new(false);
        let mut preview_probe = PreviewProbeState::default();
        let mut probes = 0;

        // The first call represents the pdftoppm attempt. The fallback's
        // pdftotext attempt shares its preview state and must reuse timeout.
        assert!(!bwrap_usable_with_probe(
            &bwrap,
            None,
            &cancel,
            &mut preview_probe,
            || {
                probes += 1;
                Err(C::Timeout)
            }
        ));
        assert!(!bwrap_usable_with_probe(
            &bwrap,
            None,
            &cancel,
            &mut preview_probe,
            || {
                probes += 1;
                Ok(())
            }
        ));
        assert_eq!(probes, 1, "text fallback must reuse this preview's timeout");

        // A fresh preview has fresh transient state and can retry successfully.
        let mut next_preview = PreviewProbeState::default();
        assert!(bwrap_usable_with_probe(
            &bwrap,
            None,
            &cancel,
            &mut next_preview,
            || {
                probes += 1;
                Ok(())
            }
        ));
        assert_eq!(probes, 2);
    }
}
