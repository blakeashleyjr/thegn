//! Sprites ownership ledger: the file store in [`crate::vps::registry`] with
//! `provider = "sprites"`, `owner` = this host's controller id and `account` =
//! the credential-free account fingerprint.
//!
//! `create` reserves a `creating` record **before** the POST and commits it as
//! `ready` after; `destroy` asks [`prove_owned`] first and never deletes a
//! sprite it cannot prove. Only a record this host wrote before the create
//! proves a sprite: a sprite with no such record (one made before the ledger,
//! or one a worktree location row merely names) is never proven.
//!
//! The registry directory is shared with VPS/Fly/Vercel records: every read
//! here filters on `provider == "sprites"`, and nothing here removes or
//! rewrites another provider's record.
//!
//! A create whose outcome could not be attributed (a 409 after an ambiguous
//! attempt, the sprite older than the attempt), or that succeeded without
//! confirming the requested backend, is kept as an `ambiguous` record: it never
//! proves a sprite ours, and `thegn env adopt` upgrades it.
//!
//! [`adopt`] is the one exception to "only a record written before the create
//! proves a sprite": adoption is the only way a sprite not created by this host
//! becomes provable; it needs an explicit, confirmed user action
//! (`thegn env adopt`, which asks the user to type the sprite's name).
//!
//! A record outlives a takeover: another controller that adopts the sprite
//! cannot touch this ledger. The provider therefore checks the creation marker
//! before a destroy or a marker write, and [`mark_taken_over_at`] turns the
//! stale record into a `disowned` one.
//!
//! What that check needs to know about a record is a tag in its `intent_id`
//! (free once a create has settled): a pending [`handover`], a sprite this
//! host really created ([`is_new_create`]), or a takeover that reattach may
//! reverse.

use std::path::Path;

use anyhow::{Context, Result, bail};

use super::marker::Handover;
use crate::vps::registry::{self, IntentGuard, ReserveError, ReserveScope, VpsRecord};

/// The ledger `provider` value for sprites records.
pub const LEDGER_PROVIDER: &str = "sprites";

/// A create intent whose outcome could not be attributed: never proves
/// ownership; `thegn env adopt` upgrades it.
pub const AMBIGUOUS_STATE: &str = "ambiguous";

/// Starts the `intent_id` of every record written since the account fingerprint
/// named the Sprites API version: such a record's account is known to be right.
/// Records without it are older (see [`is_unresolved`]).
const ACCOUNT_STAMP: &str = "sprites-account";

/// Whether `record` is a sprites record from before the account fingerprint
/// named the API version. Version 1 kept the earlier fingerprint, so such a
/// record may belong to either version and its account does not say which.
pub fn is_unresolved(record: &VpsRecord) -> bool {
    record.provider == LEDGER_PROVIDER
        && !record.intent_id.as_deref().is_some_and(|id| {
            id.starts_with(ACCOUNT_STAMP)
                || id == TAG_ADOPTED
                || id.starts_with(TAG_RESTORED)
                || id == TAG_NEW_CREATE
                || id == TAG_TAKEN_OVER
        })
}

/// The `intent_id` tags of settled records.
const TAG_ADOPTED: &str = "handover:adopted";
const TAG_RESTORED: &str = "handover:restored:";
const TAG_NEW_CREATE: &str = "new-create";
const TAG_TAKEN_OVER: &str = "taken-over";

/// The handover `record` still has to stamp on the sprite, if any.
pub fn handover(record: &VpsRecord) -> Option<Handover> {
    let tag = record.intent_id.as_deref()?;
    if tag == TAG_ADOPTED {
        return Some(Handover::Adopted(record.created_at));
    }
    let at = tag.strip_prefix(TAG_RESTORED)?;
    at.parse().ok().map(Handover::Restored)
}

/// Whether `record` is for a sprite this host's own create made, as opposed to
/// one it adopted or found already there.
pub fn is_new_create(record: &VpsRecord) -> bool {
    record.intent_id.as_deref() == Some(TAG_NEW_CREATE)
}
/// Who may create and destroy: this host's controller id and the provider
/// account fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerScope {
    pub owner: String,
    pub account: String,
}

/// How a sprite was proven to be ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    /// A ledger record under this scope.
    Ledger,
}

/// The sprites records under one scope.
pub struct OwnedView {
    pub recorded: Vec<VpsRecord>,
    /// Record names that exist but could not be read.
    pub unreadable: Vec<String>,
}

fn record(scope: &OwnerScope, name: &str, state: &str, created_at: i64) -> VpsRecord {
    VpsRecord {
        name: name.to_string(),
        provider: LEDGER_PROVIDER.into(),
        state: state.into(),
        instance_id: if state == "ready" {
            name.to_string()
        } else {
            String::new()
        },
        ip: String::new(),
        created_at,
        intent_id: Some(ACCOUNT_STAMP.into()),
        owner: scope.owner.clone(),
        account: scope.account.clone(),
        worktree: String::new(),
    }
}

fn in_scope(record: &VpsRecord, scope: &OwnerScope) -> bool {
    record.provider == LEDGER_PROVIDER
        && record.state != "disowned"
        && record.state != AMBIGUOUS_STATE
        && !scope.owner.is_empty()
        && !scope.account.is_empty()
        && record.owner == scope.owner
        && record.account == scope.account
}

/// An `ambiguous` sprites record under `scope` (non-proving, see `in_scope`).
fn ambiguous_ours(record: &VpsRecord, scope: &OwnerScope) -> bool {
    record.provider == LEDGER_PROVIDER
        && record.state == AMBIGUOUS_STATE
        && !scope.owner.is_empty()
        && !scope.account.is_empty()
        && record.owner == scope.owner
        && record.account == scope.account
}

fn reserve_error(name: &str, error: ReserveError) -> anyhow::Error {
    match error {
        ReserveError::AtCap { occupied, cap } => anyhow::anyhow!(
            "sprites: max_instances reached ({occupied} recorded; cap {cap}); refusing to create {name}"
        ),
        ReserveError::OwnedByOther { .. } => anyhow::anyhow!(
            "sprites: {name} is recorded by another controller; refusing to reuse it"
        ),
        ReserveError::OtherAccount { .. } => anyhow::anyhow!(
            "sprites: {name} is recorded under another Sprites account; refusing to reuse it"
        ),
        ReserveError::Store(error) => error.context(format!(
            "sprites: cannot write the ledger record for {name}"
        )),
    }
}

/// Reserve a `creating` intent for `name` (`cap` 0 = no cap). Dropping the
/// armed guard removes the intent.
pub fn reserve(scope: &OwnerScope, name: &str, cap: usize) -> Result<IntentGuard> {
    reserve_at(&registry::dir(), scope, name, cap)
}

/// [`reserve`] against an explicit ledger directory.
pub fn reserve_at(dir: &Path, scope: &OwnerScope, name: &str, cap: usize) -> Result<IntentGuard> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    if scope.owner.is_empty() || scope.account.is_empty() {
        bail!("sprites: no owner scope; refusing to create an unrecorded sprite");
    }
    let cap = if cap == 0 { usize::MAX } else { cap };
    let mut intent = record(scope, name, "creating", thegn_core::util::now());
    let intent_id = registry::new_intent_id()?;
    // A retry over an older record says nothing about that record's API version
    // until the create itself succeeds, so the replacement stays unresolved.
    let retries_older = matches!(
        registry::read_checked_at(dir, name),
        Ok(Some(existing)) if in_scope(&existing, scope) && is_unresolved(&existing)
    );
    intent.intent_id = Some(if retries_older {
        intent_id
    } else {
        format!("{ACCOUNT_STAMP}:{intent_id}")
    });
    // The other-provider refusal runs under the reserve lock, on the same
    // single strict read as the owner/account checks.
    let mut foreign = None;
    let mut unresolved = false;
    let mut inherited = false;
    let reserved = registry::reserve_checked_replacement_at(
        dir,
        &intent,
        cap,
        ReserveScope::Provider(LEDGER_PROVIDER),
        |existing| {
            if existing.provider != LEDGER_PROVIDER {
                foreign = Some(existing.provider.clone());
                bail!("recorded by another provider");
            }
            if ambiguous_ours(existing, scope) {
                unresolved = true;
                bail!("an earlier create is unresolved");
            }
            inherited = in_scope(existing, scope);
            Ok(())
        },
    );
    if let Some(provider) = foreign {
        bail!(
            "sprites: the name {name} is recorded by another provider ({provider}); refusing to reuse it"
        );
    }
    if unresolved {
        bail!(
            "sprites: an earlier create of {name} had an ambiguous outcome and is unresolved; if the sprite is yours: thegn env adopt {name} --env <env>; if it is gone: thegn env reap --provider sprites --apply"
        );
    }
    reserved.map_err(|error| reserve_error(name, error))?;
    Ok(if inherited {
        // A retry owns this name already. If cancelled before its POST, keep
        // the replacement creating record as the durable ownership evidence.
        let mut guard = IntentGuard::for_record_at(dir, &intent);
        guard.mark_inherited();
        guard
    } else {
        IntentGuard::for_record_at(dir, &intent)
    })
}

/// Remove only this fresh create reservation after a definite provider rejection.
/// A retry that inherited an earlier ownership record always keeps that evidence.
pub fn forget_reservation_at(
    dir: &Path,
    scope: &OwnerScope,
    expected: &VpsRecord,
    inherited: bool,
) -> Result<()> {
    if inherited {
        return Ok(());
    }
    registry::remove_locked_at(dir, &expected.name, |current| {
        Ok(current == expected && current.state == "creating" && in_scope(current, scope))
    })
    .map(|_| ())
    .with_context(|| {
        format!(
            "sprites: cannot forget rejected reservation for {}",
            expected.name
        )
    })
}

/// Rewrite a fresh `creating` intent as non-proving `ambiguous` (keeping its
/// `created_at` and intent id) when a 409 follows an ambiguous attempt and the
/// sprite cannot be attributed to this create. An inherited record already
/// proves ownership and is kept as is. Only the exact `expected` record is
/// rewritten, under the ledger lock.
pub fn mark_ambiguous_at(
    dir: &Path,
    scope: &OwnerScope,
    expected: &VpsRecord,
    inherited: bool,
) -> Result<()> {
    if inherited {
        return Ok(());
    }
    registry::update_locked_at(dir, &expected.name, |current| {
        Ok(match current {
            Some(current)
                if &current == expected
                    && current.state == "creating"
                    && in_scope(&current, scope) =>
            {
                Some(VpsRecord {
                    state: AMBIGUOUS_STATE.into(),
                    instance_id: String::new(),
                    ..expected.clone()
                })
            }
            _ => None,
        })
    })
    .with_context(|| {
        format!(
            "sprites: cannot mark the create intent for {} ambiguous",
            expected.name
        )
    })
}

/// What [`adopt`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptOutcome {
    /// A new `ready` record now proves the sprite ours.
    Adopted,
    /// A record under this scope already existed; nothing was written.
    AlreadyOurs,
}

/// Record an existing sprite (one this host did not create) as ours, so a
/// later destroy can prove it. Only `thegn env adopt`, after the user confirmed
/// the sprite's name, may call this. `cap` 0 = no cap.
pub fn adopt(scope: &OwnerScope, name: &str, cap: usize) -> Result<AdoptOutcome> {
    adopt_at(&registry::dir(), scope, name, cap)
}

/// [`adopt`] against an explicit ledger directory.
///
/// - a record for another provider, controller or account → refused;
/// - a sprites record under `scope` → [`AdoptOutcome::AlreadyOurs`] (no write);
/// - no record → a `ready` record with `created_at = now` (the lifetime counts
///   from adoption), reserved under the sprites cap. It carries a pending
///   [`handover`] until the provider stamps the sprite's marker.
///
/// The decision and the write are one step under the ledger lock (taken once,
/// in [`registry::reserve_checked_at`], with one strict read of the existing
/// record): an unreadable record is an error, never treated as absent.
pub fn adopt_at(dir: &Path, scope: &OwnerScope, name: &str, cap: usize) -> Result<AdoptOutcome> {
    /// What the locked check found in an existing record.
    enum Found {
        Ours,
        OtherProvider(String),
        OtherScope,
    }
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    if scope.owner.is_empty() || scope.account.is_empty() {
        bail!("sprites: no owner scope; refusing to adopt {name}");
    }
    let cap = if cap == 0 { usize::MAX } else { cap };
    let mut adopted = record(scope, name, "ready", thegn_core::util::now());
    adopted.intent_id = Some(TAG_ADOPTED.into());
    // An unresolved ambiguous create is upgraded in place, under the lock; it
    // already counts toward the cap, so no cap check runs.
    let mut upgraded = false;
    registry::update_locked_at(dir, name, |existing| {
        Ok(match existing {
            Some(existing) if ambiguous_ours(&existing, scope) => {
                upgraded = true;
                Some(adopted.clone())
            }
            _ => None,
        })
    })
    .with_context(|| format!("sprites: cannot upgrade the ambiguous record for {name}"))?;
    if upgraded {
        return Ok(AdoptOutcome::Adopted);
    }
    // Any existing record aborts the write from inside the lock; `found` says
    // why. Only an absent record reaches the cap check and the write.
    let mut found = None;
    let reserved = registry::reserve_checked_at(
        dir,
        &adopted,
        cap,
        ReserveScope::Provider(LEDGER_PROVIDER),
        |existing| {
            found = Some(if existing.provider != LEDGER_PROVIDER {
                Found::OtherProvider(existing.provider.clone())
            } else if in_scope(existing, scope) {
                Found::Ours
            } else {
                Found::OtherScope
            });
            bail!("an existing record is never rewritten by adopt")
        },
    );
    match found {
        Some(Found::Ours) => Ok(AdoptOutcome::AlreadyOurs),
        Some(Found::OtherProvider(provider)) => bail!(
            "sprites: the name {name} is recorded by another provider ({provider}); refusing to adopt it"
        ),
        Some(Found::OtherScope) => {
            bail!("sprites: {name} is recorded by another controller/account; refusing to adopt it")
        }
        None => {
            // The registry refuses a different owner or account before it calls
            // the check above, so those arrive here rather than as `OtherScope`.
            if let Err(ReserveError::OwnedByOther { .. } | ReserveError::OtherAccount { .. }) =
                &reserved
            {
                bail!(
                    "sprites: {name} is recorded by another controller/account; refusing to adopt it"
                )
            }
            reserved.map_err(|error| reserve_error(name, error))?;
            Ok(AdoptOutcome::Adopted)
        }
    }
}

/// Our own tombstone, written by [`mark_taken_over_at`] and not by a user's
/// `thegn env disown`.
fn taken_over_ours(record: &VpsRecord, scope: &OwnerScope) -> bool {
    record.state == "disowned"
        && record.intent_id.as_deref() == Some(TAG_TAKEN_OVER)
        && in_scope(
            &VpsRecord {
                state: "ready".into(),
                ..record.clone()
            },
            scope,
        )
}

/// First half of an automatic adoption: record `name` under the sprites cap as
/// non-proving ([`AMBIGUOUS_STATE`]) until its marker is stamped, so a failed
/// stamp leaves nothing that could be used or destroyed, and a retry resumes
/// here. With `take_back`, a sprite another controller had taken over from us
/// may be recorded again; one the user disowned never is.
pub fn begin_adoption_at(
    dir: &Path,
    scope: &OwnerScope,
    name: &str,
    cap: usize,
    take_back: bool,
) -> Result<()> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    if scope.owner.is_empty() || scope.account.is_empty() {
        bail!("sprites: no owner scope; refusing to adopt {name}");
    }
    let cap = if cap == 0 { usize::MAX } else { cap };
    let mut resumed = false;
    let reserved = registry::reserve_checked_at(
        dir,
        &record(scope, name, AMBIGUOUS_STATE, thegn_core::util::now()),
        cap,
        ReserveScope::Provider(LEDGER_PROVIDER),
        |existing| {
            if take_back && taken_over_ours(existing, scope) {
                return Ok(());
            }
            resumed = ambiguous_ours(existing, scope) || in_scope(existing, scope);
            bail!("sprites: {name} already has a ledger record; refusing to rewrite it")
        },
    );
    if resumed {
        return Ok(());
    }
    reserved.map_err(|error| reserve_error(name, error))
}

/// Second half of an automatic adoption, once the marker names us: the record
/// becomes `ready`, its lifetime counting from now.
pub fn finish_adoption_at(dir: &Path, scope: &OwnerScope, name: &str) -> Result<()> {
    registry::update_locked_at(dir, name, |existing| match existing {
        Some(existing) if ambiguous_ours(&existing, scope) => {
            Ok(Some(record(scope, name, "ready", thegn_core::util::now())))
        }
        Some(existing) if in_scope(&existing, scope) => Ok(None),
        _ => bail!("sprites: the ledger record for {name} changed; left alone"),
    })
    .with_context(|| format!("sprites: cannot record the adoption of {name}"))
}

/// Replace the tag of exactly `expected`, refusing if it changed meanwhile.
fn retag_at(
    dir: &Path,
    scope: &OwnerScope,
    expected: &VpsRecord,
    tag: Option<String>,
) -> Result<VpsRecord> {
    let updated = VpsRecord {
        intent_id: tag,
        ..expected.clone()
    };
    registry::update_locked_at(dir, &expected.name, |existing| match existing {
        Some(existing) if existing == *expected && in_scope(&existing, scope) => {
            Ok(Some(updated.clone()))
        }
        _ => bail!(
            "sprites: the ledger record for {} changed; left alone",
            expected.name
        ),
    })?;
    Ok(updated)
}

/// Note, before a checkpoint restore, that the marker it puts back may name an
/// earlier owner. Returns the updated record. An unstamped explicit adoption
/// already says so and is kept.
pub fn begin_restore_at(dir: &Path, scope: &OwnerScope, expected: &VpsRecord) -> Result<VpsRecord> {
    if matches!(handover(expected), Some(Handover::Adopted(_))) {
        return Ok(expected.clone());
    }
    let tag = format!("{TAG_RESTORED}{}", thegn_core::util::now());
    retag_at(dir, scope, expected, Some(tag))
}

/// Undo [`begin_restore_at`] after the provider refused the restore: `noted`
/// gets the tag of `before` back.
pub fn undo_restore_at(
    dir: &Path,
    scope: &OwnerScope,
    noted: &VpsRecord,
    before: &VpsRecord,
) -> Result<()> {
    retag_at(dir, scope, noted, before.intent_id.clone()).map(|_| ())
}

/// Drop the pending [`handover`] of `expected`: its marker names us now.
pub fn settle_handover_at(dir: &Path, scope: &OwnerScope, expected: &VpsRecord) -> Result<()> {
    if handover(expected).is_none() {
        return Ok(());
    }
    retag_at(dir, scope, expected, None).map(|_| ())
}

/// Whether [`adopt`] could adopt `name`, decided before any confirmation:
/// `Ok(true)` = already recorded under `scope` (adopt is a no-op),
/// `Ok(false)` = no record (adopt would write one), `Err` = adopt would refuse
/// (a record held by another provider, controller or account, or an
/// unreadable record). Read-only; [`adopt`] re-checks under the lock.
pub fn check_adoptable(scope: &OwnerScope, name: &str) -> Result<bool> {
    check_adoptable_at(&registry::dir(), scope, name)
}

/// [`check_adoptable`] against an explicit ledger directory.
pub fn check_adoptable_at(dir: &Path, scope: &OwnerScope, name: &str) -> Result<bool> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    if scope.owner.is_empty() || scope.account.is_empty() {
        bail!("sprites: no owner scope; refusing to adopt {name}");
    }
    let existing = registry::read_checked_at(dir, name)
        .with_context(|| format!("sprites: cannot read the ledger record for {name}"))?;
    match existing {
        None => Ok(false),
        Some(existing) if ambiguous_ours(&existing, scope) => Ok(false),
        Some(existing) if in_scope(&existing, scope) => Ok(true),
        Some(existing) if existing.provider != LEDGER_PROVIDER => bail!(
            "sprites: the name {name} is recorded by another provider ({}); refusing to adopt it",
            existing.provider
        ),
        Some(_) => {
            bail!("sprites: {name} is recorded by another controller/account; refusing to adopt it")
        }
    }
}

/// The sprites record for `name` under `scope`, or `None` when there is none
/// (a record held by another provider, controller or account is `None` too).
pub fn scoped_record(scope: &OwnerScope, name: &str) -> Result<Option<VpsRecord>> {
    scoped_record_at(&registry::dir(), scope, name)
}

/// [`scoped_record`] against an explicit ledger directory.
pub fn scoped_record_at(dir: &Path, scope: &OwnerScope, name: &str) -> Result<Option<VpsRecord>> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    Ok(registry::read_checked_at(dir, name)?.filter(|record| in_scope(record, scope)))
}

/// The record for `name` that an older build wrote under account `from`, whose
/// API version is still unknown (see [`is_unresolved`]). Only this controller's
/// `ready` and `ambiguous` rows: a `creating` one is a create in flight.
pub fn older_record(scope: &OwnerScope, from: &str, name: &str) -> Result<Option<VpsRecord>> {
    older_record_at(&registry::dir(), scope, from, name)
}

/// [`older_record`] against an explicit ledger directory.
pub fn older_record_at(
    dir: &Path,
    scope: &OwnerScope,
    from: &str,
    name: &str,
) -> Result<Option<VpsRecord>> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    Ok(registry::read_checked_at(dir, name)?.filter(|record| claimable(record, scope, from)))
}

fn claimable(record: &VpsRecord, scope: &OwnerScope, from: &str) -> bool {
    let older = OwnerScope {
        owner: scope.owner.clone(),
        account: from.to_string(),
    };
    is_unresolved(record)
        && record.state != "creating"
        && (in_scope(record, &older) || ambiguous_ours(record, &older))
}

/// Record that the sprite of `expected`, an [`older_record`] under account
/// `from`, belongs to `scope`'s account.
///
/// The record itself cannot say so, and a sprite of the same name proves
/// nothing: call this only with the sprite's own creation marker, or the user's
/// explicit confirmation. The row must still be exactly `expected` under the
/// ledger lock, because the evidence was gathered for that row: a row replaced
/// meanwhile is left alone (`Ok(false)`). Everything but the account and the
/// account stamp is kept.
pub fn claim_unversioned(scope: &OwnerScope, from: &str, expected: &VpsRecord) -> Result<bool> {
    claim_unversioned_at(&registry::dir(), scope, from, expected)
}

/// [`claim_unversioned`] against an explicit ledger directory. One locked
/// read-decide-write.
pub fn claim_unversioned_at(
    dir: &Path,
    scope: &OwnerScope,
    from: &str,
    expected: &VpsRecord,
) -> Result<bool> {
    let name = expected.name.as_str();
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    if scope.owner.is_empty() || scope.account.is_empty() || from.is_empty() {
        bail!("sprites: no owner scope; refusing to move the record for {name}");
    }
    let mut moved = false;
    registry::update_locked_at(dir, name, |existing| {
        Ok(existing
            .filter(|record| record == expected && claimable(record, scope, from))
            .map(|record| {
                moved = true;
                VpsRecord {
                    account: scope.account.clone(),
                    intent_id: Some(ACCOUNT_STAMP.into()),
                    ..record
                }
            }))
    })
    .with_context(|| format!("sprites: cannot move the ledger record for {name}"))?;
    Ok(moved)
}

/// Mark `name` `ready` after a successful create.
pub fn commit(scope: &OwnerScope, name: &str) -> Result<()> {
    commit_at(&registry::dir(), scope, name)
}

/// [`commit`] against an explicit ledger directory. Under the ledger lock,
/// with one strict read: an in-scope sprites record becomes `ready` (keeping
/// the intent's `created_at`); an absent record (forgotten meanwhile) or one
/// held by another controller, account or provider is refused.
pub fn commit_at(dir: &Path, scope: &OwnerScope, name: &str) -> Result<()> {
    commit_tagged_at(dir, scope, name, Some(ACCOUNT_STAMP))
}

/// [`commit_at`] for a sprite that already existed and that only the earlier
/// record claims: an older record stays unresolved ([`is_unresolved`]).
pub fn commit_existing_at(dir: &Path, scope: &OwnerScope, name: &str) -> Result<()> {
    commit_tagged_at(dir, scope, name, None)
}

/// [`commit_at`] for a sprite the create request itself made (not one it found
/// already there): the record also satisfies [`is_new_create`].
pub fn commit_new_at(dir: &Path, scope: &OwnerScope, name: &str) -> Result<()> {
    commit_tagged_at(dir, scope, name, Some(TAG_NEW_CREATE))
}

fn commit_tagged_at(dir: &Path, scope: &OwnerScope, name: &str, tag: Option<&str>) -> Result<()> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    registry::update_locked_at(dir, name, |existing| match existing {
        Some(existing) if in_scope(&existing, scope) => Ok(Some(VpsRecord {
            intent_id: match tag {
                Some(tag) => Some(tag.to_string()),
                None if is_unresolved(&existing) => None,
                None => Some(ACCOUNT_STAMP.into()),
            },
            ..record(scope, name, "ready", existing.created_at)
        })),
        Some(existing) if existing.provider != LEDGER_PROVIDER => bail!(
            "sprites: {name} is recorded by another provider ({}); refusing to mark it ready",
            existing.provider
        ),
        Some(_) => bail!(
            "sprites: {name} is recorded by another controller/account; refusing to mark it ready"
        ),
        None => bail!(
            "sprites: the ledger has no intent for {name} (it was forgotten meanwhile); refusing to mark it ready"
        ),
    })
    .with_context(|| format!("sprites: cannot mark {name} ready in the ledger"))
}

/// Prove `name` is ours before a destroy. `Err` = refuse the delete.
///
/// `legacy_ids` is ignored (kept only so the provider's call sites keep their
/// signature; production always passes an empty list): nothing but a ledger
/// record proves ownership.
pub fn prove_owned(scope: &OwnerScope, name: &str, legacy_ids: &[String]) -> Result<Proof> {
    prove_owned_at(&registry::dir(), scope, name, legacy_ids)
}

/// [`prove_owned`] against an explicit ledger directory.
///
/// - a sprites record under `scope` → [`Proof::Ledger`];
/// - any other record (another controller, account or provider) → refused;
/// - no record → refused (no worktree row or `legacy_ids` entry proves
///   anything). An unreadable record or ledger refuses too.
///
/// `legacy_ids` is ignored; see [`prove_owned`].
pub fn prove_owned_at(
    dir: &Path,
    scope: &OwnerScope,
    name: &str,
    _legacy_ids: &[String],
) -> Result<Proof> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    if scope.owner.is_empty() || scope.account.is_empty() {
        bail!("sprites: no owner scope; refusing to treat {name} as ours");
    }
    let existing = registry::read_checked_at(dir, name)
        .with_context(|| format!("sprites: cannot read the ledger record for {name}"))?;
    match existing {
        Some(existing) if in_scope(&existing, scope) => Ok(Proof::Ledger),
        Some(existing) if existing.provider != LEDGER_PROVIDER => bail!(
            "sprites: {name} is recorded by another provider ({}); refusing to treat it as a sprite of ours",
            existing.provider
        ),
        Some(_) => bail!(
            "sprites: {name} is recorded by another controller/account; refusing to treat it as ours"
        ),
        None => bail!(
            "sprites: thegn has no record of creating {name}; refusing to delete it (it may belong to another thegn instance, e.g. stable vs dev). If it is yours: thegn env adopt {name} --env <env>"
        ),
    }
}

/// Drop `name`'s record after the sprite is gone.
pub fn forget(scope: &OwnerScope, name: &str) -> Result<()> {
    forget_at(&registry::dir(), scope, name)
}

/// [`forget`] against an explicit ledger directory. Under the ledger lock,
/// with one strict read: only a sprites record under `scope` is removed. A
/// record that is already gone is `Ok` (idempotent); an unreadable one is an
/// error; another provider's, controller's or account's record is refused and
/// left alone.
pub fn forget_at(dir: &Path, scope: &OwnerScope, name: &str) -> Result<()> {
    forget_where(dir, scope, name, |_| Ok(()))
}

/// Disown a sprite recorded by this controller, without contacting the provider.
///
/// Unlike [`forget_at`], a missing record is an error: disown is an explicit
/// handover action, so a typo must not look like a successful transfer.
pub fn disown(name: &str, owner: &str) -> Result<()> {
    disown_at(&registry::dir(), name, owner)
}

/// [`disown`] against an explicit ledger directory. The provider, controller,
/// and existence checks happen under the ledger lock; the record becomes a
/// non-owning tombstone so this controller's reaper can hide the handed-over
/// sprite while continuing to report other unrecorded inventory.
pub fn disown_at(dir: &Path, name: &str, owner: &str) -> Result<()> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    if owner.is_empty() {
        bail!("sprites: no controller id; refusing to disown {name}");
    }
    let mut found = false;
    registry::update_locked_at(dir, name, |existing| {
        let Some(mut existing) = existing else {
            return Ok(None);
        };
        if existing.provider != LEDGER_PROVIDER {
            bail!(
                "sprites: the ledger name {name} belongs to another provider ({}); left alone",
                existing.provider
            );
        }
        if existing.owner != owner {
            bail!("sprites: {name} is recorded by another controller; left alone");
        }
        // After a takeover the user's own disown still counts: it stops
        // reattach from taking the sprite back.
        let taken_over = existing.intent_id.as_deref() == Some(TAG_TAKEN_OVER);
        if existing.state == "disowned" && !taken_over {
            bail!("sprites: {name} is already disowned");
        }
        if existing.state != "ready" && existing.state != "disowned" {
            bail!("sprites: {name} is not ready; refusing to disown an unresolved create");
        }
        found = true;
        existing.intent_id = None;
        existing.state = "disowned".into();
        existing.instance_id.clear();
        Ok(Some(existing))
    })
    .with_context(|| format!("sprites: cannot disown {name} in the ledger"))?;
    if !found {
        bail!("sprites: no ledger record for {name}; refusing to disown an unknown sprite");
    }
    Ok(())
}

/// Turn `expected` into a `disowned` tombstone because the sprite's creation
/// marker names another controller that took it over. Only that exact record is
/// rewritten, under the ledger lock: one replaced since it was read (a new
/// adoption) is left alone.
pub fn mark_taken_over_at(dir: &Path, scope: &OwnerScope, expected: &VpsRecord) -> Result<()> {
    registry::update_locked_at(dir, &expected.name, |existing| {
        Ok(existing
            .filter(|existing| existing == expected && in_scope(existing, scope))
            .map(|existing| VpsRecord {
                state: "disowned".into(),
                instance_id: String::new(),
                intent_id: Some(TAG_TAKEN_OVER.into()),
                ..existing
            }))
    })
    .with_context(|| format!("sprites: cannot disown {} in the ledger", expected.name))
}

/// The reaper's removal: [`forget_at`], additionally refusing unless the
/// current record exactly matches the row the pass observed and is still
/// `creating` (`creating == true`, a stale intent) or not `creating`
/// (`creating == false`, an orphan record), re-checked under the lock.
pub fn forget_reaped(scope: &OwnerScope, expected: &VpsRecord, creating: bool) -> Result<()> {
    forget_reaped_at(&registry::dir(), scope, expected, creating)
}

/// [`forget_reaped`] against an explicit ledger directory.
pub fn forget_reaped_at(
    dir: &Path,
    scope: &OwnerScope,
    expected: &VpsRecord,
    creating: bool,
) -> Result<()> {
    forget_where(dir, scope, &expected.name, |existing| {
        if existing != expected {
            bail!(
                "sprites: the ledger record for {} changed; left alone",
                expected.name
            );
        }
        if (existing.state == "creating") != creating {
            bail!(
                "sprites: the ledger record for {} changed state; left alone",
                expected.name
            );
        }
        Ok(())
    })
}

/// One locked read-decide-remove (see [`registry::remove_locked_at`]); the
/// lock is taken exactly once, there.
fn forget_where(
    dir: &Path,
    scope: &OwnerScope,
    name: &str,
    also: impl FnOnce(&VpsRecord) -> Result<()>,
) -> Result<()> {
    registry::checked_name(name).context("sprites: invalid sprite name")?;
    registry::remove_locked_at(dir, name, |existing| {
        if existing.provider != LEDGER_PROVIDER {
            bail!(
                "sprites: the ledger name {name} belongs to another provider ({}); left alone",
                existing.provider
            );
        }
        if !(in_scope(existing, scope) || ambiguous_ours(existing, scope)) {
            bail!("sprites: {name} is recorded by another controller/account; left alone");
        }
        also(existing)?;
        Ok(true)
    })
    .map(|_| ())
    .with_context(|| format!("sprites: cannot forget {name} in the ledger"))
}

/// Every sprites record under `scope`.
pub fn owned(scope: &OwnerScope) -> Result<OwnedView> {
    owned_at(&registry::dir(), scope)
}

/// [`owned`] against an explicit ledger directory. `unreadable` names every
/// record that could not be read (its provider is unknown, so it may be ours).
pub fn owned_at(dir: &Path, scope: &OwnerScope) -> Result<OwnedView> {
    let view = registry::list_checked_at(dir)?;
    Ok(OwnedView {
        recorded: view
            .records
            .into_iter()
            .filter(|record| in_scope(record, scope))
            .collect(),
        unreadable: view.unreadable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> OwnerScope {
        OwnerScope {
            owner: "ctl-a".into(),
            account: "acct1-a".into(),
        }
    }

    fn other_owner() -> OwnerScope {
        OwnerScope {
            owner: "ctl-b".into(),
            account: "acct1-a".into(),
        }
    }

    fn other_account() -> OwnerScope {
        OwnerScope {
            owner: "ctl-a".into(),
            account: "acct1-b".into(),
        }
    }

    fn ledger() -> (thegn_core::testenv::IsolatedState, tempfile::TempDir) {
        (
            thegn_core::testenv::IsolatedState::new(),
            tempfile::tempdir().unwrap(),
        )
    }

    #[test]
    fn reserve_then_commit_writes_creating_then_ready() {
        let (_state, dir) = ledger();
        let mut guard = reserve_at(dir.path(), &scope(), "sx-a", 0).unwrap();
        let intent = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(intent.provider, "sprites");
        assert_eq!(intent.state, "creating");
        assert_eq!(intent.owner, "ctl-a");
        assert_eq!(intent.account, "acct1-a");
        assert!(intent.created_at > 0);
        guard.preserve();
        drop(guard);
        commit_at(dir.path(), &scope(), "sx-a").unwrap();
        let ready = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(ready.state, "ready");
        assert_eq!(ready.instance_id, "sx-a");
        assert_eq!(ready.created_at, intent.created_at, "intent time kept");
        assert_eq!(owned_at(dir.path(), &scope()).unwrap().recorded.len(), 1);
    }

    #[test]
    fn dropping_an_armed_reserve_guard_removes_the_intent() {
        let (_state, dir) = ledger();
        drop(reserve_at(dir.path(), &scope(), "sx-a", 0).unwrap());
        assert!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reserve_refuses_at_cap() {
        let (_state, dir) = ledger();
        for name in ["sx-a", "sx-b"] {
            reserve_at(dir.path(), &scope(), name, 2)
                .unwrap()
                .preserve();
        }
        let error = reserve_at(dir.path(), &scope(), "sx-c", 2)
            .err()
            .expect("the third sprite is over the cap");
        let text = format!("{error:#}");
        assert!(text.contains("max_instances"), "{text}");
        assert!(text.contains("sx-c"), "{text}");
        assert!(
            registry::read_checked_at(dir.path(), "sx-c")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reserve_retry_of_a_recorded_name_does_not_count_itself_against_the_cap() {
        let (_state, dir) = ledger();
        // An earlier attempt left its intent (an ambiguous create kept it).
        reserve_at(dir.path(), &scope(), "sx-a", 2)
            .unwrap()
            .preserve();
        reserve_at(dir.path(), &scope(), "sx-b", 2)
            .unwrap()
            .preserve();
        // The retry replaces that record; it is not a second sprite.
        let retry = reserve_at(dir.path(), &scope(), "sx-a", 2)
            .expect("re-reserving one of two names at cap 2 replaces its own record");
        // Cancellation before POST must leave both ownership records intact.
        drop(retry);
        assert_eq!(owned_at(dir.path(), &scope()).unwrap().recorded.len(), 2);
        assert_eq!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .unwrap()
                .state,
            "creating"
        );
        // A new name is still over the cap.
        let error = reserve_at(dir.path(), &scope(), "sx-c", 2)
            .err()
            .expect("a third sprite is over the cap");
        assert!(format!("{error:#}").contains("max_instances"), "{error:#}");
    }

    #[test]
    fn reserve_cap_ignores_other_providers_records() {
        let (_state, dir) = ledger();
        let mut vercel = record(&scope(), "vx-a", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        reserve_at(dir.path(), &scope(), "sx-a", 1)
            .unwrap()
            .preserve();
    }

    #[test]
    fn reserve_cap_zero_is_unlimited() {
        let (_state, dir) = ledger();
        for index in 0..8 {
            reserve_at(dir.path(), &scope(), &format!("sx-{index}"), 0)
                .unwrap()
                .preserve();
        }
        assert_eq!(owned_at(dir.path(), &scope()).unwrap().recorded.len(), 8);
    }

    #[test]
    fn reserve_refuses_another_scope_or_provider_without_leaking_the_token() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-a", 0)
            .unwrap()
            .preserve();
        for other in [other_owner(), other_account()] {
            let error = reserve_at(dir.path(), &other, "sx-a", 0).err().unwrap();
            let text = format!("{error:#}");
            assert!(text.contains("sx-a"), "{text}");
            assert!(!text.contains("acct1-"), "{text}");
        }
        let mut vercel = record(&scope(), "vx-a", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        let error = reserve_at(dir.path(), &scope(), "vx-a", 0).err().unwrap();
        assert!(format!("{error:#}").contains("another provider"));
        assert_eq!(
            registry::read_checked_at(dir.path(), "vx-a")
                .unwrap()
                .unwrap()
                .provider,
            "vercel",
            "the vercel record is untouched"
        );
    }

    #[test]
    fn prove_owned_by_ledger_record() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-a", 0)
            .unwrap()
            .preserve();
        assert_eq!(
            prove_owned_at(dir.path(), &scope(), "sx-a", &[]).unwrap(),
            Proof::Ledger
        );
    }

    #[test]
    fn a_worktree_location_row_naming_a_sprite_does_not_prove_ownership() {
        use thegn_core::store::WorkspaceStore;
        let (_state, other) = ledger();
        let db = thegn_core::db::Db::open().unwrap();
        let blob = serde_json::json!({
            "control_prefix": ["/nix/store/x/bin/thegn", "sprite-exec", "sx-row", "--"],
            "path": "/workspace",
        })
        .to_string();
        db.put_worktree("tab", "/repo", "/wt/r", "feat", Some(&blob), None)
            .unwrap();
        drop(db);
        let legacy = vec!["sx-row".to_string()];
        for dir in [registry::dir(), other.path().to_path_buf()] {
            let error = prove_owned_at(&dir, &scope(), "sx-row", &legacy).unwrap_err();
            assert!(
                format!("{error:#}").contains("no record of creating sx-row"),
                "{error:#}"
            );
            assert!(registry::read_checked_at(&dir, "sx-row").unwrap().is_none());
        }
    }

    /// A record as written before the account named the API version.
    fn older(scope: &OwnerScope, name: &str, state: &str, created_at: i64) -> VpsRecord {
        VpsRecord {
            intent_id: None,
            ..record(scope, name, state, created_at)
        }
    }

    #[test]
    fn claim_unversioned_moves_only_this_controllers_older_record() {
        let (_state, dir) = ledger();
        let to = other_account(); // same controller, the versioned account
        let mut old = older(&scope(), "sx-a", "ready", 1234);
        old.worktree = "/wt/a".into();
        let kept = [
            older(&other_owner(), "sx-foreign", "ready", 1),
            older(&scope(), "sx-gone", "disowned", 1),
            older(&scope(), "sx-inflight", "creating", 1),
            record(&scope(), "sx-v1", "ready", 1),
        ];
        for row in kept.iter().chain([&old]) {
            registry::write_at(dir.path(), row).unwrap();
        }

        assert!(claim_unversioned_at(dir.path(), &to, "acct1-a", &old).unwrap());
        let moved = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert!(!is_unresolved(&moved));
        assert_eq!(
            moved,
            VpsRecord {
                account: to.account.clone(),
                intent_id: moved.intent_id.clone(),
                ..old.clone()
            },
            "everything else is kept"
        );
        prove_owned_at(dir.path(), &to, "sx-a", &[]).unwrap();
        assert!(
            !claim_unversioned_at(dir.path(), &to, "acct1-a", &old).unwrap(),
            "already moved"
        );

        for row in &kept {
            assert!(
                !claim_unversioned_at(dir.path(), &to, "acct1-a", row).unwrap(),
                "{}",
                row.name
            );
            let after = registry::read_checked_at(dir.path(), &row.name).unwrap();
            assert_eq!(after.as_ref(), Some(row));
        }
    }

    /// The evidence was gathered for the observed row; a create that replaced it
    /// meanwhile keeps its intent and can still commit it.
    #[test]
    fn claim_unversioned_leaves_a_row_replaced_since_it_was_observed() {
        let (_state, dir) = ledger();
        let observed = older(&scope(), "sx-a", "ready", 1234);
        registry::write_at(dir.path(), &observed).unwrap();
        reserve_at(dir.path(), &scope(), "sx-a", 0)
            .unwrap()
            .preserve();
        let intent = registry::read_checked_at(dir.path(), "sx-a").unwrap();
        let claimed = claim_unversioned_at(dir.path(), &other_account(), "acct1-a", &observed);
        assert!(!claimed.unwrap());
        assert_eq!(
            registry::read_checked_at(dir.path(), "sx-a").unwrap(),
            intent
        );
        commit_at(dir.path(), &scope(), "sx-a").unwrap();
    }

    #[test]
    fn a_retry_over_an_older_record_resolves_it_only_when_it_creates_the_sprite() {
        for created in [true, false] {
            let (_state, dir) = ledger();
            registry::write_at(dir.path(), &older(&scope(), "sx-a", "ready", 1)).unwrap();
            let read = || {
                registry::read_checked_at(dir.path(), "sx-a")
                    .unwrap()
                    .unwrap()
            };
            reserve_at(dir.path(), &scope(), "sx-a", 0)
                .unwrap()
                .preserve();
            assert!(is_unresolved(&read()));
            if created {
                commit_at(dir.path(), &scope(), "sx-a").unwrap();
            } else {
                commit_existing_at(dir.path(), &scope(), "sx-a").unwrap();
            }
            assert_eq!(is_unresolved(&read()), !created);
        }
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-new", 0)
            .unwrap()
            .preserve();
        commit_existing_at(dir.path(), &scope(), "sx-new").unwrap();
        let fresh = registry::read_checked_at(dir.path(), "sx-new")
            .unwrap()
            .unwrap();
        assert!(!is_unresolved(&fresh), "a new record is never unresolved");
    }

    #[test]
    fn prove_owned_refuses_foreign_records() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &other_owner(), "sx-b", 0)
            .unwrap()
            .preserve();
        reserve_at(dir.path(), &other_account(), "sx-c", 0)
            .unwrap()
            .preserve();
        // A legacy id never overrides another scope's record.
        let legacy = vec!["sx-b".to_string(), "sx-c".to_string()];
        for name in ["sx-b", "sx-c"] {
            let error = prove_owned_at(dir.path(), &scope(), name, &legacy).unwrap_err();
            assert!(
                format!("{error:#}").contains("another controller/account"),
                "{error:#}"
            );
        }
        let mut vercel = record(&scope(), "vx-a", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        let error = prove_owned_at(dir.path(), &scope(), "vx-a", &[]).unwrap_err();
        assert!(format!("{error:#}").contains("another provider"));
    }

    #[test]
    fn prove_owned_refuses_a_missing_sprite_without_writing() {
        let (_state, dir) = ledger();
        let error = prove_owned_at(dir.path(), &scope(), "sx-none", &[]).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "sprites: thegn has no record of creating sx-none; refusing to delete it (it may belong to another thegn instance, e.g. stable vs dev). If it is yours: thegn env adopt sx-none --env <env>"
        );
        assert!(
            registry::read_checked_at(dir.path(), "sx-none")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn prove_owned_refuses_an_empty_scope() {
        let (_state, dir) = ledger();
        let empty = OwnerScope {
            owner: String::new(),
            account: String::new(),
        };
        assert!(prove_owned_at(dir.path(), &empty, "sx-a", &["sx-a".into()]).is_err());
    }

    #[test]
    fn forget_removes_only_sprites_records() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-a", 0)
            .unwrap()
            .preserve();
        let mut vercel = record(&scope(), "vx-a", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        forget_at(dir.path(), &scope(), "sx-a").unwrap();
        let refused = forget_at(dir.path(), &scope(), "vx-a").unwrap_err();
        assert!(
            format!("{refused:#}").contains("another provider"),
            "{refused:#}"
        );
        // Already gone: idempotent.
        forget_at(dir.path(), &scope(), "sx-a").unwrap();
        assert!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .is_none()
        );
        assert!(
            registry::read_checked_at(dir.path(), "vx-a")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn disown_stops_owning_sprite_and_refuses_unknown_names() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-handover", 0)
            .unwrap()
            .preserve();
        commit_at(dir.path(), &scope(), "sx-handover").unwrap();

        disown_at(dir.path(), "sx-handover", "ctl-a").unwrap();
        let tombstone = registry::read_checked_at(dir.path(), "sx-handover")
            .unwrap()
            .unwrap();
        assert_eq!(tombstone.state, "disowned");
        assert!(
            scoped_record_at(dir.path(), &scope(), "sx-handover")
                .unwrap()
                .is_none()
        );
        let error = disown_at(dir.path(), "sx-unknown", "ctl-a").unwrap_err();
        assert!(format!("{error:#}").contains("unknown sprite"), "{error:#}");
    }

    #[test]
    fn taken_over_record_is_disowned_and_can_be_taken_back() {
        let (_state, dir) = ledger();
        adopt_at(dir.path(), &scope(), "sx-a", 0).unwrap();
        let read = || {
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .unwrap()
        };
        let seen = read();

        // A record that changed since it was read is left alone.
        let stale = VpsRecord {
            created_at: seen.created_at - 1,
            ..seen.clone()
        };
        mark_taken_over_at(dir.path(), &scope(), &stale).unwrap();
        assert_eq!(read(), seen);

        mark_taken_over_at(dir.path(), &scope(), &seen).unwrap();
        assert_eq!(read().state, "disowned");
        prove_owned_at(dir.path(), &scope(), "sx-a", &[]).unwrap_err();

        // Only the controller that holds the tombstone may take it back, and
        // only when asked to.
        let begin = |by: &OwnerScope, take_back: bool| {
            begin_adoption_at(dir.path(), by, "sx-a", 0, take_back)
        };
        begin(&other_owner(), true).unwrap_err();
        begin(&other_account(), true).unwrap_err();
        begin(&scope(), false).unwrap_err();
        begin(&scope(), true).unwrap();
        // Not ours until the marker is stamped; a retry resumes.
        prove_owned_at(dir.path(), &scope(), "sx-a", &[]).unwrap_err();
        begin(&scope(), false).unwrap();
        finish_adoption_at(dir.path(), &scope(), "sx-a").unwrap();
        prove_owned_at(dir.path(), &scope(), "sx-a", &[]).unwrap();
        assert_eq!(handover(&read()), None);
    }

    #[test]
    fn explicit_disown_is_never_taken_back() {
        let (_state, dir) = ledger();
        let begin = |name: &str| begin_adoption_at(dir.path(), &scope(), name, 0, true);
        let read = |name: &str| {
            registry::read_checked_at(dir.path(), name)
                .unwrap()
                .unwrap()
        };
        adopt_at(dir.path(), &scope(), "sx-a", 0).unwrap();
        disown_at(dir.path(), "sx-a", "ctl-a").unwrap();
        begin("sx-a").unwrap_err();
        assert_eq!(read("sx-a").state, "disowned");
        disown_at(dir.path(), "sx-a", "ctl-a").unwrap_err();

        // Disowning after a takeover makes it final too.
        adopt_at(dir.path(), &scope(), "sx-b", 0).unwrap();
        mark_taken_over_at(dir.path(), &scope(), &read("sx-b")).unwrap();
        disown_at(dir.path(), "sx-b", "ctl-a").unwrap();
        begin("sx-b").unwrap_err();
    }

    #[test]
    fn record_tags_follow_adoption_restore_and_create() {
        let (_state, dir) = ledger();
        let read = |name: &str| {
            registry::read_checked_at(dir.path(), name)
                .unwrap()
                .unwrap()
        };
        adopt_at(dir.path(), &scope(), "sx-a", 0).unwrap();
        let adopted = read("sx-a");
        assert_eq!(
            handover(&adopted),
            Some(Handover::Adopted(adopted.created_at))
        );
        assert_eq!(
            begin_restore_at(dir.path(), &scope(), &adopted).unwrap(),
            adopted,
            "a restore keeps a pending adoption"
        );
        settle_handover_at(dir.path(), &scope(), &adopted).unwrap();
        let settled = read("sx-a");
        assert_eq!(handover(&settled), None);
        settle_handover_at(dir.path(), &scope(), &adopted)
            .expect_err("the record changed since it was read");
        let restoring = begin_restore_at(dir.path(), &scope(), &settled).unwrap();
        assert_eq!(read("sx-a"), restoring);
        assert!(matches!(
            handover(&restoring),
            Some(Handover::Restored(at)) if at >= settled.created_at
        ));
        undo_restore_at(dir.path(), &scope(), &restoring, &settled).unwrap();
        assert_eq!(read("sx-a"), settled);

        for (name, new) in [("sx-new", true), ("sx-found", false)] {
            reserve_at(dir.path(), &scope(), name, 0)
                .unwrap()
                .preserve();
            assert!(!is_new_create(&read(name)));
            if new {
                commit_new_at(dir.path(), &scope(), name).unwrap();
            } else {
                commit_at(dir.path(), &scope(), name).unwrap();
            }
            assert_eq!(is_new_create(&read(name)), new);
        }
    }

    #[test]
    fn disown_refuses_another_controllers_or_providers_records() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &other_owner(), "sx-foreign", 0)
            .unwrap()
            .preserve();
        let error = disown_at(dir.path(), "sx-foreign", "ctl-a").unwrap_err();
        assert!(
            format!("{error:#}").contains("another controller"),
            "{error:#}"
        );
        assert!(
            registry::read_checked_at(dir.path(), "sx-foreign")
                .unwrap()
                .is_some()
        );

        let mut vercel = record(&scope(), "vx-foreign", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        let error = disown_at(dir.path(), "vx-foreign", "ctl-a").unwrap_err();
        assert!(
            format!("{error:#}").contains("another provider"),
            "{error:#}"
        );
        assert!(
            registry::read_checked_at(dir.path(), "vx-foreign")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn adopt_writes_a_ready_record_that_proves_ownership() {
        let (_state, dir) = ledger();
        assert!(prove_owned_at(dir.path(), &scope(), "sx-adopt", &[]).is_err());
        let before = thegn_core::util::now();
        assert_eq!(
            adopt_at(dir.path(), &scope(), "sx-adopt", 0).unwrap(),
            AdoptOutcome::Adopted
        );
        let rec = registry::read_checked_at(dir.path(), "sx-adopt")
            .unwrap()
            .unwrap();
        assert_eq!(rec.provider, "sprites");
        assert_eq!(rec.state, "ready");
        assert_eq!(rec.instance_id, "sx-adopt");
        assert_eq!(rec.owner, "ctl-a");
        assert_eq!(rec.account, "acct1-a");
        assert!(rec.created_at >= before, "lifetime counts from adoption");
        assert_eq!(
            prove_owned_at(dir.path(), &scope(), "sx-adopt", &[]).unwrap(),
            Proof::Ledger
        );
    }

    #[test]
    fn adopt_an_already_recorded_sprite_is_a_no_op() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-a", 0)
            .unwrap()
            .preserve();
        let before = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(
            adopt_at(dir.path(), &scope(), "sx-a", 1).unwrap(),
            AdoptOutcome::AlreadyOurs
        );
        let after = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(before, after, "an existing record is not rewritten");
    }

    #[test]
    fn adopt_refuses_foreign_owner_account_and_provider() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &other_owner(), "sx-b", 0)
            .unwrap()
            .preserve();
        reserve_at(dir.path(), &other_account(), "sx-c", 0)
            .unwrap()
            .preserve();
        for name in ["sx-b", "sx-c"] {
            let error = adopt_at(dir.path(), &scope(), name, 0).unwrap_err();
            let text = format!("{error:#}");
            assert!(text.contains("another controller/account"), "{text}");
            assert!(!text.contains("acct1-"), "{text}");
        }
        let mut vercel = record(&scope(), "vx-a", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        let error = adopt_at(dir.path(), &scope(), "vx-a", 0).unwrap_err();
        assert!(format!("{error:#}").contains("another provider"));
        assert_eq!(
            registry::read_checked_at(dir.path(), "vx-a")
                .unwrap()
                .unwrap()
                .provider,
            "vercel",
            "the vercel record is untouched"
        );
    }

    #[test]
    fn check_adoptable_matches_adopt_without_writing() {
        let (_state, dir) = ledger();
        assert!(!check_adoptable_at(dir.path(), &scope(), "sx-a").unwrap());
        assert!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .is_none(),
            "the precheck writes nothing"
        );
        adopt_at(dir.path(), &scope(), "sx-a", 0).unwrap();
        assert!(check_adoptable_at(dir.path(), &scope(), "sx-a").unwrap());
        reserve_at(dir.path(), &other_owner(), "sx-b", 0)
            .unwrap()
            .preserve();
        reserve_at(dir.path(), &other_account(), "sx-c", 0)
            .unwrap()
            .preserve();
        for name in ["sx-b", "sx-c"] {
            let text = format!(
                "{:#}",
                check_adoptable_at(dir.path(), &scope(), name).unwrap_err()
            );
            assert!(text.contains("another controller/account"), "{text}");
            assert!(!text.contains("acct1-"), "{text}");
        }
        let mut vercel = record(&scope(), "vx-a", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        let text = format!(
            "{:#}",
            check_adoptable_at(dir.path(), &scope(), "vx-a").unwrap_err()
        );
        assert!(text.contains("another provider"), "{text}");
    }

    #[test]
    fn scoped_record_returns_only_this_scopes_sprites_record() {
        let (_state, dir) = ledger();
        assert!(
            scoped_record_at(dir.path(), &scope(), "sx-a")
                .unwrap()
                .is_none()
        );
        adopt_at(dir.path(), &scope(), "sx-a", 0).unwrap();
        let rec = scoped_record_at(dir.path(), &scope(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(rec.state, "ready");
        assert!(rec.created_at > 0);
        assert!(
            scoped_record_at(dir.path(), &other_owner(), "sx-a")
                .unwrap()
                .is_none()
        );
        assert!(
            scoped_record_at(dir.path(), &other_account(), "sx-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn adopt_refuses_at_cap_and_an_empty_scope() {
        let (_state, dir) = ledger();
        adopt_at(dir.path(), &scope(), "sx-a", 1).unwrap();
        let error = adopt_at(dir.path(), &scope(), "sx-b", 1).unwrap_err();
        assert!(format!("{error:#}").contains("max_instances"), "{error:#}");
        assert!(
            registry::read_checked_at(dir.path(), "sx-b")
                .unwrap()
                .is_none()
        );
        let empty = OwnerScope {
            owner: String::new(),
            account: String::new(),
        };
        assert!(adopt_at(dir.path(), &empty, "sx-c", 0).is_err());
        assert!(adopt_at(dir.path(), &scope(), "", 0).is_err());
        assert!(
            registry::read_checked_at(dir.path(), "sx-c")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn forget_refuses_another_scope_and_an_unreadable_record() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &other_owner(), "sx-b", 0)
            .unwrap()
            .preserve();
        let refused = forget_at(dir.path(), &scope(), "sx-b").unwrap_err();
        assert!(
            format!("{refused:#}").contains("another controller/account"),
            "{refused:#}"
        );
        assert!(
            registry::read_checked_at(dir.path(), "sx-b")
                .unwrap()
                .is_some()
        );
        std::fs::write(dir.path().join("sx-c.json"), b"{not json").unwrap();
        assert!(forget_at(dir.path(), &scope(), "sx-c").is_err());
        assert!(dir.path().join("sx-c.json").exists());
    }

    #[test]
    fn commit_refuses_an_absent_or_foreign_record() {
        let (_state, dir) = ledger();
        let absent = commit_at(dir.path(), &scope(), "sx-a").unwrap_err();
        assert!(format!("{absent:#}").contains("no intent"), "{absent:#}");
        assert!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .is_none(),
            "a refused commit writes nothing"
        );
        reserve_at(dir.path(), &other_owner(), "sx-b", 0)
            .unwrap()
            .preserve();
        assert!(commit_at(dir.path(), &scope(), "sx-b").is_err());
        assert_eq!(
            registry::read_checked_at(dir.path(), "sx-b")
                .unwrap()
                .unwrap()
                .state,
            "creating"
        );
    }

    #[test]
    fn forget_reaped_rechecks_the_state_under_the_lock() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-a", 0)
            .unwrap()
            .preserve();
        commit_at(dir.path(), &scope(), "sx-a").unwrap();
        // Judged a stale intent, but it is `ready` now: left alone.
        let expected = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert!(forget_reaped_at(dir.path(), &scope(), &expected, true).is_err());
        assert!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .is_some()
        );
        forget_reaped_at(dir.path(), &scope(), &expected, false).unwrap();
        assert!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .is_none()
        );
    }

    /// Run `a` and `b` on two threads released by one barrier; join each with
    /// a bound, panicking with the thread's name if it does not finish.
    fn race<A, B>(a: (&'static str, A), b: (&'static str, B)) -> (Result<()>, Result<()>)
    where
        A: FnOnce() -> Result<()> + Send + 'static,
        B: FnOnce() -> Result<()> + Send + 'static,
    {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let spawn = |name: &'static str, run: Box<dyn FnOnce() -> Result<()> + Send>| {
            let barrier = barrier.clone();
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    barrier.wait();
                    sender.send(run()).unwrap_or_default(); // best-effort: the joiner may have timed out
                })
                .unwrap();
            (name, receiver)
        };
        let first = spawn(a.0, Box::new(a.1));
        let second = spawn(b.0, Box::new(b.1));
        let join = |(name, receiver): (&str, std::sync::mpsc::Receiver<Result<()>>)| {
            receiver
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|error| {
                    panic!("thread {name} did not finish within 30s ({error}); a lock deadlock?")
                })
        };
        (join(first), join(second))
    }

    fn assert_not_unreadable(name: &str, result: &Result<()>) {
        if let Err(error) = result {
            let text = format!("{error:#}");
            assert!(
                !text.contains("unreadable existing record") && !text.contains("is unreadable"),
                "thread {name} saw an unreadable record: {text}"
            );
        }
    }

    #[test]
    fn concurrent_commit_and_forget_end_in_a_legal_state() {
        for round in 0..50 {
            let (_state, dir) = ledger();
            let path = dir.path().to_path_buf();
            reserve_at(&path, &scope(), "sx-a", 0).unwrap().preserve();
            let (commit_dir, forget_dir) = (path.clone(), path.clone());
            let (committed, forgot) = race(
                ("commit", move || commit_at(&commit_dir, &scope(), "sx-a")),
                ("forget", move || forget_at(&forget_dir, &scope(), "sx-a")),
            );
            assert_not_unreadable("commit", &committed);
            assert_not_unreadable("forget", &forgot);
            forgot.unwrap_or_else(|error| panic!("round {round}: forget failed: {error:#}"));
            // Either order ends with no record: commit-then-forget removes the
            // `ready` record; forget-then-commit refuses (no intent left).
            assert!(
                registry::read_checked_at(&path, "sx-a").unwrap().is_none(),
                "round {round}: a record survived (commit: {committed:?})"
            );
            if let Err(error) = committed {
                assert!(
                    format!("{error:#}").contains("no intent"),
                    "round {round}: {error:#}"
                );
            }
        }
    }

    #[test]
    fn concurrent_forget_and_reserve_end_in_a_legal_state() {
        for round in 0..50 {
            let (_state, dir) = ledger();
            let path = dir.path().to_path_buf();
            reserve_at(&path, &scope(), "sx-a", 0).unwrap().preserve();
            commit_at(&path, &scope(), "sx-a").unwrap();
            let (forget_dir, reserve_dir) = (path.clone(), path.clone());
            let (forgot, reserved) = race(
                ("forget", move || forget_at(&forget_dir, &scope(), "sx-a")),
                ("reserve", move || {
                    reserve_at(&reserve_dir, &scope(), "sx-a", 0).map(|mut guard| guard.preserve())
                }),
            );
            assert_not_unreadable("forget", &forgot);
            assert_not_unreadable("reserve", &reserved);
            forgot.unwrap_or_else(|error| panic!("round {round}: forget failed: {error:#}"));
            reserved.unwrap_or_else(|error| panic!("round {round}: reserve failed: {error:#}"));
            // reserve-then-forget: gone; forget-then-reserve: a fresh intent.
            match registry::read_checked_at(&path, "sx-a").unwrap() {
                None => {}
                Some(record) => {
                    assert_eq!(record.state, "creating", "round {round}: {record:?}");
                    assert!(in_scope(&record, &scope()), "round {round}: {record:?}");
                }
            }
        }
    }

    #[test]
    fn concurrent_adopt_and_reserve_end_with_exactly_one_owner() {
        for round in 0..50 {
            let (_state, dir) = ledger();
            let path = dir.path().to_path_buf();
            let (adopt_dir, reserve_dir) = (path.clone(), path.clone());
            let (adopted, reserved) = race(
                ("adopt", move || {
                    adopt_at(&adopt_dir, &scope(), "sx-a", 0).map(|_| ())
                }),
                ("reserve", move || {
                    reserve_at(&reserve_dir, &other_owner(), "sx-a", 0)
                        .map(|mut guard| guard.preserve())
                }),
            );
            assert_not_unreadable("adopt", &adopted);
            assert_not_unreadable("reserve", &reserved);
            // Exactly one wins; the loser is refused as another controller's.
            assert!(
                adopted.is_ok() != reserved.is_ok(),
                "round {round}: adopt {adopted:?}, reserve {reserved:?}"
            );
            let record = registry::read_checked_at(&path, "sx-a")
                .unwrap()
                .unwrap_or_else(|| panic!("round {round}: no record survived"));
            if adopted.is_ok() {
                assert!(in_scope(&record, &scope()), "round {round}: {record:?}");
                assert_eq!(record.state, "ready", "round {round}: {record:?}");
                let error = reserved.unwrap_err();
                assert!(
                    format!("{error:#}").contains("another controller"),
                    "round {round}: {error:#}"
                );
            } else {
                assert!(
                    in_scope(&record, &other_owner()),
                    "round {round}: {record:?}"
                );
                assert_eq!(record.state, "creating", "round {round}: {record:?}");
                let Err(error) = adopted else {
                    unreachable!("round {round}: adopt must have lost here")
                };
                assert!(
                    format!("{error:#}").contains("another controller/account"),
                    "round {round}: {error:#}"
                );
            }
        }
    }

    #[test]
    fn owned_filters_to_this_scope_and_provider() {
        let (_state, dir) = ledger();
        reserve_at(dir.path(), &scope(), "sx-a", 0)
            .unwrap()
            .preserve();
        reserve_at(dir.path(), &other_owner(), "sx-b", 0)
            .unwrap()
            .preserve();
        let mut vercel = record(&scope(), "vx-a", "ready", 1);
        vercel.provider = "vercel".into();
        registry::write_at(dir.path(), &vercel).unwrap();
        let view = owned_at(dir.path(), &scope()).unwrap();
        let names: Vec<&str> = view.recorded.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["sx-a"]);
        assert!(view.unreadable.is_empty());
    }

    /// A fresh `creating` intent for `name`, preserved, and its record.
    fn fresh_intent(dir: &Path, name: &str) -> VpsRecord {
        let mut guard = reserve_at(dir, &scope(), name, 0).unwrap();
        guard.preserve();
        guard.record().cloned().unwrap()
    }

    #[test]
    fn mark_ambiguous_makes_a_fresh_intent_non_proving() {
        let (_state, dir) = ledger();
        let intent = fresh_intent(dir.path(), "sx-a");
        mark_ambiguous_at(dir.path(), &scope(), &intent, false).unwrap();
        let stored = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(stored.state, AMBIGUOUS_STATE);
        assert_eq!(stored.created_at, intent.created_at);
        assert!(prove_owned_at(dir.path(), &scope(), "sx-a", &[]).is_err());
        assert!(commit_at(dir.path(), &scope(), "sx-a").is_err());
        assert!(owned_at(dir.path(), &scope()).unwrap().recorded.is_empty());
        assert!(
            scoped_record_at(dir.path(), &scope(), "sx-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn mark_ambiguous_keeps_inherited_ownership() {
        let (_state, dir) = ledger();
        let intent = fresh_intent(dir.path(), "sx-a");
        mark_ambiguous_at(dir.path(), &scope(), &intent, true).unwrap();
        let stored = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(stored, intent);
    }

    #[test]
    fn adopt_upgrades_an_ambiguous_record_to_ready() {
        let (_state, dir) = ledger();
        let intent = fresh_intent(dir.path(), "sx-a");
        mark_ambiguous_at(dir.path(), &scope(), &intent, false).unwrap();
        assert!(!check_adoptable_at(dir.path(), &scope(), "sx-a").unwrap());
        assert!(adopt_at(dir.path(), &other_owner(), "sx-a", 0).is_err());
        assert_eq!(
            adopt_at(dir.path(), &scope(), "sx-a", 0).unwrap(),
            AdoptOutcome::Adopted
        );
        assert!(prove_owned_at(dir.path(), &scope(), "sx-a", &[]).is_ok());
    }

    #[test]
    fn reserve_refuses_over_an_ambiguous_record() {
        let (_state, dir) = ledger();
        let intent = fresh_intent(dir.path(), "sx-a");
        mark_ambiguous_at(dir.path(), &scope(), &intent, false).unwrap();
        let before = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        let error = reserve_at(dir.path(), &scope(), "sx-a", 0)
            .err()
            .expect("an unresolved ambiguous create blocks a fresh create");
        assert!(
            format!("{error:#}").contains("thegn env adopt"),
            "{error:#}"
        );
        let after = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn forget_reaped_removes_an_ambiguous_record() {
        let (_state, dir) = ledger();
        let intent = fresh_intent(dir.path(), "sx-a");
        mark_ambiguous_at(dir.path(), &scope(), &intent, false).unwrap();
        let stored = registry::read_checked_at(dir.path(), "sx-a")
            .unwrap()
            .unwrap();
        forget_reaped_at(dir.path(), &scope(), &stored, false).unwrap();
        assert!(
            registry::read_checked_at(dir.path(), "sx-a")
                .unwrap()
                .is_none()
        );
    }
}
