//! One admission path for PR queue, CI autofix and review handoffs.
//! Evidence is fresh, location-bound and rechecked after preparation, before
//! consuming an attempt/claim. This is not a global credential freeze: an
//! external account change after the last check remains THE-541 territory.

use thegn_core::db::Db;
use thegn_core::forge::{
    Forge,
    authorship::{GithubRepository, PrAuthorship},
    model::PrStatus,
};
use thegn_core::remote::GitLoc;
use thegn_core::store::WorkspaceStore;

#[derive(Debug, Clone)]
pub(crate) struct Permit {
    worktree: std::path::PathBuf,
    origin: String,
    proof: PrAuthorship,
}

impl Permit {
    /// Match a selected view against the structured repository authenticated by
    /// this proof. Comparing the canonical full URL rejects foreign authorities,
    /// userinfo, extra path segments, query strings and fragments.
    pub(crate) fn matches_pr_url(&self, url: &str, number: u64) -> bool {
        self.proof.number == number && self.proof.repository.matches_pr_url(url, number)
    }

    pub(crate) fn matches_review(&self, repository: &str, number: u64) -> bool {
        self.proof.number == number
            && format!(
                "{}/{}",
                self.proof.repository.owner, self.proof.repository.name
            )
            .eq_ignore_ascii_case(repository)
    }
}

pub(crate) const HELD: &str = "own-PR automation held: current author, account, repository and head must be verified by the selected forge";
pub(crate) const AFTER_AGENT_HELD: &str = "own-PR automation held after the agent ran: the PR author, forge account, repository or head changed or could not be verified while it ran; thegn did not record the agent's push or update the PR row";

pub(crate) fn acquire(
    own_only: bool,
    db: &Db,
    forge: &dyn Forge,
    loc: &GitLoc,
    selected_forge: &str,
    expected_number: u64,
    pr: &PrStatus,
) -> Result<Option<Permit>, &'static str> {
    if !own_only {
        return Ok(None);
    }
    if expected_number == 0
        || pr.number != expected_number
        || selected_forge != forge.id()
        || !forge.caps().pr_authorship
    {
        return Err(HELD);
    }
    let worktree = local_execution_location(db, loc)?;
    let origin = loc
        .git_text(&["remote", "get-url", "origin"])
        .map_err(|_| HELD)?;
    let repository = GithubRepository::from_origin(&origin).ok_or(HELD)?;
    let proof = forge
        .pr_authorship(loc, expected_number)
        .map_err(|_| HELD)?;
    let current_origin = loc
        .git_text(&["remote", "get-url", "origin"])
        .map_err(|_| HELD)?;
    let current_head = loc.git_text(&["rev-parse", "HEAD"]).map_err(|_| HELD)?;
    if !proof.authorizes(selected_forge, &repository, pr)
        || current_origin != origin
        || current_head != pr.head_ref_oid
    {
        return Err(HELD);
    }
    local_execution_location(db, loc)?;
    Ok(Some(Permit {
        worktree,
        origin,
        proof,
    }))
}

pub(crate) const MERGE_HELD: &str = "green and mergeable, not merged: own_prs_only needs fresh forge proof that you authored this PR (author, account, repository and head); merge it yourself";

/// Own-only admission for a forge-side merge or auto-merge. Unlike [`acquire`]
/// it puts no requirement on the local checkout: the merge runs on the forge,
/// fenced to the reviewed head, and a queued PR may have no worktree at all.
pub(crate) fn acquire_merge(
    own_only: bool,
    forge: &dyn Forge,
    loc: &GitLoc,
    selected_forge: &str,
    expected_number: u64,
    pr: &PrStatus,
) -> Result<Option<PrAuthorship>, &'static str> {
    if !own_only {
        return Ok(None);
    }
    if expected_number == 0
        || pr.number != expected_number
        || selected_forge != forge.id()
        || !forge.caps().pr_authorship
    {
        return Err(MERGE_HELD);
    }
    let read_origin = || {
        loc.git_text(&["remote", "get-url", "origin"])
            .map_err(|_| MERGE_HELD)
    };
    let origin = read_origin()?;
    let repository = GithubRepository::from_origin(&origin).ok_or(MERGE_HELD)?;
    let proof = forge
        .pr_authorship(loc, expected_number)
        .map_err(|_| MERGE_HELD)?;
    if !proof.authorizes(selected_forge, &repository, pr) || read_origin()? != origin {
        return Err(MERGE_HELD);
    }
    Ok(Some(proof))
}

/// Prove authorship again just before the forge mutation, against the freshly
/// re-read PR. The account, PR, repository and head must all be unchanged.
pub(crate) fn revalidate_merge(
    before: Option<&PrAuthorship>,
    forge: &dyn Forge,
    loc: &GitLoc,
    pr: &PrStatus,
) -> Result<(), &'static str> {
    let Some(before) = before else {
        return Ok(());
    };
    let after =
        acquire_merge(true, forge, loc, &before.provider, before.number, pr)?.ok_or(MERGE_HELD)?;
    if !before.same_context(&after) || before.head != after.head {
        return Err(MERGE_HELD);
    }
    Ok(())
}

/// The agent runner can use a local shell even for a remote control-plane
/// location. Until that execution authority is verified, own-only automation
/// must not authorize against a remote/provider proof or silently read a local
/// checkout with the same path. Database failures and malformed metadata hold.
pub(crate) fn local_execution_location(
    db: &Db,
    loc: &GitLoc,
) -> Result<std::path::PathBuf, &'static str> {
    const LOCATION_HELD: &str = "own-PR automation held: local agent execution authority must be verified; remote/provider handoff needs an explicit verified route";
    let GitLoc::Local(path) = loc else {
        return Err(LOCATION_HELD);
    };
    let location = db
        .location_for(&path.to_string_lossy())
        .map_err(|_| LOCATION_HELD)?;
    if location
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty() && value.trim() != "local")
    {
        return Err(LOCATION_HELD);
    }
    Ok(path.clone())
}

/// Fresh proof must match the preparation's authority and account generation.
/// Only the existing verified-push review path may admit an advanced head.
pub(crate) fn revalidate(
    permit: Option<&Permit>,
    db: &Db,
    forge: &dyn Forge,
    loc: &GitLoc,
    pr: &PrStatus,
    verified_head_advanced: bool,
) -> Result<(), &'static str> {
    let Some(before) = permit else {
        return Ok(());
    };
    let after = acquire(
        true,
        db,
        forge,
        loc,
        &before.proof.provider,
        before.proof.number,
        pr,
    )?
    .ok_or(HELD)?;
    if before.worktree != after.worktree
        || before.origin != after.origin
        || !before.proof.same_context(&after.proof)
        || (!verified_head_advanced && before.proof.head != after.proof.head)
    {
        return Err(HELD);
    }
    Ok(())
}

/// Before thegn's own follow-up writes after an automatic agent returns. `fresh` is the PR re-read
/// by number after the agent (None = unavailable); `own_head` is what `observe_own_head` attributed
/// to the agent (Some only for a pushed descendant of the admitted head).
pub(crate) fn revalidate_after_agent(
    permit: Option<&Permit>,
    db: &Db,
    forge: &dyn Forge,
    loc: &GitLoc,
    fresh: Option<&PrStatus>,
    own_head: Option<&str>,
) -> Result<(), &'static str> {
    let Some(permit) = permit else {
        return Ok(());
    };
    let Some(fresh) = fresh else {
        return Err(AFTER_AGENT_HELD);
    };
    let advanced = own_head == Some(fresh.head_ref_oid.as_str());
    if !advanced && fresh.head_ref_oid != permit.proof.head {
        return Err(AFTER_AGENT_HELD);
    }
    if forge.id() != permit.proof.provider.as_str() || !forge.caps().pr_authorship {
        return Err(AFTER_AGENT_HELD);
    }
    let Ok(worktree) = local_execution_location(db, loc) else {
        return Err(AFTER_AGENT_HELD);
    };
    if worktree != permit.worktree {
        return Err(AFTER_AGENT_HELD);
    }
    let Ok(origin) = loc.git_text(&["remote", "get-url", "origin"]) else {
        return Err(AFTER_AGENT_HELD);
    };
    if origin != permit.origin {
        return Err(AFTER_AGENT_HELD);
    }
    let Some(repository) = GithubRepository::from_origin(&origin) else {
        return Err(AFTER_AGENT_HELD);
    };
    let Ok(after) = forge.pr_authorship(loc, permit.proof.number) else {
        return Err(AFTER_AGENT_HELD);
    };
    if after.authorizes(&permit.proof.provider, &repository, fresh)
        && permit.proof.same_context(&after)
    {
        Ok(())
    } else {
        Err(AFTER_AGENT_HELD)
    }
}

#[cfg(test)]
#[path = "pr_authorship_tests.rs"]
pub(crate) mod tests;
