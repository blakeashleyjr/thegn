//! The release train: pure state, checks and decisions behind
//! `thegn release train` and `thegn release status`.
//!
//! Everything here is I/O-free. The host owns git, the network and the state
//! file; this module owns what a stage may do given the facts the host read:
//! the stage order and resume point, tag-pattern refusal, and the local
//! changelog notes validation and splice.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// The default tag pattern: alpha tags only. Anything else needs an explicit
/// pattern, so a beta, rc or stable publish is never the default.
pub const DEFAULT_TAG_PATTERN: &str = r"^v\d+\.\d+\.\d+-alpha\.\d+$";

/// State file schema version.
pub const STATE_SCHEMA: u32 = 1;

/// One stage of the train, in run order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    Cut,
    Bump,
    Changelog,
    Gate,
    Land,
    Push,
    Tag,
    BuildAdmission,
    Notes,
    Publish,
    Verify,
    Tap,
}

impl Stage {
    /// Every stage, in the order the train runs them.
    pub const ALL: [Stage; 12] = [
        Stage::Cut,
        Stage::Bump,
        Stage::Changelog,
        Stage::Gate,
        Stage::Land,
        Stage::Push,
        Stage::Tag,
        Stage::BuildAdmission,
        Stage::Notes,
        Stage::Publish,
        Stage::Verify,
        Stage::Tap,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Cut => "cut",
            Stage::Bump => "bump",
            Stage::Changelog => "changelog",
            Stage::Gate => "gate",
            Stage::Land => "land",
            Stage::Push => "push",
            Stage::Tag => "tag",
            Stage::BuildAdmission => "build-admission",
            Stage::Notes => "notes",
            Stage::Publish => "publish",
            Stage::Verify => "verify",
            Stage::Tap => "tap",
        }
    }

    /// The stages that only run with `--publish`.
    pub fn needs_publish(self) -> bool {
        matches!(self, Stage::BuildAdmission | Stage::Publish | Stage::Verify)
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a stage finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StageOutcome {
    /// The stage did its work, or found it already done.
    Done,
    /// The stage does not apply to this train (for example publish without
    /// `--publish`).
    Skipped,
}

/// One completed stage in the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageRecord {
    pub stage: Stage,
    pub outcome: StageOutcome,
    /// RFC 3339 time the stage finished.
    pub at: String,
}

/// A gate result. It binds to the tree hash it passed on and the target
/// branch tip it was run against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateResult {
    pub tree: String,
    pub main: String,
    pub branch: String,
    pub passed: bool,
    /// Who produced the result (`operator` for a recorded external gate).
    pub source: String,
}

/// The per-release state file (`release-train/<tag>.json`). It is a record of
/// progress, not the truth: each stage re-reads git before acting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrainState {
    pub schema: u32,
    pub tag: String,
    pub version: String,
    pub branch: String,
    pub target: String,
    pub remote: String,
    pub from: String,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub merges: Vec<String>,
    #[serde(default)]
    pub merge_shas: Vec<String>,
    #[serde(default)]
    pub base_sha: Option<String>,
    #[serde(default)]
    pub old_version: Option<String>,
    #[serde(default)]
    pub cut_date: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub main_at_cut: Option<String>,
    #[serde(default)]
    pub branch_sha: Option<String>,
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub gate: Option<GateResult>,
    #[serde(default)]
    pub publish: bool,
    #[serde(default)]
    pub tap: bool,
    #[serde(default)]
    pub run_ids: BTreeMap<String, u64>,
    #[serde(default)]
    pub completed: Vec<StageRecord>,
}

impl TrainState {
    pub fn new(tag: &str, version: &str, branch: &str, from: &str) -> TrainState {
        TrainState {
            schema: STATE_SCHEMA,
            tag: tag.to_string(),
            version: version.to_string(),
            branch: branch.to_string(),
            target: "main".to_string(),
            remote: "origin".to_string(),
            from: from.to_string(),
            repository: None,
            merges: Vec::new(),
            merge_shas: Vec::new(),
            base_sha: None,
            old_version: None,
            cut_date: None,
            notes: None,
            main_at_cut: None,
            branch_sha: None,
            tree: None,
            gate: None,
            publish: false,
            tap: false,
            run_ids: BTreeMap::new(),
            completed: Vec::new(),
        }
    }

    pub fn is_complete(&self, stage: Stage) -> bool {
        self.completed.iter().any(|r| r.stage == stage)
    }

    /// The first stage not yet recorded, or `None` when the train is done.
    pub fn next_stage(&self) -> Option<Stage> {
        Stage::ALL.into_iter().find(|s| !self.is_complete(*s))
    }

    /// The last recorded stage.
    pub fn last_stage(&self) -> Option<Stage> {
        Stage::ALL.into_iter().rev().find(|s| self.is_complete(*s))
    }

    /// Record a stage (idempotent: a second record of the same stage is a
    /// no-op so a resumed run never duplicates history).
    pub fn record(&mut self, stage: Stage, outcome: StageOutcome, at: &str) {
        if !self.is_complete(stage) {
            self.completed.push(StageRecord {
                stage,
                outcome,
                at: at.to_string(),
            });
        }
    }

    /// One line telling the operator what happens next.
    pub fn next_action(&self) -> String {
        let resume = format!("thegn release train --resume {}", self.tag);
        match self.next_stage() {
            None => format!("{} is released; nothing left to do", self.tag),
            Some(Stage::Gate) => format!(
                "gate is the first unavailable stage; candidate tree {} is recorded",
                self.tree.as_deref().unwrap_or("<unknown>")
            ),
            Some(stage) if stage.needs_publish() && !self.publish => {
                format!("{resume} (stage {stage} is skipped without --publish)")
            }
            Some(stage) => format!("{resume} (next stage: {stage})"),
        }
    }

    /// The stable `release status --json` document.
    pub fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "schema": self.schema,
            "tag": self.tag,
            "version": self.version,
            "branch": self.branch,
            "target": self.target,
            "stage": self.last_stage().map(Stage::as_str),
            "next": self.next_stage().map(Stage::as_str),
            "next_action": self.next_action(),
            "completed": self
                .completed
                .iter()
                .map(|r| serde_json::json!({
                    "stage": r.stage.as_str(),
                    "outcome": r.outcome,
                    "at": r.at,
                }))
                .collect::<Vec<_>>(),
            "tree": self.tree,
            "main_at_cut": self.main_at_cut,
            "branch_sha": self.branch_sha,
            "gate": self.gate.as_ref().map(|g| serde_json::json!({
                "tree": g.tree,
                "main": g.main,
                "passed": g.passed,
                "source": g.source,
            })),
            "publish": self.publish,
            "tap": self.tap,
        })
    }

    /// The human `release status` text.
    pub fn status_text(&self) -> String {
        let stage = self.last_stage().map_or("none", Stage::as_str);
        let next = self.next_stage().map_or("done", Stage::as_str);
        format!(
            "{tag} ({branch} -> {target})\n  stage: {stage}\n  next:  {next}\n  action: {action}\n",
            tag = self.tag,
            branch = self.branch,
            target = self.target,
            action = self.next_action(),
        )
    }
}

/// What the train refuses, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrainError {
    /// The tag does not match the configured pattern.
    TagNotAllowed { tag: String, pattern: String },
    /// The tag pattern is not a valid regular expression.
    BadPattern(String),
}

impl fmt::Display for TrainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrainError::TagNotAllowed { tag, pattern } => write!(
                f,
                "tag {tag} does not match the release tag pattern `{pattern}`"
            ),
            TrainError::BadPattern(e) => write!(f, "invalid tag pattern: {e}"),
        }
    }
}

impl std::error::Error for TrainError {}

/// Refuse a tag the pattern does not allow.
pub fn check_tag_allowed(tag: &str, pattern: &str) -> Result<(), TrainError> {
    let re = regex::Regex::new(pattern).map_err(|e| TrainError::BadPattern(e.to_string()))?;
    if re.is_match(tag) {
        Ok(())
    } else {
        Err(TrainError::TagNotAllowed {
            tag: tag.to_string(),
            pattern: pattern.to_string(),
        })
    }
}

/// Splice an operator-written notes body into the newly cut changelog
/// section `## [<version>]`, directly under its heading. Refuses when the
/// section is missing or already has a body (so a re-run never doubles it).
pub fn splice_notes(changelog: &str, version: &str, notes: &str) -> Result<String, String> {
    validate_release_notes(notes)?;
    let heading = format!("## [{version}]");
    let lines: Vec<&str> = changelog.split_inclusive('\n').collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with(&heading))
        .ok_or_else(|| format!("CHANGELOG.md has no `{heading}` section"))?;
    let body_has_text = lines[at + 1..]
        .iter()
        .take_while(|l| !l.starts_with("## ") && !(l.starts_with('[') && l.contains("]: ")))
        .any(|l| !l.trim().is_empty());
    if body_has_text {
        return Err(format!(
            "the `{heading}` section already has entries; edit CHANGELOG.md instead of --notes"
        ));
    }
    let eol = if changelog.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut out = String::with_capacity(changelog.len() + notes.len() + 4);
    for l in &lines[..=at] {
        out.push_str(l);
    }
    out.push_str(eol);
    for l in notes.trim().lines() {
        out.push_str(l);
        out.push_str(eol);
    }
    // Keep exactly one blank line before whatever follows.
    let rest: Vec<&str> = lines[at + 1..]
        .iter()
        .copied()
        .skip_while(|l| l.trim().is_empty())
        .collect();
    if !rest.is_empty() {
        out.push_str(eol);
    }
    for l in rest {
        out.push_str(l);
    }
    Ok(out)
}

/// Require release notes to contain at least one lintable Keep a Changelog
/// bullet under a supported category, and reject release headings supplied by
/// the notes file.
pub fn validate_release_notes(notes: &str) -> Result<(), String> {
    let categories = ["Added", "Changed", "Fixed", "Security", "Removed"];
    let mut in_category = false;
    let mut has_entry = false;
    for (line_number, line) in notes.lines().enumerate() {
        let line = line.trim_end();
        if let Some(category) = line.strip_prefix("### ") {
            in_category = categories.contains(&category);
            if !in_category {
                return Err(format!(
                    "release notes line {} has unsupported category `{category}`",
                    line_number + 1
                ));
            }
        } else if line.starts_with("## ") {
            return Err(format!(
                "release notes line {} must not add a release heading",
                line_number + 1
            ));
        } else if let Some(entry) = line.strip_prefix("- ") {
            if !in_category || entry.trim().is_empty() {
                return Err(format!(
                    "release notes line {} must be a non-empty bullet under a category",
                    line_number + 1
                ));
            }
            has_entry = true;
        } else if !line.trim().is_empty() && !in_category {
            return Err(format!(
                "release notes line {} must be under a supported category",
                line_number + 1
            ));
        }
    }
    if !has_entry {
        return Err("release notes must contain at least one categorized bullet".to_string());
    }
    Ok(())
}

/// Runs one stage for [`drive`]. The host implementation talks to git; tests
/// use fakes.
pub trait StageRunner {
    type Error: From<TrainError>;
    fn run(&mut self, stage: Stage, state: &mut TrainState) -> Result<StageOutcome, Self::Error>;
}

/// Drive the train from its next unrecorded stage. After each stage the state
/// is recorded and `persist` is called, so killing the process between any
/// two stages resumes at the first unfinished one. `now` supplies the record
/// time.
pub fn drive<R: StageRunner>(
    state: &mut TrainState,
    runner: &mut R,
    persist: &mut dyn FnMut(&TrainState) -> Result<(), R::Error>,
    now: &dyn Fn() -> String,
) -> Result<(), R::Error> {
    while let Some(stage) = state.next_stage() {
        let outcome = runner.run(stage, state)?;
        state.record(stage, outcome, &now());
        persist(state)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "release_train_tests.rs"]
mod tests;
