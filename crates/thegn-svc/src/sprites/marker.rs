//! The creation marker: a small file thegn writes on a sprite it created, so a
//! different thegn instance on the same Sprites account (stable vs dev keep
//! separate ledgers) can recognise the sprite and adopt it on reattach without
//! a manual `thegn env adopt`.
//!
//! The marker names the sprite, the credential-free account fingerprint and
//! the creating controller, plus a short lease the owner refreshes whenever it
//! reattaches. [`decide`] adopts only when the marker is well formed, names
//! this sprite and account, and either belongs to this controller (the ledger
//! was lost) or its lease has lapsed. A live lease held by another controller
//! always refuses. Everything here is pure; the provider does the I/O.
//!
//! Adoption leaves the previous owner's ledger record behind, so a ledger
//! record alone does not prove a sprite is still ours. [`claim`] settles it
//! before a destroy, a restore or a marker write: the marker names the current
//! owner.

use serde::{Deserialize, Serialize};

use super::ledger::OwnerScope;

/// Where the marker lives on the sprite.
pub const MARKER_PATH: &str = "/workspace/.thegn/sprite-owner";

/// How long a marker's lease holds other instances off, in seconds.
pub const LEASE_SECS: i64 = 1800;

const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct Marker {
    v: u32,
    sprite: String,
    account: String,
    owner: String,
    lease_until: i64,
}

/// The marker bytes `scope` writes for `name` at time `now` (unix seconds).
pub fn encode(scope: &OwnerScope, name: &str, now: i64) -> Vec<u8> {
    let marker = Marker {
        v: VERSION,
        sprite: name.to_string(),
        account: scope.account.clone(),
        owner: scope.owner.clone(),
        lease_until: now.saturating_add(LEASE_SECS),
    };
    serde_json::to_vec(&marker).unwrap_or_default()
}

/// The ledger's evidence that this controller was given a sprite whose marker
/// it has not stamped yet, with the time of that evidence (unix seconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handover {
    /// The user ran `thegn env adopt`.
    Adopted(i64),
    /// We restored a checkpoint, which put back the marker saved in it.
    Restored(i64),
}

/// Whether a recorded sprite is still ours, going by its marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The marker is ours, or it is the lapsed one a handover left behind.
    Ours,
    /// Another controller stamped the marker and we hold no evidence of a
    /// handover from it: it has taken the sprite over, live lease or not.
    TakenOver,
    /// The sprite was handed to us, but another controller's marker still
    /// protects it until we stamp our own.
    Contested,
}

/// Settle who owns `name` from the marker `bytes` on the sprite. `Err` = the
/// marker proves nothing.
///
/// Stamp times come from each controller's own clock, so a foreign marker that
/// merely looks older than our record is never ours: only `handover` evidence
/// says so. A foreign owner counts whatever its account fingerprint, which
/// includes a local credential name and so differs between controllers on the
/// same account.
pub fn claim(
    bytes: &[u8],
    scope: &OwnerScope,
    name: &str,
    handover: Option<Handover>,
    now: i64,
) -> Result<Claim, String> {
    let marker = decode(bytes, name)?;
    if marker.owner == scope.owner {
        return check(&marker, scope).map(|()| Claim::Ours);
    }
    let stamped = marker.lease_until.saturating_sub(LEASE_SECS);
    let live = marker.lease_until > now;
    Ok(match handover {
        None => Claim::TakenOver,
        // The marker a restore puts back was stamped before that restore.
        Some(Handover::Restored(at)) if stamped >= at => Claim::TakenOver,
        Some(Handover::Adopted(at)) if stamped >= at => Claim::Contested,
        Some(_) if live => Claim::Contested,
        Some(_) => Claim::Ours,
    })
}

/// May `scope` adopt `name` given the marker `bytes` read from the sprite?
/// `Err` carries the refusal reason.
pub fn decide(bytes: &[u8], scope: &OwnerScope, name: &str, now: i64) -> Result<(), String> {
    let marker = parse(bytes, scope, name)?;
    if marker.owner == scope.owner {
        return Ok(());
    }
    if marker.lease_until > now {
        return Err(
            "another thegn instance holds a live lease on it (it refreshes while in use)".into(),
        );
    }
    Ok(())
}

/// Whether `owner` itself stamped the marker `bytes` on the sprite `name` under
/// one of `accounts`. Stricter than [`decide`]: another controller's lapsed
/// lease does not count, so this identifies the sprite an existing record of
/// `owner` is about.
pub fn stamped_by(bytes: &[u8], owner: &str, accounts: &[&str], name: &str) -> bool {
    serde_json::from_slice::<Marker>(bytes).is_ok_and(|marker| {
        marker.v == VERSION
            && !owner.is_empty()
            && marker.owner == owner
            && marker.sprite == name
            && accounts.contains(&marker.account.as_str())
    })
}

/// Whether `bytes` is a marker `scope` itself wrote for `name`.
pub fn is_own(bytes: &[u8], scope: &OwnerScope, name: &str) -> bool {
    parse(bytes, scope, name).is_ok_and(|marker| marker.owner == scope.owner)
}

/// A well-formed marker for this sprite and account, or why it is not one.
fn parse(bytes: &[u8], scope: &OwnerScope, name: &str) -> Result<Marker, String> {
    let marker = decode(bytes, name)?;
    check(&marker, scope)?;
    Ok(marker)
}

/// A marker that names an owner of this sprite, of any version or account.
fn decode(bytes: &[u8], name: &str) -> Result<Marker, String> {
    let marker: Marker = serde_json::from_slice(bytes)
        .map_err(|_| "its creation marker is unreadable".to_string())?;
    if marker.owner.is_empty() {
        return Err("its creation marker names no owner".into());
    }
    if marker.sprite != name {
        return Err("its creation marker names a different sprite".into());
    }
    Ok(marker)
}

/// Whether `marker` is of this version and for `scope`'s account.
fn check(marker: &Marker, scope: &OwnerScope) -> Result<(), String> {
    if marker.v != VERSION {
        return Err("its creation marker is not a thegn marker this version knows".into());
    }
    if marker.account != scope.account {
        return Err("its creation marker belongs to another Sprites account".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(owner: &str) -> OwnerScope {
        OwnerScope {
            owner: owner.into(),
            account: "acct1-a".into(),
        }
    }

    #[test]
    fn lapsed_foreign_lease_is_adoptable() {
        let bytes = encode(&scope("ctl-dev"), "sx-a", 1000);
        decide(&bytes, &scope("ctl-stable"), "sx-a", 1000 + LEASE_SECS).unwrap();
    }

    #[test]
    fn live_foreign_lease_refuses() {
        let bytes = encode(&scope("ctl-dev"), "sx-a", 1000);
        let reason = decide(&bytes, &scope("ctl-stable"), "sx-a", 1001).unwrap_err();
        assert!(reason.contains("live lease"), "{reason}");
    }

    #[test]
    fn own_marker_is_adoptable_while_leased() {
        let bytes = encode(&scope("ctl-a"), "sx-a", 1000);
        decide(&bytes, &scope("ctl-a"), "sx-a", 1001).unwrap();
    }

    #[test]
    fn stamped_by_needs_this_controller_sprite_and_account() {
        let bytes = encode(&scope("ctl-a"), "sx-a", 0);
        let both = ["acct1-v2", "acct1-a"];
        assert!(stamped_by(&bytes, "ctl-a", &both, "sx-a"));
        assert!(!stamped_by(&bytes, "ctl-b", &both, "sx-a"));
        assert!(!stamped_by(&bytes, "ctl-a", &["acct1-v2"], "sx-a"));
        assert!(!stamped_by(&bytes, "ctl-a", &both, "sx-b"));
        assert!(!stamped_by(b"", "ctl-a", &both, "sx-a"));
    }

    #[test]
    fn claim_needs_handover_evidence_for_a_foreign_marker() {
        let ours = scope("ctl-a");
        let claim_at = |bytes: &[u8], handover, now| claim(bytes, &ours, "sx-a", handover, now);
        // Our own marker, live or lapsed.
        let own = encode(&ours, "sx-a", 1000);
        assert_eq!(claim_at(&own, None, 1001), Ok(Claim::Ours));
        assert_eq!(claim_at(&own, None, 99_999), Ok(Claim::Ours));
        // Another controller's marker. A lapsed lease only means its owner is
        // idle, never that the sprite is ours again.
        let theirs = encode(&scope("ctl-b"), "sx-a", 5000);
        let lapsed = 5000 + LEASE_SECS;
        assert_eq!(claim_at(&theirs, None, 5001), Ok(Claim::TakenOver));
        assert_eq!(claim_at(&theirs, None, lapsed), Ok(Claim::TakenOver));
        // Adopted explicitly after their last stamp.
        let adopted = |at| Some(Handover::Adopted(at));
        assert_eq!(claim_at(&theirs, adopted(5001), 5002), Ok(Claim::Contested));
        assert_eq!(claim_at(&theirs, adopted(5001), lapsed), Ok(Claim::Ours));
        // Stamped after our adoption: not deletable until we stamp it.
        assert_eq!(
            claim_at(&theirs, adopted(5000), lapsed),
            Ok(Claim::Contested)
        );
        // A restore excuses only markers older than the restore.
        let restored = |at| Some(Handover::Restored(at));
        assert_eq!(
            claim_at(&theirs, restored(5001), 5002),
            Ok(Claim::Contested)
        );
        assert_eq!(claim_at(&theirs, restored(5001), lapsed), Ok(Claim::Ours));
        assert_eq!(
            claim_at(&theirs, restored(5000), lapsed),
            Ok(Claim::TakenOver)
        );
        claim_at(b"not json", None, 1001).unwrap_err();
        claim(&theirs, &ours, "sx-b", None, 1001).unwrap_err();
    }

    #[test]
    fn a_foreign_owner_under_another_credential_name_still_counts() {
        let mut theirs = scope("ctl-b");
        theirs.account = "acct1-b".into();
        let bytes = encode(&theirs, "sx-a", 1000);
        assert_eq!(
            claim(&bytes, &scope("ctl-a"), "sx-a", None, 1001),
            Ok(Claim::TakenOver)
        );
        // Adoption still needs the same account.
        decide(&bytes, &scope("ctl-a"), "sx-a", 99_999).unwrap_err();
    }

    #[test]
    fn wrong_sprite_account_or_garbage_refuses() {
        let bytes = encode(&scope("ctl-dev"), "sx-a", 0);
        decide(&bytes, &scope("ctl-stable"), "sx-b", 99_999).unwrap_err();
        let mut other = scope("ctl-stable");
        other.account = "acct1-b".into();
        decide(&bytes, &other, "sx-a", 99_999).unwrap_err();
        decide(b"not json", &scope("ctl-stable"), "sx-a", 99_999).unwrap_err();
        decide(b"{}", &scope("ctl-stable"), "sx-a", 99_999).unwrap_err();
    }
}
