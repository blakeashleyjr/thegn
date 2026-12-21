//! Template expansion for lazygit-style user-defined custom commands:
//! `git push {{.SelectedBranch.Name | quote}}` with dotted paths resolved
//! against the current UI selection (and prompt responses collected first).
//!
//! Compiled commands keep argument data separate from trusted shell syntax. A
//! referenced-but-missing value is a hard error, never a silent empty string —
//! that's how people force-push the wrong branch. An empty commit id, branch
//! name, file or worktree path counts as missing; free text (a subject, an
//! author, a stash message, a prompt answer) may be empty.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

/// The selection context a template is expanded against. All fields optional —
/// referencing a missing one yields [`TemplateError::MissingValue`].
#[derive(Debug, Clone, Default)]
pub struct TemplateCtx {
    pub selected_commit: Option<CommitVars>,
    pub selected_branch: Option<BranchVars>,
    pub checked_out_branch: Option<BranchVars>,
    /// Repo-relative path of the selected file.
    pub selected_file: Option<String>,
    pub selected_stash: Option<StashVars>,
    pub worktree_path: Option<String>,
    /// Prompt answers keyed by the prompt's config key (`.Form.<Key>`).
    pub prompt_responses: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct CommitVars {
    pub sha: String,
    pub short: String,
    pub subject: String,
    pub author: String,
}

#[derive(Debug, Clone, Default)]
pub struct BranchVars {
    pub name: String,
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StashVars {
    pub index: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    /// Syntactically valid dotted path that isn't in the path table.
    UnknownPath(String),
    /// Known path, but the selection doesn't carry a value for it.
    MissingValue(String),
    Policy(&'static str),
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPath(p) => write!(f, "unknown template path '{p}'"),
            Self::MissingValue(p) => write!(f, "no value for '{p}' in the current selection"),
            Self::Policy(m) => write!(f, "custom command: {m}"),
        }
    }
}

impl std::error::Error for TemplateError {}

mod command;
pub use command::{
    DEFAULT_TIMEOUT_SECS, ExpandedCommand, MAX_TIMEOUT_SECS, compile, validate_commands,
    validate_write,
};
#[cfg(test)]
mod command_tests;

/// Resolve a dotted path against the context. Case-sensitive; accepts the
/// lazygit alias spellings alongside the canonical thegn names.
fn resolve<'a>(path: &str, ctx: &'a TemplateCtx) -> Result<Cow<'a, str>, TemplateError> {
    let missing = || TemplateError::MissingValue(path.to_string());
    if let Some(key) = path
        .strip_prefix(".Form.")
        .or_else(|| path.strip_prefix(".Prompts."))
    {
        if key.is_empty() {
            return Err(TemplateError::UnknownPath(path.to_string()));
        }
        return ctx
            .prompt_responses
            .get(key)
            .map(|value| Cow::Borrowed(value.as_str()))
            .ok_or_else(missing);
    }
    // A field that names a git object or a path. The host fills these from
    // panel state that starts out empty (no repository, a read that has not
    // landed), so an empty string is an absent selection, not a value: it must
    // not reach the command as `''` or an empty argument.
    let named = |value: Option<&'a str>| {
        value
            .filter(|v| !v.is_empty())
            .map(Cow::Borrowed)
            .ok_or_else(missing)
    };
    let commit = ctx.selected_commit.as_ref();
    let commit_id = |get: fn(&CommitVars) -> &str| named(commit.map(get));
    // Free text (a subject, an author) may legitimately be empty.
    let text = |get: fn(&CommitVars) -> &str| match commit {
        Some(c) => Ok(Cow::Borrowed(get(c))),
        None => Err(missing()),
    };
    let branch = ctx.selected_branch.as_ref();
    let head = ctx.checked_out_branch.as_ref();
    match path {
        ".SelectedCommit.Sha" | ".SelectedLocalCommit.Sha" => commit_id(|c| &c.sha),
        ".SelectedCommit.Short" | ".SelectedLocalCommit.Short" => commit_id(|c| &c.short),
        ".SelectedCommit.Subject" | ".SelectedLocalCommit.Subject" => text(|c| &c.subject),
        ".SelectedCommit.Author" | ".SelectedLocalCommit.Author" => text(|c| &c.author),
        ".SelectedBranch.Name" | ".SelectedLocalBranch.Name" => {
            named(branch.map(|b| b.name.as_str()))
        }
        ".SelectedBranch.Upstream" | ".SelectedLocalBranch.Upstream" => {
            named(branch.and_then(|b| b.upstream.as_deref()))
        }
        ".CheckedOutBranch.Name" => named(head.map(|b| b.name.as_str())),
        ".CheckedOutBranch.Upstream" => named(head.and_then(|b| b.upstream.as_deref())),
        ".SelectedFile" | ".SelectedFile.Name" => named(ctx.selected_file.as_deref()),
        ".SelectedStash.Index" | ".SelectedStashEntry.Index" => ctx
            .selected_stash
            .as_ref()
            .map(|s| Cow::Owned(s.index.to_string()))
            .ok_or_else(missing),
        ".SelectedStash.Message" | ".SelectedStashEntry.Message" => ctx
            .selected_stash
            .as_ref()
            .map(|s| Cow::Borrowed(s.message.as_str()))
            .ok_or_else(missing),
        ".WorktreePath" => named(ctx.worktree_path.as_deref()),
        _ => Err(TemplateError::UnknownPath(path.to_string())),
    }
}
