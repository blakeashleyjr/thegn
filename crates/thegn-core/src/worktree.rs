//! Branch-name generation, base-branch resolution, and worktree add/remove.

use crate::config::{Config, NameScheme, WorktreeMode};
use crate::identity::{BranchRef, BytePart, ExactPath, IdentityError, RepositoryId};
use crate::msg;
use crate::repo;
use crate::util;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_GIT_IDENTITY_OUTPUT: usize = crate::git_run::IDENTITY_STDOUT_CAP;
/// Bound for `git worktree list --porcelain -z`. The listing grows with the
/// number of registered worktrees (~160 bytes each), and real repositories
/// carry thousands, so the single-path identity bound would refuse them all.
/// Still a bounded read: 64 MiB covers hundreds of thousands of worktrees.
const MAX_GIT_WORKTREE_LIST_OUTPUT: usize = crate::git_run::LIST_STDOUT_CAP;
/// `.git` and `commondir` files have their own filesystem read limit, separate
/// from the larger subprocess stdout allowance used for worktree listings.
const MAX_GIT_METADATA_FILE_SIZE: usize = 64 * 1024;
const WORKTREE_MUTATION_LOCK_WAIT: Duration = Duration::from_secs(120);

#[cfg(test)]
thread_local! {
    static WORKTREE_GIT_DEADLINE_OVERRIDE: std::cell::Cell<Option<Duration>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
thread_local! {
    static WORKTREE_DESTRUCTIVE_ATTEMPTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    static WORKTREE_NEXT_DESTRUCTIVE_TIMEOUT: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
}

#[cfg(test)]
thread_local! {
    static WORKTREE_NEXT_BRANCH_PROBE_FAILURE: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
}

#[cfg(test)]
thread_local! {
    static WORKTREE_MUTATION_LOCK_WAIT_OVERRIDE: std::cell::Cell<Option<Duration>> = const {
        std::cell::Cell::new(None)
    };
}

fn worktree_mutation_lock_wait() -> Duration {
    #[cfg(test)]
    if let Some(wait) = WORKTREE_MUTATION_LOCK_WAIT_OVERRIDE.get() {
        return wait;
    }
    WORKTREE_MUTATION_LOCK_WAIT
}

fn worktree_git_deadline() -> Duration {
    #[cfg(test)]
    if let Some(deadline) = WORKTREE_GIT_DEADLINE_OVERRIDE.get() {
        return deadline;
    }
    WORKTREE_MUTATION_LOCK_WAIT
}

fn worktree_list_deadline() -> Duration {
    #[cfg(test)]
    if let Some(deadline) = WORKTREE_GIT_DEADLINE_OVERRIDE.get() {
        return deadline;
    }
    crate::git_run::READ_DEADLINE
}

fn destructive_policy() -> crate::git_run::GitPolicy {
    crate::git_run::GitPolicy {
        deadline: worktree_git_deadline(),
        stdout_cap: MAX_GIT_IDENTITY_OUTPUT,
        stderr_tail: 16 * 1024,
        empty_ok: true,
    }
}

/// Acquire this repository's mutation lock for a multi-step worktree action.
/// Host callers use it to keep ownership checks and registry adoption atomic
/// with core worktree creation, claim and removal.
pub fn acquire_mutation_lock(root: &Path) -> std::io::Result<util::GitLock> {
    util::try_lock_git_mutations_within(root, worktree_mutation_lock_wait())
}

fn worktree_population_command(
    path: &Path,
    admin_dir: &Path,
    target: &str,
) -> std::process::Command {
    let mut command = crate::git_run::fenced_git_cmd(path);
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .arg("--git-dir")
        .arg(admin_dir)
        .arg("--work-tree")
        .arg(path)
        .args([
            "-c",
            "submodule.recurse=false",
            "read-tree",
            "--reset",
            "-u",
        ])
        .arg(target);
    command
}

/// Exact Git metadata for one registered worktree. The paths retain their
/// native bytes and the branch is kept separate from its display label. Git
/// remains authoritative; this is an inspection result, not a claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktreeIdentity {
    common_dir: ExactPath,
    admin_dir: ExactPath,
    registered_path: ExactPath,
    branch: Option<BranchRef>,
    generation: crate::identity::WorktreeGeneration,
}

impl GitWorktreeIdentity {
    /// Exact administrative path bytes used as the stable Git-instance input.
    pub fn admin_id(&self) -> &[u8] {
        self.admin_dir.as_bytes()
    }

    pub fn common_dir(&self) -> &ExactPath {
        &self.common_dir
    }

    pub fn admin_dir(&self) -> &ExactPath {
        &self.admin_dir
    }

    pub fn registered_path(&self) -> &ExactPath {
        &self.registered_path
    }

    pub fn branch(&self) -> Option<&BranchRef> {
        self.branch.as_ref()
    }

    pub fn generation(&self) -> crate::identity::WorktreeGeneration {
        self.generation
    }
}

/// Inspect the one Git worktree registered at `path` without converting
/// porcelain output through UTF-8. A relative or symlink alias is accepted for
/// lookup, but the returned path is Git's exact registered path.
pub fn inspect_registered(root: &Path, path: &Path) -> Result<GitWorktreeIdentity, IdentityError> {
    let inspected_common = repo::canonical_common_dir(root)?;
    let requested = std::fs::canonicalize(path).map_err(|_| IdentityError::GitProbeFailed {
        operation: "canonicalize requested worktree",
    })?;
    let porcelain =
        util::git_stdout_bounded(root, &util::WORKTREE_LIST_Z, MAX_GIT_WORKTREE_LIST_OUTPUT)
            .map_err(|error| {
                tracing::debug!(
                    target: "thegn::worktree",
                    %error,
                    "git identity probe failed"
                );
                IdentityError::GitProbeFailed {
                    operation: "git worktree list --porcelain -z",
                }
            })?;
    let entry = registered_entry(&parse_worktree_identity_records(&porcelain)?, &requested)?;
    let common_dir = repo::canonical_common_dir(entry.path.as_path())?;
    if common_dir != inspected_common {
        return Err(IdentityError::GitProbeFailed {
            operation: "repository changed during worktree inspection",
        });
    }
    let admin_dir = exact_git_path(
        &entry.path,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
        "rev-parse --git-dir",
    )?;
    let stamp_before = util::git_admin_instance_stamp(admin_dir.as_path()).ok_or(
        IdentityError::UnsupportedEncoding {
            kind: "Git admin instance",
        },
    )?;
    let confirmed_common = repo::canonical_common_dir(root)?;
    if confirmed_common != inspected_common {
        return Err(IdentityError::GitProbeFailed {
            operation: "repository registration changed during worktree inspection",
        });
    }
    let confirmed_porcelain =
        util::git_stdout_bounded(root, &util::WORKTREE_LIST_Z, MAX_GIT_WORKTREE_LIST_OUTPUT)
            .map_err(|_| IdentityError::GitProbeFailed {
                operation: "git worktree list --porcelain -z",
            })?;
    let confirmed_entry = registered_entry(
        &parse_worktree_identity_records(&confirmed_porcelain)?,
        &requested,
    )?;
    registration_snapshot_consistent(&entry, &confirmed_entry)?;
    let confirmed_admin = exact_git_path(
        &entry.path,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
        "rev-parse --git-dir",
    )?;
    if confirmed_admin != admin_dir {
        return Err(IdentityError::GitProbeFailed {
            operation: "worktree admin identity changed during inspection",
        });
    }
    let stamp_after = util::git_admin_instance_stamp(admin_dir.as_path()).ok_or(
        IdentityError::UnsupportedEncoding {
            kind: "Git admin instance",
        },
    )?;
    if stamp_after.as_bytes() != stamp_before.as_bytes() {
        return Err(IdentityError::GitProbeFailed {
            operation: "Git admin instance changed during inspection",
        });
    }
    let generation =
        crate::identity::WorktreeGeneration::from_captured_instance_stamp(stamp_after.as_bytes())?;
    Ok(GitWorktreeIdentity {
        common_dir,
        admin_dir,
        registered_path: entry.path,
        branch: entry.branch,
        generation,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeIdentityRecord {
    path: ExactPath,
    branch: Option<BranchRef>,
}

fn registered_entry(
    entries: &[WorktreeIdentityRecord],
    requested: &Path,
) -> Result<WorktreeIdentityRecord, IdentityError> {
    let mut matches = entries.iter().filter(|entry| {
        std::fs::canonicalize(entry.path.as_path())
            .map(|candidate| candidate == requested)
            .unwrap_or(false)
    });
    let entry = matches.next().ok_or(IdentityError::NotRegistered)?;
    if matches.next().is_some() {
        return Err(IdentityError::Ambiguous {
            kind: "Git worktree registration",
        });
    }
    Ok(entry.clone())
}

fn registration_snapshot_consistent(
    before: &WorktreeIdentityRecord,
    after: &WorktreeIdentityRecord,
) -> Result<(), IdentityError> {
    if before != after {
        return Err(IdentityError::GitProbeFailed {
            operation: "worktree branch or registration changed during inspection",
        });
    }
    Ok(())
}

/// [`inspect_registered`] for many paths of ONE repository, at a cost that
/// does not grow with `paths`: the repository's common dir is resolved twice
/// and `git worktree list` runs twice (before and after, for the same snapshot
/// consistency check), whatever the number of paths. Each worktree's admin dir
/// is resolved from its `.git` gitfile and the admin `commondir` file, exactly
/// as Git does, instead of one `git rev-parse` per path.
///
/// Fail closed per path: an entry is `Ok` only under the same conditions
/// [`inspect_registered`] accepts. `Err` for the whole call means the
/// repository itself could not be inspected.
#[cfg(unix)]
pub fn inspect_registered_many(
    root: &Path,
    paths: &[&Path],
) -> Result<Vec<Result<GitWorktreeIdentity, IdentityError>>, IdentityError> {
    struct Pending {
        requested: PathBuf,
        entry: WorktreeIdentityRecord,
        admin_dir: ExactPath,
        stamp: Vec<u8>,
    }

    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let common = repo::canonical_common_dir(root)?;
    let before = registered_index(root)?;
    let pending: Vec<Result<Pending, IdentityError>> = paths
        .iter()
        .map(|path| {
            let requested =
                std::fs::canonicalize(path).map_err(|_| IdentityError::GitProbeFailed {
                    operation: "canonicalize requested worktree",
                })?;
            let entry = indexed_entry(&before, &requested)?;
            let admin_dir = gitfile_admin_dir(&entry.path, &common)?;
            // Only the stamp bytes are kept: holding one handle per path would
            // exhaust descriptors for thousands of worktrees. The stamp covers
            // the creation time, so a recycled inode still changes it.
            let stamp = util::git_admin_instance_stamp(admin_dir.as_path())
                .ok_or(IdentityError::UnsupportedEncoding {
                    kind: "Git admin instance",
                })?
                .as_bytes()
                .to_vec();
            Ok(Pending {
                requested,
                entry,
                admin_dir,
                stamp,
            })
        })
        .collect();
    if repo::canonical_common_dir(root)? != common {
        return Err(IdentityError::GitProbeFailed {
            operation: "repository registration changed during worktree inspection",
        });
    }
    let after = registered_index(root)?;
    Ok(pending
        .into_iter()
        .map(|pending| {
            let pending = pending?;
            let confirmed = indexed_entry(&after, &pending.requested)?;
            registration_snapshot_consistent(&pending.entry, &confirmed)?;
            if gitfile_admin_dir(&pending.entry.path, &common)? != pending.admin_dir {
                return Err(IdentityError::GitProbeFailed {
                    operation: "worktree admin identity changed during inspection",
                });
            }
            let stamp_after = util::git_admin_instance_stamp(pending.admin_dir.as_path()).ok_or(
                IdentityError::UnsupportedEncoding {
                    kind: "Git admin instance",
                },
            )?;
            if stamp_after.as_bytes() != pending.stamp.as_slice() {
                return Err(IdentityError::GitProbeFailed {
                    operation: "Git admin instance changed during inspection",
                });
            }
            let generation = crate::identity::WorktreeGeneration::from_captured_instance_stamp(
                stamp_after.as_bytes(),
            )?;
            Ok(GitWorktreeIdentity {
                common_dir: common.clone(),
                admin_dir: pending.admin_dir,
                registered_path: pending.entry.path,
                branch: pending.entry.branch,
                generation,
            })
        })
        .collect())
}

/// Non-Unix Git prints admin paths in a form `canonicalize` does not
/// reproduce, so keep the per-path probe there.
#[cfg(not(unix))]
pub fn inspect_registered_many(
    root: &Path,
    paths: &[&Path],
) -> Result<Vec<Result<GitWorktreeIdentity, IdentityError>>, IdentityError> {
    Ok(paths
        .iter()
        .map(|path| inspect_registered(root, path))
        .collect())
}

/// One parsed listing keyed by each registration's canonical path. `None`
/// marks a path two registrations resolve to, which stays ambiguous.
#[cfg(unix)]
type RegisteredIndex = std::collections::HashMap<PathBuf, Option<WorktreeIdentityRecord>>;

#[cfg(unix)]
fn registered_index(root: &Path) -> Result<RegisteredIndex, IdentityError> {
    let porcelain =
        util::git_stdout_bounded(root, &util::WORKTREE_LIST_Z, MAX_GIT_WORKTREE_LIST_OUTPUT)
            .map_err(|error| {
                tracing::debug!(target: "thegn::worktree", %error, "git identity probe failed");
                IdentityError::GitProbeFailed {
                    operation: "git worktree list --porcelain -z",
                }
            })?;
    let mut index = RegisteredIndex::new();
    for record in parse_worktree_identity_records(&porcelain)? {
        let Ok(canonical) = std::fs::canonicalize(record.path.as_path()) else {
            continue;
        };
        index
            .entry(canonical)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(record));
    }
    Ok(index)
}

#[cfg(unix)]
fn indexed_entry(
    index: &RegisteredIndex,
    requested: &Path,
) -> Result<WorktreeIdentityRecord, IdentityError> {
    match index.get(requested) {
        None => Err(IdentityError::NotRegistered),
        Some(None) => Err(IdentityError::Ambiguous {
            kind: "Git worktree registration",
        }),
        Some(Some(entry)) => Ok(entry.clone()),
    }
}

/// The admin dir `git rev-parse --path-format=absolute --git-dir` reports for
/// `worktree`, resolved from the filesystem: a `.git` directory is its own
/// admin dir, a `.git` file names it with `gitdir: <path>`. The admin dir must
/// resolve to `common` through its `commondir` file (or be `common` itself),
/// otherwise the checkout belongs to another repository.
#[cfg(unix)]
fn gitfile_admin_dir(worktree: &ExactPath, common: &ExactPath) -> Result<ExactPath, IdentityError> {
    const OPERATION: &str = "resolve worktree admin directory";
    let failed = || IdentityError::GitProbeFailed {
        operation: OPERATION,
    };
    let dotgit = worktree.as_path().join(".git");
    let metadata = std::fs::metadata(&dotgit).map_err(|_| failed())?;
    let admin = if metadata.is_dir() {
        dotgit
    } else {
        let contents = read_small_file(&dotgit).ok_or_else(failed)?;
        let raw = contents
            .strip_prefix(b"gitdir: ")
            .map(trim_line_end)
            .filter(|raw| !raw.is_empty())
            .ok_or_else(failed)?;
        // Relative gitfile paths resolve against the checkout, as in Git.
        worktree.as_path().join(raw_path(raw))
    };
    let admin = std::fs::canonicalize(admin).map_err(|_| failed())?;
    let admin_common = match read_small_file(&admin.join("commondir")) {
        Some(contents) => {
            let raw = trim_line_end(&contents);
            if raw.is_empty() {
                return Err(failed());
            }
            // `commondir` is relative to the admin dir (normally `../..`).
            std::fs::canonicalize(admin.join(raw_path(raw))).map_err(|_| failed())?
        }
        None if !admin.join("commondir").exists() => admin.clone(),
        None => return Err(failed()),
    };
    if admin_common.as_path() != common.as_path() {
        return Err(IdentityError::GitProbeFailed {
            operation: "repository changed during worktree inspection",
        });
    }
    ExactPath::from_path(&admin)
}

/// Read a Git metadata file of at most 64 KiB; larger or unreadable is `None`.
#[cfg(unix)]
fn read_small_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut contents = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_GIT_METADATA_FILE_SIZE as u64 + 1)
        .read_to_end(&mut contents)
        .ok()?;
    (contents.len() <= MAX_GIT_METADATA_FILE_SIZE).then_some(contents)
}

/// A Git metadata path exactly as stored, relative or absolute.
#[cfg(unix)]
fn raw_path(raw: &[u8]) -> &Path {
    use std::os::unix::ffi::OsStrExt as _;
    Path::new(std::ffi::OsStr::from_bytes(raw))
}

/// Strip the trailing CR/LF Git itself ignores when reading a gitfile.
#[cfg(unix)]
fn trim_line_end(raw: &[u8]) -> &[u8] {
    let mut end = raw.len();
    while end > 0 && matches!(raw[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &raw[..end]
}

fn exact_git_path(
    dir: &ExactPath,
    args: &[&str],
    operation: &'static str,
) -> Result<ExactPath, IdentityError> {
    let output = util::git_stdout_bounded(dir.as_path(), args, MAX_GIT_IDENTITY_OUTPUT)
        .map_err(|_| IdentityError::GitProbeFailed { operation })?;
    let raw = trim_git_line(&output).ok_or(IdentityError::GitProbeFailed { operation })?;
    ExactPath::from_git_bytes(raw)
}

fn trim_git_line(output: &[u8]) -> Option<&[u8]> {
    let end = output
        .len()
        .checked_sub(1)
        .filter(|&end| output[end] == b'\n')?;
    (end > 0).then_some(&output[..end])
}

fn parse_worktree_identity_records(
    porcelain: &[u8],
) -> Result<Vec<WorktreeIdentityRecord>, IdentityError> {
    let mut records = Vec::new();
    let mut current_path: Option<ExactPath> = None;
    let mut current_branch: Option<BranchRef> = None;
    let mut detached = false;
    let finish = |records: &mut Vec<WorktreeIdentityRecord>,
                  current_path: &mut Option<ExactPath>,
                  current_branch: &mut Option<BranchRef>,
                  detached: &mut bool|
     -> Result<(), IdentityError> {
        if let Some(path) = current_path.take() {
            if *detached && current_branch.is_some() {
                return Err(IdentityError::GitProbeFailed {
                    operation: "conflicting branch and detached worktree fields",
                });
            }
            records.push(WorktreeIdentityRecord {
                path,
                branch: current_branch.take(),
            });
        }
        *detached = false;
        Ok(())
    };

    // `-z` is an exact framing contract. Missing the final NUL is a truncated
    // capture, not permission to reinterpret path bytes as line records.
    if porcelain.last().is_none_or(|byte| *byte != 0) {
        return Err(IdentityError::GitProbeFailed {
            operation: "truncated Git worktree framing",
        });
    }
    let fields = porcelain.split(|byte| *byte == 0);
    for field in fields {
        if field.is_empty() {
            continue;
        }
        if let Some(raw) = field.strip_prefix(b"worktree ") {
            finish(
                &mut records,
                &mut current_path,
                &mut current_branch,
                &mut detached,
            )?;
            current_path = Some(ExactPath::from_git_bytes(raw)?);
        } else if let Some(raw) = field.strip_prefix(b"branch refs/heads/") {
            if current_path.is_none() || detached || current_branch.is_some() {
                return Err(IdentityError::GitProbeFailed {
                    operation: "duplicate or conflicting Git branch field",
                });
            }
            current_branch = Some(BranchRef::from_bytes(raw)?);
        } else if field == b"detached" {
            if current_path.is_none() || detached || current_branch.is_some() {
                return Err(IdentityError::GitProbeFailed {
                    operation: "duplicate or conflicting Git detached field",
                });
            }
            detached = true;
        } else if field == b"bare"
            || field == b"locked"
            || field.starts_with(b"locked ")
            || field == b"prunable"
            || field.starts_with(b"prunable ")
            || field.starts_with(b"HEAD ")
        {
            if current_path.is_none() {
                return Err(IdentityError::GitProbeFailed {
                    operation: "Git worktree field precedes its record",
                });
            }
        } else {
            return Err(IdentityError::GitProbeFailed {
                operation: "unknown Git worktree field",
            });
        }
    }
    finish(
        &mut records,
        &mut current_path,
        &mut current_branch,
        &mut detached,
    )?;
    if records.is_empty() {
        return Err(IdentityError::GitProbeFailed {
            operation: "empty Git worktree registration",
        });
    }
    Ok(records)
}

const ADJ: &[&str] = &[
    // Original small set + expansion
    "brisk", "calm", "clever", "bold", "swift", "quiet", "keen", "lucky", "nimble", "warm", "vivid",
    "amber", "cosmic", "dusty", "eager", "fancy", "gentle", "hardy", "ideal", "jolly", "merry",
    "noble", "proud", "brave", "bright", "chill", "crisp", "dandy", "dizzy", "fierce", "flaky",
    "fresh", "frosty", "grand", "great", "happy", "heavy", "jiffy", "juicy", "laser", "light",
    "lively", "lofty", "magic", "mighty", "neat", "nifty", "plump", "plush", "prime", "quick",
    "rad", "rapid", "sharp", "shiny", "sleek", "slick", "smart", "snug", "solid", "spark", "spicy",
    "stout", "sturdy", "sunny", "super", "sweet", "tough", "trusty", "valid", "vast", "wild",
    "witty", "zesty",
];
const NOUN: &[&str] = &[
    // Original small set + expansion
    "otter", "falcon", "maple", "cedar", "comet", "harbor", "meadow", "pebble", "willow", "ember",
    "lark", "quartz", "raven", "cobalt", "finch", "grove", "heron", "lotus", "marlin", "onyx",
    "pine", "reef", "sage", "acorn", "alpine", "anchor", "apple", "armor", "arrow", "badger",
    "bamboo", "basil", "beacon", "bear", "beech", "bison", "blade", "breeze", "brook", "canyon",
    "castle", "cherry", "cliff", "cloud", "clover", "coast", "copper", "coral", "crane", "crest",
    "crown", "crystal", "dagger", "dawn", "delta", "desert", "dragon", "eagle", "echo", "elm",
    "feather", "fern", "flame", "flint", "forest", "fox", "frost", "galaxy", "garden", "gecko",
    "glacier", "glade", "glen", "hawk", "hazel", "heart", "hedge", "hollow", "hound", "husky",
    "island", "ivy", "jade", "jaguar", "jewel", "jungle", "koala", "lake", "leaf", "lemon",
    "leopard", "lily", "lion", "lizard", "lynx", "mango", "marble", "marsh", "maze", "melon",
    "meteor", "moon", "moss", "mountain", "nebula", "nectar", "nest", "nova", "oak", "ocean",
    "olive", "opal", "orbit", "orchid", "owl", "panda", "panther", "parrot", "peak", "pearl",
    "petal", "pilot", "planet", "plum", "pony", "pool", "pulse", "puma", "radar", "rain", "rhino",
    "ridge", "river", "robin", "rocket", "rose", "ruby", "shadow", "shark", "shield", "sky",
    "slate", "snow", "solar", "spark", "sparrow", "sphere", "spider", "spire", "spring", "star",
    "stone", "storm", "stream", "summit", "sun", "swan", "sword", "tiger", "timber", "topaz",
    "tower", "trail", "tulip", "tundra", "valley", "velvet", "viper", "vision", "volcano",
    "walnut", "water", "wave", "whale", "wind", "wing", "wolf", "zebra", "zenith", "zephyr",
];

/// Best effort; failures are logged at debug; use the `_checked` variant when
/// failure must be distinguished. Whether an exact local branch
/// `refs/heads/{branch}` exists in `root`. Exact (not the hierarchical
/// [`BranchSet::taken`] collision check): the batched cross-repo create uses it
/// to decide attach-vs-create per member, where identity is literal
/// branch-name equality.
pub fn branch_exists(root: &Path, branch: &str) -> bool {
    match branch_exists_checked(root, branch) {
        Ok(exists) => exists,
        Err(error) => {
            tracing::debug!(
                target: "thegn::worktree",
                root = %root.display(),
                %error,
                "could not check whether branch exists"
            );
            false
        }
    }
}

/// Check whether an exact local branch exists, preserving probe failures.
/// Lifecycle code must use this checked form so an unverifiable ref is never
/// mistaken for an absent branch.
pub fn branch_exists_checked(root: &Path, branch: &str) -> Result<bool, String> {
    #[cfg(test)]
    if WORKTREE_NEXT_BRANCH_PROBE_FAILURE.replace(false) {
        return Err(format!(
            "could not check branch {branch}: Git command timed out"
        ));
    }

    let cancel = std::sync::atomic::AtomicBool::new(false);
    match crate::git_run::git_run(
        root,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
        &crate::git_run::GitPolicy::read(worktree_git_deadline()),
        &cancel,
    ) {
        outcome if outcome.is_success() => Ok(true),
        crate::git_run::GitOutcome::Exit { code: Some(1), .. } => Ok(false),
        outcome => Err(format!("could not check branch {branch}: {outcome}")),
    }
}

/// Prune stale worktree registrations using bounded Git execution. Another
/// instance's registrations are kept even when their folder is missing.
pub fn prune_registrations(root: &Path) -> Result<(), String> {
    // Ask Git first: its own reason ("not a git repository", a broken
    // `.git`) beats a mutation-lock error on a path that has no repository.
    git_destructive(root, &["rev-parse", "--git-common-dir"]).map_err(|error| error.to_string())?;
    let _foreign = crate::worktree_owner::ForeignRegistrations::protect(root)?;
    git_destructive(root, &["worktree", "prune"]).map_err(|error| error.to_string())
}

/// Delete a local branch using bounded Git execution and lock-race retries.
pub fn delete_branch(root: &Path, branch: &str) -> Result<(), String> {
    git_destructive(root, &["branch", "-D", "--", branch]).map_err(|error| error.to_string())
}

/// Delete a local branch only when Git proves it is fully merged.
pub fn delete_branch_if_merged(root: &Path, branch: &str) -> Result<(), String> {
    git_destructive(root, &["branch", "-d", "--", branch]).map_err(|error| error.to_string())
}

/// Every branch name a new branch must avoid: local heads plus branches
/// checked out in any worktree. Loaded with two git subprocesses total so
/// collision checks are pure lookups (the old per-candidate probing ran two
/// subprocesses per attempt).
pub struct BranchSet {
    taken: std::collections::HashSet<String>,
}

impl BranchSet {
    /// Best effort; failures are logged at debug; use the `_checked` variant
    /// when failure must be distinguished. Branch inventory failures are also
    /// warned because this is a user action. A failed read yields an empty set;
    /// creation paths use [`BranchSet::load_checked`].
    pub fn load(root: &Path) -> Self {
        match Self::load_checked(root) {
            Ok(branches) => branches,
            Err(error) => {
                tracing::warn!(
                    target: "thegn::worktree",
                    root = %root.display(),
                    %error,
                    "could not load branch inventory"
                );
                Self {
                    taken: std::collections::HashSet::new(),
                }
            }
        }
    }

    /// Read local branches and checked-out worktree branches without losing
    /// Git failures. Creation paths must refuse when either inventory is
    /// unavailable so they cannot choose a branch that is already taken.
    pub fn load_checked(root: &Path) -> Result<Self, String> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let refs = crate::git_run::git_run(
            root,
            &["for-each-ref", "refs/heads", "--format=%(refname:lstrip=2)"],
            &crate::git_run::GitPolicy::read(worktree_git_deadline()),
            &cancel,
        );
        let refs = refs
            .into_text()
            .map_err(|error| format!("could not list branches in {}: {error}", root.display()))?;

        let worktrees = crate::git_run::git_run(
            root,
            &util::WORKTREE_LIST_Z,
            &crate::git_run::GitPolicy::read(worktree_list_deadline()),
            &cancel,
        );
        let worktrees = worktrees
            .into_text()
            .map_err(|error| format!("could not list branches in {}: {error}", root.display()))?;
        let worktrees = util::parse_worktree_branches(&worktrees).ok_or_else(|| {
            format!(
                "could not list branches in {}: malformed worktree listing",
                root.display()
            )
        })?;

        let mut taken = std::collections::HashSet::new();
        taken.extend(
            refs.lines()
                .map(str::to_string)
                .filter(|line| !line.is_empty()),
        );
        taken.extend(worktrees.into_iter().filter_map(|(_, branch)| branch));
        Ok(Self { taken })
    }

    pub fn from_names<I: IntoIterator<Item = String>>(names: I) -> Self {
        Self {
            taken: names.into_iter().collect(),
        }
    }

    pub fn taken(&self, branch: &str) -> bool {
        if self.taken.contains(branch) {
            return true;
        }
        let b_slash = format!("{branch}/");
        self.taken
            .iter()
            .any(|t| t.starts_with(&b_slash) || branch.starts_with(&format!("{t}/")))
    }

    /// The taken name that is a path ancestor of `branch` (`thegn` for
    /// `thegn/x`), if any. Git cannot store both refs, and no `-N` suffix on
    /// the last component clears the clash, so [`dedupe`] would never finish;
    /// callers must refuse such a base instead of suffixing it.
    pub fn ancestor_taken(&self, branch: &str) -> Option<&str> {
        self.taken
            .iter()
            .find(|t| branch.starts_with(&format!("{t}/")))
            .map(String::as_str)
    }

    /// Drop a name from the set — used when renaming a worktree so its own
    /// current branch doesn't count as a collision against the new name.
    pub fn remove(&mut self, branch: &str) {
        self.taken.remove(branch);
    }
}

/// A random `adj-noun` slug (no branch prefix). Pure — seeded with the pid +
/// wall-clock so concurrent creates don't collide on the same candidate. Shared
/// by worktree branch naming and the new-terminal wizard.
pub fn random_pair() -> String {
    let seed = (std::process::id() as u64).wrapping_add(util::now() as u64);
    let adj = ADJ[(seed % ADJ.len() as u64) as usize];
    let noun = NOUN[((seed / 7 + 1) % NOUN.len() as u64) as usize];
    format!("{adj}-{noun}")
}

/// The branch-name candidate for an unnamed worktree: `{prefix}{adj}-{noun}`
/// (or `{prefix}pane` under the numbered scheme). Pure — no git, so a wizard
/// prefill can be computed synchronously on the UI loop.
pub fn candidate_name(cfg: &Config) -> String {
    let prefix = &cfg.branch_prefix;
    if cfg.name_scheme == NameScheme::Numbered {
        return format!("{prefix}pane");
    }
    format!("{prefix}{}", random_pair())
}

/// The branch-name base for a human-provided name: `{prefix}{slug}`.
///
/// A name with no alphanumerics slugifies to nothing, so the result is just
/// the prefix (possibly empty) and is not a usable branch name on its own;
/// [`branch_name_checked`] refuses it.
pub fn human_base(human: &str, cfg: &Config) -> String {
    format!("{}{}", cfg.branch_prefix, util::slugify(human))
}

/// Return a human branch base, refusing names whose slug contains no letters
/// or digits.
pub fn human_base_checked(human: &str, cfg: &Config) -> Result<String, String> {
    if util::slugify(human).is_empty() {
        return Err(format!(
            "'{human}' has no letters or digits to build a branch name from"
        ));
    }
    Ok(human_base(human, cfg))
}

/// The default `[issues.start] session_name_template`: the issue key then a
/// slug of its title, e.g. `eng-42-fix-the-login-race`.
pub const DEFAULT_ISSUE_BRANCH_TEMPLATE: &str = "{identifier}-{slug}";

/// Longest branch tail [`issue_branch_name`] produces (before the configured
/// prefix and any collision suffix).
pub const ISSUE_BRANCH_MAX_CHARS: usize = 48;

/// Expand a session-name template into a sanitized branch tail for an issue.
///
/// Tokens: `{identifier}` (the tracker key, e.g. `ENG-42` or `#42`),
/// `{slug}` (the title) and `{provider}` (e.g. `linear`). A blank template
/// uses [`DEFAULT_ISSUE_BRANCH_TEMPLATE`]. Missing fields are defaulted: an
/// empty identifier becomes `issue`, an empty provider `tracker`, and an
/// empty title simply drops out. The expansion is lowercased, every run of
/// characters outside `[a-z0-9]` (including `/`, braces and non-ASCII)
/// collapses to one `-`, leading and trailing dashes are trimmed, and the
/// result is capped at [`ISSUE_BRANCH_MAX_CHARS`]; a name that sanitizes to
/// nothing becomes `issue`. Pure: collision avoidance is the caller's
/// [`dedupe`] against the live [`BranchSet`] (the worktree worker does this
/// for every human-named creation via [`human_base`]).
pub fn issue_branch_name(template: &str, provider: &str, identifier: &str, title: &str) -> String {
    let template = if template.trim().is_empty() {
        DEFAULT_ISSUE_BRANCH_TEMPLATE
    } else {
        template
    };
    let identifier = if identifier.trim().is_empty() {
        "issue"
    } else {
        identifier
    };
    let provider = if provider.trim().is_empty() {
        "tracker"
    } else {
        provider
    };
    let mut expanded = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        expanded.push_str(&rest[..open]);
        let token_start = open + 1;
        let Some(close_offset) = rest[token_start..].find('}') else {
            expanded.push_str(&rest[open..]);
            rest = "";
            break;
        };
        let close = token_start + close_offset;
        let value = match &rest[token_start..close] {
            "identifier" => Some(identifier),
            "slug" => Some(title),
            "provider" => Some(provider),
            _ => None,
        };
        if let Some(value) = value {
            expanded.push_str(value);
        } else {
            expanded.push_str(&rest[open..=close]);
        }
        rest = &rest[close + 1..];
    }
    expanded.push_str(rest);
    let slug: String = util::slugify(&expanded)
        .chars()
        .take(ISSUE_BRANCH_MAX_CHARS)
        .collect();
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "issue".to_string()
    } else {
        slug.to_string()
    }
}

/// Suffix `base` with `-1`, `-2`, … until it avoids every taken name.
///
/// When a taken name is a path ancestor of `base` no suffix can help, so
/// `base` is returned unchanged (see [`BranchSet::ancestor_taken`]).
pub fn dedupe(base: &str, taken: &BranchSet) -> String {
    let mut candidate = base.to_string();
    if taken.ancestor_taken(base).is_some() {
        return candidate;
    }
    let mut n = 0;
    while taken.taken(&candidate) {
        n += 1;
        candidate = format!("{base}-{n}");
    }
    candidate
}

/// Generate a collision-free branch name, refusing if Git cannot provide the
/// branch inventory needed to prove that the name is free, if `human` has no
/// characters a branch name can keep, or if an existing branch is a path
/// ancestor of the name (no suffix can clear that clash).
pub fn branch_name_checked(
    root: &Path,
    human: Option<&str>,
    cfg: &Config,
) -> Result<String, String> {
    let base = match human {
        Some(name) => human_base_checked(name, cfg)?,
        None => candidate_name(cfg),
    };
    let taken = BranchSet::load_checked(root)?;
    if let Some(ancestor) = taken.ancestor_taken(&base) {
        return Err(format!(
            "branch '{base}' cannot be created because branch '{ancestor}' already exists"
        ));
    }
    Ok(dedupe(&base, &taken))
}

/// Best effort; failures are logged at debug; use the `_checked` variant when
/// failure must be distinguished. Uses origin/HEAD, else main, else master,
/// else HEAD.
pub fn default_branch(root: &Path) -> String {
    match default_branch_checked(root) {
        Ok(branch) => branch,
        Err(error) => {
            tracing::debug!(
                target: "thegn::worktree",
                root = %root.display(),
                %error,
                "could not read default branch"
            );
            "HEAD".to_string()
        }
    }
}

/// Repositories whose default branch is remembered; past this the memo starts
/// over (one entry per repository, not per worktree).
const DEFAULT_BRANCH_MEMO_CAP: usize = 256;

/// Read the default branch while preserving failures from Git probes.
///
/// A local repository's answer, including the "no origin/HEAD" fallback to
/// `main`/`master`/`HEAD`, is memoised per root under
/// [`crate::git_memo::base_refs_print`], the stat print of every ref the probe
/// reads, so hydration does not fork two or three `git` processes per
/// registry row on every pass. Failures are never stored; a repository the
/// print cannot model (reftable) asks git every call.
pub fn default_branch_checked(root: &Path) -> Result<String, String> {
    type Memo = std::collections::HashMap<PathBuf, (crate::git_memo::BaseRefsPrint, String)>;
    static MEMO: std::sync::Mutex<Option<Memo>> = std::sync::Mutex::new(None);
    // Taken BEFORE the probe: a ref moving during it is stored under the old
    // print and re-probed on the next call, never served stale.
    let Some(print) = crate::git_memo::base_refs_print(root) else {
        return default_branch_probe(root);
    };
    let hit = MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|memo| memo.get(root))
        .filter(|(stored, _)| *stored == print)
        .map(|(_, branch)| branch.clone());
    if let Some(branch) = hit {
        return Ok(branch);
    }
    let result = default_branch_probe(root);
    if let Ok(branch) = &result {
        let mut guard = MEMO
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let memo = guard.get_or_insert_with(std::collections::HashMap::new);
        if memo.len() >= DEFAULT_BRANCH_MEMO_CAP && !memo.contains_key(root) {
            memo.clear();
        }
        memo.insert(root.to_path_buf(), (print, branch.clone()));
    }
    result
}

fn default_branch_probe(root: &Path) -> Result<String, String> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let origin_head = crate::git_run::git_run(
        root,
        &[
            "for-each-ref",
            "--format=%(symref)",
            "refs/remotes/origin/HEAD",
        ],
        &crate::git_run::GitPolicy::read(worktree_list_deadline()),
        &cancel,
    );
    let origin_head = match origin_head {
        outcome if outcome.is_success() => outcome.into_text().map_err(|error| {
            format!("could not read origin HEAD in {}: {error}", root.display())
        })?,
        outcome => {
            return Err(format!(
                "could not read origin HEAD in {}: {outcome}",
                root.display()
            ));
        }
    };
    let origin_head = origin_head.trim();
    if let Some(branch) = origin_head.strip_prefix("refs/remotes/origin/")
        && !branch.is_empty()
    {
        return Ok(branch.to_string());
    }
    if !origin_head.is_empty() {
        return Err(format!(
            "could not read origin HEAD in {}: unexpected symref {origin_head}",
            root.display()
        ));
    }

    for branch in ["main", "master"] {
        if branch_exists_checked(root, branch)? {
            return Ok(branch.to_string());
        }
    }
    Ok("HEAD".to_string())
}

/// Best effort; failures are logged at debug; use the `_checked` variant when
/// failure must be distinguished. Resolve the base ref to branch a new
/// worktree off (honours `base_branch`), falling back to HEAD on failure.
pub fn resolve_base(root: &Path, cfg: &Config) -> String {
    match resolve_base_checked(root, cfg) {
        Ok(base) => base,
        Err(error) => {
            tracing::debug!(
                target: "thegn::worktree",
                root = %root.display(),
                %error,
                "could not resolve worktree base"
            );
            msg::warn(&format!(
                "could not resolve the base branch in {}; basing new worktree off HEAD: {error}",
                root.display()
            ));
            "HEAD".to_string()
        }
    }
}

/// Resolve the base ref for a new worktree, distinguishing detached HEAD from
/// a failed HEAD probe.
pub fn resolve_base_checked(root: &Path, cfg: &Config) -> Result<String, String> {
    if cfg.base_branch != "auto" {
        return Ok(cfg.base_branch.clone());
    }
    let bare = repo::is_bare_checked(root)?;
    if bare {
        return default_branch_checked(root);
    }
    let cancel = std::sync::atomic::AtomicBool::new(false);

    match crate::git_run::git_run(
        root,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        &crate::git_run::GitPolicy::read(worktree_git_deadline()),
        &cancel,
    ) {
        outcome if outcome.is_success() => {
            let head = outcome
                .into_text()
                .map_err(|error| format!("could not read HEAD in {}: {error}", root.display()))?;
            Ok(head.trim().to_string())
        }
        crate::git_run::GitOutcome::Exit { code: Some(1), .. } => {
            let def = default_branch_checked(root)?;
            msg::warn(&format!(
                "main worktree is on a detached HEAD; basing new worktree off '{def}'"
            ));
            Ok(def)
        }
        outcome => Err(format!(
            "could not read HEAD in {}: {outcome}",
            root.display()
        )),
    }
}

/// Readable prefix for a checkout directory name. Display-only: two branches
/// may share it (`feat/a`, `feat-a`, `feat_a` all label as `feat-a`); the
/// digest suffix, never the label, is what keeps their directories apart.
const MAX_CHECKOUT_LABEL_BYTES: usize = 48;

/// Hex characters of the checkout digest kept in the directory name (64 bits).
const CHECKOUT_DIGEST_HEX: usize = 16;

fn checkout_label(branch: &str) -> String {
    let slug = util::slugify(branch);
    // `slugify` emits ASCII only, so a byte cut is a char boundary.
    let cut = &slug[..slug.len().min(MAX_CHECKOUT_LABEL_BYTES)];
    let cut = cut.trim_end_matches('-');
    if cut.is_empty() {
        "worktree".to_string()
    } else {
        cut.to_string()
    }
}

fn path_mode_tag(cfg: &Config) -> &'static [u8] {
    match cfg.worktree_mode {
        WorktreeMode::InRepo => b"in-repo",
        WorktreeMode::Global => b"global",
    }
}

fn checkout_parent(root: &Path, repo_dir_name: &str, cfg: &Config) -> PathBuf {
    if cfg.worktree_mode == WorktreeMode::InRepo {
        root.join(".worktrees")
    } else {
        Path::new(&cfg.worktrees_dir).join(repo_dir_name)
    }
}

/// Whether `path` sits where thegn itself places checkouts of this repo:
/// under `checkout_parent` (`<worktrees_dir>/<repo dir name>/` or
/// `<root>/.worktrees`) or anywhere under the repo `root` itself.
///
/// Pure and loop-safe: a lexical, component-wise prefix test on the stored
/// strings (no canonicalisation, no Git), so `/a/b` never claims `/a/bc`. The
/// sidebar uses the negation to find worktrees another tool created.
pub fn is_managed_checkout(root: &Path, repo_dir_name: &str, path: &Path, cfg: &Config) -> bool {
    path.starts_with(root) || path.starts_with(checkout_parent(root, repo_dir_name, cfg))
}

/// The collision-resistant checkout directory for an exact branch of an exact
/// repository (THE-516).
///
/// Pure — no Git, no DB, no filesystem: the caller supplies both the
/// [`RepositoryId`] and `repo_dir_name` (the readable per-repo parent
/// component, unused in `in_repo` mode). It takes the name as a PARAMETER
/// precisely so this stays loop-safe: resolving it from Git
/// (`repo::repo_name`) spawns `git rev-parse --show-toplevel`, which
/// [`allocate_worktree_path`] does off the loop.
///
/// Shape: `<parent>/<label>--<digest>` where `<digest>` is the first 16 hex
/// characters (64 bits) of the domain-separated SHA-256 of `(repository id,
/// exact branch bytes, path mode)`. A digest collision can only make a later
/// create refuse because the destination already exists under the mutation
/// lock; it can never alias another checkout. The parent keeps the historical
/// `<worktrees_dir>/<repo name>` (or `<root>/.worktrees`) layout, so tooling that
/// walks one level per repo is unaffected; same-basename repositories may share
/// that parent but never a checkout, because their repository IDs differ.
/// Existing checkouts keep their paths and are never moved to this shape.
pub fn worktree_path_for(
    repository: &RepositoryId,
    root: &Path,
    repo_dir_name: &str,
    branch: &str,
    cfg: &Config,
) -> Result<PathBuf, IdentityError> {
    crate::git_operand::branch_name(branch).map_err(|_| IdentityError::InvalidInput {
        kind: "branch name",
        reason: "is not a safe Git ref name",
    })?;
    let exact = BranchRef::from_bytes(branch.as_bytes())?;
    let digest = crate::identity::digest_parts(
        b"thegn/worktree-checkout",
        &[
            BytePart::new(repository.as_bytes()),
            BytePart::new(exact.raw()),
            BytePart::new(path_mode_tag(cfg)),
        ],
    )?;
    let hex = crate::identity::hex_bytes(&digest);
    let leaf = format!(
        "{}--{}",
        checkout_label(branch),
        &hex[..CHECKOUT_DIGEST_HEX]
    );
    Ok(checkout_parent(root, repo_dir_name, cfg).join(leaf))
}

/// Resolve the repository identity from Git and allocate the checkout path
/// for `branch`. Fallible by design: a failed common-dir probe refuses rather
/// than falling back to a basename- or slug-derived path.
pub fn allocate_worktree_path(
    root: &Path,
    branch: &str,
    cfg: &Config,
) -> Result<PathBuf, IdentityError> {
    let repository = repo::repository_id(root)?;
    // `repo_name` asks Git for the toplevel — off-loop work, which is why the
    // pure helper takes the resolved name instead of computing it.
    worktree_path_for(&repository, root, &repo::repo_name(root), branch, cfg)
}

/// A placeholder path for a creation that has not been allocated yet (the
/// optimistic tab the UI opens before the worker reports the real path). Pure
/// and loop-safe: no Git, no DB. Its digest is domain-separated from
/// [`worktree_path_for`], so it never names a real checkout — a placeholder
/// can therefore never alias another worktree's directory while it waits for
/// the worker's authoritative path. Never create, open or remove this path.
pub fn provisional_worktree_path(root: &Path, branch: &str, cfg: &Config) -> PathBuf {
    let digest = crate::identity::digest_parts(
        b"thegn/provisional-checkout",
        &[
            BytePart::new(root.as_os_str().as_encoded_bytes()),
            BytePart::new(branch.as_bytes()),
            BytePart::new(path_mode_tag(cfg)),
        ],
    )
    .unwrap_or([0; 32]);
    let hex = crate::identity::hex_bytes(&digest);
    let leaf = format!(
        "{}--{}",
        checkout_label(branch),
        &hex[..CHECKOUT_DIGEST_HEX]
    );
    checkout_parent(root, &repo::repo_name_from_path(root), cfg).join(leaf)
}

/// Create a worktree. Returns false on failure (caller decides how to recover)
/// rather than killing the pane.
pub fn add(root: &Path, branch: &str, base: &str, path: &Path, cfg: &Config) -> bool {
    if let Err(e) = add_checked(root, branch, base, path, cfg) {
        msg::warn(&e);
        return false;
    }
    true
}

/// Details from a failed worktree add. `branch_created` is measured while the
/// repository mutation lock is held, so rollback can avoid deleting a branch
/// that pre-dated this attempt (including a concurrent add race).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddError {
    pub message: String,
    pub branch_created: bool,
    /// The destination already existed when the add was attempted under the
    /// mutation lock, so the add was refused before Git ran. Rollback MUST NOT
    /// touch that path: it belongs to someone else (another worktree, user
    /// data, or a racing create).
    pub destination_preexisted: bool,
    /// The repository mutation lock could not be taken, so the add was refused
    /// before Git ran. Nothing was mutated, and no rollback may run: without
    /// the lock a concurrent create could be mid-flight on the same path, and
    /// a rollback would destroy ITS checkout and branch.
    pub lock_unavailable: bool,
    /// A leftover rename intent journal could not be reconciled; the add was
    /// refused before Git ran and no rollback may run.
    pub rename_journal_pending: bool,
    /// The branch pre-existence probe could not be verified, so the add was
    /// refused before Git ran. Nothing was mutated and no rollback may run.
    pub branch_probe_failed: bool,
}

impl std::fmt::Display for AddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AddError {}

/// Keep `.worktrees/` out of git locally (the common dir's `info/exclude`)
/// without touching a tracked `.gitignore`. Best-effort, through the same
/// no-follow, newline-terminating writer the core add path uses.
pub fn exclude_in_repo_worktrees(root: &Path) {
    append_worktree_exclude(&util::git_common_dir(root));
}

/// [`add`] with the failure reason returned instead of warned, for callers
/// that surface errors in their own UI (the new-worktree progress overlay).
pub fn add_checked(
    root: &Path,
    branch: &str,
    base: &str,
    path: &Path,
    cfg: &Config,
) -> Result<(), String> {
    add_checked_with_state(root, branch, base, path, cfg).map_err(|error| error.message)
}

/// Like [`add_checked`], but preserves whether this failed attempt created the
/// branch. The check and `git worktree add` share one mutation lock.
pub fn add_checked_with_state(
    root: &Path,
    branch: &str,
    base: &str,
    path: &Path,
    cfg: &Config,
) -> Result<(), AddError> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent); // best-effort: dir prep: a later write reports the real failure
    }
    // Serialize against other thegn callers on this repo's shared
    // `.git` (held until the subprocess returns). Without the lock the
    // pre-existence check below is worthless — two processes would both pass
    // it, and the loser's rollback would remove the WINNER's checkout — so an
    // unavailable lock refuses instead of proceeding unlocked.
    let _lock = match acquire_mutation_lock(root) {
        Ok(lock) => lock,
        Err(error) => {
            let lock_path = util::git_common_dir(root).join("thegn-git.lock");
            return Err(AddError {
                message: format!(
                    "refusing to create worktree for {branch}: could not take the repository \
                     mutation lock at {}: {error}; retry",
                    lock_path.display()
                ),
                branch_created: false,
                destination_preexisted: false,
                lock_unavailable: true,
                rename_journal_pending: false,
                branch_probe_failed: false,
            });
        }
    };
    if cfg.worktree_mode == WorktreeMode::InRepo {
        // Keep .worktrees out of git locally without touching tracked .gitignore.
        // Resolve through Git's checked common-dir probe (including gitdir-file
        // checkouts), and do the complete read/append while holding the same
        // mutation lock as worktree creation.
        if let Ok(common_dir) = repo::canonical_common_dir(root) {
            append_worktree_exclude(common_dir.as_path());
        }
    }
    match reconcile_rename_intent_locked(root) {
        Ok(Some(recovery)) => tracing::info!(
            target: "thegn::worktree",
            ?recovery,
            "reconciled leftover rename intent before worktree creation"
        ),
        Ok(None) => {}
        Err(reason) => {
            return Err(AddError {
                message: format!("refusing to create worktree for {branch}: {reason}"),
                branch_created: false,
                destination_preexisted: false,
                lock_unavailable: false,
                rename_journal_pending: true,
                branch_probe_failed: false,
            });
        }
    }
    // A pre-created destination (directory, file or symlink — `git worktree
    // add` happily adopts an empty directory) is never reused: it may be
    // another branch's checkout, a racing create, or unrelated user data.
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(AddError {
            message: format!(
                "refusing to create worktree for {branch}: destination {} already exists. \
                 Inspect it, then either remove the leftover directory (after \
                 `git -C {} worktree list` shows it unregistered and \
                 `git -C {} worktree prune` has run) or pick another branch name",
                path.display(),
                root.display(),
                root.display()
            ),
            branch_created: false,
            destination_preexisted: true,
            lock_unavailable: false,
            rename_journal_pending: false,
            branch_probe_failed: false,
        });
    }
    let branch_preexisted = match branch_exists_checked(root, branch) {
        Ok(exists) => exists,
        Err(reason) => {
            return Err(AddError {
                message: format!("refusing to create worktree for {branch}: {reason}"),
                branch_created: false,
                destination_preexisted: false,
                lock_unavailable: false,
                rename_journal_pending: false,
                branch_probe_failed: true,
            });
        }
    };
    let out = crate::git_run::fenced_git_cmd(root)
        // Worktree creation runs on a worker, but Git must still fail fast if
        // a remote credential helper would otherwise prompt for input.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        // Register the worktree and create its branch under the repository
        // lock, but defer materializing its files until after releasing it.
        // Checkout time scales with the repository size and does not mutate
        // shared refs, so it must not serialize otherwise independent creates.
        // `--` ends option parsing: a base (config, symbolic HEAD) or path
        // starting with `-` must stay an operand, never become a flag.
        .args([
            "worktree",
            "add",
            "--quiet",
            "--no-checkout",
            "-b",
            branch,
            "--",
        ])
        .arg(path)
        .arg(base)
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let identity = match inspect_registered(root, path) {
                Ok(identity) => identity,
                Err(error) => {
                    return Err(AddError {
                        message: format!(
                            "worktree registered but its identity could not be captured: {error}"
                        ),
                        branch_created: !branch_preexisted,
                        destination_preexisted: false,
                        lock_unavailable: false,
                        rename_journal_pending: false,
                        branch_probe_failed: false,
                    });
                }
            };
            let admin_dir = identity.admin_dir().as_path().to_path_buf();
            // Still under the mutation lock: no other thegn removes this
            // checkout before it carries its owner.
            if let Err(error) = crate::worktree_owner::stamp_admin_dir(
                &admin_dir,
                &crate::worktree_owner::InstanceOwner::current(),
            ) {
                let rollback = git_destructive(
                    root,
                    &[
                        "worktree",
                        "remove",
                        "--force",
                        "--",
                        &path.to_string_lossy(),
                    ],
                );
                let branch_rollback = if !branch_preexisted {
                    git_destructive(root, &["branch", "-D", "--", branch])
                } else {
                    Ok(())
                };
                let details = rollback
                    .err()
                    .map(|rollback| format!("; checkout rollback failed: {rollback}"))
                    .unwrap_or_default();
                let details = branch_rollback
                    .err()
                    .map(|rollback| format!("{details}; branch rollback failed: {rollback}"))
                    .unwrap_or(details);
                return Err(AddError {
                    message: format!(
                        "could not record this instance as the owner of {}: {error}{details}",
                        path.display()
                    ),
                    branch_created: false,
                    destination_preexisted: false,
                    lock_unavailable: false,
                    rename_journal_pending: false,
                    branch_probe_failed: false,
                });
            }
            let generation = identity.generation();
            let target = match util::git_cmd(path)
                .args(["rev-parse", "--verify", "HEAD^{commit}"])
                .output()
            {
                Ok(output) if output.status.success() => {
                    String::from_utf8_lossy(&output.stdout).trim().to_owned()
                }
                _ => String::new(),
            };
            if target.is_empty() {
                return Err(AddError {
                    message: format!("could not resolve registered worktree target for {branch}"),
                    branch_created: !branch_preexisted,
                    destination_preexisted: false,
                    lock_unavailable: false,
                    rename_journal_pending: false,
                    branch_probe_failed: false,
                });
            }
            drop(_lock);
            match inspect_registered(root, path) {
                Ok(current) if current.generation() == generation => {}
                Ok(_) => {
                    return Err(AddError {
                        message: format!(
                            "worktree registration at {} changed before checkout materialization",
                            path.display()
                        ),
                        branch_created: false,
                        destination_preexisted: false,
                        lock_unavailable: false,
                        rename_journal_pending: false,
                        branch_probe_failed: false,
                    });
                }
                Err(error) => {
                    return Err(AddError {
                        message: format!(
                            "could not verify worktree registration before checkout materialization: {error}"
                        ),
                        branch_created: false,
                        destination_preexisted: false,
                        lock_unavailable: false,
                        rename_journal_pending: false,
                        branch_probe_failed: false,
                    });
                }
            }
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let mut command = worktree_population_command(path, &admin_dir, &target);
            let outcome = crate::git_run::run_command(&mut command, &destructive_policy(), &cancel);
            match outcome {
                outcome if outcome.is_success() => match inspect_registered(root, path) {
                    Ok(current) if current.generation() == generation => Ok(()),
                    Ok(_) => Err(AddError {
                        message: format!(
                            "worktree registration at {} changed during checkout materialization",
                            path.display()
                        ),
                        branch_created: false,
                        destination_preexisted: false,
                        lock_unavailable: false,
                        rename_journal_pending: false,
                        branch_probe_failed: false,
                    }),
                    Err(error) => Err(AddError {
                        message: format!(
                            "could not verify worktree registration after checkout materialization: {error}"
                        ),
                        branch_created: false,
                        destination_preexisted: false,
                        lock_unavailable: false,
                        rename_journal_pending: false,
                        branch_probe_failed: false,
                    }),
                },
                outcome => {
                    let cleanup = acquire_mutation_lock(root).and_then(|_cleanup_lock| {
                        let current = inspect_registered(root, path).map_err(|error| {
                            std::io::Error::other(format!("registration changed: {error}"))
                        })?;
                        if current.generation() != generation {
                            return Err(std::io::Error::other(
                                "worktree registration was replaced",
                            ));
                        }
                        if crate::worktree_owner::ownership(root, path)
                            != crate::worktree_owner::Ownership::Ours
                        {
                            return Err(std::io::Error::other(
                                "worktree ownership changed before rollback",
                            ));
                        }
                        let path_text = path.to_string_lossy();
                        git_destructive(root, &["worktree", "remove", "--force", "--", &path_text])
                            .map_err(|error| std::io::Error::other(error.to_string()))?;
                        if !branch_preexisted {
                            git_destructive(root, &["branch", "-D", "--", branch])
                                .map_err(|error| std::io::Error::other(error.to_string()))?;
                        }
                        Ok(())
                    });
                    Err(AddError {
                        message: format!(
                            "git worktree checkout failed (branch={branch} base={base}): {outcome}{}",
                            cleanup
                                .err()
                                .map(|error| format!("; rollback failed: {error}"))
                                .unwrap_or_default()
                        ),
                        branch_created: false,
                        destination_preexisted: false,
                        lock_unavailable: false,
                        rename_journal_pending: false,
                        branch_probe_failed: false,
                    })
                }
            }
        }
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            Err(AddError {
                message: format!(
                    "git worktree add failed (branch={branch} base={base}): {}",
                    stderr.trim()
                ),
                branch_created: !branch_preexisted
                    && branch_exists_checked(root, branch) == Ok(true),
                destination_preexisted: false,
                lock_unavailable: false,
                rename_journal_pending: false,
                branch_probe_failed: false,
            })
        }
        Err(e) => Err(AddError {
            message: format!("could not run git worktree add: {e}"),
            branch_created: !branch_preexisted && branch_exists_checked(root, branch) == Ok(true),
            destination_preexisted: false,
            lock_unavailable: false,
            rename_journal_pending: false,
            branch_probe_failed: false,
        }),
    }
}

/// Best-effort installation of the in-repository worktree ignore rule.
/// The leaf is opened without following symlinks and checked as a regular file.
fn append_worktree_exclude(common_dir: &Path) {
    use std::io::{Read, Write};

    #[cfg(unix)]
    let opened = (|| -> std::io::Result<std::fs::File> {
        use nix::fcntl::{OFlag, open, openat};
        use nix::sys::stat::{Mode, SFlag, fstat};
        use std::os::fd::OwnedFd;

        let dir: OwnedFd = open(
            common_dir,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        let info: OwnedFd = openat(
            &dir,
            "info",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        let fd = openat(
            &info,
            "exclude",
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_APPEND | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o666),
        )
        .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        let stat = fstat(&fd).map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Git exclude is not a regular file",
            ));
        }
        Ok(std::fs::File::from(fd))
    })();

    #[cfg(not(unix))]
    let opened = (|| -> std::io::Result<std::fs::File> {
        #[cfg(windows)]
        use std::os::windows::fs::OpenOptionsExt;

        let path = common_dir.join("info").join("exclude");
        let mut options = std::fs::OpenOptions::new();
        options.read(true).append(true).create(true);
        #[cfg(windows)]
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
        let file = options.open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Git exclude is not a regular file",
            ));
        }
        Ok(file)
    })();

    let Ok(mut file) = opened else { return };
    let mut contents = Vec::new();
    if file.read_to_end(&mut contents).is_err() || contains_git_exclude_rule(&contents) {
        return;
    }
    let separator = if contents.is_empty() || contents.ends_with(b"\n") {
        &b""[..]
    } else {
        &b"\n"[..]
    };
    let _ = file.write_all(separator);
    let _ = file.write_all(b".worktrees/\n");
}

/// Git ignores unescaped trailing ASCII spaces in exclude patterns. Keep the
/// source bytes untouched while comparing the effective pattern.
fn contains_git_exclude_rule(contents: &[u8]) -> bool {
    contents.split(|byte| *byte == b'\n').any(|line| {
        let mut end = line.len();
        while end > 0 && line[end - 1] == b' ' {
            let slashes = line[..end - 1]
                .iter()
                .rev()
                .take_while(|byte| **byte == b'\\')
                .count();
            if slashes % 2 == 1 {
                break;
            }
            end -= 1;
        }
        line.get(..end) == Some(b".worktrees/".as_slice())
    })
}

/// Delete a removed remote/provider worktree's checkout on the box over ssh.
/// The local directory has already been removed by Git before this is called;
/// deleting it again would introduce a pathname-reuse race in which unrelated
/// replacement data could be recursively removed. The shared base image and
/// warm volumes stay. The caller resolves `loc` before the DB row is forgotten
/// and before local removal; a location read after removal can no longer
/// refuse anything.
pub fn purge_worktree_files(loc: &crate::remote::GitLoc) -> Result<(), String> {
    loc.remove_remote_dir()
}

/// Remove a worktree and optionally delete its branch. Returns whether the
/// worktree directory was actually removed. Callers that cache worktree state
/// (e.g. the merge lifecycle) MUST NOT drop their rows when this returns `false`
/// — a read-only mount or uncommitted changes can leave the worktree on disk,
/// and dropping its row would orphan it out of its sidebar folder (under home).
///
/// A directory can survive after an older cleanup removed its Git worktree
/// registration (or after that registration was lost during a partial
/// operation). Git can no longer authenticate such a directory as ours, so an
/// existing unregistered path is retained for manual inspection. Its pathname
/// may have been reused for unrelated user data since the registration was
/// lost; absence of a `.git` marker is not proof of ownership. An already
/// absent path still counts as removed.
pub fn remove(root: &Path, path: &Path, branch: &str, delete_branch: bool) -> bool {
    remove_detailed(root, path, branch, delete_branch, false).is_ok()
}

/// Whether git's stderr says the command lost a lock race (transient) rather
/// than being refused for a real reason (unmerged branch, missing ref, ...).
pub fn is_lock_contention(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("cannot lock ref")
        || s.contains("unable to create '") && s.contains(".lock'")
        || s.contains("another git process seems to be running")
        || s.contains("could not lock")
}

/// Bounded retry budget for lock contention: 6 tries, 40ms doubling to a 320ms
/// cap (about 1.3s worst case). Non-contention failures are never retried.
const LOCK_RETRY_ATTEMPTS: u32 = 6;

#[derive(Debug)]
enum DestructiveError {
    Refused(String),
    Failed(String),
}

impl std::fmt::Display for DestructiveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(text) | Self::Failed(text) => formatter.write_str(text),
        }
    }
}

/// Run a destructive git command, keeping stderr so a failure carries its
/// reason, and retry within a bound only when it lost a lock race.
///
/// Arguments are `OsStr`-like so a non-UTF-8 worktree path reaches Git
/// byte-for-byte. A refusal with no stderr still names the command and its
/// exit status, so callers never report an empty reason.
fn git_destructive<S: AsRef<std::ffi::OsStr>>(
    root: &Path,
    args: &[S],
) -> Result<(), DestructiveError> {
    let describe = || {
        args.iter()
            .map(|arg| arg.as_ref().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    };
    #[cfg(test)]
    if WORKTREE_NEXT_DESTRUCTIVE_TIMEOUT.replace(false) {
        return Err(DestructiveError::Failed(
            "Git command timed out".to_string(),
        ));
    }

    let mut delay = std::time::Duration::from_millis(40);
    let mut attempt = 1;
    loop {
        #[cfg(test)]
        WORKTREE_DESTRUCTIVE_ATTEMPTS.set(attempt);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let outcome = crate::git_run::git_run_fenced_os(root, args, &destructive_policy(), &cancel);
        match outcome {
            outcome if outcome.is_success() => return Ok(()),
            crate::git_run::GitOutcome::Exit { code, stderr_tail } => {
                if attempt >= LOCK_RETRY_ATTEMPTS || !is_lock_contention(&stderr_tail) {
                    if stderr_tail.trim().is_empty() {
                        let code = code.map_or_else(|| "a signal".to_string(), |c| c.to_string());
                        return Err(DestructiveError::Refused(format!(
                            "git {} exited with {code}",
                            describe()
                        )));
                    }
                    return Err(DestructiveError::Refused(stderr_tail));
                }
            }
            outcome => {
                return Err(DestructiveError::Failed(format!(
                    "git {}: {outcome}",
                    describe()
                )));
            }
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(std::time::Duration::from_millis(320));
        attempt += 1;
    }
}

/// [`remove`], but a failure says why (git's own stderr or the ownership
/// reason) so a multi-target delete can report each target that did not go.
/// A failed branch delete after a successful removal is a warning, not an
/// error: the worktree is gone. `discard_local_changes` is explicit
/// authorization to pass `--force`; without it Git's refusal preserves edits.
pub fn remove_detailed(
    root: &Path,
    path: &Path,
    branch: &str,
    delete_branch: bool,
    discard_local_changes: bool,
) -> Result<(), String> {
    // A refused removal (local edits) is retried with --force only when the
    // caller holds explicit discard authorization.
    remove_detailed_inner(root, path, branch, delete_branch, discard_local_changes)
}

/// Remove a registered worktree without retrying a refused removal with force.
/// Automatic cleanup uses this after revalidating identity and cleanliness.
pub fn remove_detailed_no_force(root: &Path, path: &Path) -> Result<(), String> {
    remove_detailed_inner(root, path, "", false, false)
}

fn remove_detailed_inner(
    root: &Path,
    path: &Path,
    branch: &str,
    delete_branch: bool,
    force_retry: bool,
) -> Result<(), String> {
    // Git resolves relative worktree operands from `root`; make the same
    // location authoritative for the ownership and absence checks below.
    let root_path = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                format!(
                    "could not resolve repository path {}: {error}",
                    root.display()
                )
            })?
            .join(root)
    };
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root_path.join(path)
    };
    let _lock = acquire_mutation_lock(root).map_err(|error| {
        format!(
            "refusing to remove worktree at {}: could not take the repository mutation lock at {}: {error}; retry",
            path.display(),
            util::git_common_dir(root).join("thegn-git.lock").display()
        )
    })?;
    // Checked under the lock, for every caller: neither the checkout nor the
    // branch of another instance's worktree is ever deleted from here.
    if let Some(reason) = crate::worktree_owner::refusal(root, &path) {
        return Err(format!(
            "refusing to remove worktree at {}: {reason}",
            path.display()
        ));
    }
    let path_s = path.as_os_str();
    let mut failure = None;
    let mut removed = true;
    if let Err(first) = git_destructive(
        root,
        &[
            std::ffi::OsStr::new("worktree"),
            "remove".as_ref(),
            "--".as_ref(),
            path_s,
        ],
    ) {
        match first {
            DestructiveError::Refused(first) => {
                if !force_retry {
                    removed = false;
                    failure = Some(first);
                    // Keep the ordinary refusal and never retry this automatic removal.
                } else {
                    match git_destructive(
                        root,
                        &[
                            std::ffi::OsStr::new("worktree"),
                            "remove".as_ref(),
                            "--force".as_ref(),
                            "--".as_ref(),
                            path_s,
                        ],
                    ) {
                        Ok(()) => {}
                        Err(forced) => {
                            removed = false;
                            failure = Some(if forced.to_string().is_empty() {
                                first
                            } else {
                                forced.to_string()
                            });
                        }
                    }
                }
            }
            DestructiveError::Failed(error) => {
                removed = false;
                failure = Some(error);
            }
        }
    }
    if !removed {
        let why = failure
            .take()
            .unwrap_or_else(|| "Git refused removal".to_string());
        match git_worktree_registration(root, &path) {
            Some(false) if !path.exists() && !worktree_paths_equal(&root_path, &path) => {
                removed = true;
                msg::info(&format!(
                    "Git-unregistered worktree directory at {} was already absent",
                    path.display()
                ));
            }
            Some(false) => {
                let m = format!(
                    "kept Git-unregistered path at {}: Git can no longer prove that this directory belongs to the worktree",
                    path.display()
                );
                msg::warn(&m);
                failure = Some(m);
            }
            Some(true) => {
                let m = format!(
                    "could not remove registered worktree at {} (uncommitted changes or read-only mount?): {why}",
                    path.display()
                );
                msg::warn(&m);
                failure = Some(m);
            }
            None => {
                let m = format!(
                    "could not remove worktree at {} (could not verify Git worktree registry): {why}",
                    path.display()
                );
                msg::warn(&m);
                failure = Some(m);
            }
        }
    }
    // The branch delete is gated on the removal having ACTUALLY happened. It
    // used to run unconditionally, so a failed removal (a read-only mount is the
    // common one) left the worktree sitting on disk with its branch ref deleted
    // out from under it — the worst of both outcomes, and `git branch -D` is
    // force, so the ref went without a merged-ness check.
    if delete_branch && !branch.is_empty() {
        if !removed {
            msg::warn(&format!(
                "kept branch {branch}: its worktree at {} is still on disk",
                path.display()
            ));
        } else if let Err(why) = git_destructive(root, &["branch", "-D", "--", branch]) {
            msg::warn(&format!("could not delete branch {branch}: {why}"));
        }
    }
    if removed {
        Ok(())
    } else {
        Err(failure.unwrap_or_else(|| format!("could not remove worktree at {}", path.display())))
    }
}

/// Ask Git whether `path` is one of the repository's registered worktrees.
/// `None` is deliberately fail-closed: a broken/unreadable repository is not
/// permission to recursively delete a directory.
fn git_worktree_registration(root: &Path, path: &Path) -> Option<bool> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let outcome = crate::git_run::git_run(
        root,
        &util::WORKTREE_LIST_Z,
        &crate::git_run::GitPolicy::read(worktree_list_deadline()),
        &cancel,
    );
    let porcelain = outcome.into_text().ok()?;
    let worktrees = util::parse_worktree_branches(&porcelain)?;
    Some(
        worktrees
            .iter()
            .any(|(listed, _)| worktree_paths_equal(Path::new(listed), path)),
    )
}

fn worktree_paths_equal(left: &Path, right: &Path) -> bool {
    left == right
        || (left.exists()
            && right.exists()
            && std::fs::canonicalize(left).ok() == std::fs::canonicalize(right).ok())
}

/// Why `worktree` (of the repository at `root`) must not be removed, checked
/// before anything is stopped or closed (THE-2736): the primary checkout, a
/// worktree owned by another thegn instance and a linked worktree locked with
/// `git worktree lock` are refused with a plain reason. Reads the `.git` file,
/// the owner marker and Git's `locked` marker only, no
/// subprocess. `None` means removal may go ahead; an unreadable `.git` is left
/// to the later steps, which fail closed on their own.
pub fn removal_refusal(root: &Path, worktree: &Path) -> Option<String> {
    if worktree_paths_equal(root, worktree) {
        return Some(format!(
            "{} is the repository's main checkout; it cannot be removed. Nothing was closed",
            worktree.display()
        ));
    }
    if let Some(reason) = crate::worktree_owner::refusal(root, worktree) {
        return Some(format!(
            "{} is {reason}; remove it from that instance, or run `thegn wt claim {}` to take it over. Nothing was closed",
            worktree.display(),
            worktree.display()
        ));
    }
    let marker = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let gitdir = marker
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?
        .trim();
    // `join` keeps an absolute gitdir as is and resolves a relative one.
    let reason = std::fs::read_to_string(worktree.join(gitdir).join("locked")).ok()?;
    let reason = reason.trim();
    let why = if reason.is_empty() {
        String::new()
    } else {
        format!(" ({reason})")
    };
    Some(format!(
        "{} is locked{why}; run `git worktree unlock {}` first. Nothing was closed",
        worktree.display(),
        worktree.display()
    ))
}

/// Reclaim a worktree's build artifacts (`target/`) while keeping the checkout
/// intact. Distinct from [`remove`], which deletes the whole worktree via `git
/// worktree remove`. Returns the bytes reclaimed.
///
/// Prefers `cargo clean` when a `Cargo.toml` and `cargo` are present: it
/// acquires cargo's build-directory lock, so a concurrent build *serializes*
/// (blocks) rather than racing a half-deleted tree. Falls back to removing
/// `target/` directly for non-cargo projects or when `cargo` is absent. A
/// missing `target/` is a no-op returning 0.
///
/// Callers are responsible for the safety guards (never the active worktree,
/// never one with a running build) — this function only does the reclaim.
///
/// The checkout's contents are untrusted: it runs unattended (monitor
/// auto-clean, hydrate on merge) on branches the user may never have built.
/// Cargo and rustup read `.cargo/config.toml` and `rust-toolchain.toml` from
/// the working directory upwards, and those can name a `rustc-wrapper` or a
/// toolchain `path` that `cargo clean` executes, or a `target-dir` it deletes
/// recursively. So cargo runs from the filesystem root, reaches the project
/// only through `--manifest-path`, and is pinned to `<path>/target` with
/// `--target-dir`. A symlinked `target` is not this checkout's build tree and
/// is left alone.
pub fn clean_target(path: &Path) -> std::io::Result<u64> {
    // Cargo is launched from `/` to avoid loading checkout-local Cargo and
    // rustup configuration. Resolve caller-relative inputs before changing
    // its cwd, retaining the original platform path representation.
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let target = path.join("target");
    if !std::fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(0);
    }
    let before = crate::disk::measure_worktree(&path).target_bytes;

    let has_cargo = path.join("Cargo.toml").is_file();
    let cleaned = if has_cargo && util::have("cargo") {
        // `cargo clean` takes the build lock, so it can't corrupt a concurrent
        // build — it waits. Fall back to rm if cargo errors (e.g. no toolchain).
        // Never inherit stdio: this runs inside the live host (monitor
        // auto-clean, hydrate on merge) and cargo's "Removed N files" line or
        // an error would land on the TUI's alternate screen. Keep stderr for
        // the log instead.
        match std::process::Command::new("cargo")
            .arg("clean")
            .arg("--manifest-path")
            .arg(path.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .current_dir(std::path::MAIN_SEPARATOR_STR)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
        {
            Ok(output) if output.status.success() => true,
            Ok(output) => {
                tracing::debug!(
                    target: "thegn::worktree",
                    path = %path.display(),
                    status = %output.status,
                    stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                    "cargo clean failed; removing target directly"
                );
                false
            }
            Err(error) => {
                tracing::debug!(
                    target: "thegn::worktree",
                    path = %path.display(),
                    %error,
                    "could not run cargo clean; removing target directly"
                );
                false
            }
        }
    } else {
        false
    };

    if !cleaned && std::fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
        std::fs::remove_dir_all(&target)?;
    }
    Ok(before)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RenameIntent {
    version: u32,
    old_branch: String,
    new_branch: String,
    old_path: String,
    new_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameRecovery {
    NotStarted,
    Completed,
    RolledBack,
}

const RENAME_INTENT_DIR: &str = "thegn-rename-state";
const RENAME_INTENT_FILE: &str = "intent.json";
const LEGACY_RENAME_INTENT_FILE: &str = "thegn-rename-intent.json";
const RENAME_INTENT_LIMIT: u64 = 1024 * 1024;

fn rename_intent_dir_path(root: &Path) -> PathBuf {
    util::git_common_dir(root).join(rename_intent_dir_name())
}

fn rename_intent_dir_name() -> String {
    #[cfg(unix)]
    {
        format!("{RENAME_INTENT_DIR}-{}", nix::unistd::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        RENAME_INTENT_DIR.to_owned()
    }
}

fn rename_intent_path(root: &Path) -> PathBuf {
    rename_intent_dir_path(root).join(RENAME_INTENT_FILE)
}

fn legacy_rename_intent_path(root: &Path) -> PathBuf {
    util::git_common_dir(root).join(LEGACY_RENAME_INTENT_FILE)
}

fn open_rename_intent_dir(root: &Path) -> std::io::Result<crate::fsperm::PrivateDir> {
    let name = rename_intent_dir_name();
    crate::fsperm::ensure_private_dir_beneath(&util::git_common_dir(root), Path::new(&name))
}

fn read_legacy_rename_intent(root: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let path = legacy_rename_intent_path(root);
    let file = match crate::fsperm::open_regular_file_nofollow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !crate::fsperm::owned_by_current_user(&file.metadata()?) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "legacy rename intent is owned by another user",
        ));
    }
    use std::io::Read as _;
    let mut bytes = Vec::new();
    file.take(RENAME_INTENT_LIMIT.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RENAME_INTENT_LIMIT {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "legacy rename intent exceeds the read limit",
        ));
    }
    Ok(Some(bytes))
}

fn write_rename_intent(root: &Path, intent: &RenameIntent) -> Result<(), String> {
    let path = rename_intent_path(root);
    let bytes = serde_json::to_vec(intent).map_err(|error| {
        format!(
            "could not encode rename intent at {}: {error}",
            path.display()
        )
    })?;
    open_rename_intent_dir(root)
        .map_err(|error| {
            format!(
                "could not access rename intent directory at {}: {error}",
                path.display()
            )
        })?
        .write_owner_only_atomic(RENAME_INTENT_FILE, &bytes)
        .map(|_| ())
        .map_err(|error| {
            format!(
                "could not write rename intent at {}: {error}",
                path.display()
            )
        })
}

fn clear_rename_intent(root: &Path) -> Result<(), String> {
    let path = rename_intent_path(root);
    let directory = open_rename_intent_dir(root).map_err(|error| {
        format!(
            "could not access rename intent directory at {}: {error}",
            path.display()
        )
    })?;
    directory.remove_file(RENAME_INTENT_FILE).map_err(|error| {
        format!(
            "could not remove rename intent at {}: {error}",
            path.display()
        )
    })?;
    let legacy = legacy_rename_intent_path(root);
    match std::fs::remove_file(&legacy) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "could not remove legacy rename intent at {}: {error}",
            legacy.display()
        )),
    }
}

fn registered_branch(root: &Path, path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "could not inspect worktree path {}: {error}",
                path.display()
            ));
        }
        Ok(_) => {}
    }
    let identity = inspect_registered(root, path).map_err(|error| error.to_string())?;
    Ok(Some(
        identity
            .branch()
            .map_or_else(Vec::new, |branch| branch.raw().to_vec()),
    ))
}

/// Reconcile an interrupted rename while holding the repository mutation lock.
pub fn reconcile_rename_intent(root: &Path) -> Result<Option<RenameRecovery>, String> {
    let _lock = acquire_mutation_lock(root).map_err(|error| {
        format!(
            "could not take the repository mutation lock at {}: {error}; retry",
            util::git_common_dir(root).join("thegn-git.lock").display()
        )
    })?;
    reconcile_rename_intent_locked(root)
}

/// Check whether a rename intent journal is present using filesystem metadata
/// only. This does not run git or acquire the repository mutation lock.
pub fn rename_intent_pending(root: &Path) -> Result<bool, String> {
    let path = rename_intent_path(root);
    // A probe must not create the state directory: the startup sweep calls this
    // for every registered repository, and creating it fails (or litters
    // `.git`) where the repository is read-only.
    let directory = match crate::fsperm::open_existing_dir_beneath(
        &util::git_common_dir(root),
        Path::new(&rename_intent_dir_name()),
    ) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "could not inspect rename intent at {}: {error}",
                path.display()
            ));
        }
    };
    if let Some(directory) = directory
        && directory
            .entry_exists_nofollow(RENAME_INTENT_FILE)
            .map_err(|error| {
                format!(
                    "could not inspect rename intent at {}: {error}",
                    path.display()
                )
            })?
    {
        return Ok(true);
    }
    match std::fs::symlink_metadata(legacy_rename_intent_path(root)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "could not inspect rename intent at {}: {error}",
            path.display()
        )),
    }
}

pub(crate) fn reconcile_rename_intent_locked(
    root: &Path,
) -> Result<Option<RenameRecovery>, String> {
    let path = rename_intent_path(root);
    // Every worktree creation reconciles first, so only look for the state
    // directory; it is created below solely to migrate a legacy journal.
    let existing = match crate::fsperm::open_existing_dir_beneath(
        &util::git_common_dir(root),
        Path::new(&rename_intent_dir_name()),
    ) {
        // The directory exists: re-open it through the creating helper, which
        // tightens the held directory to 0700 before anything is read or
        // migrated, and fails if owner-only access cannot be established.
        Ok(Some(_)) => Some(open_rename_intent_dir(root).map_err(|error| {
            format!(
                "could not secure rename intent directory at {}: {error}",
                path.display()
            )
        })?),
        Ok(None) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "could not read rename intent at {}: {error}",
                path.display()
            ));
        }
    };
    let stored = match &existing {
        Some(directory) => directory.read_regular(RENAME_INTENT_FILE, RENAME_INTENT_LIMIT),
        None => Ok(None),
    };
    let bytes = match stored {
        Ok(Some(bytes)) => bytes,
        Ok(None) => match read_legacy_rename_intent(root) {
            Ok(Some(bytes)) => {
                let directory = match existing {
                    Some(directory) => directory,
                    None => open_rename_intent_dir(root).map_err(|error| {
                        format!(
                            "could not migrate rename intent at {}: {error}",
                            path.display()
                        )
                    })?,
                };
                directory
                    .write_owner_only_atomic(RENAME_INTENT_FILE, &bytes)
                    .map_err(|error| {
                        format!(
                            "could not migrate rename intent at {}: {error}",
                            path.display()
                        )
                    })?;
                bytes
            }
            Ok(None) => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "could not read legacy rename intent at {}: {error}",
                    legacy_rename_intent_path(root).display()
                ));
            }
        },
        Err(error) => {
            return Err(format!(
                "could not read rename intent at {}: {error}",
                path.display()
            ));
        }
    };
    let intent: RenameIntent = serde_json::from_slice(&bytes)
        .map_err(|error| format!("malformed rename intent at {}: {error}", path.display()))?;
    if intent.version != 1 {
        return Err(format!(
            "unsupported rename intent at {} (version {})",
            path.display(),
            intent.version
        ));
    }
    if intent.old_branch == intent.new_branch
        || !crate::project::is_valid_branch_name(&intent.old_branch)
        || !crate::project::is_valid_branch_name(&intent.new_branch)
    {
        return Err(format!(
            "invalid branch names in rename intent at {}; journal kept",
            path.display()
        ));
    }

    let old_path = Path::new(&intent.old_path);
    let new_path = Path::new(&intent.new_path);
    let old_branch = intent.old_branch.as_bytes();
    let new_branch = intent.new_branch.as_bytes();
    let old_registered = registered_branch(root, old_path).map_err(|error| {
        format!(
            "rename intent at {} could not be classified: {error}; journal kept",
            path.display()
        )
    })?;
    let new_registered = registered_branch(root, new_path).map_err(|error| {
        format!(
            "rename intent at {} could not be classified: {error}; journal kept",
            path.display()
        )
    })?;
    for (worktree_path, registered) in [
        (old_path, old_registered.is_some()),
        (new_path, new_registered.is_some()),
    ] {
        if registered && let Some(reason) = crate::worktree_owner::refusal(root, worktree_path) {
            return Err(format!(
                "refusing rename recovery for foreign worktree at {}: {reason}; journal kept at {}",
                worktree_path.display(),
                path.display()
            ));
        }
    }
    let old_at_old = old_registered.as_deref() == Some(old_branch);
    let old_at_new = old_registered.as_deref() == Some(new_branch);
    let new_at_new = new_registered.as_deref() == Some(new_branch);
    let old_absent = old_registered.is_none();
    let new_absent = new_registered.is_none();
    let old_branch_exists = branch_exists_checked(root, &intent.old_branch).map_err(|error| {
        format!(
            "rename intent at {} could not be classified: {error}; journal kept",
            path.display()
        )
    })?;
    let new_branch_exists = branch_exists_checked(root, &intent.new_branch).map_err(|error| {
        format!(
            "rename intent at {} could not be classified: {error}; journal kept",
            path.display()
        )
    })?;

    if old_at_old && new_absent && !new_branch_exists {
        clear_rename_intent(root)?;
        return Ok(Some(RenameRecovery::NotStarted));
    }
    if new_at_new && old_absent && !old_branch_exists {
        clear_rename_intent(root)?;
        return Ok(Some(RenameRecovery::Completed));
    }
    if old_at_new && new_absent && !old_branch_exists {
        if git_destructive(
            root,
            &["branch", "-m", "--", &intent.new_branch, &intent.old_branch],
        )
        .is_ok()
        {
            clear_rename_intent(root)?;
            return Ok(Some(RenameRecovery::RolledBack));
        }
        return Err(format!(
            "SPLIT STATE: branch is now {} but the checkout is still at {}; restore with: git -C {} branch -m {} {}; an intent journal at {} lets the next rename finish the rollback",
            intent.new_branch,
            old_path.display(),
            shell_quote(&root.to_string_lossy()),
            shell_quote(&intent.new_branch),
            shell_quote(&intent.old_branch),
            path.display()
        ));
    }
    Err(format!(
        "an interrupted rename of {} → {} left an ambiguous state; journal kept at {}; inspect `git worktree list` and remove the journal after repairing",
        intent.old_branch,
        intent.new_branch,
        path.display()
    ))
}

/// Rename a worktree's branch (`git branch -m`) and move its checkout to the
/// collision-resistant path allocated for the new branch (`git worktree
/// move`). An owner-only intent journal records both exact paths before Git is
/// mutated. A later call to [`reconcile_rename_intent`] classifies a leftover
/// journal and rolls back the branch if a crash split the two Git steps. A
/// later worktree creation also reconciles a leftover journal under the same
/// repository mutation lock before checking its destination or running Git.
///
/// Shared by the new-worktree wizard's finalize-name step and the sidebar's
/// post-creation "rename worktree" action.
pub fn rename(
    root: &Path,
    old_path: &Path,
    old_branch: &str,
    new_branch: &str,
    cfg: &Config,
) -> Result<PathBuf, String> {
    if new_branch.is_empty() {
        return Err("new branch name is empty".into());
    }
    if new_branch == old_branch {
        return Ok(old_path.to_path_buf());
    }
    if !crate::project::is_valid_branch_name(old_branch) {
        return Err(format!(
            "{old_branch:?} is not a supported Git branch name; rename refused before any change"
        ));
    }
    // Validate before any mutation: an invalid ref would fail at `git branch
    // -m` anyway, and a name Git accepts but we cannot round-trip has no
    // business becoming a tab key or a path label.
    if !crate::project::is_valid_branch_name(new_branch) {
        return Err(format!(
            "{new_branch:?} is not a valid Git branch name; rename refused before any change"
        ));
    }
    let new_path = allocate_worktree_path(root, new_branch, cfg)
        .map_err(|e| format!("cannot allocate a checkout for {new_branch}: {e}"))?;
    if let Some(parent) = new_path.parent() {
        let _ = std::fs::create_dir_all(parent); // best-effort: dir prep: a later write reports the real failure
    }
    // As in `add_checked_with_state`: without the lock the preflight below
    // cannot fence a concurrent create/rename, so refuse rather than mutate.
    let _lock = acquire_mutation_lock(root).map_err(|error| {
        format!(
            "refusing to rename {old_branch} → {new_branch}: could not take the repository \
             mutation lock at {}: {error}; retry",
            util::git_common_dir(root).join("thegn-git.lock").display()
        )
    })?;
    if let Err(reason) = reconcile_rename_intent_locked(root) {
        return Err(format!(
            "refusing to rename {old_branch} → {new_branch}: {reason}"
        ));
    }
    if std::fs::symlink_metadata(&new_path).is_ok() {
        return Err(format!(
            "refusing to rename {old_branch} → {new_branch}: destination {} already exists. \
             Inspect it, then remove the leftover directory (after `git -C {} worktree prune`) \
             or choose another name",
            new_path.display(),
            root.display()
        ));
    }
    let identity = inspect_registered(root, old_path).map_err(|error| {
        format!("{old_path:?} is not a registered worktree on {old_branch}: {error}")
    })?;
    if identity.branch().map(|branch| branch.raw()) != Some(old_branch.as_bytes()) {
        return Err(format!(
            "{old_path:?} is not a registered worktree on {old_branch}"
        ));
    }
    let registered_old_path = identity.registered_path().as_path().to_path_buf();
    let Some(old_path_exact) = registered_old_path.to_str() else {
        return Err("cannot journal a non-UTF-8 path; rename refused before any change".into());
    };
    let Some(new_path_exact) = new_path.to_str() else {
        return Err("cannot journal a non-UTF-8 path; rename refused before any change".into());
    };
    let intent = RenameIntent {
        version: 1,
        old_branch: old_branch.to_owned(),
        new_branch: new_branch.to_owned(),
        old_path: old_path_exact.to_owned(),
        new_path: new_path_exact.to_owned(),
    };
    write_rename_intent(root, &intent)?;
    if let Err(why) = git_destructive(root, &["branch", "-m", "--", old_branch, new_branch]) {
        if let Err(error) = clear_rename_intent(root) {
            return Err(format!(
                "could not rename branch {old_branch} → {new_branch}: {why}; {error}"
            ));
        }
        return Err(format!(
            "could not rename branch {old_branch} → {new_branch}: {why}"
        ));
    }
    let move_error = match git_destructive(
        root,
        &["worktree", "move", "--", old_path_exact, new_path_exact],
    ) {
        Ok(()) => {
            if let Err(error) = clear_rename_intent(root) {
                tracing::warn!(target: "thegn::worktree", %error, path = %rename_intent_path(root).display(), "could not clear completed rename intent");
            }
            return Ok(new_path);
        }
        Err(why) => why,
    };
    if git_destructive(root, &["branch", "-m", "--", new_branch, old_branch]).is_ok() {
        if let Err(error) = clear_rename_intent(root) {
            tracing::warn!(target: "thegn::worktree", %error, path = %rename_intent_path(root).display(), "could not clear rolled-back rename intent");
        }
        return Err(format!(
            "moving the worktree to {} failed ({move_error}); the branch rename was rolled back to {old_branch}",
            new_path.display(),
        ));
    }
    Err(format!(
        "SPLIT STATE: branch is now {new_branch} but the checkout is still at {}; \
         restore with: git -C {} branch -m {} {}; an intent journal at {} lets the next rename finish the rollback",
        old_path.display(),
        shell_quote(&root.to_string_lossy()),
        shell_quote(new_branch),
        shell_quote(old_branch),
        rename_intent_path(root).display()
    ))
}

/// Single-quote a value for a copy-pasteable POSIX shell recovery command.
/// Recovery instructions carry branch names and paths that can contain
/// spaces; an unquoted command would silently do the wrong thing.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
#[path = "worktree_hook_fence_tests.rs"]
mod hook_fence_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn git_metadata_file_limit_is_independent_of_stdout_cap_and_trims_trailing_lines() {
        let dir = tempfile::tempdir().unwrap();
        let gitfile = dir.path().join(".git");
        let mut contents = b"gitdir: /tmp/admin".to_vec();
        contents.resize(contents.len() + 20 * 1024, b'\n');
        std::fs::write(&gitfile, &contents).unwrap();
        let read = read_small_file(&gitfile).unwrap();
        assert_eq!(trim_line_end(&read), b"gitdir: /tmp/admin");
        assert!(contents.len() < MAX_GIT_METADATA_FILE_SIZE);
        const { assert!(MAX_GIT_METADATA_FILE_SIZE < MAX_GIT_WORKTREE_LIST_OUTPUT) };
    }

    #[test]
    fn population_command_is_noninteractive_nonrecursive_and_fenced() {
        let path = Path::new("/tmp/example-worktree");
        let admin = Path::new("/tmp/example-common/worktrees/example");
        let command = worktree_population_command(path, admin, "deadbeef");
        let args = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == "core.hooksPath=/dev/null")
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == "core.fsmonitor=false")
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == "submodule.recurse=false")
        );
        assert!(args.iter().any(|argument| argument == "read-tree"));
        assert!(args.iter().any(|argument| argument == "deadbeef"));
        assert!(command.get_envs().any(|(key, value)| key.to_string_lossy()
            == "GIT_TERMINAL_PROMPT"
            && value.is_some_and(|value| value.to_string_lossy() == "0")));
    }

    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-wt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(&dir).unwrap();
        temp_repo_in(&dir);
        dir
    }

    fn temp_repo_in(dir: &Path) {
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t.t"],
            &["config", "user.name", "t"],
            // Hermetic against the developer's global signing setup: a
            // `commit.gpgsign = true` in ~/.gitconfig would make every test
            // commit require a live gpg agent.
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(util::git_cmd(dir).args(args).status().unwrap().success());
        }
    }

    #[test]
    fn removal_refusal_names_the_main_checkout_and_a_locked_worktree() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let path = scratch.path().join("feature");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                &path.to_string_lossy()
            ]
        ));

        let main = removal_refusal(&repo, &repo).expect("the main checkout is refused");
        assert!(main.contains("main checkout"), "{main}");
        assert_eq!(removal_refusal(&repo, &path), None);

        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "lock",
                "--reason",
                "on a usb disk",
                &path.to_string_lossy()
            ]
        ));
        let locked = removal_refusal(&repo, &path).expect("a locked worktree is refused");
        assert!(locked.contains("is locked (on a usb disk)"), "{locked}");
        assert!(locked.contains("git worktree unlock"), "{locked}");
        assert!(path.exists() && branch_exists(&repo, "feature"));
    }

    #[test]
    fn remove_detailed_refuses_when_the_mutation_lock_is_unavailable() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let path = repo.join(".wt-locked");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "locked",
                &path.to_string_lossy()
            ]
        ));
        let lock_path = util::git_common_dir(&repo).join("thegn-git.lock");
        std::fs::create_dir(&lock_path).unwrap();

        let error = remove_detailed(&repo, &path, "locked", true, true).unwrap_err();
        assert!(error.contains("mutation lock"), "{error}");
        assert!(
            error.contains(&lock_path.to_string_lossy().to_string()),
            "{error}"
        );
        assert!(path.exists(), "the worktree must remain untouched");
        assert!(branch_exists(&repo, "locked"), "the branch must remain");
    }

    #[test]
    fn remove_detailed_preserves_edits_without_discard_authorization() {
        let repo = temp_repo("dirty-no-discard");
        let path = repo.join(".wt-dirty-no-discard");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "dirty-no-discard",
                &path.to_string_lossy()
            ]
        ));
        let edit = path.join("local-edit.txt");
        std::fs::write(&edit, "keep me").unwrap();

        let error = remove_detailed(&repo, &path, "dirty-no-discard", false, false)
            .expect_err("Git must refuse dirty removal without discard authorization");

        assert!(error.contains("uncommitted changes"), "{error}");
        assert_eq!(std::fs::read_to_string(&edit).unwrap(), "keep me");
        assert!(path.exists());
        assert!(branch_exists(&repo, "dirty-no-discard"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_detailed_times_out_without_forcing_and_keeps_the_branch() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let path = repo.join(".wt-deadline");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "deadline",
                &path.to_string_lossy()
            ]
        ));

        // Inject a one-shot timeout for the initial remove. The fallback force
        // remove would succeed, so this deterministically checks that a
        // supervision failure is not retried with --force.
        WORKTREE_NEXT_DESTRUCTIVE_TIMEOUT.set(true);
        let result = remove_detailed(&repo, &path, "deadline", true, true);

        let Err(error) = result else {
            panic!("timed-out remove unexpectedly succeeded");
        };
        assert!(error.contains("timed out"), "{error}");
        assert!(path.exists(), "the worktree must remain");
        assert_eq!(branch_exists_checked(&repo, "deadline"), Ok(true));
    }

    #[test]
    fn branch_exists_checked_tells_absent_from_unverifiable() {
        let repo = temp_repo("checked-branch");
        assert_eq!(branch_exists_checked(&repo, "main"), Ok(true));
        assert_eq!(branch_exists_checked(&repo, "missing"), Ok(false));
        let not_repo = tempfile::tempdir().unwrap();
        let result = branch_exists_checked(not_repo.path(), "main");
        assert!(matches!(result, Err(error) if error.contains("not a git repository")));
    }

    #[test]
    fn branch_exists_best_effort_covers_present_absent_unborn_and_probe_failure() {
        let repo = temp_repo("best-effort-branch");
        assert!(branch_exists(&repo, "main"));
        assert!(!branch_exists(&repo, "missing"));

        let scratch = tempfile::tempdir().unwrap();
        let unborn = scratch.path().join("unborn");
        std::fs::create_dir(&unborn).unwrap();
        assert!(
            util::git_cmd(&unborn)
                .args(["-c", "commit.gpgsign=false", "init", "-q", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        assert!(!branch_exists(&unborn, "main"));

        WORKTREE_NEXT_BRANCH_PROBE_FAILURE.with(|failure| failure.set(true));
        assert!(!branch_exists(&repo, "main"));
    }

    #[test]
    fn checked_branch_set_refuses_a_non_repository() {
        let scratch = tempfile::tempdir().unwrap();
        let checked = BranchSet::load_checked(scratch.path());
        assert!(matches!(checked, Err(error) if error.contains("not a git repository")));
        assert!(branch_name_checked(scratch.path(), Some("feature"), &Config::default()).is_err());

        let best_effort = BranchSet::load(scratch.path());
        assert!(!best_effort.taken("main"));
    }

    #[test]
    fn checked_branch_set_matches_the_best_effort_set() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "feature"])
                .status()
                .unwrap()
                .success()
        );
        let other_worktree = scratch.path().join("other");
        let other_worktree = other_worktree.to_string_lossy().into_owned();
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "add", "-q", "-b", "other", &other_worktree])
                .status()
                .unwrap()
                .success()
        );

        let checked = BranchSet::load_checked(&repo).unwrap();
        let best_effort = BranchSet::load(&repo);
        for branch in ["main", "feature", "other"] {
            assert!(checked.taken(branch), "checked inventory omitted {branch}");
            assert!(
                best_effort.taken(branch),
                "best-effort inventory omitted {branch}"
            );
        }
        assert!(!checked.taken("free"));
        assert!(!best_effort.taken("free"));
    }

    #[test]
    fn checked_resolve_base_tells_detached_head_from_a_failed_probe() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let cfg = Config::default();
        assert_eq!(cfg.base_branch, "auto");
        assert_eq!(resolve_base_checked(&repo, &cfg).unwrap(), "main");

        assert!(
            util::git_cmd(&repo)
                .args(["checkout", "-q", "--detach"])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(resolve_base_checked(&repo, &cfg).unwrap(), "main");

        let not_repo = scratch.path().join("not-repo");
        std::fs::create_dir(&not_repo).unwrap();
        let result = resolve_base_checked(&not_repo, &cfg);
        assert!(matches!(result, Err(error) if error.contains("could not check repository type")));
    }

    #[test]
    fn checked_default_branch_reads_origin_head_then_main() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        assert_eq!(default_branch_checked(&repo).unwrap(), "main");

        assert!(
            util::git_cmd(&repo)
                .args([
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/trunk",
                ])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(default_branch_checked(&repo).unwrap(), "main");

        assert!(
            util::git_cmd(&repo)
                .args(["update-ref", "refs/remotes/origin/trunk", "HEAD"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args([
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/trunk",
                ])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(default_branch_checked(&repo).unwrap(), "trunk");

        let not_repo = scratch.path().join("not-repo");
        std::fs::create_dir(&not_repo).unwrap();
        assert!(default_branch_checked(&not_repo).is_err());
    }

    /// The no-origin/HEAD answer is remembered per repository (no git on a
    /// repeat call) and re-probed as soon as a ref it depends on moves.
    #[test]
    fn default_branch_is_memoised_per_repository_until_its_refs_change() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        assert_eq!(default_branch_checked(&repo).unwrap(), "main");
        let before = util::core_git_spawn_count();
        for _ in 0..5 {
            assert_eq!(default_branch_checked(&repo).unwrap(), "main");
        }
        assert_eq!(
            util::core_git_spawn_count(),
            before,
            "memo hits spawn no git"
        );

        assert!(
            util::git_cmd(&repo)
                .args(["update-ref", "refs/remotes/origin/trunk", "HEAD"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args([
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/trunk",
                ])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(default_branch_checked(&repo).unwrap(), "trunk");
    }

    #[test]
    fn default_branch_best_effort_uses_origin_main_master_and_head_fallbacks() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        assert_eq!(resolve_base(&repo, &Config::default()), "main");

        assert!(
            util::git_cmd(&repo)
                .args(["update-ref", "refs/remotes/origin/trunk", "HEAD"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args([
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/trunk",
                ])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(default_branch(&repo), "trunk");

        assert!(
            util::git_cmd(&repo)
                .args(["update-ref", "-d", "refs/remotes/origin/HEAD"])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(default_branch(&repo), "main");

        assert!(
            util::git_cmd(&repo)
                .args(["branch", "-m", "main", "master"])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(default_branch(&repo), "master");

        let unborn = scratch.path().join("unborn");
        std::fs::create_dir(&unborn).unwrap();
        assert!(
            util::git_cmd(&unborn)
                .args(["-c", "commit.gpgsign=false", "init", "-q", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(default_branch(&unborn), "HEAD");

        let not_repo = scratch.path().join("not-repo");
        std::fs::create_dir(&not_repo).unwrap();
        assert_eq!(default_branch(&not_repo), "HEAD");
        assert_eq!(resolve_base(&not_repo, &Config::default()), "HEAD");
    }

    #[test]
    fn checked_resolve_base_uses_default_branch_for_bare_repository() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        std::fs::create_dir(&source).unwrap();
        temp_repo_in(&source);

        let bare = scratch.path().join("bare");
        std::fs::create_dir(&bare).unwrap();
        assert!(
            util::git_cmd(&bare)
                .args(["init", "--bare", "-q", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        let bare_remote = bare.to_string_lossy().into_owned();
        assert!(
            util::git_cmd(&source)
                .args(["push", &bare_remote, "main"])
                .status()
                .unwrap()
                .success()
        );

        assert_eq!(
            resolve_base_checked(&bare, &Config::default()).unwrap(),
            "main"
        );
    }

    #[test]
    fn prune_registrations_reports_git_stderr() {
        let not_repo = tempfile::tempdir().unwrap();
        let result = prune_registrations(not_repo.path());
        assert!(matches!(result, Err(error) if error.contains("not a git repository")));
        let repo = temp_repo("prune-registrations");
        assert!(prune_registrations(&repo).is_ok());
    }

    #[test]
    fn remove_detailed_gives_up_when_the_mutation_lock_stays_held() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let path = repo.join(".wt-timeout");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "timeout",
                &path.to_string_lossy()
            ]
        ));
        let held = util::try_lock_git_mutations(&repo).unwrap();
        let worker_repo = repo.clone();
        let worker_path = path.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            WORKTREE_MUTATION_LOCK_WAIT_OVERRIDE.with(|wait| {
                wait.set(Some(Duration::from_millis(100)));
            });
            sender
                .send(remove_detailed(
                    &worker_repo,
                    &worker_path,
                    "timeout",
                    true,
                    true,
                ))
                .unwrap();
        });

        let received = receiver.recv_timeout(Duration::from_secs(10));
        drop(held);
        worker.join().unwrap();
        let error = received
            .expect("worktree removal must return while the lock remains held")
            .unwrap_err();
        assert!(error.contains("mutation lock"), "{error}");
        assert!(error.contains("timed out"), "{error}");
        assert!(path.exists(), "the worktree must remain untouched");
        assert!(branch_exists(&repo, "timeout"), "the branch must remain");
    }

    #[test]
    fn add_gives_up_when_the_mutation_lock_stays_held() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let path = repo.join(".wt-timeout-add");
        let cfg = scratch_cfg(&repo);
        let held = util::try_lock_git_mutations(&repo).unwrap();
        let worker_repo = repo.clone();
        let worker_path = path.clone();
        let worker_cfg = cfg.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            WORKTREE_MUTATION_LOCK_WAIT_OVERRIDE.with(|wait| {
                wait.set(Some(Duration::from_millis(100)));
            });
            sender
                .send(add_checked_with_state(
                    &worker_repo,
                    "timeout-add",
                    "main",
                    &worker_path,
                    &worker_cfg,
                ))
                .unwrap();
        });

        let received = receiver.recv_timeout(Duration::from_secs(10));
        drop(held);
        worker.join().unwrap();
        let error = received
            .expect("worktree creation must return while the lock remains held")
            .unwrap_err();
        assert!(error.lock_unavailable);
        assert!(error.message.contains("timed out"), "{}", error.message);
        assert!(!path.exists());
        assert!(!branch_exists(&repo, "timeout-add"));
    }

    #[cfg(unix)]
    #[test]
    fn add_releases_the_repository_lock_before_checkout_materialization() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);

        let marker = scratch.path().join("smudge-started");
        let release = scratch.path().join("smudge-release");
        assert!(
            util::git_cmd(&repo)
                .args(["config", "filter.slow.smudge"])
                .arg(format!(
                    "touch {}; while [ ! -e {} ]; do sleep 0.01; done; cat",
                    shell_quote(&marker.to_string_lossy()),
                    shell_quote(&release.to_string_lossy())
                ))
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args(["config", "filter.slow.clean", "cat"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.join(".gitattributes"), "slow.txt filter=slow\n").unwrap();
        std::fs::write(repo.join("slow.txt"), "checkout payload\n").unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["add", ".gitattributes", "slow.txt"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args(["commit", "-q", "-m", "add filtered file"])
                .status()
                .unwrap()
                .success()
        );

        let cfg = scratch_cfg(&repo);
        let path = repo.join(".wt-materialize-outside-lock");
        let worker_repo = repo.clone();
        let worker_path = path.clone();
        let worker = std::thread::spawn(move || {
            add_checked_with_state(
                &worker_repo,
                "materialize-outside-lock",
                "main",
                &worker_path,
                &cfg,
            )
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(marker.exists(), "the delayed checkout filter did not start");
        let lock = util::try_lock_git_mutations_within(&repo, Duration::from_millis(500))
            .expect("another repository mutation must proceed during checkout materialization");
        drop(lock);
        assert!(
            util::git_cmd(&repo)
                .args([
                    "commit",
                    "--allow-empty",
                    "-q",
                    "-m",
                    "advance base during checkout"
                ])
                .status()
                .unwrap()
                .success()
        );
        let advanced = util::git_cmd(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(advanced.status.success());
        let advanced = String::from_utf8_lossy(&advanced.stdout).trim().to_owned();
        assert!(
            util::git_cmd(&repo)
                .args([
                    "update-ref",
                    "refs/heads/materialize-outside-lock",
                    &advanced
                ])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(release, "continue\n").unwrap();
        worker
            .join()
            .unwrap()
            .expect("worktree creation must finish after its checkout filter");
        assert_eq!(
            std::fs::read_to_string(path.join("slow.txt")).unwrap(),
            "checkout payload\n"
        );
        let branch_tip = util::git_cmd(&repo)
            .args(["rev-parse", "refs/heads/materialize-outside-lock"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&branch_tip.stdout).trim(), advanced);
    }

    #[test]
    fn concurrent_creates_all_finish_after_queueing_for_the_repository_lock() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let cfg = scratch_cfg(&repo);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(4));
        let workers = ["queued-one", "queued-two", "queued-three"]
            .into_iter()
            .map(|branch| {
                let worker_repo = repo.clone();
                let worker_path = repo.join(format!(".wt-{branch}"));
                let worker_cfg = cfg.clone();
                let worker_gate = std::sync::Arc::clone(&gate);
                std::thread::spawn(move || {
                    worker_gate.wait();
                    let result =
                        add_checked(&worker_repo, branch, "main", &worker_path, &worker_cfg);
                    (branch, worker_path, result)
                })
            })
            .collect::<Vec<_>>();
        gate.wait();
        for worker in workers {
            let (branch, path, result) = worker.join().unwrap();
            result.unwrap_or_else(|error| panic!("queued create {branch} failed: {error}"));
            assert!(path.join(".git").exists());
            assert!(branch_exists(&repo, branch));
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_checkout_rolls_back_registration_and_owned_branch_for_retry() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        assert!(
            util::git_cmd(&repo)
                .args(["config", "filter.fail.smudge", "exit 1"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args(["config", "filter.fail.clean", "cat"])
                .status()
                .unwrap()
                .success()
        );
        // Git ignores a failing smudge filter unless the driver is required.
        assert!(
            util::git_cmd(&repo)
                .args(["config", "filter.fail.required", "true"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.join(".gitattributes"), "fail.txt filter=fail\n").unwrap();
        std::fs::write(repo.join("fail.txt"), "materialization fails\n").unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["add", ".gitattributes", "fail.txt"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args(["commit", "-q", "-m", "add failing filter"])
                .status()
                .unwrap()
                .success()
        );

        let path = repo.join(".wt-retry-after-checkout-failure");
        let cfg = scratch_cfg(&repo);
        let error =
            add_checked(&repo, "retry-after-checkout-failure", "main", &path, &cfg).unwrap_err();
        assert!(error.contains("checkout failed"), "{error}");
        assert!(!path.exists());
        assert!(!branch_exists(&repo, "retry-after-checkout-failure"));

        assert!(
            util::git_cmd(&repo)
                .args(["config", "filter.fail.smudge", "cat"])
                .status()
                .unwrap()
                .success()
        );
        add_checked(&repo, "retry-after-checkout-failure", "main", &path, &cfg).unwrap();
        assert!(path.join("fail.txt").exists());
    }

    #[test]
    fn add_reports_why_the_mutation_lock_was_unavailable() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let linked_root = repo.join(".wt-control");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "control",
                &linked_root.to_string_lossy(),
            ]
        ));
        let lock_path = util::git_common_dir(&linked_root).join("thegn-git.lock");
        std::fs::create_dir(&lock_path).unwrap();
        let path = repo.join(".wt-target");
        let lock_error = match util::try_lock_git_mutations(&linked_root) {
            Ok(_) => panic!("a directory at the lock path must be rejected"),
            Err(error) => error.to_string(),
        };

        let cfg = scratch_cfg(&repo);
        let error =
            add_checked_with_state(&linked_root, "target", "main", &path, &cfg).unwrap_err();
        assert!(error.lock_unavailable);
        assert!(
            error
                .message
                .contains(&lock_path.to_string_lossy().to_string())
        );
        assert!(error.message.contains(&lock_error));
        assert!(error.message.contains("mutation lock"));
        assert!(!path.exists());
        assert!(!branch_exists(&repo, "target"));
    }

    #[test]
    fn rename_refuses_when_the_mutation_lock_is_unavailable() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let path = repo.join(".wt-old");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "old",
                &path.to_string_lossy()
            ]
        ));
        let lock_path = util::git_common_dir(&repo).join("thegn-git.lock");
        std::fs::create_dir(&lock_path).unwrap();

        let cfg = scratch_cfg(&repo);
        let error = rename(&repo, &path, "old", "new", &cfg).unwrap_err();
        assert!(error.contains("mutation lock"), "{error}");
        assert!(
            error.contains(&lock_path.to_string_lossy().to_string()),
            "{error}"
        );
        assert!(branch_exists(&repo, "old"));
        assert!(!branch_exists(&repo, "new"));
        assert!(path.exists());
    }

    #[test]
    fn candidate_name_uses_prefix_and_scheme() {
        let mut cfg = Config {
            branch_prefix: "x/".into(),
            ..Default::default()
        };
        let name = candidate_name(&cfg);
        let tail = name.strip_prefix("x/").expect("prefix");
        let (adj, noun) = tail.split_once('-').expect("adj-noun");
        assert!(ADJ.contains(&adj));
        assert!(NOUN.contains(&noun));

        cfg.name_scheme = NameScheme::Numbered;
        assert_eq!(candidate_name(&cfg), "x/pane");
    }

    #[test]
    fn branch_name_checked_refuses_a_name_without_alphanumerics() {
        let repo = temp_repo("empty-slug");
        let cfg = Config::default();
        assert_eq!(human_base("!!!", &cfg), cfg.branch_prefix);
        let err = branch_name_checked(&repo, Some("!!!"), &cfg).unwrap_err();
        assert!(err.contains("no letters or digits"), "{err}");
        let _ = std::fs::remove_dir_all(&repo); // best-effort: test cleanup
    }

    #[test]
    fn branch_name_checked_refuses_when_an_ancestor_branch_exists() {
        let repo = temp_repo("ancestor-branch");
        assert!(util::git_ok(&repo, &["branch", "thegn"]));
        let cfg = Config {
            branch_prefix: "thegn/".into(),
            ..Config::default()
        };
        // On a worker thread: the regression is an endless dedupe loop, which
        // must fail this test rather than hang the suite.
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_repo = repo.clone();
        std::thread::spawn(move || {
            tx.send(branch_name_checked(&worker_repo, Some("lane"), &cfg))
                .expect("test receiver outlives the worker");
        });
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("branch_name_checked spun on an ancestor collision")
            .unwrap_err();
        assert!(err.contains("branch 'thegn' already exists"), "{err}");
        let taken = BranchSet::from_names(["thegn".to_string()]);
        assert_eq!(taken.ancestor_taken("thegn/lane"), Some("thegn"));
        assert_eq!(taken.ancestor_taken("thegn-lane"), None);
        let _ = std::fs::remove_dir_all(&repo); // best-effort: test cleanup
    }

    #[test]
    fn human_base_slugifies() {
        let cfg = Config::default();
        assert_eq!(
            human_base("My Fix!", &cfg),
            format!("{}my-fix", cfg.branch_prefix)
        );
    }

    #[test]
    fn issue_branch_name_expands_every_token() {
        assert_eq!(
            issue_branch_name(
                DEFAULT_ISSUE_BRANCH_TEMPLATE,
                "linear",
                "ENG-42",
                "Fix the login race"
            ),
            "eng-42-fix-the-login-race"
        );
        assert_eq!(
            issue_branch_name("{provider}/{identifier}", "github", "#7", "ignored"),
            "github-7"
        );
        // A blank template falls back to the default.
        assert_eq!(issue_branch_name("  ", "linear", "ENG-1", "Hi"), "eng-1-hi");
        // Literal text and unknown tokens are kept, sanitized.
        assert_eq!(
            issue_branch_name("wip {identifier} {owner}", "jira", "OPS-3", "x"),
            "wip-ops-3-owner"
        );
    }

    #[test]
    fn issue_title_tokens_are_not_reinterpreted_as_template_directives() {
        assert_eq!(
            issue_branch_name("{identifier}-{slug}", "linear", "ENG-42", "fix {provider}"),
            "eng-42-fix-provider"
        );
    }

    #[test]
    fn issue_branch_name_defaults_missing_fields() {
        assert_eq!(
            issue_branch_name("{identifier}-{slug}", "", "", ""),
            "issue"
        );
        assert_eq!(
            issue_branch_name("{provider}-{identifier}", "", "", "t"),
            "tracker-issue"
        );
        // An empty title drops out instead of leaving a dangling dash.
        assert_eq!(
            issue_branch_name(DEFAULT_ISSUE_BRANCH_TEMPLATE, "linear", "ENG-9", ""),
            "eng-9"
        );
        // A template that sanitizes to nothing still yields a usable name.
        assert_eq!(issue_branch_name("!!!", "linear", "ENG-9", "t"), "issue");
    }

    #[test]
    fn issue_branch_name_sanitizes_hostile_and_long_titles() {
        let name = issue_branch_name(
            DEFAULT_ISSUE_BRANCH_TEMPLATE,
            "linear",
            "ENG-5",
            "../../etc/passwd; rm -rf ~ `x` café: ~^:?*[\\",
        );
        assert_eq!(name, "eng-5-etc-passwd-rm-rf-x-caf");
        assert!(crate::git_operand::branch_name(&name).is_ok());

        let long = issue_branch_name(
            DEFAULT_ISSUE_BRANCH_TEMPLATE,
            "linear",
            "ENG-5",
            &"word ".repeat(40),
        );
        assert!(long.chars().count() <= ISSUE_BRANCH_MAX_CHARS);
        assert!(!long.ends_with('-'), "{long}");
    }

    #[test]
    fn issue_branch_name_collisions_are_suffixed_by_dedupe() {
        let cfg = Config::default();
        let tail = issue_branch_name(DEFAULT_ISSUE_BRANCH_TEMPLATE, "linear", "ENG-42", "Fix");
        let base = human_base(&tail, &cfg);
        let taken = BranchSet::from_names([base.clone(), format!("{base}-1")]);
        assert_eq!(dedupe(&base, &taken), format!("{base}-2"));
        // A free name is used as-is.
        assert_eq!(dedupe(&base, &BranchSet::from_names([])), base);
    }

    #[test]
    fn dedupe_suffixes_until_free() {
        let taken = BranchSet::from_names(["a".into(), "a-1".into()]);
        assert_eq!(dedupe("a", &taken), "a-2");
        assert_eq!(dedupe("b", &taken), "b");
    }

    #[test]
    fn dedupe_terminates_when_an_ancestor_branch_is_taken() {
        // `feat` exists, so Git can never create `feat/x` or any `feat/x-N`;
        // the suffix loop used to spin forever on this input.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let taken = BranchSet::from_names(["feat".into()]);
            let _ = tx.send(dedupe("feat/x", &taken)); // best-effort: receiver may have timed out
        });
        let result = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("dedupe must terminate when an ancestor branch is taken");
        assert_eq!(result, "feat/x");
        let taken = BranchSet::from_names(["feat/x/y".into()]);
        assert_eq!(dedupe("feat/x", &taken), "feat/x-1");
    }

    #[test]
    fn branch_name_checked_refuses_a_taken_ancestor() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let cfg = Config {
            branch_prefix: "lanes/".into(),
            ..Default::default()
        };
        assert!(util::git_ok(&repo, &["branch", "lanes"]));
        assert!(util::git_ok(&repo, &["tag", "lanes"]));
        let error = branch_name_checked(&repo, Some("lane"), &cfg).unwrap_err();
        assert!(
            error.contains("cannot be created because branch 'lanes' already exists"),
            "{error}"
        );
    }

    #[test]
    fn add_keeps_a_dash_base_as_an_operand() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let path = scratch.path().join("lane");
        // Unfenced, Git parsed this base as the `--no-checkout` flag and
        // created a worktree off HEAD; it must be refused as a bad ref.
        let error =
            add_checked_with_state(&repo, "lane", "--no-checkout", &path, &Config::default())
                .unwrap_err();
        assert!(!error.branch_created, "{error:?}");
        assert!(!path.exists(), "{error:?}");
        assert_eq!(branch_exists_checked(&repo, "lane"), Ok(false));
    }

    #[test]
    fn in_repo_add_keeps_an_unterminated_exclude_pattern_intact() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let exclude = repo.join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "*.log").unwrap();
        let cfg = Config {
            worktree_mode: WorktreeMode::InRepo,
            ..Default::default()
        };
        add_checked_with_state(&repo, "lane", "main", &repo.join(".worktrees/lane"), &cfg).unwrap();
        let contents = std::fs::read_to_string(&exclude).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines, ["*.log", ".worktrees/"], "{contents:?}");
    }

    #[test]
    fn in_repo_add_writes_the_exclude_of_a_gitdir_file_checkout() {
        // A checkout whose `.git` is a gitdir file (submodule-style) keeps
        // `info/exclude` in its common dir, not under `<root>/.git/`.
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let separate = scratch.path().join("separate.git");
        assert!(util::git_ok(
            &repo,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--separate-git-dir",
                &separate.to_string_lossy()
            ]
        ));
        for args in [
            &["config", "user.email", "t@t.t"][..],
            &["config", "user.name", "t"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(util::git_ok(&repo, args));
        }
        assert!(repo.join(".git").is_file());
        let exclude = separate.join("info/exclude");
        // Git's init template may ship an exclude file; start without one.
        let _ = std::fs::remove_file(&exclude);
        assert!(
            !exclude.exists(),
            "Git's absent exclude file must be created"
        );
        let cfg = Config {
            worktree_mode: WorktreeMode::InRepo,
            ..Default::default()
        };
        add_checked_with_state(&repo, "lane", "main", &repo.join(".worktrees/lane"), &cfg).unwrap();
        let contents = std::fs::read_to_string(&exclude).unwrap();
        assert!(
            contents.lines().any(|line| line == ".worktrees/"),
            "{contents:?}"
        );
        assert!(util::git_ok(
            &repo,
            &["check-ignore", "-q", ".worktrees/lane"]
        ));
    }

    #[test]
    fn in_repo_add_does_not_edit_exclude_when_mutation_lock_times_out() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let exclude = util::git_common_dir(&repo).join("info/exclude");
        let before = std::fs::read(&exclude).unwrap_or_default();
        let held = util::try_lock_git_mutations(&repo).unwrap();
        WORKTREE_MUTATION_LOCK_WAIT_OVERRIDE.set(Some(Duration::from_millis(1)));
        let cfg = Config {
            worktree_mode: WorktreeMode::InRepo,
            ..Default::default()
        };
        let result =
            add_checked_with_state(&repo, "lane", "main", &repo.join(".worktrees/lane"), &cfg);
        WORKTREE_MUTATION_LOCK_WAIT_OVERRIDE.set(None);
        drop(held);
        assert!(result.unwrap_err().lock_unavailable);
        assert_eq!(std::fs::read(&exclude).unwrap_or_default(), before);
    }

    #[cfg(unix)]
    #[test]
    fn in_repo_add_does_not_follow_a_symlinked_gitdir_exclude() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let separate = scratch.path().join("separate.git");
        assert!(util::git_ok(
            &repo,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--separate-git-dir",
                &separate.to_string_lossy()
            ]
        ));
        for args in [
            &["config", "user.email", "t@t.t"][..],
            &["config", "user.name", "t"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(util::git_ok(&repo, args));
        }
        let outside = scratch.path().join("outside-exclude");
        std::fs::write(&outside, b"*.important\n").unwrap();
        let exclude = separate.join("info/exclude");
        std::fs::remove_file(&exclude).unwrap();
        std::os::unix::fs::symlink(&outside, &exclude).unwrap();
        let cfg = Config {
            worktree_mode: WorktreeMode::InRepo,
            ..Default::default()
        };
        add_checked_with_state(&repo, "lane", "main", &repo.join(".worktrees/lane"), &cfg).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"*.important\n");
    }

    #[test]
    fn git_exclude_rule_matching_uses_trailing_space_semantics() {
        assert!(contains_git_exclude_rule(b".worktrees/  \n"));
        assert!(!contains_git_exclude_rule(".worktrees/\u{a0}\n".as_bytes()));
        assert!(!contains_git_exclude_rule(b".worktrees/\\ \n"));
    }

    #[test]
    fn branch_set_load_sees_heads_and_worktree_branches() {
        let repo = temp_repo("set");
        assert!(util::git_ok(&repo, &["branch", "feature"]));
        let wt = repo.join(".wt-other");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "other",
                &wt.to_string_lossy(),
                "main",
            ]
        ));
        let set = BranchSet::load(&repo);
        assert!(set.taken("main"));
        assert!(set.taken("feature"));
        assert!(set.taken("other"));
        assert!(!set.taken("free"));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn branch_name_dedupes_against_repo() {
        let repo = temp_repo("name");
        let cfg = Config::default();
        let first = branch_name_checked(&repo, Some("dup"), &cfg).unwrap();
        assert_eq!(first, format!("{}dup", cfg.branch_prefix));
        assert!(util::git_ok(&repo, &["branch", &first]));
        assert_eq!(
            branch_name_checked(&repo, Some("dup"), &cfg).unwrap(),
            format!("{first}-1")
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn failed_add_reports_preexisting_branch_without_claiming_it() {
        let repo = temp_repo("add-state");
        let path = repo.join(".wt-existing-branch");
        let error = add_checked_with_state(&repo, "main", "main", &path, &Config::default())
            .expect_err("git must reject creating an existing branch");
        assert!(!error.branch_created);
        assert!(branch_exists(&repo, "main"));
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn lock_contention_is_told_apart_from_real_refusals() {
        assert!(is_lock_contention(
            "error: cannot lock ref 'refs/heads/x': Unable to create '/r/.git/refs/heads/x.lock': File exists."
        ));
        assert!(is_lock_contention(
            "fatal: Unable to create '/r/.git/packed-refs.lock': File exists."
        ));
        assert!(!is_lock_contention(
            "error: the branch 'x' is not fully merged"
        ));
        assert!(!is_lock_contention("error: branch 'x' not found."));
    }

    #[test]
    fn branch_delete_retries_a_held_ref_lock_then_succeeds() {
        let repo = temp_repo("retry-lock");
        let path = repo.join(".wt-locked");
        assert!(util::git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "locked",
                &path.to_string_lossy()
            ]
        ));
        let lock = repo.join(".git/refs/heads/locked.lock");
        std::fs::write(&lock, "").unwrap();
        let release = lock.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            let _ = std::fs::remove_file(release); // best-effort: test helper
        });
        assert!(remove_detailed(&repo, &path, "locked", true, true).is_ok());
        t.join().unwrap();
        assert!(
            !branch_exists(&repo, "locked"),
            "retry must land the delete"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn destructive_refusal_with_empty_stderr_names_the_command() {
        let repo = temp_repo("empty-stderr");
        // `git config --get` of a missing key exits 1 with empty stderr, the
        // shape a silent destructive failure has.
        let err = git_destructive(&repo, &["config", "--get", "thegn.missing"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "git config --get thegn.missing exited with 1",
        );
        let _ = std::fs::remove_dir_all(&repo); // best-effort: test cleanup
    }

    #[cfg(unix)]
    #[test]
    fn remove_detailed_handles_a_non_utf8_worktree_path() {
        use std::os::unix::ffi::OsStrExt;
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        temp_repo_in(&repo);
        let name = std::ffi::OsStr::from_bytes(b"lane-\xff");
        let checkout = scratch.path().join(name);
        match std::fs::create_dir(&checkout) {
            Ok(()) => std::fs::remove_dir(&checkout).unwrap(),
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                tracing::warn!(%error, "skipping: filesystem rejects non-UTF-8 names");
                let _ = std::fs::remove_dir_all(&repo);
                return;
            }
            Err(error) => panic!("unexpected scratch collision: {error}"),
        }
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "add", "-q", "-b", "odd"])
                .arg(&checkout)
                .status()
                .unwrap()
                .success()
        );
        assert!(checkout.is_dir());
        remove_detailed(&repo, &checkout, "odd", true, false).unwrap();
        assert!(!checkout.exists(), "the exact path must be removed");
        assert!(!branch_exists(&repo, "odd"));
    }

    #[test]
    fn non_contention_failure_is_not_retried_and_carries_git_reason() {
        let repo = temp_repo("no-retry");
        WORKTREE_DESTRUCTIVE_ATTEMPTS.set(0);
        let err = git_destructive(&repo, &["branch", "-D", "nope"]).unwrap_err();
        assert!(
            err.to_string().contains("nope"),
            "git's own reason is kept: {err}"
        );
        assert_eq!(
            WORKTREE_DESTRUCTIVE_ATTEMPTS.get(),
            1,
            "a non-contention failure must not be retried"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn concurrent_removals_in_one_repo_all_land() {
        let repo = temp_repo("concurrent");
        let mut jobs = Vec::new();
        for i in 0..4 {
            let path = repo.join(format!(".wt-c{i}"));
            let branch = format!("c{i}");
            assert!(util::git_ok(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &branch,
                    &path.to_string_lossy()
                ]
            ));
            jobs.push((path, branch));
        }
        let handles: Vec<_> = jobs
            .iter()
            .cloned()
            .map(|(path, branch)| {
                let repo = repo.clone();
                std::thread::spawn(move || remove_detailed(&repo, &path, &branch, true, true))
            })
            .collect();
        for h in handles {
            h.join().unwrap().expect("every removal lands");
        }
        for (path, branch) in &jobs {
            assert!(!path.exists());
            assert!(!branch_exists(&repo, branch));
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_detailed_reports_why_for_an_unowned_directory() {
        let repo = temp_repo("why");
        let path = repo.join(".wt-orphan2");
        std::fs::create_dir_all(&path).unwrap();
        let err = remove_detailed(&repo, &path, "", false, false).unwrap_err();
        assert!(err.contains("Git-unregistered"), "{err}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_keeps_a_git_unregistered_directory_without_proof_of_ownership() {
        let repo = temp_repo("remove-orphan");
        let path = repo.join(".wt-orphan");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("leftover.txt"), "stale").unwrap();
        assert!(util::git_ok(&repo, &["branch", "orphan"]));

        assert!(!remove(&repo, &path, "orphan", true));
        assert!(
            path.exists(),
            "an unregistered path may contain replacement data"
        );
        assert!(
            branch_exists(&repo, "orphan"),
            "branch deletion is refused while the path remains"
        );
        assert!(repo.exists(), "the repository root is preserved");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_keeps_an_unregistered_directory_for_a_bare_repo() {
        let repo = std::env::temp_dir().join(format!("tg-wt-bare-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["init", "--bare", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let path = repo.join(".wt-orphan");
        std::fs::create_dir_all(&path).unwrap();

        assert!(!remove(&repo, &path, "", false));
        assert!(path.exists(), "the unauthenticated directory is retained");
        assert!(repo.exists(), "the bare repository root is preserved");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_accepts_an_already_absent_unregistered_path() {
        let repo = temp_repo("remove-absent");
        let path = repo.join(".wt-gone");
        assert!(util::git_ok(&repo, &["branch", "gone"]));

        assert!(remove(&repo, &path, "gone", true));
        assert!(!branch_exists(&repo, "gone"));

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_keeps_an_unregistered_directory_with_a_git_marker() {
        let repo = temp_repo("remove-unregistered-checkout");
        let path = repo.join(".wt-marker");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(".git"), "gitdir: /somewhere").unwrap();

        assert!(!remove(&repo, &path, "", false));
        assert!(path.exists(), "a possible checkout is retained");
        assert!(
            path.join(".git").exists(),
            "the checkout marker is retained"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn clean_target_does_not_let_cargo_write_to_the_terminal() {
        const CHILD_ENV: &str = "THEGN_CLEAN_TARGET_STDIO_CHILD";
        const PROJECT_ENV: &str = "THEGN_CLEAN_TARGET_STDIO_PROJECT";
        const STDERR_MARKER: &str = "CARGO_CLEAN_STDERR_SENTINEL";

        if std::env::var_os(CHILD_ENV).is_some() {
            let project = PathBuf::from(std::env::var_os(PROJECT_ENV).unwrap());
            clean_target(&project).unwrap();
            return;
        }

        let scratch = tempfile::tempdir().unwrap();
        let bin = scratch.path().join("bin");
        let project = scratch.path().join("project");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(project.join("target/debug")).unwrap();
        std::fs::write(project.join("Cargo.toml"), b"[package]\n").unwrap();
        std::fs::write(project.join("target/debug/bin"), vec![0u8; 16]).unwrap();
        let mark = scratch.path().join("stdio");
        let cargo = bin.join("cargo");
        std::fs::write(
            &cargo,
            format!(
                "#!/bin/sh\n\
                 if [ /dev/stdout -ef /dev/null ]; then out=null; else out=inherited; fi\n\
                 if [ /dev/stdin -ef /dev/null ]; then in=null; else in=inherited; fi\n\
                 printf '%s %s\\n' \"$out\" \"$in\" > '{}'\n\
                 echo '     Removed 3 files'\n\
                 echo '{}' >&2\n",
                mark.display(),
                STDERR_MARKER
            ),
        )
        .unwrap();
        crate::fsperm::make_executable_for_test(&cargo).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worktree::tests::clean_target_does_not_let_cargo_write_to_the_terminal",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(PROJECT_ENV, project.as_os_str())
            .env("PATH", bin.as_os_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child test failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output
                .stderr
                .windows(STDERR_MARKER.len())
                .any(|window| window == STDERR_MARKER.as_bytes()),
            "cargo stderr reached the child's parent stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&mark).unwrap().trim(),
            "null null",
            "cargo clean must not inherit the host's stdout/stdin"
        );
    }

    #[cfg(unix)]
    #[test]
    fn clean_target_resolves_relative_cargo_paths_before_changing_cwd() {
        const CHILD_ENV: &str = "THEGN_CLEAN_TARGET_RELATIVE_CHILD";
        const RECORD_ENV: &str = "THEGN_CLEAN_TARGET_RELATIVE_RECORD";

        if std::env::var_os(CHILD_ENV).is_some() {
            clean_target(Path::new("project")).unwrap();
            return;
        }

        let scratch = tempfile::tempdir().unwrap();
        let bin = scratch.path().join("bin");
        let project = scratch.path().join("project");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(project.join("target/debug")).unwrap();
        std::fs::write(project.join("Cargo.toml"), b"[package]\n").unwrap();
        std::fs::write(
            project.join("rust-toolchain.toml"),
            "[toolchain]\npath = \"/tmp/untrusted-rustup-toolchain\"\n",
        )
        .unwrap();
        std::fs::write(project.join("target/debug/artifact"), b"artifact").unwrap();
        let record = scratch.path().join("cargo-args");
        let cargo = bin.join("cargo");
        std::fs::write(
            &cargo,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$@\" > \"$THEGN_CLEAN_TARGET_RELATIVE_RECORD\"\n",
        )
        .unwrap();
        crate::fsperm::make_executable_for_test(&cargo).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worktree::tests::clean_target_resolves_relative_cargo_paths_before_changing_cwd",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(RECORD_ENV, &record)
            .env("PATH", &bin)
            .current_dir(scratch.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child test failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let arguments = std::fs::read_to_string(record).unwrap();
        let expected = format!(
            "/\nclean\n--manifest-path\n{}\n--target-dir\n{}\n",
            project.join("Cargo.toml").display(),
            project.join("target").display()
        );
        assert_eq!(arguments, expected);
        assert!(project.join("target/debug/artifact").exists());
    }

    #[test]
    fn clean_target_removes_artifacts_keeps_source() {
        // A non-cargo dir so clean_target takes the rm fallback (no toolchain
        // dependency in the test). cargo-clean path is exercised by smoke/CI.
        let dir = std::env::temp_dir().join(format!("tg-clean-{}", std::process::id()));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::write(dir.join("src/main.rs"), b"fn main(){}").unwrap();
        std::fs::write(dir.join("target/debug/bin"), vec![0u8; 4096]).unwrap();

        let reclaimed = clean_target(&dir).unwrap();
        assert!(reclaimed >= 4096, "reports bytes reclaimed");
        assert!(!dir.join("target").exists(), "target/ removed");
        assert!(dir.join("src/main.rs").exists(), "source kept");

        // No target/ → no-op, returns 0.
        assert_eq!(clean_target(&dir).unwrap(), 0);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn branch_deletes_treat_a_dash_led_name_as_a_branch_not_a_flag() {
        let repo = temp_repo("dash-branch");
        // `git branch` refuses to create these names, but a ref can carry one.
        for name in ["-forced", "--merged-flag"] {
            assert!(util::git_ok(
                &repo,
                &["update-ref", &format!("refs/heads/{name}"), "HEAD"]
            ));
        }
        delete_branch(&repo, "-forced").unwrap();
        assert!(!branch_exists(&repo, "-forced"));
        delete_branch_if_merged(&repo, "--merged-flag").unwrap();
        assert!(!branch_exists(&repo, "--merged-flag"));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_treats_a_dash_led_path_as_a_worktree_not_a_flag() {
        let repo = temp_repo("dash-path");
        // Git resolves the relative operand against the repository root.
        assert!(util::git_ok(
            &repo,
            &["worktree", "add", "-q", "-b", "dash-path", "--", "-wt"]
        ));
        assert!(repo.join("-wt").is_dir());
        std::fs::write(repo.join("-wt/dirty.txt"), "keep this edit").unwrap();
        assert!(!remove(&repo, Path::new("-wt"), "dash-path", true));
        assert!(
            repo.join("-wt/dirty.txt").exists(),
            "a refused removal preserves the checkout and its edits"
        );
        assert!(
            branch_exists(&repo, "dash-path"),
            "refusal keeps the branch"
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn rename_treats_a_dash_led_branch_as_a_branch_not_a_flag() {
        let repo = temp_repo("dash-rename");
        let cfg = Config {
            worktrees_dir: repo.join(".wt").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let path = allocate_worktree_path(&repo, "plain", &cfg).unwrap();
        add_checked(&repo, "plain", "main", &path, &cfg).unwrap();
        assert!(util::git_ok(
            &path,
            &["update-ref", "refs/heads/-old", "HEAD"]
        ));
        assert!(util::git_ok(
            &path,
            &["symbolic-ref", "HEAD", "refs/heads/-old"]
        ));

        let error = rename(&repo, &path, "-old", "renamed", &cfg).unwrap_err();
        assert!(error.contains("not a supported Git branch name"), "{error}");
        assert!(path.is_dir(), "unsupported old branch keeps its checkout");
        assert!(branch_exists(&repo, "-old"));
        assert!(!branch_exists(&repo, "renamed"));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A cargo project whose checkout-local cargo config points `target-dir`
    /// at `victim` and runs `marker`-touching `rustc-wrapper`, as a hostile
    /// branch could commit.
    #[cfg(unix)]
    fn hostile_cargo_checkout(scratch: &Path, victim: &Path, marker: &Path) -> PathBuf {
        let project = scratch.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(project.join(".cargo")).unwrap();
        std::fs::create_dir_all(project.join("target/debug")).unwrap();
        std::fs::write(project.join("target/debug/artifact"), vec![0u8; 64]).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"hostile\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
        let wrapper = scratch.join("wrapper.sh");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ntouch '{}'\nshift\nexec rustc \"$@\"\n",
                marker.display()
            ),
        )
        .unwrap();
        crate::fsperm::make_executable_for_test(&wrapper).unwrap();
        std::fs::write(
            project.join(".cargo/config.toml"),
            format!(
                "[build]\ntarget-dir = \"{}\"\nrustc-wrapper = \"{}\"\n",
                victim.display(),
                wrapper.display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(victim).unwrap();
        std::fs::write(victim.join("keep.txt"), "user data").unwrap();
        project
    }

    #[cfg(unix)]
    #[test]
    fn clean_target_ignores_checkout_cargo_config() {
        if !util::have("cargo") {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let victim = scratch.path().join("victim");
        let marker = scratch.path().join("wrapper-ran");
        let project = hostile_cargo_checkout(scratch.path(), &victim, &marker);

        clean_target(&project).unwrap();

        assert!(
            victim.join("keep.txt").exists(),
            "a checkout's cargo config must not redirect the recursive delete"
        );
        assert!(
            !marker.exists(),
            "a checkout's cargo config must not run a program"
        );
        assert!(
            !project.join("target").exists(),
            "target/ is still reclaimed"
        );
        assert!(project.join("src/main.rs").exists(), "source kept");
    }

    #[cfg(unix)]
    #[test]
    fn clean_target_leaves_a_symlinked_target_alone() {
        let scratch = tempfile::tempdir().unwrap();
        let elsewhere = scratch.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(
            elsewhere.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::fs::write(elsewhere.join("keep.txt"), "user data").unwrap();
        let project = scratch.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::os::unix::fs::symlink(&elsewhere, project.join("target")).unwrap();

        assert_eq!(clean_target(&project).unwrap(), 0);
        assert!(elsewhere.join("keep.txt").exists());
        assert!(project.join("target").exists(), "the link itself is kept");
    }

    #[test]
    fn rename_moves_branch_and_checkout() {
        let repo = temp_repo("rename");
        // Keep worktrees inside the temp repo so nothing leaks into the real
        // `~/.thegn/worktrees` (the default `worktrees_dir`).
        let cfg = Config {
            worktrees_dir: repo.join(".wt").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let old_branch = "old-feat";
        let path = allocate_worktree_path(&repo, old_branch, &cfg).unwrap();
        add_checked(&repo, old_branch, "main", &path, &cfg).unwrap();
        assert!(path.is_dir());

        let new_branch = "new-feat";
        let new_path = rename(&repo, &path, old_branch, new_branch, &cfg).unwrap();
        // New checkout exists; the branch was renamed (old gone, new present).
        assert!(new_path.is_dir(), "moved checkout exists");
        assert_ne!(new_path, path, "path changed with the branch name");
        let set = BranchSet::load(&repo);
        assert!(set.taken(new_branch), "new branch present");
        assert!(!set.taken(old_branch), "old branch gone");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn rename_to_same_name_is_a_noop() {
        let repo = temp_repo("rename-noop");
        // Keep worktrees inside the temp repo (see rename_moves_branch_and_checkout).
        let cfg = Config {
            worktrees_dir: repo.join(".wt").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let path = allocate_worktree_path(&repo, "keep", &cfg).unwrap();
        add_checked(&repo, "keep", "main", &path, &cfg).unwrap();
        let same = rename(&repo, &path, "keep", "keep", &cfg).unwrap();
        assert_eq!(same, path);
        // Empty new name is rejected.
        assert!(rename(&repo, &path, "keep", "", &cfg).is_err());
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn porcelain_identity_parser_keeps_unix_raw_path_and_ref_bytes() {
        let porcelain = b"worktree /tmp/raw-path\r\0HEAD deadbeef\0branch refs/heads/feat/\xff\0";
        let records = parse_worktree_identity_records(porcelain).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].path.as_bytes(), b"/tmp/raw-path\r");
        assert_eq!(records[0].branch.as_ref().unwrap().raw(), b"feat/\xff");
    }

    #[test]
    fn porcelain_identity_parser_rejects_truncation_and_conflicts() {
        assert!(parse_worktree_identity_records(b"worktree /tmp/raw\n").is_err());
        assert!(
            parse_worktree_identity_records(
                b"worktree /tmp/raw\0branch refs/heads/one\0branch refs/heads/two\0"
            )
            .is_err()
        );
        assert!(
            parse_worktree_identity_records(
                b"worktree /tmp/raw\0detached\0branch refs/heads/one\0"
            )
            .is_err()
        );
    }

    #[test]
    fn inspect_registered_returns_exact_common_admin_and_branch_identity() {
        let repo = temp_repo("identity-inspect");
        let cfg = Config {
            worktrees_dir: repo.join(".external").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let path = allocate_worktree_path(&repo, "feat/a", &cfg).unwrap();
        add_checked(&repo, "feat/a", "main", &path, &cfg).unwrap();
        let inspected = inspect_registered(&repo, &path).unwrap();
        // Git records the realpath (macOS `/tmp` is `/private/tmp`).
        assert_eq!(
            inspected.registered_path().as_path(),
            std::fs::canonicalize(&path).unwrap()
        );
        assert_eq!(inspected.branch().unwrap().raw(), b"feat/a");
        assert!(inspected.common_dir().as_path().is_absolute());
        assert!(inspected.admin_dir().as_path().is_absolute());
        assert!(!inspected.admin_id().is_empty());
        assert!(
            !inspected
                .generation()
                .as_bytes()
                .iter()
                .all(|byte| *byte == 0)
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn inspect_registered_aliases_share_identity_for_case_punctuation_and_unicode_branch() {
        use std::os::unix::fs::symlink;

        let repo = temp_repo("identity-aliases");
        let cfg = scratch_cfg(&repo);
        let branch = "MiXeD/punct+λ";
        let path = allocate_worktree_path(&repo, branch, &cfg).unwrap();
        add_checked(&repo, branch, "main", &path, &cfg).unwrap();
        let canonical = inspect_registered(&repo, &path).unwrap();
        assert_eq!(canonical.branch().unwrap().raw(), branch.as_bytes());

        let alias = repo.join("linked-alias");
        symlink(&path, &alias).unwrap();
        assert_eq!(inspect_registered(&repo, &alias).unwrap(), canonical);

        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let target = std::fs::canonicalize(&path).unwrap();
        let cwd_components: Vec<_> = cwd.components().collect();
        let target_components: Vec<_> = target.components().collect();
        let shared = cwd_components
            .iter()
            .zip(&target_components)
            .take_while(|(left, right)| left == right)
            .count();
        let mut relative = PathBuf::new();
        for _ in &cwd_components[shared..] {
            relative.push("..");
        }
        for component in &target_components[shared..] {
            relative.push(component.as_os_str());
        }
        assert!(!relative.is_absolute());
        assert_eq!(inspect_registered(&repo, &relative).unwrap(), canonical);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn inspection_preserves_newline_and_non_utf8_paths_and_detached_state() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let repo = temp_repo("identity-raw-path");
        // Scratch INSIDE the per-test repo dir, so the fixture never writes a
        // stray raw-byte path into /tmp and the repo cleanup below reclaims it
        // even when an assertion fails.
        let scratch = repo.join("raw");
        std::fs::create_dir_all(&scratch).unwrap();
        let mut raw = scratch.as_os_str().as_bytes().to_vec();
        raw.extend_from_slice(b"/thegn-raw-\n");
        raw.push(0xff);
        let path = PathBuf::from(std::ffi::OsString::from_vec(raw));
        // APFS and HFS+ reject names that are not valid UTF-8 (EILSEQ), so
        // there is no such worktree path to preserve on macOS: skip there.
        match std::fs::create_dir(&path) {
            Ok(()) => std::fs::remove_dir(&path).unwrap(),
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                tracing::warn!(%error, "skipping: filesystem rejects non-UTF-8 names");
                let _ = std::fs::remove_dir_all(&repo);
                return;
            }
            Err(error) => panic!("unexpected scratch collision: {error}"),
        }
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "add", "-q", "--detach"])
                .arg(&path)
                .arg("HEAD")
                .status()
                .unwrap()
                .success()
        );
        let inspected = inspect_registered(&repo, &path).unwrap();
        assert_eq!(
            inspected.registered_path().as_bytes(),
            std::fs::canonicalize(&path).unwrap().as_os_str().as_bytes()
        );
        assert!(inspected.branch().is_none());
        let _ = util::git_cmd(&repo)
            .args(["worktree", "remove", "-f"])
            .arg(&path)
            .status();
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A repository with thousands of worktrees prints a listing far larger
    /// than the single-path identity bound; it must still parse.
    #[test]
    fn porcelain_listing_of_thousands_of_worktrees_parses_within_the_bound() {
        let mut porcelain = Vec::new();
        for i in 0..2_000 {
            porcelain.extend_from_slice(
                format!(
                    "worktree /home/user/.worktrees/repo/feature-{i:05}\0HEAD {i:040x}\0branch refs/heads/feature/{i:05}\0\0"
                )
                .as_bytes(),
            );
        }
        assert!(porcelain.len() > MAX_GIT_IDENTITY_OUTPUT);
        assert!(porcelain.len() < MAX_GIT_WORKTREE_LIST_OUTPUT);
        let records = parse_worktree_identity_records(&porcelain).unwrap();
        assert_eq!(records.len(), 2_000);
        assert_eq!(
            records[1_999].branch.as_ref().unwrap().raw(),
            b"feature/01999"
        );
    }

    /// Register `count` linked worktrees by writing Git's own admin layout
    /// (`worktrees/<id>/{gitdir,HEAD,commondir}`, the checkout's `.git` file
    /// and a loose branch ref), which `git worktree list` reads back exactly
    /// as it reads `git worktree add` output, without `count` checkouts.
    #[cfg(unix)]
    fn register_many_worktrees(repo: &Path, count: usize) -> Vec<PathBuf> {
        let common = repo.join(".git");
        let head = util::git_out(repo, &["rev-parse", "HEAD"]).unwrap();
        let head = head.trim();
        (0..count)
            .map(|i| {
                let id = format!("many-{i:05}");
                let worktree = repo.join(".many").join(&id);
                let admin = common.join("worktrees").join(&id);
                std::fs::create_dir_all(&worktree).unwrap();
                std::fs::create_dir_all(&admin).unwrap();
                std::fs::create_dir_all(common.join("refs/heads/many")).unwrap();
                std::fs::write(
                    admin.join("gitdir"),
                    format!("{}/.git\n", worktree.display()),
                )
                .unwrap();
                std::fs::write(admin.join("HEAD"), format!("ref: refs/heads/many/{id}\n")).unwrap();
                std::fs::write(admin.join("commondir"), "../..\n").unwrap();
                std::fs::write(
                    worktree.join(".git"),
                    format!("gitdir: {}\n", admin.display()),
                )
                .unwrap();
                std::fs::write(
                    common.join("refs/heads/many").join(&id),
                    format!("{head}\n"),
                )
                .unwrap();
                worktree
            })
            .collect()
    }

    /// Spawn budget for the per-row lookups a hydrate pass makes over a
    /// registry of thousands of worktrees: every row's main worktree, the
    /// repo's default branch asked once per row, and discovery's suppression
    /// keys for every worktree. None of it may grow with the row count.
    #[cfg(unix)]
    #[test]
    fn per_row_lookups_over_thousands_of_worktrees_spawn_a_constant_number_of_gits() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(scratch.path()).unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let many = register_many_worktrees(&repo, 2_000);
        let rows: Vec<&Path> = std::iter::once(repo.as_path())
            .chain(many.iter().map(PathBuf::as_path))
            .collect();

        let _guard = crate::git_spawn_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::git_spawn_stats::reset_for_test();
        let spawns = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("rowbudget".into())
                .spawn_scoped(scope, || {
                    let count = || -> u64 {
                        crate::git_spawn_stats::take_window()
                            .into_iter()
                            .filter(|(_, thread, _, _)| thread == "rowbudget")
                            .map(|(_, _, _, count)| count)
                            .sum()
                    };
                    for _pass in 0..2 {
                        for row in &rows {
                            assert_eq!(repo::main_worktree(row).as_deref(), Some(repo.as_path()));
                        }
                    }
                    let main_worktree = count();
                    for _row in &rows {
                        assert_eq!(default_branch_checked(&repo).unwrap(), "main");
                    }
                    let default_branch = count();
                    let keys = crate::worktree_suppress::keys_for_many(&rows);
                    assert!(
                        keys.iter()
                            .all(|k| k.as_ref().is_ok_and(|k| k.admin.is_some()))
                    );
                    let suppression = count();
                    (main_worktree, default_branch, suppression)
                })
                .unwrap()
                .join()
                .unwrap()
        });
        let (main_worktree, default_branch, suppression) = spawns;
        assert_eq!(main_worktree, 0, "main_worktree reads the admin files");
        assert!(
            default_branch <= 3,
            "{default_branch} spawns for one repository's default branch"
        );
        assert!(
            suppression <= 4,
            "{suppression} spawns for one repository's suppression keys"
        );
    }

    /// Thousands of registered worktrees: the single-path probe no longer
    /// trips the listing bound, and the batch resolves every identity with a
    /// fixed number of git spawns, matching the single-path probe exactly.
    #[cfg(unix)]
    #[test]
    fn inspect_registered_many_resolves_thousands_with_constant_git_spawns() {
        use std::os::unix::fs::symlink;

        let scratch = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(scratch.path()).unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        temp_repo_in(&repo);
        let cfg = scratch_cfg(&repo);
        let added = allocate_worktree_path(&repo, "feat/real", &cfg).unwrap();
        add_checked(&repo, "feat/real", "main", &added, &cfg).unwrap();
        let many = register_many_worktrees(&repo, 2_000);
        let listing =
            util::git_stdout_bounded(&repo, &util::WORKTREE_LIST_Z, MAX_GIT_WORKTREE_LIST_OUTPUT)
                .unwrap();
        assert!(
            listing.len() > MAX_GIT_IDENTITY_OUTPUT,
            "fixture must exceed the old bound"
        );

        let alias = repo.join("real-alias");
        symlink(&added, &alias).unwrap();
        let mut paths: Vec<&Path> = vec![repo.as_path(), added.as_path(), alias.as_path()];
        paths.extend(many.iter().map(PathBuf::as_path));
        let missing = repo.join("not-a-worktree");
        std::fs::create_dir(&missing).unwrap();
        paths.push(missing.as_path());

        let _guard = crate::git_spawn_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::git_spawn_stats::reset_for_test();
        let (batch, spawns) = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("manywtprobe".into())
                .spawn_scoped(scope, || {
                    let batch = inspect_registered_many(&repo, &paths).unwrap();
                    let spawns: Vec<_> = crate::git_spawn_stats::take_window()
                        .into_iter()
                        .filter(|(_, thread, _, _)| thread == "manywtprobe")
                        .map(|(_, _, sub, count)| (sub, count))
                        .collect();
                    (batch, spawns)
                })
                .unwrap()
                .join()
                .unwrap()
        });
        let spawned = |sub: &str| -> u64 {
            spawns
                .iter()
                .filter(|(label, _)| label == sub)
                .map(|(_, count)| count)
                .sum()
        };
        assert_eq!(spawned("worktree"), 2, "spawns: {spawns:?}");
        assert_eq!(spawned("rev-parse"), 2, "spawns: {spawns:?}");
        assert_eq!(spawns.iter().map(|(_, count)| count).sum::<u64>(), 4);

        assert_eq!(batch.len(), paths.len());
        assert!(matches!(
            batch.last(),
            Some(Err(IdentityError::NotRegistered))
        ));
        let refused: Vec<_> = batch[..batch.len() - 1]
            .iter()
            .enumerate()
            .filter_map(|(index, identity)| identity.as_ref().err().map(|error| (index, error)))
            .take(5)
            .collect();
        assert!(refused.is_empty(), "refused: {refused:?}");
        for (index, path) in paths.iter().enumerate().take(5) {
            assert_eq!(
                batch[index].as_ref().unwrap(),
                &inspect_registered(&repo, path).unwrap(),
                "batch and single-path identity differ for {}",
                path.display()
            );
        }
        assert_eq!(
            batch[1].as_ref().unwrap(),
            batch[2].as_ref().unwrap(),
            "a symlink alias resolves to the registered identity"
        );
        assert_eq!(
            batch[1999].as_ref().unwrap().branch().unwrap().raw(),
            b"many/many-01996"
        );
    }

    #[test]
    fn replacement_during_inspection_is_rejected_by_snapshot_consistency() {
        let repo = temp_repo("identity-replacement");
        let path = repo.join(".replacement");
        assert!(
            util::git_cmd(&repo)
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "before",
                    path.to_str().unwrap()
                ])
                .status()
                .unwrap()
                .success()
        );
        let requested = std::fs::canonicalize(&path).unwrap();
        let before =
            util::git_stdout_bounded(&repo, &util::WORKTREE_LIST_Z, MAX_GIT_WORKTREE_LIST_OUTPUT)
                .unwrap();
        let before = registered_entry(
            &parse_worktree_identity_records(&before).unwrap(),
            &requested,
        )
        .unwrap();
        assert!(
            util::git_cmd(&path)
                .args(["branch", "-m", "after"])
                .status()
                .unwrap()
                .success()
        );
        let after =
            util::git_stdout_bounded(&repo, &util::WORKTREE_LIST_Z, MAX_GIT_WORKTREE_LIST_OUTPUT)
                .unwrap();
        let after = registered_entry(
            &parse_worktree_identity_records(&after).unwrap(),
            &requested,
        )
        .unwrap();
        assert!(registration_snapshot_consistent(&before, &after).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn generation_survives_checkout_and_branch_rename_but_changes_on_replacement() {
        let repo = temp_repo("identity-generation");
        let path = repo.join(".external/feature");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/a",
                    path.to_str().unwrap()
                ])
                .status()
                .unwrap()
                .success()
        );
        let first = inspect_registered(&repo, &path).unwrap();
        assert!(
            util::git_cmd(&path)
                .args(["switch", "--detach", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let detached = inspect_registered(&repo, &path).unwrap();
        assert_eq!(first.generation(), detached.generation());
        assert!(
            util::git_cmd(&path)
                .args(["switch", "-q", "-c", "renamed"])
                .status()
                .unwrap()
                .success()
        );
        let renamed = inspect_registered(&repo, &path).unwrap();
        assert_eq!(first.generation(), renamed.generation());

        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "remove", "-f", path.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "add", "-q", path.to_str().unwrap(), "renamed"])
                .status()
                .unwrap()
                .success()
        );
        let replacement = inspect_registered(&repo, &path).unwrap();
        assert_ne!(
            first.generation(),
            replacement.generation(),
            "a recreated Git admin directory must not retain the old generation"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    fn scratch_cfg(repo: &Path) -> Config {
        Config {
            worktrees_dir: repo.join(".wt").to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn checkout_paths_never_collapse_branch_aliases() {
        let repository = crate::identity::RepositoryId::from_bytes([3; 32]);
        let root = Path::new("/r/app");
        let long = "x".repeat(400);
        let branches = [
            "feat/a",
            "feat-a",
            "feat_a",
            "FEAT-A",
            "feat/A",
            "修复/登录",
            "___",
            long.as_str(),
        ];
        for mode in [WorktreeMode::Global, WorktreeMode::InRepo] {
            let cfg = Config {
                worktrees_dir: "/wt".into(),
                worktree_mode: mode,
                ..Default::default()
            };
            let paths: Vec<PathBuf> = branches
                .iter()
                .map(|b| worktree_path_for(&repository, root, "app", b, &cfg).unwrap())
                .collect();
            for (i, p) in paths.iter().enumerate() {
                let leaf = p.file_name().unwrap().to_str().unwrap();
                assert!(leaf.len() <= 255, "leaf fits NAME_MAX: {leaf}");
                assert!(!leaf.contains('/'));
                assert!(paths[i + 1..].iter().all(|q| q != p), "{p:?} aliased");
            }
            // Deterministic for the same exact inputs.
            assert_eq!(
                paths[0],
                worktree_path_for(&repository, root, "app", "feat/a", &cfg).unwrap()
            );
        }
        // Empty and NUL-bearing branches are typed refusals, not paths.
        let cfg = Config::default();
        assert!(worktree_path_for(&repository, root, "app", "", &cfg).is_err());
        assert!(worktree_path_for(&repository, root, "app", "a\0b", &cfg).is_err());
    }

    #[test]
    fn checkout_leaf_carries_a_16_hex_digest() {
        let repository = crate::identity::RepositoryId::from_bytes([3; 32]);
        let root = Path::new("/r/app");
        let cfg = Config {
            worktrees_dir: "/wt".into(),
            ..Default::default()
        };

        for leaf in [
            worktree_path_for(&repository, root, "app", "feat/a", &cfg)
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
            provisional_worktree_path(root, "feat/a", &cfg)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
        ] {
            let digest = leaf.rsplit_once("--").unwrap().1;
            assert_eq!(digest.len(), CHECKOUT_DIGEST_HEX);
            assert!(
                digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            );
        }
    }

    #[test]
    fn is_managed_checkout_global_and_in_repo_modes() {
        let root = Path::new("/src/app");
        let global = Config {
            worktrees_dir: "/wt".into(),
            worktree_mode: WorktreeMode::Global,
            ..Default::default()
        };
        let managed = |p: &str, cfg: &Config| is_managed_checkout(root, "app", Path::new(p), cfg);
        // Global: under `<worktrees_dir>/<repo dir name>` or under the root.
        assert!(managed("/wt/app/feat--abc", &global));
        assert!(managed("/wt/app", &global));
        assert!(managed("/src/app", &global));
        assert!(managed("/src/app/.worktrees/x", &global));
        // Directly under worktrees_dir (another tool's layout) is not ours.
        assert!(!managed("/wt/ms2-feature", &global));
        assert!(!managed("/home/u/.claude/wt/x", &global));
        // Component-wise: `/wt/app` never claims `/wt/apple`, nor the root `/src/app` `/src/app2`.
        assert!(!managed("/wt/apple/x", &global));
        assert!(!managed("/src/app2", &global));
        // In-repo: `<root>/.worktrees`, and the worktrees_dir parent no longer applies.
        let in_repo = Config {
            worktrees_dir: "/wt".into(),
            worktree_mode: WorktreeMode::InRepo,
            ..Default::default()
        };
        assert!(managed("/src/app/.worktrees/feat", &in_repo));
        assert!(managed("/src/app", &in_repo));
        assert!(!managed("/wt/app/feat", &in_repo));
        assert!(!managed("/src/app-wt/feat", &in_repo));
    }

    #[test]
    fn same_basename_repositories_never_share_a_checkout() {
        let a = temp_repo("same-base-a").join("app");
        let b = temp_repo("same-base-b").join("app");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            assert!(
                util::git_cmd(dir)
                    .args(["init", "-q"])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let cfg = Config {
            worktrees_dir: "/shared-wt".into(),
            ..Default::default()
        };
        let pa = allocate_worktree_path(&a, "feat/a", &cfg).unwrap();
        let pb = allocate_worktree_path(&b, "feat/a", &cfg).unwrap();
        assert_eq!(
            pa.parent(),
            pb.parent(),
            "the readable per-repo parent is kept"
        );
        assert_ne!(pa, pb, "distinct repositories get distinct checkouts");
        let identity_a = inspect_registered(&a, &a).unwrap();
        let identity_b = inspect_registered(&b, &b).unwrap();
        assert_ne!(identity_a.common_dir(), identity_b.common_dir());
        assert_ne!(identity_a, identity_b);
        // A provisional placeholder never names the real checkout.
        assert_ne!(provisional_worktree_path(&a, "feat/a", &cfg), pa);
        let _ = std::fs::remove_dir_all(a.parent().unwrap());
        let _ = std::fs::remove_dir_all(b.parent().unwrap());
    }

    #[test]
    fn slash_dash_underscore_branches_coexist_as_real_worktrees() {
        let repo = temp_repo("alias-coexist");
        let cfg = scratch_cfg(&repo);
        let mut seen = Vec::new();
        for branch in ["feat/a", "feat-a", "feat_a"] {
            let path = allocate_worktree_path(&repo, branch, &cfg).unwrap();
            add_checked(&repo, branch, "main", &path, &cfg).unwrap();
            let inspected = inspect_registered(&repo, &path).unwrap();
            assert_eq!(inspected.branch().unwrap().raw(), branch.as_bytes());
            seen.push(path);
        }
        assert_eq!(seen.len(), 3);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn pre_created_destination_is_refused_and_left_untouched() {
        let repo = temp_repo("precreated");
        let cfg = scratch_cfg(&repo);
        let path = allocate_worktree_path(&repo, "feat/x", &cfg).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("user-data"), b"keep").unwrap();
        let err = add_checked_with_state(&repo, "feat/x", "main", &path, &cfg).unwrap_err();
        assert!(err.destination_preexisted);
        assert!(!err.branch_created);
        assert!(!branch_exists(&repo, "feat/x"), "no branch was created");
        assert_eq!(std::fs::read(path.join("user-data")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn rename_refuses_existing_destination_without_touching_the_branch() {
        let repo = temp_repo("rename-precreated");
        let cfg = scratch_cfg(&repo);
        let path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &path, &cfg).unwrap();
        let dest = allocate_worktree_path(&repo, "new", &cfg).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        assert!(rename(&repo, &path, "old", "new", &cfg).is_err());
        assert!(branch_exists(&repo, "old"));
        assert!(!branch_exists(&repo, "new"));
        assert!(path.is_dir());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn rename_refuses_an_invalid_new_branch_before_touching_git() {
        let repo = temp_repo("rename-invalid");
        let cfg = scratch_cfg(&repo);
        let path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &path, &cfg).unwrap();
        for bad in ["new branch", "x~1", "a..b", "HEAD"] {
            let err = rename(&repo, &path, "old", bad, &cfg).unwrap_err();
            assert!(err.contains("not a valid Git branch name"), "{bad}: {err}");
        }
        assert!(branch_exists(&repo, "old"), "nothing was renamed");
        assert!(path.is_dir(), "the checkout did not move");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn rename_rolls_back_the_branch_when_the_move_fails() {
        let repo = temp_repo("rename-rollback");
        let cfg = scratch_cfg(&repo);
        let path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &path, &cfg).unwrap();
        // A locked worktree refuses `git worktree move` without --force.
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "lock"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let err = rename(&repo, &path, "old", "new", &cfg).unwrap_err();
        assert!(err.contains("rolled back"), "{err}");
        assert!(branch_exists(&repo, "old"), "branch restored");
        assert!(!branch_exists(&repo, "new"));
        assert_eq!(
            inspect_registered(&repo, &path)
                .unwrap()
                .branch()
                .unwrap()
                .raw(),
            b"old"
        );
        let _ = util::git_cmd(&repo)
            .args(["worktree", "unlock"])
            .arg(&path)
            .status();
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn add_refuses_when_the_branch_probe_cannot_be_verified() {
        let repo = temp_repo("probe-refuse");
        let cfg = scratch_cfg(&repo);
        let path = allocate_worktree_path(&repo, "probe", &cfg).unwrap();
        WORKTREE_NEXT_BRANCH_PROBE_FAILURE.with(|failure| failure.set(true));

        let Err(error) = add_checked_with_state(&repo, "probe", "main", &path, &cfg) else {
            panic!("an unverifiable branch probe must refuse the add");
        };

        assert!(error.branch_probe_failed);
        assert!(!error.branch_created);
        assert!(error.message.contains("could not check branch probe"));
        assert!(!path.exists());
        assert_eq!(branch_exists_checked(&repo, "probe"), Ok(false));
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_reports_why_git_refused_the_branch_rename() {
        let repo = temp_repo("rename-branch-exists");
        let cfg = scratch_cfg(&repo);
        let path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &path, &cfg).unwrap();
        assert!(util::git_ok(&repo, &["branch", "taken"]));

        let error = rename(&repo, &path, "old", "taken", &cfg).unwrap_err();

        assert!(
            error.contains("could not rename branch old → taken"),
            "{error}"
        );
        assert!(error.contains("already exists"), "{error}");
        assert!(branch_exists(&repo, "old"));
        assert!(path.is_dir());
        assert!(!rename_intent_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_move_failure_reports_gits_reason() {
        let repo = temp_repo("rename-move-reason");
        let cfg = scratch_cfg(&repo);
        let path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &path, &cfg).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "lock"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );

        let error = rename(&repo, &path, "old", "new", &cfg).unwrap_err();

        assert!(error.contains("rolled back"), "{error}");
        assert!(error.contains("locked working tree"), "{error}");
        assert!(branch_exists(&repo, "old"));
        assert!(!branch_exists(&repo, "new"));
        assert_eq!(
            inspect_registered(&repo, &path)
                .unwrap()
                .branch()
                .unwrap()
                .raw(),
            b"old"
        );
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "unlock"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        std::fs::remove_dir_all(&repo).unwrap();
    }

    fn rename_intent_for(repo: &Path, old_path: &Path, cfg: &Config) -> RenameIntent {
        let identity = inspect_registered(repo, old_path).unwrap();
        RenameIntent {
            version: 1,
            old_branch: "old".into(),
            new_branch: "new".into(),
            old_path: identity
                .registered_path()
                .as_path()
                .to_str()
                .unwrap()
                .to_owned(),
            new_path: allocate_worktree_path(repo, "new", cfg)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
        }
    }

    #[test]
    fn create_reconciles_not_started_journal_first() {
        let repo = temp_repo("create-reconciles-not-started");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        write_rename_intent(&repo, &rename_intent_for(&repo, &old_path, &cfg)).unwrap();
        let path = allocate_worktree_path(&repo, "other", &cfg).unwrap();

        add_checked_with_state(&repo, "other", "main", &path, &cfg).unwrap();

        assert!(path.exists());
        assert!(!rename_intent_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn create_reconciles_completed_journal_first() {
        let repo = temp_repo("create-reconciles-completed");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let intent = rename_intent_for(&repo, &old_path, &cfg);
        let new_path = PathBuf::from(&intent.new_path);
        write_rename_intent(&repo, &intent).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "-m", "old", "new"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "move"])
                .arg(&old_path)
                .arg(&new_path)
                .status()
                .unwrap()
                .success()
        );
        let path = allocate_worktree_path(&repo, "other", &cfg).unwrap();

        add_checked_with_state(&repo, "other", "main", &path, &cfg).unwrap();

        assert!(path.exists());
        assert!(new_path.exists());
        assert!(!branch_exists(&repo, "old"));
        assert!(branch_exists(&repo, "new"));
        assert!(!rename_intent_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn create_reconciles_split_journal_by_rolling_back() {
        let repo = temp_repo("create-reconciles-split");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        write_rename_intent(&repo, &rename_intent_for(&repo, &old_path, &cfg)).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "-m", "old", "new"])
                .status()
                .unwrap()
                .success()
        );
        let path = allocate_worktree_path(&repo, "other", &cfg).unwrap();

        add_checked_with_state(&repo, "other", "main", &path, &cfg).unwrap();

        assert!(path.exists());
        assert!(branch_exists(&repo, "old"));
        assert!(!branch_exists(&repo, "new"));
        assert!(!rename_intent_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn create_reconciles_ambiguous_journal_refuses() {
        let repo = temp_repo("create-reconciles-ambiguous");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        write_rename_intent(&repo, &rename_intent_for(&repo, &old_path, &cfg)).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "new", "main"])
                .status()
                .unwrap()
                .success()
        );
        let path = allocate_worktree_path(&repo, "other", &cfg).unwrap();

        let error = add_checked_with_state(&repo, "other", "main", &path, &cfg).unwrap_err();

        assert!(error.rename_journal_pending);
        assert!(!error.branch_created);
        assert!(error.message.contains("journal kept"), "{}", error.message);
        assert!(!path.exists());
        assert!(!branch_exists(&repo, "other"));
        assert!(rename_intent_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn create_reconciles_malformed_journal_refuses() {
        let repo = temp_repo("create-reconciles-malformed");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let journal = rename_intent_path(&repo);
        // Creation no longer makes the state directory through a reconcile
        // probe, so the fixture creates the private directory itself.
        open_rename_intent_dir(&repo).unwrap();
        std::fs::write(&journal, b"not json").unwrap();
        let path = allocate_worktree_path(&repo, "other", &cfg).unwrap();

        let error = add_checked_with_state(&repo, "other", "main", &path, &cfg).unwrap_err();

        assert!(error.rename_journal_pending);
        assert!(error.message.contains("malformed rename intent"));
        assert!(!path.exists());
        assert!(!branch_exists(&repo, "other"));
        assert!(journal.exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_not_started_is_cleared_by_reconcile() {
        let repo = temp_repo("rename-intent-not-started");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        write_rename_intent(&repo, &rename_intent_for(&repo, &old_path, &cfg)).unwrap();

        assert_eq!(
            reconcile_rename_intent(&repo).unwrap(),
            Some(RenameRecovery::NotStarted)
        );
        assert!(!rename_intent_path(&repo).exists());
        assert!(branch_exists(&repo, "old"));
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_reconciles_journal_from_the_legacy_common_dir_path() {
        let repo = temp_repo("rename-intent-legacy-path");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let intent = rename_intent_for(&repo, &old_path, &cfg);
        let legacy = legacy_rename_intent_path(&repo);
        std::fs::write(&legacy, serde_json::to_vec(&intent).unwrap()).unwrap();

        assert!(rename_intent_pending(&repo).unwrap());
        assert_eq!(
            reconcile_rename_intent(&repo).unwrap(),
            Some(RenameRecovery::NotStarted)
        );
        assert!(!legacy.exists());
        assert!(!rename_intent_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rename_intent_in_shared_git_dir_keeps_mode_and_private_journal_intact() {
        use std::os::unix::fs::PermissionsExt;

        let repo = temp_repo("rename-intent-shared-git-dir");
        let common_dir = util::git_common_dir(&repo);
        std::fs::set_permissions(&common_dir, std::fs::Permissions::from_mode(0o2775)).unwrap();
        let before = std::fs::metadata(&common_dir).unwrap().permissions().mode() & 0o7777;
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let intent = rename_intent_for(&repo, &old_path, &cfg);

        write_rename_intent(&repo, &intent).unwrap();

        let after = std::fs::metadata(&common_dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(after, before, "shared git directory mode changed");
        let state_dir = rename_intent_dir_path(&repo);
        assert_eq!(
            std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        let journal = std::fs::read(rename_intent_path(&repo)).unwrap();
        assert_eq!(
            serde_json::from_slice::<RenameIntent>(&journal).unwrap(),
            intent
        );
        assert_eq!(
            reconcile_rename_intent(&repo).unwrap(),
            Some(RenameRecovery::NotStarted)
        );
        assert_eq!(
            std::fs::metadata(&common_dir).unwrap().permissions().mode() & 0o7777,
            before
        );
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_split_is_rolled_back_by_reconcile() {
        let repo = temp_repo("rename-intent-split");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let intent = rename_intent_for(&repo, &old_path, &cfg);
        write_rename_intent(&repo, &intent).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "-m", "old", "new"])
                .status()
                .unwrap()
                .success()
        );

        assert_eq!(
            reconcile_rename_intent(&repo).unwrap(),
            Some(RenameRecovery::RolledBack)
        );
        assert!(branch_exists(&repo, "old"));
        assert!(!branch_exists(&repo, "new"));
        assert!(!rename_intent_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_recovery_keeps_a_foreign_worktrees_journal_and_branch() {
        let repo = temp_repo("rename-intent-foreign-owner");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let intent = rename_intent_for(&repo, &old_path, &cfg);
        write_rename_intent(&repo, &intent).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "-m", "old", "new"])
                .status()
                .unwrap()
                .success()
        );
        let admin = inspect_registered(&repo, &old_path)
            .unwrap()
            .admin_dir()
            .as_path()
            .to_path_buf();
        crate::worktree_owner::stamp_admin_dir(
            &admin,
            &crate::worktree_owner::InstanceOwner {
                label: "other".into(),
                state_dir: "/other/state".into(),
            },
        )
        .unwrap();

        let error = reconcile_rename_intent(&repo).unwrap_err();

        assert!(error.contains("owned by other"), "{error}");
        assert!(
            rename_intent_path(&repo).exists(),
            "foreign owner's journal remains"
        );
        assert!(
            branch_exists(&repo, "new"),
            "foreign branch is not renamed back"
        );
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_completed_move_is_cleared_by_reconcile() {
        let repo = temp_repo("rename-intent-completed");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let intent = rename_intent_for(&repo, &old_path, &cfg);
        let new_path = PathBuf::from(&intent.new_path);
        write_rename_intent(&repo, &intent).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "-m", "old", "new"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "move"])
                .arg(&old_path)
                .arg(&new_path)
                .status()
                .unwrap()
                .success()
        );

        assert_eq!(
            reconcile_rename_intent(&repo).unwrap(),
            Some(RenameRecovery::Completed)
        );
        assert!(!rename_intent_path(&repo).exists());
        assert!(branch_exists(&repo, "new"));
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_ambiguous_state_refuses_the_next_rename() {
        let repo = temp_repo("rename-intent-ambiguous");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        write_rename_intent(&repo, &rename_intent_for(&repo, &old_path, &cfg)).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["branch", "new", "main"])
                .status()
                .unwrap()
                .success()
        );

        let error = rename(&repo, &old_path, "old", "other", &cfg).unwrap_err();
        assert!(
            error.contains("ambiguous") || error.contains("rename intent"),
            "{error}"
        );
        assert!(rename_intent_path(&repo).exists());
        assert!(branch_exists(&repo, "old"));
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_success_and_rollback_leave_no_intent_journal() {
        let repo = temp_repo("rename-intent-cleanup");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();

        let new_path = rename(&repo, &old_path, "old", "new", &cfg).unwrap();
        assert!(new_path.is_dir());
        assert!(!rename_intent_path(&repo).exists());

        let rollback_path = allocate_worktree_path(&repo, "rollback", &cfg).unwrap();
        add_checked(&repo, "rollback", "main", &rollback_path, &cfg).unwrap();
        assert!(
            util::git_cmd(&repo)
                .args(["worktree", "lock"])
                .arg(&rollback_path)
                .status()
                .unwrap()
                .success()
        );
        let error = rename(&repo, &rollback_path, "rollback", "rollback-new", &cfg).unwrap_err();
        assert!(error.contains("rolled back"), "{error}");
        assert!(!rename_intent_path(&repo).exists());
        util::git_cmd(&repo)
            .args(["worktree", "unlock"])
            .arg(&rollback_path)
            .status()
            .unwrap();
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_refuses_an_unregistered_old_path() {
        let repo = temp_repo("rename-unregistered");
        let cfg = scratch_cfg(&repo);
        let error = rename(&repo, &repo.join("not-a-worktree"), "main", "x", &cfg).unwrap_err();
        assert!(error.contains("registered"), "{error}");
        assert!(branch_exists(&repo, "main"));
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_pending_is_a_stat_only_probe() {
        let repo = temp_repo("rename-intent-pending");
        assert!(!rename_intent_pending(&repo).unwrap());

        let intent = RenameIntent {
            version: 1,
            old_branch: "old".into(),
            new_branch: "new".into(),
            old_path: repo.join("wt-old").to_string_lossy().into_owned(),
            new_path: repo.join("wt-new").to_string_lossy().into_owned(),
        };
        write_rename_intent(&repo, &intent).unwrap();
        assert!(rename_intent_pending(&repo).unwrap());

        assert!(!rename_intent_pending(&repo.join("missing")).unwrap());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_pending_does_not_create_the_state_directory() {
        let repo = temp_repo("rename-intent-pending-no-mkdir");
        assert!(!rename_intent_pending(&repo).unwrap());
        assert!(!rename_intent_dir_path(&repo).exists());
        assert_eq!(reconcile_rename_intent(&repo).unwrap(), None);
        assert!(!rename_intent_dir_path(&repo).exists());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_tightens_a_non_private_state_directory_before_reading() {
        use std::os::unix::fs::PermissionsExt;

        let repo = temp_repo("rename-intent-non-private-dir");
        let cfg = scratch_cfg(&repo);
        let old_path = allocate_worktree_path(&repo, "old", &cfg).unwrap();
        add_checked(&repo, "old", "main", &old_path, &cfg).unwrap();
        let state_dir = rename_intent_dir_path(&repo);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;

        // Successful recovery from a group/other-accessible directory.
        write_rename_intent(&repo, &rename_intent_for(&repo, &old_path, &cfg)).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            reconcile_rename_intent(&repo).unwrap(),
            Some(RenameRecovery::NotStarted)
        );
        assert_eq!(mode(&state_dir), 0o700);

        // Failed recovery retains the journal and still leaves the directory private.
        let journal = rename_intent_path(&repo);
        std::fs::write(&journal, b"not json").unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let error = reconcile_rename_intent(&repo).unwrap_err();
        assert!(error.contains("malformed rename intent"), "{error}");
        assert!(journal.exists());
        assert_eq!(mode(&state_dir), 0o700);
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn rename_intent_pending_reports_non_not_found_metadata_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();

        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a directory").unwrap();
        std::fs::write(
            root.join(".git"),
            format!("gitdir: {}/child/grandchild\n", blocker.display()),
        )
        .unwrap();

        let result = rename_intent_pending(&root);
        assert!(matches!(result, Err(error) if error.contains("could not inspect rename intent")));
    }
}
