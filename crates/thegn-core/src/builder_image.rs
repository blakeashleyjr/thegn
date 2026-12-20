//! Builder image derivation: which repo artefact a sandbox builder image is
//! built from, and a stable key that changes whenever that source, the target
//! platform or the recipe version changes.
//!
//! Detection order (first usable source wins; every other artefact found is
//! reported in [`BuilderImageSpec::also_found`]):
//!
//! 1. Nix flake devShell (`flake.nix`), devenv (`devenv.nix`), or classic Nix
//!    (`shell.nix` / `default.nix`)
//! 2. devcontainer (see `devcontainer_select`)
//! 3. `Dockerfile`, then a compose file
//! 4. toolchain pins (`.tool-versions`, mise config)
//! 5. a synthesized flake from language manifests
//!
//! [`detect`] does blocking file reads, so callers run it off the host event
//! loop. It never follows symlinks for hashed files.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::devcontainer_select;
use crate::envplan::{self, EnvRequirements};
use crate::sandbox_build::{self, SandboxBuild};

/// Bumped whenever the derivation recipe changes, so every key changes with it.
pub const RECIPE_VERSION: u32 = 2;

const COMPOSE_FILES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

// Manifests that contribute to a synthesized language environment. Include
// lockfiles when present so dependency changes invalidate the derived image.
const SYNTHESIZED_INPUTS: [&str; 21] = [
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "deno.json",
    "deno.jsonc",
    "pyproject.toml",
    "requirements.txt",
    "setup.py",
    "poetry.lock",
    "uv.lock",
    "Cargo.toml",
    "Cargo.lock",
    "go.mod",
    "go.sum",
    "Gemfile",
    "Gemfile.lock",
    "build.sbt",
    "project/build.properties",
    ".scala-version",
];

// Files beside the entry file that pin a Nix flake or devenv environment.
const NIX_FLAKE_INPUTS: [&str; 1] = ["flake.lock"];
const DEVENV_INPUTS: [&str; 2] = ["devenv.lock", "devenv.yaml"];

/// The kind of repo artefact a builder image can be derived from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    NixFlake,
    Devenv,
    NixClassic,
    Devcontainer,
    Dockerfile,
    Compose,
    ToolchainPins,
    Synthesized,
}

impl SourceKind {
    fn tag(self) -> &'static str {
        match self {
            Self::NixFlake => "nix-flake",
            Self::Devenv => "devenv",
            Self::NixClassic => "nix-classic",
            Self::Devcontainer => "devcontainer",
            Self::Dockerfile => "dockerfile",
            Self::Compose => "compose",
            Self::ToolchainPins => "toolchain-pins",
            Self::Synthesized => "synthesized-flake",
        }
    }
}

/// One artefact that could provide the builder image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderSource {
    pub kind: SourceKind,
    /// Worktree-relative file path. `None` for toolchain pins (several files)
    /// and for a synthesized flake (no file).
    pub path: Option<PathBuf>,
}

/// The derived builder image recipe for one worktree and platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderImageSpec {
    /// The source the image is built from.
    pub source: BuilderSource,
    /// Other artefacts found but not chosen, in detection order. Includes an
    /// unusable devcontainer (ambiguous or malformed) so the operator sees why
    /// it was skipped.
    pub also_found: Vec<BuilderSource>,
    /// Target platform the key was computed for, e.g. `linux/amd64`.
    pub platform: String,
    /// Stable hex SHA-256 over the recipe version, platform, source kind, source
    /// path and source digest.
    pub image_key: String,
    /// Local content tag, present only for a Dockerfile source, built with
    /// `sandbox_build::content_tag`.
    pub dockerfile_tag: Option<String>,
}

/// The identity of one image built for a specific builder, workspace and platform.
///
/// The workspace is an opaque stable identifier supplied by the caller; it is
/// not interpreted as a local filesystem path here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BuilderImageTarget {
    pub builder: String,
    pub workspace: String,
    pub platform: String,
}

impl BuilderImageTarget {
    /// Identify an image record for one builder, workspace and platform.
    pub fn new(
        builder: impl Into<String>,
        workspace: impl Into<String>,
        platform: impl Into<String>,
    ) -> Self {
        Self {
            builder: builder.into(),
            workspace: workspace.into(),
            platform: platform.into(),
        }
    }
}

struct Found {
    source: BuilderSource,
    usable: bool,
}

impl Found {
    fn file(kind: SourceKind, name: &str, usable: bool) -> Self {
        Self {
            source: BuilderSource {
                kind,
                path: Some(PathBuf::from(name)),
            },
            usable,
        }
    }

    fn pins(kind: SourceKind) -> Self {
        Self {
            source: BuilderSource { kind, path: None },
            usable: true,
        }
    }
}

/// Derive the builder image recipe for `worktree`, or `None` when the repo
/// declares no usable source. `devcontainer_selector` and `mise_env` mirror
/// the host config and the target's ambient `MISE_ENV`.
pub fn detect(
    worktree: &Path,
    platform: &str,
    devcontainer_selector: Option<&str>,
    mise_env: Option<&str>,
) -> Option<BuilderImageSpec> {
    let env = envplan::detect_with_mise_env(worktree, mise_env);
    let mut found: Vec<Found> = Vec::new();
    let mut devcontainer_raw: Option<String> = None;

    if env.nix_flake_devshell {
        found.push(Found::file(SourceKind::NixFlake, "flake.nix", true));
    }
    if env.devenv {
        found.push(Found::file(SourceKind::Devenv, "devenv.nix", true));
    }
    if env.nix_classic {
        let name = if worktree.join("shell.nix").exists() {
            "shell.nix"
        } else {
            "default.nix"
        };
        found.push(Found::file(SourceKind::NixClassic, name, true));
    }

    if env.devcontainer {
        let selection = devcontainer_select::select_and_parse(worktree, devcontainer_selector);
        match (selection.selected, selection.raw_content) {
            (Some(path), Some(raw)) => {
                found.push(Found {
                    source: BuilderSource {
                        kind: SourceKind::Devcontainer,
                        path: Some(devcontainer_select::relative_path(worktree, &path)),
                    },
                    usable: true,
                });
                devcontainer_raw = Some(raw);
            }
            _ => {
                let path = devcontainer_select::candidates(worktree)
                    .first()
                    .map(|p| devcontainer_select::relative_path(worktree, p));
                found.push(Found {
                    source: BuilderSource {
                        kind: SourceKind::Devcontainer,
                        path,
                    },
                    usable: false,
                });
            }
        }
    }

    if worktree.join("Dockerfile").exists() {
        found.push(Found::file(SourceKind::Dockerfile, "Dockerfile", true));
    }
    if let Some(name) = COMPOSE_FILES
        .iter()
        .find(|name| worktree.join(name).exists())
    {
        found.push(Found::file(SourceKind::Compose, name, true));
    }

    if env.tool_versions {
        found.push(Found::pins(SourceKind::ToolchainPins));
    }
    if !env.languages.is_empty() {
        found.push(Found::pins(SourceKind::Synthesized));
    }

    let idx = found.iter().position(|f| f.usable)?;
    let chosen = found.remove(idx).source;
    let also_found = found.into_iter().map(|f| f.source).collect();

    let digest = source_digest(worktree, &chosen, &env, devcontainer_raw.as_deref());
    let image_key = image_key(platform, &chosen, &digest);
    let dockerfile_tag = match (chosen.kind, &chosen.path) {
        (SourceKind::Dockerfile, Some(path)) => Some(dockerfile_tag(worktree, path, &digest)),
        _ => None,
    };

    Some(BuilderImageSpec {
        source: chosen,
        also_found,
        platform: platform.to_string(),
        image_key,
        dockerfile_tag,
    })
}

fn source_digest(
    worktree: &Path,
    source: &BuilderSource,
    env: &EnvRequirements,
    devcontainer_raw: Option<&str>,
) -> String {
    let root = std::fs::canonicalize(worktree)
        .ok()
        .and_then(|path| crate::fsperm::open_rooted_dir(&path).ok());
    let input_digest = |name: &str| -> Option<String> {
        root.as_ref()
            .and_then(|root| input_digest_anchored(root, name))
    };
    let required_digest = |name: &str| -> String {
        root.as_ref().map_or_else(
            || format!("unreadable:{:?}", std::io::ErrorKind::NotFound),
            |root| file_digest_anchored(root, name),
        )
    };
    match source.kind {
        SourceKind::Devcontainer => match devcontainer_raw {
            Some(raw) => sha256_hex(raw.as_bytes()),
            None => "missing".to_string(),
        },
        SourceKind::Synthesized => {
            let mut hasher = Sha256::new();
            let mut langs: Vec<String> = env.languages.iter().map(|l| format!("{l:?}")).collect();
            langs.sort();
            hash_field(&mut hasher, langs.join(",").as_bytes());
            for name in SYNTHESIZED_INPUTS {
                if let Some(digest) = input_digest(name) {
                    hash_field(&mut hasher, name.as_bytes());
                    hash_field(&mut hasher, digest.as_bytes());
                }
            }
            crate::util::hex_lower(hasher.finalize())
        }
        SourceKind::ToolchainPins => {
            let mut hasher = Sha256::new();
            for name in env.toolchain_files.all_files() {
                hash_field(&mut hasher, name.as_bytes());
                hash_field(&mut hasher, required_digest(&name).as_bytes());
            }
            crate::util::hex_lower(hasher.finalize())
        }
        SourceKind::NixFlake | SourceKind::Devenv => {
            // `nix flake update` / `devenv update` rewrite only the lockfile,
            // so the pinned inputs must move the key along with the entry file.
            let mut hasher = Sha256::new();
            if let Some(path) = &source.path {
                let path = path.to_string_lossy();
                hash_field(&mut hasher, required_digest(path.as_ref()).as_bytes());
            }
            let inputs: &[&str] = match source.kind {
                SourceKind::NixFlake => &NIX_FLAKE_INPUTS,
                _ => &DEVENV_INPUTS,
            };
            for name in inputs {
                if let Some(digest) = input_digest(name) {
                    hash_field(&mut hasher, name.as_bytes());
                    hash_field(&mut hasher, digest.as_bytes());
                }
            }
            crate::util::hex_lower(hasher.finalize())
        }
        _ => match &source.path {
            Some(path) => required_digest(path.to_string_lossy().as_ref()),
            None => String::new(),
        },
    }
}

/// Open the parent directory of a worktree-relative input from a held root
/// handle, refusing any symlink or non-directory ancestor.
fn open_parent_anchored<'a>(
    root: &crate::fsperm::RootedDir,
    relative: &'a str,
) -> Option<(crate::fsperm::RootedDir, &'a str)> {
    open_parent_anchored_after(root, relative, || {})
}

fn open_parent_anchored_after<'a>(
    root: &crate::fsperm::RootedDir,
    relative: &'a str,
    after_ancestors: impl FnOnce(),
) -> Option<(crate::fsperm::RootedDir, &'a str)> {
    let mut components = Path::new(relative).components().peekable();
    let mut current = root.try_clone().ok()?;
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            return None;
        };
        let part = part.to_str()?;
        if components.peek().is_none() {
            after_ancestors();
            return Some((current, part));
        }
        current = current.open_child_dir(part).ok()??;
    }
    None
}

/// Digest a worktree-relative input from a held root handle. A missing input
/// or ancestor is `None`; a present leaf, including a final symlink, is hashed
/// without following that leaf. An unreadable file is encoded by its error
/// kind, so the key still changes when it becomes readable.
fn input_digest_anchored(root: &crate::fsperm::RootedDir, relative: &str) -> Option<String> {
    input_digest_anchored_after_open(root, relative, || {})
}

fn input_digest_anchored_after_open(
    root: &crate::fsperm::RootedDir,
    relative: &str,
    after_ancestors: impl FnOnce(),
) -> Option<String> {
    let (dir, leaf) = open_parent_anchored_after(root, relative, after_ancestors)?;
    let metadata = dir.metadata_nofollow(leaf).ok()??;
    if metadata.file_type().is_symlink() {
        return Some(format!("unreadable:{:?}", std::io::ErrorKind::InvalidInput));
    }
    Some(match dir.open_regular_nofollow(leaf) {
        Ok(file) => digest_file(file),
        Err(error) => format!("unreadable:{:?}", error.kind()),
    })
}

/// Digest an always-named worktree-relative input from a held root handle.
/// Missing or unreachable entries digest as unreadable, like the path-based
/// hash did, while symlink ancestors are refused instead of followed.
fn file_digest_anchored(root: &crate::fsperm::RootedDir, relative: &str) -> String {
    let Some((dir, leaf)) = open_parent_anchored(root, relative) else {
        return format!("unreadable:{:?}", std::io::ErrorKind::NotFound);
    };
    match dir.metadata_nofollow(leaf) {
        Ok(Some(metadata)) if metadata.file_type().is_symlink() => {
            format!("unreadable:{:?}", std::io::ErrorKind::InvalidInput)
        }
        Ok(Some(_)) => match dir.open_regular_nofollow(leaf) {
            Ok(file) => digest_file(file),
            Err(error) => format!("unreadable:{:?}", error.kind()),
        },
        Ok(None) => format!("unreadable:{:?}", std::io::ErrorKind::NotFound),
        Err(error) => format!("unreadable:{:?}", error.kind()),
    }
}

fn digest_file(mut file: std::fs::File) -> String {
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return crate::util::hex_lower(hasher.finalize()),
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) => return format!("unreadable:{:?}", error.kind()),
        }
    }
}

fn image_key(platform: &str, source: &BuilderSource, digest: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"thegn.builder-image.v1\0");
    hasher.update(RECIPE_VERSION.to_be_bytes());
    hash_field(&mut hasher, platform.as_bytes());
    hash_field(&mut hasher, source.kind.tag().as_bytes());
    let path = source
        .path
        .as_deref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    hash_field(&mut hasher, path.as_bytes());
    hash_field(&mut hasher, digest.as_bytes());
    crate::util::hex_lower(hasher.finalize())
}

fn dockerfile_tag(worktree: &Path, path: &Path, digest: &str) -> String {
    let basename = worktree
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("img");
    let build = SandboxBuild {
        dockerfile: worktree.join(path).display().to_string(),
        context: worktree.display().to_string(),
        args: BTreeMap::new(),
        target: None,
    };
    // A context digest that exceeds its bounds (or fails) leaves the tag to
    // cover the Dockerfile only, which `content_tag` documents as valid.
    sandbox_build::content_tag(
        basename,
        &build,
        Some(digest),
        sandbox_build::context_sha256(worktree).ok().as_deref(),
    )
}

fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    crate::util::hex_lower(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATFORM: &str = "linux/amd64";

    fn write(root: &Path, name: &str, body: &str) {
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn file(kind: SourceKind, name: &str) -> BuilderSource {
        BuilderSource {
            kind,
            path: Some(PathBuf::from(name)),
        }
    }

    fn detect_root(root: &Path) -> Option<BuilderImageSpec> {
        detect(root, PLATFORM, None, None)
    }

    fn also_kinds(spec: &BuilderImageSpec) -> Vec<SourceKind> {
        spec.also_found.iter().map(|s| s.kind).collect()
    }

    #[test]
    fn nix_flake_devshell_outranks_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "flake.nix",
            "{ outputs = { self }: { devShells.default = {}; }; }",
        );
        write(dir.path(), "Dockerfile", "FROM scratch\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(spec.source, file(SourceKind::NixFlake, "flake.nix"));
        assert_eq!(also_kinds(&spec), vec![SourceKind::Dockerfile]);
        assert_eq!(spec.dockerfile_tag, None);
    }

    #[test]
    fn devenv_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "devenv.nix", "{ pkgs, ... }: { }\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(spec.source, file(SourceKind::Devenv, "devenv.nix"));
        assert!(spec.also_found.is_empty());
    }

    #[test]
    fn classic_shell_nix_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "shell.nix",
            "{ pkgs ? import <nixpkgs> {} }: pkgs.mkShell {}\n",
        );
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(spec.source, file(SourceKind::NixClassic, "shell.nix"));
    }

    #[test]
    fn devcontainer_outranks_dockerfile() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            ".devcontainer/devcontainer.json",
            r#"{"image": "alpine:3"}"#,
        );
        write(dir.path(), "Dockerfile", "FROM scratch\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(
            spec.source,
            file(SourceKind::Devcontainer, ".devcontainer/devcontainer.json")
        );
        assert_eq!(also_kinds(&spec), vec![SourceKind::Dockerfile]);
    }

    #[test]
    fn ambiguous_devcontainer_is_reported_and_skipped() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            ".devcontainer/a/devcontainer.json",
            r#"{"image": "alpine:3"}"#,
        );
        write(
            dir.path(),
            ".devcontainer/b/devcontainer.json",
            r#"{"image": "debian:12"}"#,
        );
        write(dir.path(), "Dockerfile", "FROM scratch\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(spec.source, file(SourceKind::Dockerfile, "Dockerfile"));
        assert_eq!(also_kinds(&spec), vec![SourceKind::Devcontainer]);
    }

    #[test]
    fn dockerfile_is_detected_with_a_local_tag() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Dockerfile", "FROM scratch\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(spec.source, file(SourceKind::Dockerfile, "Dockerfile"));
        assert!(
            spec.dockerfile_tag
                .as_deref()
                .is_some_and(|tag| tag.starts_with("thegn-dc-"))
        );
    }

    #[test]
    fn compose_is_detected_and_dockerfile_is_reported_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "compose.yaml", "services: {}\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(spec.source, file(SourceKind::Compose, "compose.yaml"));
        assert!(spec.also_found.is_empty());

        write(dir.path(), "Dockerfile", "FROM scratch\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(spec.source, file(SourceKind::Dockerfile, "Dockerfile"));
        assert_eq!(also_kinds(&spec), vec![SourceKind::Compose]);
    }

    #[test]
    fn toolchain_pins_outrank_synthesized_flake() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), ".tool-versions", "rust 1.80.0\n");
        write(dir.path(), "Cargo.toml", "[package]\nname = \"x\"\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(
            spec.source,
            BuilderSource {
                kind: SourceKind::ToolchainPins,
                path: None
            }
        );
        assert_eq!(also_kinds(&spec), vec![SourceKind::Synthesized]);
    }

    #[test]
    fn language_manifest_synthesizes_a_flake() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Cargo.toml", "[package]\nname = \"x\"\n");
        let spec = detect_root(dir.path()).unwrap();
        assert_eq!(
            spec.source,
            BuilderSource {
                kind: SourceKind::Synthesized,
                path: None
            }
        );
        assert!(spec.also_found.is_empty());
    }

    #[test]
    fn synthesized_key_changes_when_manifest_contents_change() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Cargo.toml", "[package]\nname = \"x\"\n");
        let first = detect_root(dir.path()).unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"2\"\n",
        );
        let changed = detect_root(dir.path()).unwrap();
        assert_ne!(first.image_key, changed.image_key);
    }

    #[test]
    fn nix_flake_key_changes_when_flake_lock_changes() {
        // THE-3290: `nix flake update` rewrites only flake.lock; the key must
        // follow it or a stale toolchain image is reused.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "flake.nix",
            "{ outputs = { self }: { devShells.default = {}; }; }",
        );
        let unlocked = detect_root(dir.path()).unwrap();
        write(dir.path(), "flake.lock", r#"{"nodes":{"nixpkgs":"a"}}"#);
        let first = detect_root(dir.path()).unwrap();
        assert_eq!(first.source, file(SourceKind::NixFlake, "flake.nix"));
        assert_ne!(unlocked.image_key, first.image_key);
        write(dir.path(), "flake.lock", r#"{"nodes":{"nixpkgs":"b"}}"#);
        let updated = detect_root(dir.path()).unwrap();
        assert_ne!(first.image_key, updated.image_key);
    }

    #[test]
    fn devenv_key_changes_when_devenv_lock_or_yaml_changes() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "devenv.nix", "{ pkgs, ... }: { }\n");
        write(dir.path(), "devenv.lock", r#"{"nodes":{"nixpkgs":"a"}}"#);
        let first = detect_root(dir.path()).unwrap();
        assert_eq!(first.source, file(SourceKind::Devenv, "devenv.nix"));
        write(dir.path(), "devenv.lock", r#"{"nodes":{"nixpkgs":"b"}}"#);
        let relocked = detect_root(dir.path()).unwrap();
        assert_ne!(first.image_key, relocked.image_key);
        write(dir.path(), "devenv.yaml", "inputs: {}\n");
        let configured = detect_root(dir.path()).unwrap();
        assert_ne!(relocked.image_key, configured.image_key);
        write(dir.path(), "devenv.yaml", "inputs: { devenv: latest }\n");
        let updated = detect_root(dir.path()).unwrap();
        assert_ne!(configured.image_key, updated.image_key);
    }

    #[test]
    fn nix_lockfile_symlink_keys_ignore_target_presence() {
        let flake = tempfile::tempdir().unwrap();
        let devenv = tempfile::tempdir().unwrap();
        let targets = tempfile::tempdir().unwrap();
        write(
            flake.path(),
            "flake.nix",
            "{ outputs = { self }: { devShells.default = {}; }; }",
        );
        write(devenv.path(), "devenv.nix", "{ pkgs, ... }: { }\n");
        if !crate::testenv::symlink_file(
            &targets.path().join("flake-target"),
            &flake.path().join("flake.lock"),
        )
        .unwrap()
        {
            return; // no unprivileged symlinks on this platform
        }
        assert!(
            crate::testenv::symlink_file(
                &targets.path().join("devenv-lock-target"),
                &devenv.path().join("devenv.lock"),
            )
            .unwrap()
        );
        assert!(
            crate::testenv::symlink_file(
                &targets.path().join("devenv-yaml-target"),
                &devenv.path().join("devenv.yaml"),
            )
            .unwrap()
        );

        let dangling_flake = detect_root(flake.path()).unwrap();
        let dangling_devenv = detect_root(devenv.path()).unwrap();
        write(targets.path(), "flake-target", "flake lock bytes");
        write(targets.path(), "devenv-lock-target", "devenv lock bytes");
        write(targets.path(), "devenv-yaml-target", "devenv yaml bytes");
        let targets_present_flake = detect_root(flake.path()).unwrap();
        let targets_present_devenv = detect_root(devenv.path()).unwrap();
        assert_eq!(dangling_flake.image_key, targets_present_flake.image_key);
        assert_eq!(dangling_devenv.image_key, targets_present_devenv.image_key);

        std::fs::remove_file(targets.path().join("flake-target")).unwrap();
        std::fs::remove_file(targets.path().join("devenv-lock-target")).unwrap();
        std::fs::remove_file(targets.path().join("devenv-yaml-target")).unwrap();
        let targets_removed_flake = detect_root(flake.path()).unwrap();
        let targets_removed_devenv = detect_root(devenv.path()).unwrap();
        assert_eq!(dangling_flake.image_key, targets_removed_flake.image_key);
        assert_eq!(dangling_devenv.image_key, targets_removed_devenv.image_key);
    }

    #[test]
    fn synthesized_key_ignores_target_through_symlinked_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(dir.path(), "Cargo.toml", "[package]\nname = \"demo\"\n");
        write(outside.path(), "build.properties", "sbt.version=1.0.0\n");
        if !crate::testenv::symlink_file(outside.path(), &dir.path().join("project")).unwrap() {
            return; // no unprivileged symlinks on this platform
        }
        let first = detect_root(dir.path()).unwrap();
        assert_eq!(first.source.kind, SourceKind::Synthesized);
        write(outside.path(), "build.properties", "sbt.version=2.0.0\n");
        let second = detect_root(dir.path()).unwrap();
        assert_eq!(first.image_key, second.image_key);
    }

    #[test]
    fn synthesized_input_hashes_through_held_parent_after_swap() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "project/build.properties",
            "sbt.version=1.0.0\n",
        );
        write(outside.path(), "build.properties", "sbt.version=2.0.0\n");
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let rooted = crate::fsperm::open_rooted_dir(&root).unwrap();
        let digest = input_digest_anchored_after_open(&rooted, "project/build.properties", || {
            std::fs::rename(root.join("project"), root.join("moved-project")).unwrap();
            assert!(crate::testenv::symlink_file(outside.path(), &root.join("project")).unwrap());
        });
        assert_eq!(digest, Some(sha256_hex(b"sbt.version=1.0.0\n")));
    }

    #[test]
    fn classic_nix_key_ignores_flake_lock() {
        // NixClassic does not read flake.lock, so it must not move the key.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "shell.nix",
            "{ pkgs ? import <nixpkgs> {} }: pkgs.mkShell {}\n",
        );
        let first = detect_root(dir.path()).unwrap();
        assert_eq!(first.source, file(SourceKind::NixClassic, "shell.nix"));
        write(dir.path(), "flake.lock", "{}");
        let again = detect_root(dir.path()).unwrap();
        assert_eq!(first.image_key, again.image_key);
    }

    #[test]
    fn empty_repo_yields_no_spec() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(detect_root(dir.path()), None);
    }

    #[test]
    fn key_is_stable_and_follows_platform_and_source_bytes() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Dockerfile", "FROM scratch\n");
        let first = detect(dir.path(), PLATFORM, None, None).unwrap();
        let again = detect(dir.path(), PLATFORM, None, None).unwrap();
        assert_eq!(first.image_key, again.image_key);

        let other_platform = detect(dir.path(), "linux/arm64", None, None).unwrap();
        assert_ne!(first.image_key, other_platform.image_key);

        write(dir.path(), "Dockerfile", "FROM alpine\n");
        let edited = detect_root(dir.path()).unwrap();
        assert_ne!(first.image_key, edited.image_key);
        assert_ne!(first.dockerfile_tag, edited.dockerfile_tag);
    }
}
