//! Git-aware capture of a developer's current worktree into verified objects.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
    time::SystemTime,
};

#[cfg(unix)]
use std::{
    ffi::CString,
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
};

use anyhow::{Context, Result, bail, ensure};

use crate::{Digest, Entry, ObjectStore, encode_directory};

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

    /// Writes every verified object in this capture into a content-addressed store.
    pub fn store_into(&self, store: &ObjectStore) -> Result<()> {
        self.verify()?;
        for bytes in self.objects.values() {
            store.put(bytes)?;
        }
        Ok(())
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
///
/// `git` builds the `git -C <dir>` command this crate runs; the caller supplies it
/// (e.g. `thegn_core::util::git_cmd`) so repo-targeting env is scrubbed there.
pub fn capture_worktree(
    _worktree: &Path,
    _policy: &CapturePolicy,
    _git: &dyn Fn(&Path) -> Command,
) -> Result<CapturedRoot> {
    #[cfg(not(unix))]
    {
        bail!("workspace capture requires a supported protected filesystem view");
    }
    #[cfg(unix)]
    {
        validate_policy(_policy)?;
        let worktree = fs::canonicalize(_worktree).context("resolve worktree")?;
        #[cfg(unix)]
        let root = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&worktree)
                .context("open worktree root")?
        };
        #[cfg(unix)]
        let root_signature = Signature::new(&root.metadata()?);
        let before_inventory = git_paths(&worktree, _git)?;
        let before_paths = &before_inventory.paths;
        #[cfg(unix)]
        ensure!(
            root_signature == Signature::new(&fs::metadata(&worktree)?),
            "worktree root changed before capture"
        );
        let directory_view = directory_signatures(&worktree, before_paths)?;
        let mut files = BTreeMap::<PathBuf, Captured>::new();
        let mut absent = BTreeSet::new();
        let mut stamps = BTreeMap::new();

        for relative in before_paths {
            if excluded(relative, _policy) {
                continue;
            }
            ensure!(
                !before_inventory.gitlinks.contains(relative),
                "gitlinks are unsupported workspace inputs: {}",
                relative.display()
            );
            let stamp = match workspace_stamp(
                &worktree,
                relative,
                #[cfg(unix)]
                &root,
            ) {
                Ok(stamp) => Some(stamp),
                Err(error) if is_absent(&error) => None,
                Err(error) => {
                    return Err(error).with_context(|| format!("stat {}", relative.display()));
                }
            };
            stamps.insert(relative.clone(), stamp);
        }

        for relative in before_paths {
            if excluded(relative, _policy) {
                continue;
            }
            if !ensure_directory_ancestry(&worktree, relative)? {
                absent.insert(relative.clone());
                continue;
            }
            if stamps.get(relative).is_some_and(Option::is_none) {
                absent.insert(relative.clone());
                continue;
            }
            let input = match workspace_input(
                &worktree,
                relative,
                #[cfg(unix)]
                &root,
            ) {
                Ok(input) => input,
                Err(error) if is_absent(&error) => {
                    // A tracked path absent from the worktree is a deletion,
                    // including one whose parent directory became a file.
                    absent.insert(relative.clone());
                    continue;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("stat {}", relative.display()));
                }
            };
            ensure!(
                stamps
                    .get(relative)
                    .is_some_and(|stamp| stamp.as_ref().is_some_and(|stamp| stamp.matches(&input))),
                "input changed before its payload was read: {}",
                relative.display()
            );
            files.insert(relative.clone(), input);
        }

        let links = files
            .iter()
            .filter_map(|(path, input)| match input {
                Captured::Symlink { target, .. } => Some((path.clone(), target.clone())),
                Captured::File { .. } => None,
            })
            .collect::<BTreeMap<_, _>>();
        let captured_paths = files.keys().cloned().collect::<BTreeSet<_>>();
        for (link, target) in &links {
            ensure!(
                safe_link(&worktree, link, target, _policy, &links, &captured_paths),
                "unsafe symlink target: {}",
                link.display()
            );
        }

        ensure!(
            before_inventory == git_paths(&worktree, _git)?,
            "workspace path inventory changed while capturing"
        );
        ensure!(
            directory_view == directory_signatures(&worktree, before_paths)?,
            "workspace directory membership changed while capturing"
        );
        #[cfg(unix)]
        ensure!(
            root_signature == Signature::new(&fs::metadata(&worktree)?),
            "worktree root changed while capturing"
        );
        for (relative, captured) in &files {
            ensure!(
                captured.still_matches(
                    &worktree,
                    relative,
                    #[cfg(unix)]
                    &root
                )?,
                "input changed before capture completed: {}",
                relative.display()
            );
        }
        for relative in absent {
            ensure!(
                workspace_input(
                    &worktree,
                    &relative,
                    #[cfg(unix)]
                    &root
                )
                .is_err_and(|e| is_absent(&e)),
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
}
fn is_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn ensure_directory_ancestry(worktree: &Path, relative: &Path) -> Result<bool> {
    let Some(parent) = relative.parent() else {
        return Ok(true);
    };
    let mut prefix = PathBuf::new();
    for component in parent.components() {
        match component {
            Component::Normal(name) => prefix.push(name),
            Component::CurDir => continue,
            _ => bail!("invalid worktree path: {}", relative.display()),
        }
        let path = worktree.join(&prefix);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!(
                    "refusing to capture through symlinked directory: {}",
                    prefix.display()
                );
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(error) if is_absent(&error) => return Ok(false),
            Err(error) => {
                return Err(error).with_context(|| format!("stat {}", prefix.display()));
            }
        }
    }
    Ok(true)
}

#[cfg(unix)]
fn directory_signatures(
    worktree: &Path,
    paths: &[PathBuf],
) -> Result<BTreeMap<PathBuf, Signature>> {
    let mut directories = BTreeSet::from([PathBuf::new()]);
    for path in paths {
        let mut parent = path.parent();
        while let Some(directory) = parent {
            directories.insert(directory.to_path_buf());
            if directory.as_os_str().is_empty() {
                break;
            }
            parent = directory.parent();
        }
    }
    let mut signatures = BTreeMap::new();
    for relative in directories {
        let path = if relative.as_os_str().is_empty() {
            worktree.to_path_buf()
        } else {
            worktree.join(&relative)
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if is_absent(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_dir() && !metadata.file_type().is_symlink() {
            // A stable file replacing a tracked directory hides its
            // descendants; their paths are classified as deletions.
            continue;
        }
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "workspace ancestry is not a directory: {}",
            relative.display()
        );
        signatures.insert(relative, Signature::new(&metadata));
    }
    Ok(signatures)
}

fn unsupported_kind(metadata: &fs::Metadata) -> std::io::Error {
    std::io::Error::new(
        if metadata.is_dir() {
            std::io::ErrorKind::NotADirectory
        } else {
            std::io::ErrorKind::InvalidData
        },
        "unsupported workspace input kind",
    )
}
fn validate_policy(policy: &CapturePolicy) -> Result<()> {
    for excluded in &policy.excluded {
        ensure!(
            !excluded.as_os_str().is_empty() && !excluded.is_absolute(),
            "capture exclusions must be non-empty relative paths"
        );
        ensure!(
            excluded
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir)),
            "capture exclusions cannot escape the worktree"
        );
    }
    Ok(())
}

enum Captured {
    File {
        bytes: Vec<u8>,
        executable: bool,
        signature: Signature,
    },
    Symlink {
        target: String,
    },
}

enum InputStamp {
    File {
        signature: Signature,
        executable: bool,
    },
    Symlink(String),
}

impl InputStamp {
    fn matches(&self, input: &Captured) -> bool {
        match (self, input) {
            (
                Self::File {
                    signature,
                    executable,
                },
                Captured::File {
                    signature: current,
                    executable: current_executable,
                    ..
                },
            ) => signature == current && executable == current_executable,
            (Self::Symlink(target), Captured::Symlink { target: current }) => target == current,
            _ => false,
        }
    }
}

#[cfg(unix)]
fn workspace_stamp(_worktree: &Path, relative: &Path, root: &File) -> std::io::Result<InputStamp> {
    let (parent, name) = open_parent(root, relative)?;
    if let Some(target) = read_link_at(&parent, &name)? {
        return Ok(InputStamp::Symlink(target));
    }
    let descriptor = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(descriptor) };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(unsupported_kind(&metadata));
    }
    Ok(InputStamp::File {
        signature: Signature::new(&metadata),
        executable: executable(&metadata),
    })
}

#[cfg(not(unix))]
fn workspace_stamp(worktree: &Path, relative: &Path) -> std::io::Result<InputStamp> {
    let path = worktree.join(relative);
    let metadata = fs::symlink_metadata(&path)?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(path)?
            .into_os_string()
            .into_string()
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 symlink target")
            })?;
        Ok(InputStamp::Symlink(target))
    } else if metadata.is_file() {
        Ok(InputStamp::File {
            signature: Signature::new(&metadata),
            executable: executable(&metadata),
        })
    } else {
        Err(unsupported_kind(&metadata))
    }
}

impl Captured {
    fn still_matches(
        &self,
        worktree: &Path,
        relative: &Path,
        #[cfg(unix)] root: &File,
    ) -> Result<bool> {
        let current = workspace_input(
            worktree,
            relative,
            #[cfg(unix)]
            root,
        )?;
        Ok(match (self, current) {
            (
                Self::File {
                    bytes,
                    executable,
                    signature,
                },
                Self::File {
                    bytes: current_bytes,
                    executable: current_executable,
                    signature: current_signature,
                },
            ) => {
                signature == &current_signature
                    && executable == &current_executable
                    && bytes == &current_bytes
            }
            (Self::Symlink { target }, Self::Symlink { target: current }) => target == &current,
            _ => false,
        })
    }
}

#[cfg(unix)]
fn workspace_input(_worktree: &Path, relative: &Path, root: &File) -> std::io::Result<Captured> {
    let (parent, name) = open_parent(root, relative)?;
    if let Some(target) = read_link_at(&parent, &name)? {
        return Ok(Captured::Symlink { target });
    }

    let descriptor = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(descriptor) };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(unsupported_kind(&metadata));
    }
    let signature = Signature::new(&metadata);
    let executable = executable(&metadata);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if signature != Signature::new(&after) {
        return Err(std::io::Error::other("file changed while capturing"));
    }
    Ok(Captured::File {
        bytes,
        executable,
        signature,
    })
}

#[cfg(unix)]
fn read_link_at(parent: &File, name: &CString) -> std::io::Result<Option<String>> {
    use std::os::unix::ffi::OsStringExt;

    let mut buffer = vec![0_u8; 256];
    loop {
        let length = unsafe {
            libc::readlinkat(
                parent.as_raw_fd(),
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if length >= 0 {
            let length = length as usize;
            if length < buffer.len() {
                buffer.truncate(length);
                let target = std::ffi::OsString::from_vec(buffer);
                let target = target.into_string().map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 symlink target")
                })?;
                return Ok(Some(target));
            }
            if buffer.len() >= 4096 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "symlink target exceeds capture limit",
                ));
            }
            buffer.resize((buffer.len() * 2).min(4096), 0);
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINVAL) {
            return Ok(None);
        }
        return Err(error);
    }
}

#[cfg(unix)]
fn open_parent(root: &File, relative: &Path) -> std::io::Result<(File, CString)> {
    let mut components = relative.components().peekable();
    let mut current = root.try_clone()?;
    let mut leaf = None;
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "workspace path is not relative and normalized",
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in workspace path")
        })?;
        if components.peek().is_none() {
            leaf = Some(name);
            break;
        }
        if read_link_at(&current, &name)?.is_some() {
            return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
        }
        let descriptor = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if descriptor < 0 {
            let error = std::io::Error::last_os_error();
            if read_link_at(&current, &name)?.is_some() {
                return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
            }
            return Err(error);
        }
        current = unsafe { File::from_raw_fd(descriptor) };
    }
    leaf.map(|name| (current, name)).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty workspace path")
    })
}

#[cfg(not(unix))]
fn workspace_input(worktree: &Path, relative: &Path) -> std::io::Result<Captured> {
    let path = worktree.join(relative);
    let metadata = fs::symlink_metadata(&path)?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(path)?
            .into_os_string()
            .into_string()
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 symlink target")
            })?;
        Ok(Captured::Symlink { target })
    } else if metadata.is_file() {
        Ok(Captured::File {
            bytes: fs::read(path)?,
            executable: executable(&metadata),
            signature: Signature::new(&metadata),
        })
    } else {
        Err(unsupported_kind(&metadata))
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
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Signature {
    fn new(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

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
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct GitInventory {
    paths: Vec<PathBuf>,
    gitlinks: BTreeSet<PathBuf>,
}

fn git_paths(root: &Path, git: &dyn Fn(&Path) -> Command) -> Result<GitInventory> {
    let output = git(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()
        .context("run git ls-files")?;
    ensure!(
        output.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let paths = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            let path = std::str::from_utf8(path).context("non-UTF-8 worktree path")?;
            Ok(PathBuf::from(path))
        })
        .collect::<Result<Vec<_>>>()?;
    let staged = git(root)
        .args(["ls-files", "--stage", "-z"])
        .output()
        .context("run git ls-files --stage")?;
    ensure!(
        staged.status.success(),
        "git ls-files --stage failed: {}",
        String::from_utf8_lossy(&staged.stderr)
    );
    let mut gitlinks = BTreeSet::new();
    for record in staged
        .stdout
        .split(|byte| *byte == 0)
        .filter(|r| !r.is_empty())
    {
        let Some(separator) = record.iter().position(|byte| *byte == b'\t') else {
            bail!("malformed git index inventory entry");
        };
        let (header, tail) = record.split_at(separator);
        let path = &tail[1..];
        if header.starts_with(b"160000 ") {
            gitlinks.insert(PathBuf::from(
                std::str::from_utf8(path).context("non-UTF-8 gitlink path")?,
            ));
        }
    }
    Ok(GitInventory { paths, gitlinks })
}

fn excluded(path: &Path, policy: &CapturePolicy) -> bool {
    let components = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    const SECRET_PATHS: &[&[&str]] = &[
        &[".config", "git", "credentials"],
        &[".config", "hub"],
        &[".config", "glab-cli"],
        &[".config", "doctl"],
        &[".config", "hcloud"],
        &[".config", "op"],
        &[".config", "sops"],
        &[".config", "age"],
        &[".config", "rclone"],
        &[".cargo", "credentials"],
        &[".cargo", "credentials.toml"],
        &[".terraform.d"],
        &[".password-store"],
        &[".vault-token"],
        &[".local", "share", "keyrings"],
        &[".local", "share", "atuin"],
        &[".local", "share", "thegn"],
        &[".local", "state", "thegn"],
        &[".mozilla"],
        &[".config", "google-chrome"],
        &[".config", "chromium"],
        &[".config", "BraveSoftware"],
    ];
    components.iter().any(|value| {
        value == ".git"
            || value == ".ssh"
            || value == ".claude"
            || value == ".claude-profiles"
            || value == ".codex"
            || value == ".gemini"
            || value == ".env"
            || value.starts_with(".env")
            || matches!(
                value.as_str(),
                ".netrc"
                    | ".git-credentials"
                    | ".npmrc"
                    | ".pypirc"
                    | ".aws"
                    | ".azure"
                    | ".kube"
                    | ".docker"
                    | ".secrets"
                    | ".gnupg"
                    | "credentials"
                    | "credentials.json"
                    | "credentials.toml"
                    | "credentials.tfrc.json"
                    | "id_rsa"
                    | "id_ed25519"
            )
    }) || SECRET_PATHS.iter().any(|pattern| {
        components.windows(pattern.len()).any(|window| {
            window
                .iter()
                .map(String::as_str)
                .eq(pattern.iter().copied())
        })
    }) || components.windows(2).any(|pair| {
        (pair[0] == ".config" && matches!(pair[1].as_str(), "gh" | "gcloud" | "containers"))
            || (pair[0] == ".gnupg" && pair[1] == "private-keys-v1.d")
    }) || policy.excluded.iter().any(|excluded| {
        excluded == Path::new(".") || path == excluded || path.starts_with(excluded)
    })
}

fn safe_link(
    _worktree: &Path,
    link: &Path,
    target: &str,
    policy: &CapturePolicy,
    links: &BTreeMap<PathBuf, String>,
    captured_paths: &BTreeSet<PathBuf>,
) -> bool {
    fn push_components(queue: &mut VecDeque<std::ffi::OsString>, path: &Path) -> bool {
        for component in path.components() {
            match component {
                Component::CurDir | Component::Normal(_) | Component::ParentDir => {
                    queue.push_back(component.as_os_str().to_owned());
                }
                Component::Prefix(_) | Component::RootDir => return false,
            }
        }
        true
    }

    let target_path = Path::new(target);
    if target_path.is_absolute() {
        return false;
    }
    let mut requires_directory = target.ends_with('/') || target.ends_with("/.") || target == ".";
    let Some(parent) = link.parent() else {
        return false;
    };
    let mut resolved = parent.to_path_buf();
    let mut pending = VecDeque::new();
    if !push_components(&mut pending, target_path) {
        return false;
    }

    // Follow links in any target prefix as the host filesystem would. The hop
    // bound rejects cycles and mirrors the usual filesystem symlink limit.
    let mut hops = 0;
    while let Some(component) = pending.pop_front() {
        if component == "." {
            if !captured_directory(&resolved, captured_paths) {
                return false;
            }
            continue;
        }
        if component == ".." {
            if !captured_directory(&resolved, captured_paths) {
                return false;
            }
            if !resolved.pop() {
                return false;
            }
            continue;
        }
        if !captured_directory(&resolved, captured_paths) {
            return false;
        }
        resolved.push(component);
        if excluded(&resolved, policy) {
            return false;
        }
        if let Some(link_target) = links.get(&resolved) {
            hops += 1;
            if hops > 40 {
                return false;
            }
            resolved.pop();
            let mut target_components = VecDeque::new();
            if !push_components(&mut target_components, Path::new(link_target)) {
                return false;
            }
            if target_components.is_empty() {
                return false;
            }
            if pending.is_empty()
                && (link_target.ends_with('/') || link_target.ends_with("/.") || link_target == ".")
            {
                requires_directory = true;
            }
            target_components.append(&mut pending);
            pending = target_components;
        } else if captured_paths.contains(&resolved) {
            // A captured regular file cannot be traversed as a directory, even
            // if a later lexical `..` would otherwise make the final path safe.
            if !pending.is_empty() || requires_directory {
                return false;
            }
        } else if !captured_directory(&resolved, captured_paths) {
            return false;
        }
    }
    // Final directories are implicit in the captured tree.
    if resolved.as_os_str().is_empty() || captured_directory(&resolved, captured_paths) {
        return true;
    }
    captured_paths.contains(&resolved) && !links.contains_key(&resolved) && !requires_directory
}

fn captured_directory(path: &Path, captured_paths: &BTreeSet<PathBuf>) -> bool {
    path.as_os_str().is_empty()
        || (!captured_paths.contains(path)
            && captured_paths
                .iter()
                .any(|captured| captured.starts_with(path)))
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

#[cfg(test)]
mod tests {
    use super::{CapturePolicy, CapturedRoot, safe_link};
    use crate::{Digest, Entry, ObjectStore, encode_directory};
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        path::{Path, PathBuf},
    };

    #[test]
    fn safe_link_rejects_escape_when_live_directory_replaces_captured_symlink() {
        let worktree = tempfile::tempdir().unwrap();
        fs::create_dir(worktree.path().join("x")).unwrap();
        fs::write(worktree.path().join("payload"), b"captured payload").unwrap();
        let links = BTreeMap::from([
            (PathBuf::from("x"), ".".to_owned()),
            (PathBuf::from("escape"), "x/../payload".to_owned()),
        ]);
        let captured_paths = BTreeSet::from([
            PathBuf::from("escape"),
            PathBuf::from("payload"),
            PathBuf::from("x"),
        ]);
        let policy = CapturePolicy::default();

        assert!(safe_link(
            worktree.path(),
            Path::new("x"),
            ".",
            &policy,
            &links,
            &captured_paths,
        ));
        assert!(!safe_link(
            worktree.path(),
            Path::new("escape"),
            "x/../payload",
            &policy,
            &links,
            &captured_paths,
        ));
    }

    #[test]
    fn store_into_persists_root_and_file_objects() {
        let file_bytes = b"captured file".to_vec();
        let file_digest = Digest::of(&file_bytes);
        let root_bytes = encode_directory(vec![(
            "file.txt".to_owned(),
            Entry::File {
                digest: file_digest.clone(),
                executable: false,
            },
        )])
        .unwrap();
        let root = Digest::of(&root_bytes);
        let captured = CapturedRoot {
            root: root.clone(),
            objects: BTreeMap::from([
                (file_digest.hash().to_owned(), file_bytes.clone()),
                (root.hash().to_owned(), root_bytes.clone()),
            ]),
        };
        let directory = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(directory.path()).unwrap();

        captured.store_into(&store).unwrap();

        assert_eq!(store.read(&file_digest).unwrap(), file_bytes);
        assert_eq!(store.read(&root).unwrap(), root_bytes);
    }
}
