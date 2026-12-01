//! Git-aware capture of a developer's current worktree into verified objects.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
    time::SystemTime,
};

use anyhow::{Context, Result, bail, ensure};

use crate::{Digest, Entry, encode_directory};

/// Additional workspace-relative paths omitted from a capture.
#[derive(Debug, Clone, Default)]
pub struct CapturePolicy {
    pub excluded: Vec<PathBuf>,
}

/// A root and all byte objects needed to reconstruct it.
#[derive(Debug, Clone)]
pub struct CapturedRoot {
    root: Digest,
    objects: BTreeMap<String, Vec<u8>>,
}

impl CapturedRoot {
    pub fn root(&self) -> &Digest {
        &self.root
    }

    pub fn objects(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.objects
    }

    /// Rehash every object and ensure the root object is present and valid.
    pub fn verify(&self) -> Result<()> {
        for (hash, bytes) in &self.objects {
            ensure!(
                Digest::of(bytes).hash() == hash,
                "object digest mismatch: {hash}"
            );
        }
        let root = self
            .objects
            .get(self.root.hash())
            .context("root object is missing")?;
        ensure!(Digest::of(root) == self.root, "root digest mismatch");
        Ok(())
    }
}

/// Capture the current contents of a Git worktree. Changes detected during
/// capture return an error so callers can retry instead of admitting a mixed cut.
pub fn capture_worktree(worktree: &Path, policy: &CapturePolicy) -> Result<CapturedRoot> {
    let worktree = fs::canonicalize(worktree).context("resolve worktree")?;
    let before_paths = git_paths(&worktree)?;
    let mut files = BTreeMap::<PathBuf, Captured>::new();
    let mut absent = BTreeSet::new();

    for relative in &before_paths {
        if excluded(relative, policy) {
            continue;
        }
        let path = worktree.join(relative);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A tracked path absent from the worktree is a deletion.
                absent.insert(relative.clone());
                continue;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("stat {}", relative.display()));
            }
        };
        let signature = Signature::new(&metadata);
        let input = if metadata.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            let after = fs::symlink_metadata(&path)?;
            ensure!(
                signature == Signature::new(&after),
                "symlink changed while capturing: {}",
                relative.display()
            );
            let target = target
                .to_str()
                .context("non-UTF-8 symlink target")?
                .to_owned();
            ensure!(
                safe_link(relative, &target, policy),
                "unsafe symlink target: {}",
                relative.display()
            );
            Captured::Symlink { target, signature }
        } else if metadata.is_file() {
            let bytes = fs::read(&path).with_context(|| format!("read {}", relative.display()))?;
            let after = fs::symlink_metadata(&path)?;
            ensure!(
                signature == Signature::new(&after),
                "file changed while capturing: {}",
                relative.display()
            );
            Captured::File {
                bytes,
                executable: executable(&metadata),
                signature,
            }
        } else {
            bail!("unsupported workspace input kind: {}", relative.display());
        };
        files.insert(relative.clone(), input);
    }

    ensure!(
        before_paths == git_paths(&worktree)?,
        "workspace path inventory changed while capturing"
    );
    for (relative, captured) in &files {
        let path = worktree.join(relative);
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            captured.still_matches(&path, &metadata)?,
            "input changed before capture completed: {}",
            relative.display()
        );
    }
    for relative in absent {
        ensure!(
            fs::symlink_metadata(worktree.join(&relative))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "deleted input reappeared: {}",
            relative.display()
        );
    }
    let mut objects = BTreeMap::new();
    let mut tree = Tree::default();
    for (relative, input) in files {
        tree.insert(&relative, input, &mut objects)?;
    }
    let root_bytes = tree.encode(&mut objects)?;
    let root = Digest::of(&root_bytes);
    objects.insert(root.hash().to_owned(), root_bytes);
    let captured = CapturedRoot { root, objects };
    captured.verify()?;
    Ok(captured)
}

fn normalized_link_target(link: &Path, target: &str) -> Result<PathBuf> {
    let mut resolved = link.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => ensure!(resolved.pop(), "symlink escapes workspace"),
            Component::Normal(value) => resolved.push(value),
            Component::Prefix(_) | Component::RootDir => bail!("absolute symlink target"),
        }
    }
    Ok(resolved)
}

#[derive(Clone)]
enum Captured {
    File {
        bytes: Vec<u8>,
        executable: bool,
        signature: Signature,
    },
    Symlink {
        target: String,
        signature: Signature,
    },
}

impl Captured {
    fn still_matches(&self, path: &Path, metadata: &fs::Metadata) -> Result<bool> {
        match self {
            Self::File {
                bytes, signature, ..
            } => Ok(signature == &Signature::new(metadata)
                && fs::read(path)?.as_slice() == bytes.as_slice()),
            Self::Symlink { target, signature } => Ok(signature == &Signature::new(metadata)
                && fs::read_link(path)?.to_str() == Some(target)),
        }
    }
}

#[derive(Default)]
struct Tree(BTreeMap<String, Node>);

enum Node {
    File(Digest, bool),
    Symlink(String),
    Directory(Tree),
}

impl Tree {
    fn insert(
        &mut self,
        path: &Path,
        input: Captured,
        objects: &mut BTreeMap<String, Vec<u8>>,
    ) -> Result<()> {
        let mut components = path.components();
        let name = components.next().context("empty input path")?;
        let name = name
            .as_os_str()
            .to_str()
            .context("non-UTF-8 input path")?
            .to_owned();
        if let Some(rest) = components.next() {
            let mut tail = PathBuf::from(rest.as_os_str());
            for component in components {
                tail.push(component.as_os_str());
            }
            let node = self
                .0
                .entry(name)
                .or_insert_with(|| Node::Directory(Tree::default()));
            let Node::Directory(child) = node else {
                bail!("file/directory path collision");
            };
            child.insert(&tail, input, objects)
        } else {
            let node = match input {
                Captured::File {
                    bytes, executable, ..
                } => {
                    let digest = Digest::of(&bytes);
                    objects.insert(digest.hash().to_owned(), bytes);
                    Node::File(digest, executable)
                }
                Captured::Symlink { target, .. } => Node::Symlink(target),
            };
            ensure!(
                self.0.insert(name, node).is_none(),
                "duplicate worktree path"
            );
            Ok(())
        }
    }

    fn encode(&self, objects: &mut BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
        let mut entries = Vec::with_capacity(self.0.len());
        for (name, node) in &self.0 {
            let entry = match node {
                Node::File(digest, executable) => Entry::File {
                    digest: digest.clone(),
                    executable: *executable,
                },
                Node::Symlink(target) => Entry::Symlink {
                    target: target.clone(),
                },
                Node::Directory(child) => {
                    let bytes = child.encode(objects)?;
                    let digest = Digest::of(&bytes);
                    objects.insert(digest.hash().to_owned(), bytes);
                    Entry::Directory(digest)
                }
            };
            entries.push((name.clone(), entry));
        }
        encode_directory(entries)
    }
}

#[derive(PartialEq, Eq)]
struct Signature {
    len: u64,
    modified: Option<SystemTime>,
    executable: bool,
    kind: u8,
}

impl Signature {
    fn new(metadata: &fs::Metadata) -> Self {
        let kind = if metadata.file_type().is_symlink() {
            2
        } else if metadata.is_file() {
            1
        } else {
            0
        };
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            executable: executable_mode(metadata),
            kind,
        }
    }
}

fn git_paths(root: &Path) -> Result<Vec<PathBuf>> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(root)
        .output()
        .context("run git ls-files")?;
    ensure!(
        output.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            let path = std::str::from_utf8(path).context("non-UTF-8 worktree path")?;
            Ok(PathBuf::from(path))
        })
        .collect()
}

fn excluded(path: &Path, policy: &CapturePolicy) -> bool {
    path.components().any(|component| {
        let value = component.as_os_str().to_string_lossy();
        value == ".git"
            || value == ".ssh"
            || value == ".claude"
            || value == ".codex"
            || value == ".env"
            || value.starts_with(".env")
            || matches!(
                value.as_ref(),
                ".netrc" | ".npmrc" | ".pypirc" | ".aws" | ".azure"
            )
    }) || policy
        .excluded
        .iter()
        .any(|excluded| path == excluded || path.starts_with(excluded))
}

fn safe_link(link: &Path, target: &str, policy: &CapturePolicy) -> bool {
    let target = Path::new(target);
    if target.is_absolute()
        || target
            .components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return false;
    }
    normalized_link_target(link, target).is_ok_and(|resolved| !excluded(&resolved, policy))
}

#[cfg(unix)]
fn executable_mode(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}
#[cfg(not(unix))]
fn executable_mode(_metadata: &fs::Metadata) -> bool {
    false
}
fn executable(metadata: &fs::Metadata) -> bool {
    executable_mode(metadata)
}
