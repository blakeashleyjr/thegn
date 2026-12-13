//! The release train: pure state, checks and decisions behind
//! `thegn release train` and `thegn release status`.
//!
//! Everything here is I/O-free. The host owns git, the network and the state
//! file; this module owns what a stage may do given the facts the host read:
//! the stage order and the resume point, the failure classifier and backoff
//! schedule for network-class retries, the tag pattern and tag-move refusal,
//! the land check that binds a gate result to a tree hash, the pre-push
//! environment scrub, the Homebrew formula check, and the release-notes merge.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The default tag pattern: alpha tags only. Anything else needs an explicit
/// pattern, so a beta, rc or stable publish is never the default.
pub const DEFAULT_TAG_PATTERN: &str = r"^v\d+\.\d+\.\d+-alpha\.\d+$";

/// `GIT_SSH_COMMAND` for the push stage. GitHub idles while a relayed
/// pre-push hook runs (about 45 minutes), so the client keeps the session
/// alive for up to two hours of silence.
pub const SSH_KEEPALIVE_COMMAND: &str = "ssh -o ServerAliveInterval=30 -o ServerAliveCountMax=240";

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
    pub merges: Vec<String>,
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
            merges: Vec::new(),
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
            Some(Stage::Gate) if self.gate.is_none() => format!(
                "run the gate on tree {} and record it: {resume} --gate-passed <TREE>",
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
    /// The tag already exists at another commit; the train never moves tags.
    TagMoved {
        tag: String,
        existing: String,
        wanted: String,
    },
    /// No passing gate result is recorded.
    NotGated,
    /// The gate passed on a different tree than the branch has now.
    TreeMismatch { gated: String, branch: String },
    /// The target branch moved since the gate ran.
    MainMoved { gated: String, now: String },
    /// The release branch moved since the gate ran.
    BranchMoved { gated: String, now: String },
    /// The target branch is not an ancestor of the release branch.
    NotFastForward,
    /// A refspec that would force-update a ref.
    ForcedRefspec(String),
    /// The Homebrew formula does not match the release.
    Formula(String),
}

impl fmt::Display for TrainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrainError::TagNotAllowed { tag, pattern } => write!(
                f,
                "tag {tag} does not match the release tag pattern `{pattern}`; only alpha tags are published unless --tag-pattern says otherwise"
            ),
            TrainError::BadPattern(e) => write!(f, "invalid tag pattern: {e}"),
            TrainError::TagMoved {
                tag,
                existing,
                wanted,
            } => write!(
                f,
                "tag {tag} already points at {existing}, not {wanted}; the release train never moves or deletes a tag"
            ),
            TrainError::NotGated => f.write_str(
                "no passing gate result is recorded; land never gates locally (record one with --gate-passed <TREE>)",
            ),
            TrainError::TreeMismatch { gated, branch } => write!(
                f,
                "stamp mismatch: the gate passed on tree {gated} but the branch tree is {branch}; re-run the gate"
            ),
            TrainError::MainMoved { gated, now } => write!(
                f,
                "the target branch moved since the gate ({gated} -> {now}); re-cut and re-gate"
            ),
            TrainError::BranchMoved { gated, now } => write!(
                f,
                "the release branch moved since the gate ({gated} -> {now}); re-run the gate"
            ),
            TrainError::NotFastForward => {
                f.write_str("the target branch is not an ancestor of the release branch; refusing a non-fast-forward land")
            }
            TrainError::ForcedRefspec(r) => {
                write!(f, "refusing the forced refspec `{r}`: the release train never force-pushes")
            }
            TrainError::Formula(why) => write!(f, "Homebrew formula refused: {why}"),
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

/// What the tag stage does given what git already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagAction {
    /// The tag is absent: create it.
    Create,
    /// The tag already points at the wanted commit: nothing to do.
    AlreadyThere,
}

/// Decide the tag stage. `existing` is the commit the tag peels to, if it
/// exists locally or on the remote. Another commit refuses.
pub fn tag_action(
    tag: &str,
    existing: Option<&str>,
    wanted: &str,
) -> Result<TagAction, TrainError> {
    match existing {
        None => Ok(TagAction::Create),
        Some(sha) if sha == wanted => Ok(TagAction::AlreadyThere),
        Some(sha) => Err(TrainError::TagMoved {
            tag: tag.to_string(),
            existing: sha.to_string(),
            wanted: wanted.to_string(),
        }),
    }
}

/// The git facts the land stage read just before acting.
#[derive(Debug, Clone, Copy)]
pub struct LandFacts<'a> {
    /// Tree of the release branch tip now.
    pub branch_tree: &'a str,
    /// Release branch tip now.
    pub branch_now: &'a str,
    /// Target branch tip now.
    pub main_now: &'a str,
    /// Whether the target tip is an ancestor of the release branch tip.
    pub main_is_ancestor: bool,
}

/// What the land stage does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandAction {
    /// Fast-forward the target from `from` to `to` (compare-and-swap).
    FastForward { from: String, to: String },
    /// The target already sits at the release branch tip.
    AlreadyLanded,
}

/// The land check: the same rule as `thegn land` ("land never gates locally;
/// refuses on stamp mismatch"). The gate result must have passed on exactly
/// the branch's current tree, and neither the target nor the branch may have
/// moved since the gate ran.
pub fn check_land(
    gate: Option<&GateResult>,
    facts: LandFacts<'_>,
) -> Result<LandAction, TrainError> {
    let gate = gate.filter(|g| g.passed).ok_or(TrainError::NotGated)?;
    if gate.tree != facts.branch_tree {
        return Err(TrainError::TreeMismatch {
            gated: gate.tree.clone(),
            branch: facts.branch_tree.to_string(),
        });
    }
    if gate.branch != facts.branch_now {
        return Err(TrainError::BranchMoved {
            gated: gate.branch.clone(),
            now: facts.branch_now.to_string(),
        });
    }
    if facts.main_now == facts.branch_now {
        return Ok(LandAction::AlreadyLanded);
    }
    if gate.main != facts.main_now {
        return Err(TrainError::MainMoved {
            gated: gate.main.clone(),
            now: facts.main_now.to_string(),
        });
    }
    if !facts.main_is_ancestor {
        return Err(TrainError::NotFastForward);
    }
    Ok(LandAction::FastForward {
        from: facts.main_now.to_string(),
        to: facts.branch_now.to_string(),
    })
}

/// Whether a failure is worth retrying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// A transient network failure: retry with backoff.
    Network,
    /// Anything else: stop at once.
    Fatal,
}

/// Markers of network-class failures (lowercase). Matches what `relretry.sh`
/// retried on: timeouts, EOF, TLS, "unable to access", connection resets.
const NETWORK_MARKERS: &[&str] = &[
    "timed out",
    "timeout",
    "eof",
    "tls",
    "ssl_",
    "gnutls",
    "unable to access",
    "connection reset",
    "connection closed",
    "connection refused",
    "connection timed",
    "broken pipe",
    "too slow",
    "could not resolve host",
    "remote end hung up unexpectedly",
    "network is unreachable",
];

/// Classify a failed command's output.
pub fn classify_failure(output: &str) -> FailureClass {
    let lower = output.to_ascii_lowercase();
    if NETWORK_MARKERS.iter().any(|m| lower.contains(m)) {
        FailureClass::Network
    } else {
        FailureClass::Fatal
    }
}

/// Bounded exponential backoff for network-class failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Most attempts, the first included.
    pub max_attempts: u32,
    /// Delay before the second attempt.
    pub base: Duration,
    /// Longest single delay.
    pub cap: Duration,
    /// Longest total time spent waiting between attempts.
    pub total: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 6,
            base: Duration::from_secs(15),
            cap: Duration::from_secs(300),
            total: Duration::from_secs(1800),
        }
    }
}

impl RetryPolicy {
    /// The delay before attempt `attempt` (2-based; attempt 1 has none).
    pub fn delay_before(&self, attempt: u32) -> Duration {
        if attempt <= 1 {
            return Duration::ZERO;
        }
        let factor = 1u32.checked_shl(attempt - 2).unwrap_or(u32::MAX);
        self.base.saturating_mul(factor).min(self.cap)
    }
}

/// Why [`retry`] gave up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryFailure {
    pub attempts: u32,
    pub class: FailureClass,
    pub last_error: String,
}

impl fmt::Display for RetryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.class {
            FailureClass::Network => "network failure, retries exhausted",
            FailureClass::Fatal => "not a network failure, not retried",
        };
        write!(
            f,
            "{kind} after {} attempt(s): {}",
            self.attempts, self.last_error
        )
    }
}

impl std::error::Error for RetryFailure {}

/// Run `op` until it succeeds, retrying only network-class failures within
/// the policy's attempt and total-wait bounds. `sleep` is injected so the
/// caller decides how to wait (and tests do not).
pub fn retry<T>(
    policy: &RetryPolicy,
    sleep: &mut dyn FnMut(Duration),
    mut op: impl FnMut(u32) -> Result<T, String>,
) -> Result<T, RetryFailure> {
    let mut waited = Duration::ZERO;
    let mut attempt = 1;
    loop {
        match op(attempt) {
            Ok(v) => return Ok(v),
            Err(error) => {
                let class = classify_failure(&error);
                let delay = policy.delay_before(attempt + 1);
                let out_of_budget =
                    attempt >= policy.max_attempts || waited.saturating_add(delay) > policy.total;
                if class == FailureClass::Fatal || out_of_budget {
                    return Err(RetryFailure {
                        attempts: attempt,
                        class,
                        last_error: error,
                    });
                }
                sleep(delay);
                waited += delay;
                attempt += 1;
            }
        }
    }
}

/// The environment variables to remove before a push so relayed pre-push
/// hooks never inherit an instance's dev overrides (the `push-clean.sh`
/// incident: a config test failed under a leaked `THEGN_CONFIG_DIR`).
pub fn push_env_removals<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = names
        .into_iter()
        .map(|n| n.as_ref().to_string())
        .filter(|n| n.starts_with("THEGN_"))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The `git` arguments for a push. There is no force path: a refspec that
/// starts with `+` or a ref that names a deletion refuses.
pub fn push_args(
    remote: &str,
    refspecs: &[&str],
    hooks_path: Option<&str>,
) -> Result<Vec<String>, TrainError> {
    let mut args = Vec::new();
    if let Some(path) = hooks_path {
        args.push("-c".to_string());
        args.push(format!("core.hooksPath={path}"));
    }
    args.push("push".to_string());
    args.push("--porcelain".to_string());
    args.push(remote.to_string());
    for spec in refspecs {
        if spec.starts_with('+') || spec.starts_with(':') || spec.starts_with('-') {
            return Err(TrainError::ForcedRefspec((*spec).to_string()));
        }
        args.push((*spec).to_string());
    }
    Ok(args)
}

/// Check a Homebrew formula against the release before it is written to the
/// tap. Fails closed: the version line must name exactly `version`, and every
/// `url` must be a darwin archive named `thegn-v<version>-<target>.tar.gz`
/// under the `v<version>` release, with a 64-hex `sha256` for each.
pub fn check_formula(text: &str, version: &str) -> Result<(), TrainError> {
    let version = version.strip_prefix('v').unwrap_or(version);
    let quoted = |line: &str, key: &str| -> Option<String> {
        let rest = line.trim().strip_prefix(key)?.trim();
        let rest = rest.strip_prefix('"')?;
        Some(rest.split('"').next()?.to_string())
    };
    let versions: Vec<String> = text.lines().filter_map(|l| quoted(l, "version ")).collect();
    match versions.as_slice() {
        [v] if v == version => {}
        [v] => {
            return Err(TrainError::Formula(format!(
                "version is {v}, expected {version}"
            )));
        }
        [] => return Err(TrainError::Formula("no version line".to_string())),
        _ => {
            return Err(TrainError::Formula(
                "more than one version line".to_string(),
            ));
        }
    }
    let urls: Vec<String> = text.lines().filter_map(|l| quoted(l, "url ")).collect();
    if urls.is_empty() {
        return Err(TrainError::Formula("no archive url".to_string()));
    }
    let shas: Vec<String> = text.lines().filter_map(|l| quoted(l, "sha256 ")).collect();
    if shas.len() != urls.len()
        || shas
            .iter()
            .any(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(TrainError::Formula(
            "every archive url needs one 64-hex sha256".to_string(),
        ));
    }
    let mut darwin = 0;
    for url in &urls {
        let (dir, file) = url
            .rsplit_once('/')
            .ok_or_else(|| TrainError::Formula(format!("malformed url {url}")))?;
        if !dir.ends_with(&format!("/download/v{version}")) {
            return Err(TrainError::Formula(format!(
                "url {url} is not under the v{version} release"
            )));
        }
        let target = file
            .strip_prefix(&format!("thegn-v{version}-"))
            .and_then(|rest| rest.strip_suffix(".tar.gz"))
            .ok_or_else(|| {
                TrainError::Formula(format!(
                    "archive {file} is not thegn-v{version}-<target>.tar.gz"
                ))
            })?;
        if !target.ends_with("-apple-darwin") {
            return Err(TrainError::Formula(format!(
                "archive {file} is not a darwin archive"
            )));
        }
        darwin += 1;
    }
    if darwin == 0 {
        return Err(TrainError::Formula("no darwin archive".to_string()));
    }
    Ok(())
}

/// Merge every CHANGELOG release section newer than `last_published` (a
/// version without the leading `v`) into one notes body, grouped by `###`
/// category in first-seen order. Sections are read top-down until the heading
/// of `last_published`; `## [Unreleased]` is skipped.
pub fn merge_notes(changelog: &str, last_published: Option<&str>) -> String {
    let mut categories: Vec<(String, Vec<String>)> = Vec::new();
    let mut in_release = false;
    let mut current: Option<usize> = None;
    for line in changelog.lines() {
        if let Some(rest) = line.strip_prefix("## [") {
            let name = rest.split(']').next().unwrap_or_default();
            if Some(name) == last_published {
                break;
            }
            in_release = name != "Unreleased";
            current = None;
            continue;
        }
        if !in_release {
            continue;
        }
        if let Some(cat) = line.strip_prefix("### ") {
            let cat = cat.trim().to_string();
            let idx = categories
                .iter()
                .position(|(c, _)| *c == cat)
                .unwrap_or_else(|| {
                    categories.push((cat, Vec::new()));
                    categories.len() - 1
                });
            current = Some(idx);
            continue;
        }
        if line.starts_with('[') && line.contains("]: ") {
            // Link footer.
            continue;
        }
        if let Some(idx) = current
            && !line.trim().is_empty()
        {
            categories[idx].1.push(line.to_string());
        }
    }
    let mut out = String::new();
    for (cat, lines) in categories {
        if lines.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("### ");
        out.push_str(&cat);
        out.push_str("\n\n");
        for l in lines {
            out.push_str(&l);
            out.push('\n');
        }
    }
    out
}

/// Splice an operator-written notes body into the newly cut changelog
/// section `## [<version>]`, directly under its heading. Refuses when the
/// section is missing or already has a body (so a re-run never doubles it).
pub fn splice_notes(changelog: &str, version: &str, notes: &str) -> Result<String, String> {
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
