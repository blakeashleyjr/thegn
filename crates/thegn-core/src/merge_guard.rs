//! The in-sandbox merge guard.
//!
//! When an agent or shell runs `git merge` against the **canonical** (primary)
//! checkout from *inside* a thegn sandbox, the canonical worktree's
//! filesystem view can diverge from git's (the sandbox-canonical-worktree
//! incoherence failure mode): the merge half-applies into the working tree and
//! is silently orphaned, corrupting `main`. The blessed, structurally-immune
//! paths are `thegn integrate` (drain the whole queue) and `thegn land`
//! (one-shot land the current branch) — both object-DB folds with no checkout.
//!
//! **The sandbox boundary, and why the blessed paths work.** A sandbox mounts
//! the canonical's **working tree read-only** (to protect a live instance) but
//! keeps the shared `.git` (object + ref store) **writable**. So a `git merge` /
//! `merge --ff-only` fails — it must rewrite the read-only tree — but the fold
//! path succeeds: it writes objects and advances `refs/heads/main` by
//! compare-and-swap (`update-ref <ref> <new> <old>`), never touching the tree.
//! The tree is then re-cohered by the fold itself: on a successful CAS,
//! `util::resync_branch_checkouts` fast-forwards **every** worktree that has the
//! advanced branch checked out (`git read-tree -m -u`, which aborts rather than
//! clobber). A checkout with genuine uncommitted work is deliberately left
//! alone — and *reported*, with the exact `git reset --keep` that syncs it,
//! because a ref that moved under a live tree makes `git status` show the whole
//! fold as pending deletions. A running instance additionally self-heals on the
//! ref move (`util::heal_main_checkout_worktree`, driven by the ref fs-watcher —
//! see the host's `git_watch::spawn_main_checkout_heal`), but that path is
//! compositor-only and must never be relied on by the CLI. Never hand-roll a
//! `git update-ref` to "merge to main"; use `thegn land`, which folds, gates,
//! CAS-advances, and syncs the checkouts.
//!
//! This module ships a `pre-merge-commit` hook that detects exactly that
//! situation and refuses, pointing at `thegn integrate`. After the owner
//! records consent, thegn installs it into the shared hooks dir
//! (`core.hooksPath` → the canonical `.git/hooks`) at startup; the feature is
//! enabled by default (`[git] merge_guard`). Startup never prompts on the raw
//! terminal. The hook is bind-mounted into sandboxes at the same path and fires
//! for *any* `git merge`, including a raw one typed by a sandboxed agent — which
//! thegn's own (host-side, always coherent) merges never need.
//!
//! `pre-merge-commit` runs in *every* worktree, so the script is doubly scoped:
//! it acts only when `THEGN_SANDBOX` is set **and** it is running in the
//! primary worktree (git-dir == git-common-dir). `thegn integrate` uses
//! `commit-tree`/`update-ref` plumbing, which never fires hooks, so it is
//! unaffected.
//!
//! # Coexisting with a pre-commit framework
//!
//! A pre-commit framework (prek, or Python pre-commit) very often already owns
//! the `pre-merge-commit` slot — in this repo the flake dev shell installs one.
//! Both frameworks put a tiny **shim** in the slot that delegates to
//! `<tool> hook-impl`, and both, when they install over an existing hook, move
//! it aside to `<hook>.legacy` and keep running it ("migration mode").
//!
//! We used to displace the shim to [`CHAINED_NAME`] and take the slot, chaining
//! to it on the allow path. **That does not work**, and the failure is silent
//! until someone merges: a shim invoked while it is *not* the installed hook
//! detects migration mode, prints `prek's Git shim is installed in migration
//! mode`, and exits non-zero — so every `git merge` in the canonical checkout
//! failed with a message about hook plumbing. Worse, it flip-flopped: the
//! framework would reclaim the slot, then thegn's next startup displaced it
//! again, so the breakage came back on its own.
//!
//! So the shim keeps the slot and **we install at [`LEGACY_NAME`]**, which the
//! shim already execs at runtime — verified against prek: a non-zero exit from
//! `.legacy` blocks the merge, which is exactly the guard's contract. Both
//! systems then run, neither displaces the other, and there is nothing to
//! flip-flop over. When no framework owns the slot we take it as before,
//! chaining a genuine user hook to [`CHAINED_NAME`].
//!
//! [`plan`] also *repairs* a checkout left in the old broken shape (our hook in
//! the slot, a shim parked in [`CHAINED_NAME`]) by handing the slot back to the
//! framework — otherwise the poisoned chain would survive every upgrade.
//!
//! A shim can also be **orphaned** at [`CHAINED_NAME`] without our hook ever
//! holding the slot: a stray `prek install` reclaims the slot before our
//! installer next runs, and the shim it displaced is left where the allow path
//! execs it. That shape is unreachable by the repair above — it only fires when
//! *our* hook is in the slot, and here a shim is — so it used to be permanent,
//! failing every merge in the checkout. Two halves fix it: [`plan`] reports
//! `drop_chained` so [`install`] deletes the orphan, and the script itself
//! refuses to exec a shim from that position, which covers the window before
//! thegn is next started. [`audit`] reports the arrangement for `thegn doctor`,
//! because the installer only logs its plan at `debug` and this failure is
//! otherwise invisible until someone merges.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Marker embedded in the hook so we only ever refresh **our** script and never
/// clobber a user's hand-written `pre-merge-commit`.
pub const MARKER: &str = "thegn-merge-guard";

/// The hook filename in the hooks directory.
pub const HOOK_NAME: &str = "pre-merge-commit";

/// Where a displaced foreign hook is preserved and chained to.
pub const CHAINED_NAME: &str = "pre-merge-commit.thegn-orig";

/// Where a pre-commit framework (prek / pre-commit) parks the hook it displaced,
/// and still execs at runtime. When a framework shim owns the slot, this is
/// where our guard installs itself.
pub const LEGACY_NAME: &str = "pre-merge-commit.legacy";

/// The `pre-merge-commit` script body. Pure `/bin/sh`, no thegn runtime
/// dependency, so it works inside the network-sealed sandbox.
pub const HOOK_SCRIPT: &str = r#"#!/bin/sh
# thegn-merge-guard
#
# Refuse `git merge` in the canonical (primary) checkout when run from inside a
# thegn sandbox, where the canonical worktree's filesystem view can be
# incoherent and silently corrupt the merge. Use `thegn integrate` (an
# object-DB fold with no checkout) or merge from a host terminal instead.
#
# Installed and refreshed by thegn at startup, in one of two places: the
# pre-merge-commit slot, or — when a pre-commit framework (prek/pre-commit)
# owns that slot — pre-merge-commit.legacy, which the framework's shim execs.
# A hook we displaced is kept as pre-merge-commit.thegn-orig and chained to on
# the allow path. Escape hatch: THEGN_MERGE_GUARD_OFF=1.

hook_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
chained="$hook_dir/pre-merge-commit.thegn-orig"
# A pre-commit framework's shim can end up parked at .thegn-orig — a stray
# `prek install` reclaims the slot before our installer next runs, orphaning
# whatever was there. Exec'ing one is fatal: a shim invoked while it is not the
# installed hook detects migration mode and exits non-zero, so EVERY merge in
# the checkout fails on hook plumbing. It is generated, never a user's work, so
# skip it. (thegn's installer also deletes it at startup; this is the half that
# works before thegn has been restarted.)
is_shim() {
    grep -qE 'hook-impl|generated by prek|generated by pre-commit' "$1" 2>/dev/null
}
# Allow path: delegate to any hook we displaced, else succeed.
pass() { [ -x "$chained" ] && ! is_shim "$chained" && exec "$chained" "$@"; exit 0; }

# Only inside a sandbox; host-side merges are coherent.
[ -z "$THEGN_SANDBOX" ] && pass "$@"
# Explicit override.
[ -n "$THEGN_MERGE_GUARD_OFF" ] && pass "$@"
# Only the primary (canonical) worktree: its git-dir IS the git-common-dir.
# Linked worktrees differ, and merges there are fine.
gd=$(git rev-parse --absolute-git-dir 2>/dev/null) || pass "$@"
common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || pass "$@"
[ "$gd" != "$common" ] && pass "$@"

echo "thegn: refusing to merge in the canonical checkout from inside a sandbox." >&2
echo "  The canonical worktree's filesystem view can be incoherent here, which" >&2
echo "  silently corrupts the merge (an orphaned, half-applied result on main)." >&2
echo "  Use 'thegn integrate' (object-DB fold, no checkout), or merge from a host" >&2
echo "  terminal outside thegn. Override with THEGN_MERGE_GUARD_OFF=1." >&2
echo "  Then run 'git merge --abort' to clear the partial merge git just staged." >&2
exit 1
"#;

/// What a hook file on disk *is*, which is what decides whether it may be
/// overwritten, must be preserved, or must be left owning the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    /// Byte-identical to [`HOOK_SCRIPT`] — nothing to do.
    Current,
    /// Ours, but an older revision — safe to refresh in place.
    StaleOurs,
    /// A pre-commit-framework shim (prek / pre-commit) delegating to
    /// `hook-impl`. **Must own the slot**: invoked from anywhere else it
    /// detects migration mode and fails.
    Shim,
    /// Anything else — a real hook that must be preserved, never clobbered.
    Foreign,
}

/// Classify a hook body. A body that is not valid UTF-8 (e.g. a compiled-binary
/// hook) is [`HookKind::Foreign`]: our script is ASCII, so it can never be ours,
/// and it must be preserved rather than overwritten.
pub fn classify(body: &[u8]) -> HookKind {
    if body == HOOK_SCRIPT.as_bytes() {
        return HookKind::Current;
    }
    match std::str::from_utf8(body) {
        Ok(s) if s.contains(MARKER) => HookKind::StaleOurs,
        // Both frameworks' shims exec `<tool> hook-impl`; the generated-by
        // banner is the other half of the signature. Either is enough — a shim
        // misread as Foreign is the failure this module exists to avoid.
        Ok(s)
            if s.contains("hook-impl")
                || s.contains("generated by prek")
                || s.contains("generated by pre-commit") =>
        {
            HookKind::Shim
        }
        _ => HookKind::Foreign,
    }
}

/// Where our guard script gets written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// The `pre-merge-commit` slot itself — nothing else owns it.
    Hook,
    /// `pre-merge-commit.legacy`, because a framework shim owns the slot and
    /// execs this path at runtime.
    Legacy,
}

/// What [`install`] does to the file at [`Plan::placement`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallAction {
    /// Absent, ours-but-stale, or a redundant duplicate shim — wrote ours.
    Wrote,
    /// Ours is already byte-identical — nothing to do.
    AlreadyCurrent,
    /// A foreign hook was there — displaced it to [`CHAINED_NAME`] and wrote
    /// ours, which chains back to it on the allow path.
    Chained,
}

/// The full decision: everything [`install`] will do, computed from the three
/// files it looks at. Pure, so the awkward states are unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Hand the slot back to a framework shim we previously displaced into
    /// [`CHAINED_NAME`] (move it back, leaving no `.thegn-orig`). Repairs a
    /// checkout left in the old broken shape.
    pub restore_shim: bool,
    /// Delete a framework shim orphaned at [`CHAINED_NAME`] — one the slot has
    /// no use for, because a *different* shim already owns the slot. Nothing
    /// may exec a shim from there, and it is generated, not a user's work.
    pub drop_chained: bool,
    /// Where our script goes.
    pub placement: Placement,
    /// What happens at that path.
    pub action: InstallAction,
}

/// Pure decision from the bodies of the three files involved: the
/// `pre-merge-commit` slot, [`LEGACY_NAME`], and [`CHAINED_NAME`]. `None` means
/// the file is absent. Never discards a foreign hook, and never leaves a
/// framework shim anywhere it would be invoked as a chained hook.
pub fn plan(slot: Option<&[u8]>, legacy: Option<&[u8]>, chained: Option<&[u8]>) -> Plan {
    let slot_kind = slot.map(classify);
    // The old bug's fingerprint: our hook in the slot, a framework shim parked
    // in `.thegn-orig` where the allow path would exec it — which the shim
    // refuses. Give the slot back and install alongside instead.
    let restore_shim = matches!(slot_kind, Some(HookKind::Current | HookKind::StaleOurs))
        && chained.map(classify) == Some(HookKind::Shim);

    let effective = if restore_shim {
        Some(HookKind::Shim)
    } else {
        slot_kind
    };

    // A shim left at `.thegn-orig` that no branch below is going to consume.
    // `restore_shim` moves it into the slot, and `InstallAction::Chained`
    // overwrites it with the hook it displaces; anything else leaves it sitting
    // where the allow path would exec it, which fails "migration mode" and
    // blocks every merge. Resolved once the action is known, below.
    let orphan_shim = !restore_shim && chained.map(classify) == Some(HookKind::Shim);

    if effective == Some(HookKind::Shim) {
        // The framework keeps the slot; we go where its shim already looks.
        let action = match legacy.map(classify) {
            None | Some(HookKind::StaleOurs) => InstallAction::Wrote,
            Some(HookKind::Current) => InstallAction::AlreadyCurrent,
            // A shim here too would double-run the framework, and it is not a
            // user's work to preserve — drop it.
            Some(HookKind::Shim) => InstallAction::Wrote,
            // A real hook the framework displaced: preserve and chain to it.
            Some(HookKind::Foreign) => InstallAction::Chained,
        };
        return Plan {
            restore_shim,
            drop_chained: orphan_shim && action != InstallAction::Chained,
            placement: Placement::Legacy,
            action,
        };
    }

    let action = match slot_kind {
        None | Some(HookKind::StaleOurs) => InstallAction::Wrote,
        Some(HookKind::Current) => InstallAction::AlreadyCurrent,
        Some(HookKind::Foreign) => InstallAction::Chained,
        // Handled above.
        Some(HookKind::Shim) => InstallAction::Wrote,
    };
    Plan {
        restore_shim: false,
        drop_chained: orphan_shim && action != InstallAction::Chained,
        placement: Placement::Hook,
        action,
    }
}

/// Read a hook file, mapping only a genuine `NotFound` to `None`. Read as bytes,
/// not `read_to_string`: a non-UTF-8 (binary) hook must not be mistaken for an
/// absent file and clobbered.
fn read_hook(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Install (or refresh) the merge-guard hook into `hooks_dir`. Idempotent; a
/// no-op when our hook is current, chains (never clobbers) a foreign hook, and
/// leaves a pre-commit framework owning the slot it needs. Returns the [`Plan`]
/// it executed. Errors on I/O failure or when preserving the displaced hook
/// would overwrite a different foreign hook already saved at `.thegn-orig` —
/// callers should treat either as "skipped".
pub fn install(hooks_dir: &Path) -> std::io::Result<Plan> {
    let hook = hooks_dir.join(HOOK_NAME);
    let legacy = hooks_dir.join(LEGACY_NAME);
    let chained = hooks_dir.join(CHAINED_NAME);

    let slot = read_hook(&hook)?;
    let legacy_hook = read_hook(&legacy)?;
    let chained_hook = read_hook(&chained)?;
    let p = plan(
        slot.as_deref(),
        legacy_hook.as_deref(),
        chained_hook.as_deref(),
    );

    // Restore first: it frees `.thegn-orig` for any displacement below.
    if p.restore_shim {
        let Some(shim) = chained_hook.as_deref() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} vanished before it could be restored", chained.display()),
            ));
        };
        publish_executable(&hook, shim)?;
        remove_if_present(&chained)?;
    }
    // Likewise clear an orphaned shim before anything writes there. Tolerate a
    // concurrent unlink: the point is that the path ends up gone.
    if p.drop_chained {
        remove_if_present(&chained)?;
    }

    let target: PathBuf = match p.placement {
        Placement::Hook => hook,
        Placement::Legacy => legacy,
    };
    match p.action {
        InstallAction::AlreadyCurrent => {}
        InstallAction::Wrote => write_hook(&target)?,
        InstallAction::Chained => {
            let Some(displaced) = read_hook(&target)? else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{} vanished before it could be preserved", target.display()),
                ));
            };
            // `.thegn-orig` may already preserve an earlier user hook (e.g. the
            // user later replaced our hook in the slot with a new one of their
            // own). Replacing it would silently delete that hook, so refuse
            // and leave every file as it is; callers treat an error as skipped.
            if let Some(existing) = read_hook(&chained)?
                && classify(&existing) == HookKind::Foreign
                && displaced != existing
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "{} already preserves a different hook; refusing to overwrite it",
                        chained.display()
                    ),
                ));
            }
            // Preserve the displaced bytes as a regular executable hook without
            // writing through any symlink: the slot may link to a repo script
            // or to `.thegn-orig` itself, and `.thegn-orig` may be a dangling or
            // stale symlink. Publication replaces those links atomically.
            publish_executable(&chained, &displaced)?;
            write_hook(&target)?;
        }
    }
    Ok(p)
}

/// Atomically publish `bytes` as a regular executable at `path`, staging inside
/// the same directory and applying executable permissions before replacement.
/// Any symlink at `path` is replaced rather than followed, so an external link
/// target is never created, overwritten, or chmodded.
fn publish_executable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "hook path has no parent directory",
        )
    })?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..8 {
        let name = format!(
            ".thegn-hook-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let temporary = parent.join(&name);
        let mut file = match create_staged(parent, &name) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let staged = file
            .write_all(bytes)
            .and_then(|()| set_executable_file(&file));
        drop(file);
        if let Err(error) = staged {
            return Err(remove_staged(&temporary, error));
        }
        if let Err(error) = crate::fsperm::rename_replace(&temporary, path) {
            return Err(remove_staged(&temporary, error));
        }
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not stage a unique hook temporary",
    ))
}

fn create_staged(parent: &Path, name: &str) -> std::io::Result<std::fs::File> {
    let path = parent.join(name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

fn remove_staged(path: &Path, error: std::io::Error) -> std::io::Error {
    match std::fs::remove_file(path) {
        Ok(()) => error,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => error,
        Err(e) => std::io::Error::new(
            error.kind(),
            format!("{error}; staging cleanup failed: {e}"),
        ),
    }
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Write our script as a regular executable at `path`. Any symlink there is
/// atomically replaced, never written through.
fn write_hook(path: &Path) -> std::io::Result<()> {
    publish_executable(path, HOOK_SCRIPT.as_bytes())
}

/// What is wrong with the arrangement on disk, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// A framework shim sits at [`CHAINED_NAME`], where the guard's allow path
    /// execs it — and a shim invoked outside its own slot fails migration mode.
    /// Every `git merge` in this checkout fails on hook plumbing until it goes.
    ShimChained,
    /// The hook installation would displace (the slot's, or `.legacy`'s under
    /// a framework shim) and `.thegn-orig` are different foreign hooks.
    /// Installation preserves both and skips rather than discarding either.
    ChainedConflict,
    /// The guard is not anywhere it will be invoked, so a sandbox merge against
    /// the canonical checkout is unguarded.
    NotInstalled,
}

impl Fault {
    /// A one-line remedy, for `thegn doctor`.
    pub fn remedy(self) -> &'static str {
        match self {
            Fault::ShimChained => {
                "delete <hooks>/pre-merge-commit.thegn-orig (thegn removes it on next start)"
            }
            Fault::ChainedConflict => {
                "combine both hooks into one executable at <hooks>/pre-merge-commit (or \
                 pre-merge-commit.legacy when a pre-commit framework owns the slot), preserving \
                 both hooks' behavior; then move the old .thegn-orig aside and restart thegn"
            }
            Fault::NotInstalled => {
                "write `yes` to <git-common-dir>/thegn-merge-guard (with [git] merge_guard = true), \
                 then start thegn in this repo"
            }
        }
    }
}

/// A read-only view of the three hook files — what `thegn doctor` reports.
/// Separate from [`plan`] because it must not decide anything: a checkout the
/// installer has not visited yet still has to be describable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Audit {
    pub slot: Option<HookKind>,
    pub legacy: Option<HookKind>,
    pub chained: Option<HookKind>,
    /// Distinct foreign hooks occupy `.thegn-orig` and the path installation
    /// would displace into it (the slot, or `.legacy` under a framework shim).
    pub chained_conflict: bool,
}

impl Audit {
    /// Classify three hook bodies. `None` means the file is absent.
    pub fn of(slot: Option<&[u8]>, legacy: Option<&[u8]>, chained: Option<&[u8]>) -> Audit {
        Audit {
            slot: slot.map(classify),
            legacy: legacy.map(classify),
            chained: chained.map(classify),
            chained_conflict: {
                // The hook [`install`] would displace into `.thegn-orig`: the
                // slot's, or `.legacy`'s when a framework shim owns the slot.
                let displaced = if slot.map(classify) == Some(HookKind::Shim) {
                    legacy
                } else {
                    slot
                };
                matches!((displaced, chained), (Some(displaced), Some(chained))
                    if classify(displaced) == HookKind::Foreign
                        && classify(chained) == HookKind::Foreign
                        && displaced != chained)
            },
        }
    }

    /// Whether our guard sits somewhere git will actually reach it: the slot
    /// itself, or `.legacy` *while a framework shim owns the slot and execs it*.
    /// Our script parked at `.legacy` with no shim above it runs never.
    pub fn guard_runs(&self) -> bool {
        let ours = |k: Option<HookKind>| matches!(k, Some(HookKind::Current | HookKind::StaleOurs));
        ours(self.slot) || (self.slot == Some(HookKind::Shim) && ours(self.legacy))
    }

    /// The worst thing wrong with the arrangement, if anything.
    pub fn fault(&self) -> Option<Fault> {
        if self.chained == Some(HookKind::Shim) {
            return Some(Fault::ShimChained);
        }
        if !self.guard_runs() && self.chained_conflict {
            return Some(Fault::ChainedConflict);
        }
        (!self.guard_runs()).then_some(Fault::NotInstalled)
    }
}

/// [`Audit`] the hooks in `hooks_dir`. Errors only on genuine I/O failure.
pub fn audit(hooks_dir: &Path) -> std::io::Result<Audit> {
    Ok(Audit::of(
        read_hook(&hooks_dir.join(HOOK_NAME))?.as_deref(),
        read_hook(&hooks_dir.join(LEGACY_NAME))?.as_deref(),
        read_hook(&hooks_dir.join(CHAINED_NAME))?.as_deref(),
    ))
}

/// File (inside the repo's common git dir, beside `hooks/`) remembering the
/// owner's answer to "install the merge guard here?". Never inside `hooks/`:
/// that dir is shared with frameworks that own its contents.
pub const CONSENT_FILE: &str = "thegn-merge-guard";

/// The remembered per-repo answer: `Some(true)` accepted, `Some(false)`
/// declined, `None` never asked (or unreadable / unrecognised).
pub fn consent(common_dir: &Path) -> Option<bool> {
    match std::fs::read_to_string(common_dir.join(CONSENT_FILE))
        .ok()?
        .trim()
    {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Remember the owner's answer for this repo.
pub fn record_consent(common_dir: &Path, accepted: bool) -> std::io::Result<()> {
    std::fs::write(
        common_dir.join(CONSENT_FILE),
        if accepted { "yes\n" } else { "no\n" },
    )
}

/// What startup should do about the guard hook for one repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Install or refresh the hook.
    Install,
    /// Leave the hooks dir untouched.
    Skip,
    /// No consent is recorded and no existing hook establishes prior consent.
    ConsentRequired,
}

/// Pure startup decision. A hook of ours already on disk (any revision) keeps
/// being refreshed — the owner accepted it earlier; a repo's hooks are never
/// created or modified without a recorded "yes".
pub fn decide(enabled: bool, ours_present: bool, consent: Option<bool>) -> Decision {
    if !enabled {
        return Decision::Skip;
    }
    match consent {
        Some(true) => Decision::Install,
        Some(false) => Decision::Skip,
        None if ours_present => Decision::Install,
        None => Decision::ConsentRequired,
    }
}

/// Whether a hook of ours (any revision) is already installed in `hooks_dir`.
pub fn ours_present(hooks_dir: &Path) -> bool {
    audit(hooks_dir).is_ok_and(|a| {
        [a.slot, a.legacy]
            .into_iter()
            .flatten()
            .any(|k| matches!(k, HookKind::Current | HookKind::StaleOurs))
    })
}

#[cfg(unix)]
fn set_executable_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn set_executable_file(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A prek shim, near-verbatim from a real `.git/hooks/pre-merge-commit`.
    const PREK_SHIM: &str = r#"#!/bin/sh
# File generated by prek: https://github.com/j178/prek
# ID: 182c10f181da4464a3eec51b83331688
PREK="/nix/store/xxxx-prek-0.4.14/bin/prek"
exec "$PREK" hook-impl --hook-dir "$HERE" --hook-type=pre-merge-commit -- "$@"
"#;

    /// A Python pre-commit shim.
    const PRE_COMMIT_SHIM: &str = r#"#!/usr/bin/env bash
# File generated by pre-commit: https://pre-commit.com
ARGS=(hook-impl --config=.pre-commit-config.yaml --hook-type=pre-merge-commit)
exec "$INSTALL_PYTHON" -mpre_commit "${ARGS[@]}"
"#;

    const USER_HOOK: &str = "#!/bin/sh\necho my own check\n";

    // ── classify ────────────────────────────────────────────────────────────

    #[test]
    fn classify_recognises_our_current_script() {
        assert_eq!(classify(HOOK_SCRIPT.as_bytes()), HookKind::Current);
    }

    #[test]
    fn classify_recognises_a_stale_thegn_hook() {
        let stale = format!("#!/bin/sh\n# {MARKER}\nexit 0\n");
        assert_eq!(classify(stale.as_bytes()), HookKind::StaleOurs);
    }

    #[test]
    fn classify_recognises_both_framework_shims() {
        assert_eq!(classify(PREK_SHIM.as_bytes()), HookKind::Shim);
        assert_eq!(classify(PRE_COMMIT_SHIM.as_bytes()), HookKind::Shim);
    }

    #[test]
    fn classify_recognises_a_shim_by_banner_alone() {
        // A future shim that no longer spells `hook-impl` must still be a Shim —
        // misreading one as Foreign is exactly the bug this module exists to
        // avoid, so both halves of the signature are accepted independently.
        let banner = "#!/bin/sh\n# File generated by prek: https://x\nexec prek run\n";
        assert_eq!(classify(banner.as_bytes()), HookKind::Shim);
    }

    #[test]
    fn classify_treats_a_user_hook_as_foreign() {
        assert_eq!(classify(USER_HOOK.as_bytes()), HookKind::Foreign);
    }

    #[test]
    fn classify_treats_non_utf8_as_foreign() {
        // An ELF header with a stray 0xff/0xfe/0x80 tail — not valid UTF-8, so it
        // can't be ours (our script is ASCII) and must be preserved, not
        // clobbered. (No `from_utf8(..).is_err()` assert: the literal is invalid
        // at compile time, so clippy's `invalid_from_utf8` rightly calls that
        // assertion dead weight.)
        let binary: &[u8] = &[0x7f, b'E', b'L', b'F', 0xff, 0xfe, 0x00, 0x80];
        assert_eq!(classify(binary), HookKind::Foreign);
    }

    // ── plan ────────────────────────────────────────────────────────────────

    fn b(s: &str) -> &[u8] {
        s.as_bytes()
    }

    #[test]
    fn plan_takes_an_empty_slot() {
        assert_eq!(
            plan(None, None, None),
            Plan {
                restore_shim: false,
                drop_chained: false,
                placement: Placement::Hook,
                action: InstallAction::Wrote,
            }
        );
    }

    #[test]
    fn plan_is_a_noop_when_our_hook_owns_the_slot() {
        let p = plan(Some(b(HOOK_SCRIPT)), None, None);
        assert_eq!(p.action, InstallAction::AlreadyCurrent);
        assert_eq!(p.placement, Placement::Hook);
        assert!(!p.restore_shim);
    }

    #[test]
    fn plan_chains_a_user_hook_in_the_slot() {
        let p = plan(Some(b(USER_HOOK)), None, None);
        assert_eq!(p.action, InstallAction::Chained);
        assert_eq!(p.placement, Placement::Hook);
    }

    #[test]
    fn plan_leaves_a_shim_owning_the_slot_and_installs_at_legacy() {
        // The core of the fix: never displace the framework.
        let p = plan(Some(b(PREK_SHIM)), None, None);
        assert_eq!(p.placement, Placement::Legacy);
        assert_eq!(p.action, InstallAction::Wrote);
        assert!(!p.restore_shim);
    }

    #[test]
    fn plan_is_a_noop_when_already_installed_beside_a_shim() {
        // Idempotence in the shim arrangement — the flip-flop used to live here.
        let p = plan(Some(b(PREK_SHIM)), Some(b(HOOK_SCRIPT)), None);
        assert_eq!(p.placement, Placement::Legacy);
        assert_eq!(p.action, InstallAction::AlreadyCurrent);
    }

    #[test]
    fn plan_refreshes_a_stale_guard_sitting_beside_a_shim() {
        // The upgrade path for a checkout already in the good arrangement: the
        // script body changes, so the copy at `.legacy` must be refreshed in
        // place without disturbing the shim or touching `.thegn-orig`.
        let stale = format!("#!/bin/sh\n# {MARKER}\nexit 0\n");
        let p = plan(Some(b(PREK_SHIM)), Some(b(&stale)), None);
        assert_eq!(p.placement, Placement::Legacy);
        assert_eq!(p.action, InstallAction::Wrote);
        assert!(!p.restore_shim);
    }

    #[test]
    fn plan_preserves_a_user_hook_the_framework_displaced_to_legacy() {
        let p = plan(Some(b(PREK_SHIM)), Some(b(USER_HOOK)), None);
        assert_eq!(p.placement, Placement::Legacy);
        assert_eq!(p.action, InstallAction::Chained);
    }

    #[test]
    fn plan_drops_a_redundant_second_shim_at_legacy() {
        // A shim in both places would double-run the framework, and it is not
        // the user's work to preserve.
        let p = plan(Some(b(PREK_SHIM)), Some(b(PRE_COMMIT_SHIM)), None);
        assert_eq!(p.placement, Placement::Legacy);
        assert_eq!(p.action, InstallAction::Wrote);
    }

    #[test]
    fn plan_repairs_the_old_broken_shape() {
        // Regression: our hook in the slot with a shim parked in `.thegn-orig`,
        // which the allow path would exec — and a shim invoked while it is not
        // the installed hook fails "migration mode", blocking every merge.
        // Hand the slot back and install beside it instead.
        let p = plan(Some(b(HOOK_SCRIPT)), None, Some(b(PREK_SHIM)));
        assert!(p.restore_shim, "the shim must get its slot back");
        assert_eq!(p.placement, Placement::Legacy);
        assert_eq!(p.action, InstallAction::Wrote);
    }

    #[test]
    fn plan_repairs_the_old_broken_shape_from_a_stale_hook() {
        let stale = format!("#!/bin/sh\n# {MARKER}\nexit 0\n");
        let p = plan(Some(b(&stale)), None, Some(b(PREK_SHIM)));
        assert!(p.restore_shim);
        assert_eq!(p.placement, Placement::Legacy);
    }

    #[test]
    fn plan_does_not_restore_a_user_hook_from_chained() {
        // `.thegn-orig` holding a genuine user hook is the NORMAL arrangement —
        // it must not be mistaken for the broken shape and yanked into the slot.
        let p = plan(Some(b(HOOK_SCRIPT)), None, Some(b(USER_HOOK)));
        assert!(!p.restore_shim);
        assert_eq!(p.placement, Placement::Hook);
        assert_eq!(p.action, InstallAction::AlreadyCurrent);
    }

    #[test]
    fn plan_drops_an_orphan_shim_beside_a_framework_slot() {
        // Regression: the shape a stray `prek install` leaves behind. The
        // framework re-took the slot before our installer next ran, orphaning
        // the shim it had displaced into `.thegn-orig` — and because the slot
        // is a shim, `restore_shim` can never fire again, so the orphan was
        // permanent. The allow path execs it and every merge dies on
        // "migration mode".
        let p = plan(
            Some(b(PREK_SHIM)),
            Some(b(HOOK_SCRIPT)),
            Some(b(PRE_COMMIT_SHIM)),
        );
        assert!(p.drop_chained, "the orphaned shim must be removed");
        assert!(!p.restore_shim, "the slot already has its shim");
        assert_eq!(p.placement, Placement::Legacy);
        assert_eq!(p.action, InstallAction::AlreadyCurrent);
    }

    #[test]
    fn plan_drops_an_orphan_shim_with_no_hook_in_the_slot() {
        let p = plan(None, None, Some(b(PREK_SHIM)));
        assert!(p.drop_chained);
        assert_eq!(p.placement, Placement::Hook);
        assert_eq!(p.action, InstallAction::Wrote);
    }

    #[test]
    fn plan_keeps_a_user_hook_at_chained() {
        // Only a *shim* is disposable there; a real hook is the user's work.
        let p = plan(Some(b(PREK_SHIM)), Some(b(HOOK_SCRIPT)), Some(b(USER_HOOK)));
        assert!(!p.drop_chained);
    }

    #[test]
    fn plan_does_not_drop_a_chained_path_it_is_about_to_write() {
        // `Chained` copies the displaced hook over `.thegn-orig`; deleting it
        // first would be pointless, and deleting it *after* would lose the hook.
        let p = plan(Some(b(PREK_SHIM)), Some(b(USER_HOOK)), Some(b(PREK_SHIM)));
        assert_eq!(p.action, InstallAction::Chained);
        assert!(!p.drop_chained, "the copy overwrites it anyway");
    }

    #[test]
    fn plan_does_not_drop_the_shim_it_is_restoring() {
        let p = plan(Some(b(HOOK_SCRIPT)), None, Some(b(PREK_SHIM)));
        assert!(p.restore_shim);
        assert!(!p.drop_chained, "the rename consumes it");
    }

    // ── audit ───────────────────────────────────────────────────────────────

    #[test]
    fn audit_flags_the_orphan_shim_as_the_worst_fault() {
        let a = Audit::of(Some(b(PREK_SHIM)), Some(b(HOOK_SCRIPT)), Some(b(PREK_SHIM)));
        assert!(a.guard_runs(), "the guard itself is installed correctly");
        assert_eq!(a.fault(), Some(Fault::ShimChained));
    }

    #[test]
    fn audit_is_clean_for_the_healthy_framework_arrangement() {
        let a = Audit::of(Some(b(PREK_SHIM)), Some(b(HOOK_SCRIPT)), None);
        assert!(a.guard_runs());
        assert_eq!(a.fault(), None);
    }

    #[test]
    fn audit_is_clean_when_we_own_the_slot() {
        let a = Audit::of(Some(b(HOOK_SCRIPT)), None, Some(b(USER_HOOK)));
        assert!(a.guard_runs());
        assert_eq!(a.fault(), None);
    }

    #[test]
    fn audit_reports_a_guard_at_legacy_with_no_shim_above_it_as_uninstalled() {
        // `.legacy` is only reached because a framework shim execs it. Under a
        // user's own hook — or nothing — our script there never runs.
        let a = Audit::of(Some(b(USER_HOOK)), Some(b(HOOK_SCRIPT)), None);
        assert!(!a.guard_runs());
        assert_eq!(a.fault(), Some(Fault::NotInstalled));
    }

    #[test]
    fn audit_reports_an_untouched_checkout_as_uninstalled() {
        let a = Audit::of(None, None, None);
        assert!(!a.guard_runs());
        assert_eq!(a.fault(), Some(Fault::NotInstalled));
        assert!(!Fault::NotInstalled.remedy().is_empty());
        assert!(!Fault::ShimChained.remedy().is_empty());
    }

    #[test]
    fn plan_does_not_restore_when_a_foreign_hook_owns_the_slot() {
        // Someone else's hook in the slot is not ours to move aside for a shim.
        let p = plan(Some(b(USER_HOOK)), None, Some(b(PREK_SHIM)));
        assert!(!p.restore_shim);
        assert_eq!(p.placement, Placement::Hook);
        assert_eq!(p.action, InstallAction::Chained);
    }

    #[test]
    fn script_is_scoped_and_self_describing() {
        // The guards that keep it from firing in the wrong place, the chain
        // delegation, and the redirect must all be present.
        assert!(HOOK_SCRIPT.contains("THEGN_SANDBOX"));
        assert!(HOOK_SCRIPT.contains("git-common-dir"));
        assert!(HOOK_SCRIPT.contains("thegn integrate"));
        assert!(HOOK_SCRIPT.contains(CHAINED_NAME));
        assert!(HOOK_SCRIPT.contains(LEGACY_NAME));
        assert!(HOOK_SCRIPT.contains(MARKER));
        // Our own script must never be mistaken for a framework shim.
        assert_eq!(classify(HOOK_SCRIPT.as_bytes()), HookKind::Current);
    }

    // ── install (on-disk) ───────────────────────────────────────────────────

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tg-mg-{tag}-{}", std::process::id()));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    fn is_executable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o111 == 0o111
    }

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    #[test]
    fn install_writes_executable_then_is_idempotent() {
        let dir = scratch("install");
        assert_eq!(install(&dir).unwrap().action, InstallAction::Wrote);
        let path = dir.join(HOOK_NAME);
        assert_eq!(read(&path), HOOK_SCRIPT);
        #[cfg(unix)]
        assert!(is_executable(&path), "hook must be executable");
        assert_eq!(install(&dir).unwrap().action, InstallAction::AlreadyCurrent);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_chains_foreign_hook_and_preserves_it() {
        let dir = scratch("chain");
        let path = dir.join(HOOK_NAME);
        std::fs::write(&path, USER_HOOK).unwrap();

        assert_eq!(install(&dir).unwrap().action, InstallAction::Chained);
        assert_eq!(read(&path), HOOK_SCRIPT);
        let chained = dir.join(CHAINED_NAME);
        assert_eq!(read(&chained), USER_HOOK);
        #[cfg(unix)]
        assert!(is_executable(&chained), "chained hook must stay executable");

        // Re-running sees our own hook and refreshes without re-chaining.
        assert_eq!(install(&dir).unwrap().action, InstallAction::AlreadyCurrent);
        assert_eq!(read(&chained), USER_HOOK);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_chains_non_utf8_foreign_hook_instead_of_clobbering() {
        // Regression: a non-UTF-8 (binary) foreign hook was silently overwritten
        // (read_to_string → None → Wrote), deleting the user's hook with no
        // backup. It must be displaced to CHAINED_NAME and preserved verbatim.
        let dir = scratch("binhook");
        let path = dir.join(HOOK_NAME);
        let binary: &[u8] = &[0x7f, b'E', b'L', b'F', 0xff, 0xfe, 0x00, 0x80];
        std::fs::write(&path, binary).unwrap();

        assert_eq!(install(&dir).unwrap().action, InstallAction::Chained);
        assert_eq!(read(&path), HOOK_SCRIPT);
        let chained = dir.join(CHAINED_NAME);
        assert_eq!(std::fs::read(&chained).unwrap(), binary);
        #[cfg(unix)]
        assert!(
            is_executable(&chained),
            "chained binary hook must stay executable"
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn install_never_writes_through_a_symlinked_hook() {
        // Regression: a slot symlinked to a hook script tracked in the repo was
        // chained by copying its bytes, then `fs::write` followed the link and
        // replaced the user's tracked script with ours. The displaced bytes
        // must instead become a regular executable backup, leaving the target
        // untouched and still delegating to the user's hook.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let hooks = dir.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let tracked = dir.path().join("tracked-hook.sh");
        std::fs::write(&tracked, USER_HOOK).unwrap();
        std::fs::set_permissions(&tracked, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&tracked, hooks.join(HOOK_NAME)).unwrap();

        assert_eq!(install(&hooks).unwrap().action, InstallAction::Chained);
        assert_eq!(read(&tracked), USER_HOOK, "the link target is untouched");
        assert_eq!(
            std::fs::metadata(&tracked).unwrap().permissions().mode() & 0o777,
            0o644,
            "the link target's mode is untouched"
        );
        let slot = hooks.join(HOOK_NAME);
        assert!(!std::fs::symlink_metadata(&slot).unwrap().is_symlink());
        assert_eq!(read(&slot), HOOK_SCRIPT);
        let chained = hooks.join(CHAINED_NAME);
        assert!(!std::fs::symlink_metadata(&chained).unwrap().is_symlink());
        assert_eq!(read(&chained), USER_HOOK);
        assert!(
            is_executable(&chained),
            "the displaced hook must be an executable regular file"
        );
        let out = std::process::Command::new(&chained).output().unwrap();
        assert!(out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("my own check"),
            "the preserved hook must still run"
        );

        // A symlinked stale guard is replaced, not written through.
        let stale_target = dir.path().join("stale-guard.sh");
        let stale = format!("#!/bin/sh\n# {MARKER}\nexit 0\n");
        std::fs::write(&stale_target, &stale).unwrap();
        std::fs::set_permissions(&stale_target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&slot).unwrap();
        std::os::unix::fs::symlink(&stale_target, &slot).unwrap();
        assert_eq!(install(&hooks).unwrap().action, InstallAction::Wrote);
        assert_eq!(read(&stale_target), stale);
        assert_eq!(
            std::fs::metadata(&stale_target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert!(!std::fs::symlink_metadata(&slot).unwrap().is_symlink());
        assert_eq!(read(&slot), HOOK_SCRIPT);
    }

    #[cfg(unix)]
    #[test]
    fn install_preserves_a_slot_symlinked_to_the_existing_backup() {
        // A slot link pointing at `.thegn-orig` must not be renamed over the
        // backup (which would make it a self-referential symlink); the backup
        // stays a regular executable hook.
        let dir = tempfile::tempdir().unwrap();
        let hooks = dir.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let chained = hooks.join(CHAINED_NAME);
        std::fs::write(&chained, USER_HOOK).unwrap();
        std::os::unix::fs::symlink(&chained, hooks.join(HOOK_NAME)).unwrap();

        assert_eq!(install(&hooks).unwrap().action, InstallAction::Chained);
        let slot = hooks.join(HOOK_NAME);
        assert!(!std::fs::symlink_metadata(&slot).unwrap().is_symlink());
        assert_eq!(read(&slot), HOOK_SCRIPT);
        assert!(!std::fs::symlink_metadata(&chained).unwrap().is_symlink());
        assert_eq!(read(&chained), USER_HOOK);
        assert!(is_executable(&chained));
    }

    #[cfg(unix)]
    #[test]
    fn install_replaces_backup_symlinks_without_touching_their_targets() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();

        // A dangling `.thegn-orig` pointing outside must not be created or
        // chmodded; the displaced hook is published at the link's place.
        let hooks = dir.path().join("hooks-dangling");
        std::fs::create_dir(&hooks).unwrap();
        std::fs::write(hooks.join(HOOK_NAME), USER_HOOK).unwrap();
        let outside = dir.path().join("must-not-be-created.sh");
        symlink(&outside, hooks.join(CHAINED_NAME)).unwrap();
        assert_eq!(install(&hooks).unwrap().action, InstallAction::Chained);
        assert!(!outside.exists(), "install created the link target");
        let chained = hooks.join(CHAINED_NAME);
        assert!(!std::fs::symlink_metadata(&chained).unwrap().is_symlink());
        assert_eq!(read(&chained), USER_HOOK);
        assert!(is_executable(&chained));

        // An existing link to a stale guard is replaced, preserving the
        // external file's bytes and non-executable mode.
        let hooks = dir.path().join("hooks-stale-link");
        std::fs::create_dir(&hooks).unwrap();
        std::fs::write(hooks.join(HOOK_NAME), USER_HOOK).unwrap();
        let stale_target = dir.path().join("stale-guard-outside.sh");
        let stale = format!("#!/bin/sh\n# {MARKER}\nexit 0\n");
        std::fs::write(&stale_target, &stale).unwrap();
        std::fs::set_permissions(&stale_target, std::fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&stale_target, hooks.join(CHAINED_NAME)).unwrap();
        assert_eq!(install(&hooks).unwrap().action, InstallAction::Chained);
        assert_eq!(read(&stale_target), stale);
        assert_eq!(
            std::fs::metadata(&stale_target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        let chained = hooks.join(CHAINED_NAME);
        assert!(!std::fs::symlink_metadata(&chained).unwrap().is_symlink());
        assert_eq!(read(&chained), USER_HOOK);
        assert!(is_executable(&chained));
    }

    #[test]
    fn install_never_overwrites_a_different_hook_already_preserved_at_chained() {
        // Regression: our hook chained USER_HOOK into `.thegn-orig`; the user
        // then replaced our hook in the slot with a new hook of their own. The
        // next install saw a Foreign slot, chose Chained, and copied the new
        // hook over `.thegn-orig`, silently deleting the original user hook.
        let dir = scratch("chain-twice");
        let second = "#!/bin/sh\necho a second check\n";
        std::fs::write(dir.join(HOOK_NAME), second).unwrap();
        std::fs::write(dir.join(CHAINED_NAME), USER_HOOK).unwrap();

        assert!(install(&dir).is_err(), "must refuse rather than discard");
        assert_eq!(read(&dir.join(CHAINED_NAME)), USER_HOOK);
        assert_eq!(read(&dir.join(HOOK_NAME)), second);

        // The same hook in both places is not a loss: chaining proceeds.
        std::fs::write(dir.join(HOOK_NAME), USER_HOOK).unwrap();
        assert_eq!(install(&dir).unwrap().action, InstallAction::Chained);
        assert_eq!(read(&dir.join(HOOK_NAME)), HOOK_SCRIPT);
        assert_eq!(read(&dir.join(CHAINED_NAME)), USER_HOOK);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn not_installed_remedy_names_the_consent_record() {
        // Regression: the remedy said "start thegn in this repo, or set
        // [git] merge_guard = true" — but that key defaults to true and startup
        // never installs without a recorded `yes`, so following it did nothing.
        let remedy = Fault::NotInstalled.remedy();
        assert!(remedy.contains("<git-common-dir>"), "{remedy}");
        assert!(remedy.contains(CONSENT_FILE), "{remedy}");
        assert!(remedy.contains("yes"), "{remedy}");
    }

    #[test]
    fn audit_reports_a_preserved_hook_collision_and_recovery() {
        let audit = Audit::of(Some(b("#!/bin/sh\necho slot\n")), None, Some(b(USER_HOOK)));
        assert_eq!(audit.fault(), Some(Fault::ChainedConflict));
        let remedy = Fault::ChainedConflict.remedy();
        assert!(remedy.contains("combine both hooks"), "{remedy}");
        assert!(
            remedy.contains("preserving both hooks' behavior"),
            "{remedy}"
        );
        assert!(remedy.contains(".thegn-orig"), "{remedy}");
        assert!(remedy.contains("restart thegn"), "{remedy}");
    }

    #[test]
    fn audit_reports_a_collision_at_legacy_under_a_framework_shim() {
        // Regression: with a shim owning the slot, `install` displaces the
        // hook at `.legacy`, and refuses when `.thegn-orig` already preserves a
        // different one. The audit compared only the slot, so `thegn doctor`
        // reported `NotInstalled` and its consent remedy, which cannot help.
        let dir = scratch("legacy-collision");
        let second = "#!/bin/sh\necho a second check\n";
        std::fs::write(dir.join(HOOK_NAME), PREK_SHIM).unwrap();
        std::fs::write(dir.join(LEGACY_NAME), second).unwrap();
        std::fs::write(dir.join(CHAINED_NAME), USER_HOOK).unwrap();

        assert!(install(&dir).is_err(), "must refuse rather than discard");
        assert_eq!(audit(&dir).unwrap().fault(), Some(Fault::ChainedConflict));

        // The same hook in both places is no collision: install proceeds.
        let same = Audit::of(Some(b(PREK_SHIM)), Some(b(USER_HOOK)), Some(b(USER_HOOK)));
        assert!(!same.chained_conflict);
        assert_eq!(same.fault(), Some(Fault::NotInstalled));
        // A foreign hook at `.legacy` with no shim above it is never displaced.
        let unshimmed = Audit::of(None, Some(b(second)), Some(b(USER_HOOK)));
        assert!(!unshimmed.chained_conflict);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_refreshes_stale_thegn_hook() {
        let dir = scratch("stale");
        let path = dir.join(HOOK_NAME);
        std::fs::write(&path, format!("#!/bin/sh\n# {MARKER}\nexit 0\n")).unwrap();
        assert_eq!(install(&dir).unwrap().action, InstallAction::Wrote);
        assert_eq!(read(&path), HOOK_SCRIPT);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_leaves_the_shim_in_the_slot_and_lands_at_legacy() {
        let dir = scratch("shim");
        std::fs::write(dir.join(HOOK_NAME), PREK_SHIM).unwrap();

        let p = install(&dir).unwrap();
        assert_eq!(p.placement, Placement::Legacy);
        // The framework still owns its slot…
        assert_eq!(read(&dir.join(HOOK_NAME)), PREK_SHIM);
        // …and we are where its shim execs.
        assert_eq!(read(&dir.join(LEGACY_NAME)), HOOK_SCRIPT);
        #[cfg(unix)]
        assert!(is_executable(&dir.join(LEGACY_NAME)));
        // Nothing was parked in the poisoned chain slot.
        assert!(!dir.join(CHAINED_NAME).exists());

        // Idempotent — this is where the flip-flop used to start.
        assert_eq!(install(&dir).unwrap().action, InstallAction::AlreadyCurrent);
        assert_eq!(read(&dir.join(HOOK_NAME)), PREK_SHIM);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_repairs_the_old_broken_shape_on_disk() {
        // End-to-end repair of a checkout left by the old displace-and-chain
        // code: our hook in the slot, prek's shim parked in `.thegn-orig`.
        let dir = scratch("repair");
        std::fs::write(dir.join(HOOK_NAME), HOOK_SCRIPT).unwrap();
        std::fs::write(dir.join(CHAINED_NAME), PREK_SHIM).unwrap();

        let p = install(&dir).unwrap();
        assert!(p.restore_shim);
        assert_eq!(p.placement, Placement::Legacy);
        // Shim is back in the slot, we moved beside it, poison is gone.
        assert_eq!(read(&dir.join(HOOK_NAME)), PREK_SHIM);
        assert_eq!(read(&dir.join(LEGACY_NAME)), HOOK_SCRIPT);
        assert!(
            !dir.join(CHAINED_NAME).exists(),
            "the parked shim must not be left where the allow path execs it"
        );
        #[cfg(unix)]
        assert!(is_executable(&dir.join(HOOK_NAME)));

        // And it stays repaired.
        assert_eq!(install(&dir).unwrap().action, InstallAction::AlreadyCurrent);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_repair_keeps_a_user_hook_the_framework_had_displaced() {
        // Broken shape *and* a real user hook at `.legacy`: the shim gets its
        // slot, the user hook is preserved in the chain, we sit between them.
        let dir = scratch("repair2");
        std::fs::write(dir.join(HOOK_NAME), HOOK_SCRIPT).unwrap();
        std::fs::write(dir.join(CHAINED_NAME), PREK_SHIM).unwrap();
        std::fs::write(dir.join(LEGACY_NAME), USER_HOOK).unwrap();

        let p = install(&dir).unwrap();
        assert!(p.restore_shim);
        assert_eq!(p.action, InstallAction::Chained);
        assert_eq!(read(&dir.join(HOOK_NAME)), PREK_SHIM);
        assert_eq!(read(&dir.join(LEGACY_NAME)), HOOK_SCRIPT);
        assert_eq!(read(&dir.join(CHAINED_NAME)), USER_HOOK);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_errors_on_a_missing_hooks_dir() {
        let missing = std::env::temp_dir().join(format!("tg-mg-nope-{}", std::process::id()));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&missing);
        assert!(install(&missing).is_err());
    }

    #[test]
    fn decide_never_installs_without_consent() {
        assert_eq!(decide(true, false, None), Decision::ConsentRequired);
        assert_eq!(decide(true, false, Some(true)), Decision::Install);
        assert_eq!(decide(true, false, Some(false)), Decision::Skip);
        assert_eq!(decide(true, true, None), Decision::Install);
        assert_eq!(decide(true, true, Some(false)), Decision::Skip);
        assert_eq!(decide(false, false, Some(true)), Decision::Skip);
    }

    #[test]
    fn consent_round_trips_and_ignores_garbage() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(consent(d.path()), None);
        record_consent(d.path(), true).unwrap();
        assert_eq!(consent(d.path()), Some(true));
        record_consent(d.path(), false).unwrap();
        assert_eq!(consent(d.path()), Some(false));
        std::fs::write(d.path().join(CONSENT_FILE), "maybe").unwrap();
        assert_eq!(consent(d.path()), None);
    }

    #[test]
    fn ours_present_detects_our_hook_only() {
        let d = tempfile::tempdir().unwrap();
        assert!(!ours_present(d.path()));
        std::fs::write(d.path().join(HOOK_NAME), USER_HOOK).unwrap();
        assert!(!ours_present(d.path()));
        std::fs::write(d.path().join(HOOK_NAME), HOOK_SCRIPT).unwrap();
        assert!(ours_present(d.path()));
    }
}
