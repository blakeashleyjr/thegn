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
//! before a destroy or a lease renewal: the marker names the current owner.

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

/// Whether a recorded sprite is still ours, going by its marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The marker is ours, or it is a lapsed one stamped before we recorded
    /// the sprite (we adopted it after that owner's last sign of life).
    Ours,
    /// Another controller stamped the marker after we recorded the sprite: it
    /// has taken the sprite over, whether or not its lease is still live.
    TakenOver,
    /// We recorded the sprite after another controller's last stamp (an
    /// explicit `thegn env adopt`), but that controller's lease is still live.
    Contested,
}

/// Settle who owns `name`, which `scope` recorded at `recorded_at`, from the
/// marker `bytes` on the sprite. `Err` = the marker proves nothing.
pub fn claim(
    bytes: &[u8],
    scope: &OwnerScope,
    name: &str,
    recorded_at: i64,
    now: i64,
) -> Result<Claim, String> {
    let marker = parse(bytes, scope, name)?;
    if marker.owner == scope.owner {
        return Ok(Claim::Ours);
    }
    // A tie counts as theirs: refusing is recoverable, a delete is not.
    if marker.lease_until.saturating_sub(LEASE_SECS) >= recorded_at {
        return Ok(Claim::TakenOver);
    }
    Ok(if marker.lease_until > now {
        Claim::Contested
    } else {
        Claim::Ours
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

/// Whether `bytes` is a marker `scope` itself wrote for `name`.
pub fn is_own(bytes: &[u8], scope: &OwnerScope, name: &str) -> bool {
    parse(bytes, scope, name).is_ok_and(|marker| marker.owner == scope.owner)
}

/// A well-formed marker for this sprite and account, or why it is not one.
fn parse(bytes: &[u8], scope: &OwnerScope, name: &str) -> Result<Marker, String> {
    let marker: Marker = serde_json::from_slice(bytes)
        .map_err(|_| "its creation marker is unreadable".to_string())?;
    if marker.v != VERSION || marker.owner.is_empty() {
        return Err("its creation marker is not a thegn marker this version knows".into());
    }
    if marker.sprite != name {
        return Err("its creation marker names a different sprite".into());
    }
    if marker.account != scope.account {
        return Err("its creation marker belongs to another Sprites account".into());
    }
    Ok(marker)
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
    fn claim_follows_the_latest_owner() {
        let ours = scope("ctl-a");
        let claim_at =
            |bytes: &[u8], recorded_at, now| claim(bytes, &ours, "sx-a", recorded_at, now);
        // Our own marker, live or lapsed.
        let own = encode(&ours, "sx-a", 1000);
        assert_eq!(claim_at(&own, 1000, 1001), Ok(Claim::Ours));
        assert_eq!(claim_at(&own, 1000, 99_999), Ok(Claim::Ours));
        // Stamped by another controller after we recorded the sprite. A lapsed
        // lease only means its new owner is idle, never that it is ours again.
        let theirs = encode(&scope("ctl-b"), "sx-a", 5000);
        assert_eq!(claim_at(&theirs, 1000, 5001), Ok(Claim::TakenOver));
        assert_eq!(claim_at(&theirs, 1000, 99_999), Ok(Claim::TakenOver));
        assert_eq!(claim_at(&theirs, 5000, 5001), Ok(Claim::TakenOver), "tie");
        // We adopted explicitly after their last stamp.
        assert_eq!(claim_at(&theirs, 5001, 5002), Ok(Claim::Contested));
        assert_eq!(claim_at(&theirs, 5001, 5000 + LEASE_SECS), Ok(Claim::Ours));
        claim_at(b"not json", 1000, 1001).unwrap_err();
        claim(&theirs, &ours, "sx-b", 1000, 1001).unwrap_err();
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
