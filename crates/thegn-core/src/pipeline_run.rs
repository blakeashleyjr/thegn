//! Pipeline run policy — the **mechanism** half of the agent pipeline: the
//! pure functions a supervisor's dispatch, verification and wake steps are
//! built from.
//!
//! This module renders **no judgment**. It decides _whether a claim is true_
//! (the artifact is committed, the row is waitable, the settings file is
//! mergeable) — never _what to do about it_. That is the doctrine
//! [`crate::config_pipeline`] states as "structure, not judgment", applied to
//! the runtime side: nothing here advances a stage, moves `next` forward, or
//! fires a timeout. Deciding what to dispatch, whether a verified result is
//! good, and what to do next stays the supervising agent's.
//!
//! Everything here is **pure**: no I/O, no subprocess, no filesystem, no tokio,
//! and no [`crate::db::Db`]. Facts about git and the filesystem are gathered by
//! the host (which owns the worktree) and passed in as plain data. That keeps
//! thegn-core substrate-free and its 95% line-coverage gate satisfiable, and it
//! makes every rule below a table-testable function.

/// The tracker key with its `<provider>:` prefix stripped.
///
/// This is used for user-facing tracker-number displays. Artifact paths use
/// `artifact_issue_key` so provider identity is retained there.
pub fn issue_key(issue_id: &str) -> String {
    let raw = crate::pipeline_identity::split_issue_id(issue_id).1;
    sanitize(raw, "issue")
}

fn artifact_issue_key(issue_id: &str) -> String {
    let identity = crate::pipeline_identity::canonical_issue_id(issue_id)
        .unwrap_or_else(|_| issue_id.trim().to_string());
    let mut key = String::with_capacity(identity.len());
    for byte in identity.bytes() {
        if byte.is_ascii_alphanumeric() {
            key.push(char::from(byte));
        } else {
            key.push_str(&format!("~{byte:02X}"));
        }
    }
    if key.is_empty() {
        "issue".to_string()
    } else {
        key
    }
}

/// `.thegn/pipeline/<ISSUE>/<stage>/<row>.md` — the per-issue handoff path.
///
/// `<ISSUE>` encodes every non-alphanumeric byte of the canonical issue id so
/// distinct identities remain distinct path components. `<stage>` is
/// whitelist-sanitized to `[A-Za-z0-9._-]` (everything else maps to `-`,
/// runs of `-` collapse, leading/trailing `-`/`.` are trimmed, and an empty
/// result becomes `stage`). The row id disambiguates parallel workers.
///
/// **This is a security boundary, not cosmetics.** The result is joined under
/// a worktree path and written to, and a tracker id is attacker-adjacent data
/// (an id from a misconfigured provider is cheap to defend). No `/`, `\`,
/// control character or non-ASCII byte survives the issue encoding, so the path
/// stays inside `.thegn/pipeline/`; a bare `..` becomes `~2E~2E` and cannot be
/// interpreted as a traversal component.
pub fn artifact_path(issue_id: &str, stage: &str, row_id: i64) -> String {
    format!(
        ".thegn/pipeline/{}/{}/{}.md",
        artifact_issue_key(issue_id),
        sanitize(stage, "stage"),
        row_id
    )
}

/// Whether a recorded handoff path is the new canonical path or the historical
/// provider-stripped path kept by pre-v119 roster rows.
pub fn artifact_path_matches(issue_id: &str, stage: &str, row_id: i64, path: &str) -> bool {
    let legacy_issue = crate::pipeline_identity::split_issue_id(issue_id).1;
    path == artifact_path(issue_id, stage, row_id)
        || path
            == format!(
                ".thegn/pipeline/{}/{}/{}.md",
                sanitize(legacy_issue, "issue"),
                sanitize(stage, "stage"),
                row_id
            )
}

/// Whitelist-sanitize one path component: keep `[A-Za-z0-9._-]`, map every
/// other character (including `/`, `\`, whitespace, control chars, non-ASCII)
/// to `-`, collapse runs of `-`, trim leading/trailing `-` and `.`. An empty
/// result becomes `fallback`.
fn sanitize(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['-', '.']);
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// The filesystem/git facts about one row's artifact, gathered by the host
/// (which owns the worktree) and passed to [`verify_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyFacts {
    /// The row's pipeline stage, if any. Artifact absence is only ungated for
    /// stage-less plain dispatches; pipeline rows can be awaiting publication.
    pub stage: Option<String>,
    /// The row's `artifact_path` column.
    pub artifact: Option<String>,
    /// Whether the stored artifact belongs to this pipeline row.
    pub artifact_identity: ArtifactIdentity,
    /// The artifact is a zero-byte regular file.
    pub artifact_empty: bool,
    /// Bounded content classification; `NotRead` unless this is a pipeline
    /// row whose artifact exists.
    pub artifact_content: ArtifactContent,
    /// The file exists under the worktree.
    pub exists: bool,
    /// The file is committed in `HEAD` and unchanged at this path.
    pub tracked: bool,
    /// A Git probe needed to determine whether the artifact is committed
    /// failed, so `tracked == false` is not a confirmed negative.
    pub artifact_probe_unknown: bool,
    /// HEAD or artifact bytes changed, or a closing observation could not
    /// confirm the snapshot collected by this verification.
    pub artifact_snapshot_moved: bool,
    /// The worktree has uncommitted changes.
    pub dirty: bool,
    /// Typed observation of the complete worktree status probe. `None` means
    /// no status probe was needed (plain dispatch without an artifact).
    pub worktree_state: Option<WorktreeState>,
    /// The row's `report` column is Some and non-empty after trimming.
    /// A dispatch with an `artifact_path` set must also file a report;
    /// the gated rule in [`verify_report`] names `dispatch report` as the
    /// fix.
    pub report_present: bool,
    /// Typed result parsed once from the row report.
    pub report_verdict: crate::pipeline_report::Verdict,
    /// The report does not make an unsupported PASS claim. Non-PASS reports
    /// satisfy this automatically; PASS requires meaningful gate evidence.
    pub report_gate_valid: bool,
    /// Relationship between the filed report's HEAD and the current artifact.
    pub report_commit_binding: ReportCommitBinding,
}

/// Identity of a stored artifact path relative to its pipeline row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactIdentity {
    /// Stage-less dispatches retain their plain-dispatch behavior.
    NotPipeline,
    /// The path is the canonical handoff for this issue, stage, and row.
    Canonical,
    /// The path names a different file than this row's canonical handoff.
    Mismatch { expected: String },
}

/// Bounds shared with the dispatch CLI's chunk-file reader.
pub const ARTIFACT_MAX_BYTES: u64 = 1024 * 1024;
/// Maximum number of lines accepted in a pipeline handoff.
pub const ARTIFACT_MAX_LINES: usize = 8192;

/// Bounded classification of a pipeline artifact's contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactContent {
    /// No pipeline artifact was read, or the artifact does not exist.
    NotRead,
    /// The artifact is within bounds and contains permitted text.
    Valid,
    /// The artifact exceeds the byte bound.
    TooLarge,
    /// The artifact exceeds the line bound.
    TooManyLines,
    /// The artifact contains a NUL byte.
    Binary,
    /// The artifact is not valid UTF-8.
    InvalidUtf8,
    /// The artifact contains a C0/C1 control or bidi embedding, override, or isolate; `at` is the character index.
    Control { at: usize },
    /// The bounded open or read failed.
    Unreadable,
    /// The artifact contains a known credential format; `kind` names the shape, never the value.
    Sensitive { kind: &'static str },
}

/// Classify bounded artifact bytes without performing I/O.
pub fn classify_artifact_bytes(bytes: &[u8], over_limit: bool) -> ArtifactContent {
    if over_limit {
        return ArtifactContent::TooLarge;
    }
    if bytes.contains(&0) {
        return ArtifactContent::Binary;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ArtifactContent::InvalidUtf8;
    };
    let lines = text.bytes().filter(|byte| *byte == b'\n').count()
        + usize::from(!text.is_empty() && !text.ends_with('\n'));
    if lines > ARTIFACT_MAX_LINES {
        return ArtifactContent::TooManyLines;
    }
    for (at, character) in text.chars().enumerate() {
        if (character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
            || matches!(character as u32, 0x202A..=0x202E | 0x2066..=0x2069)
        {
            return ArtifactContent::Control { at };
        }
    }
    if let Some(kind) = crate::ci_log::contains_known_credential(text) {
        return ArtifactContent::Sensitive { kind };
    }
    ArtifactContent::Valid
}

/// Result of observing `git status --porcelain` for an artifact-bearing row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeState {
    Clean,
    Dirty,
    Unknown,
}

/// Wake-time interpretation of a vanished worker's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffOutcome {
    VerifiedHandoff,
    UnverifiedCandidate,
    Absent,
    InfrastructureUnknown,
}

impl HandoffOutcome {
    pub const fn handoff_present(self) -> bool {
        matches!(self, Self::VerifiedHandoff)
    }
}

/// The verdict for one run-completion claim, plus the reasons a caller can
/// print verbatim on refusal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VerifyReport {
    /// Whether `set-status done` may proceed.
    pub ok: bool,
    pub artifact: Option<String>,
    pub exists: bool,
    pub tracked: bool,
    pub dirty: bool,
    /// Typed status result; absent only when a plain dispatch skipped Git.
    pub worktree_state: Option<WorktreeState>,
    pub report_present: bool,
    pub report_gate_valid: bool,
    /// Whether the filed report still describes the current artifact commit.
    pub report_commit_binding: ReportCommitBinding,
    /// Only the things that make `ok` false — a caller prints this verbatim
    /// on refusal. `dirty` is deliberately *not* here: it never blocks.
    pub reasons: Vec<String>,
    /// Typed twin of `reasons`: same length, same order, one kind per reason.
    pub refusals: Vec<VerifyRefusal>,
    /// Non-blocking diagnostics about facts that could not be observed.
    pub warnings: Vec<String>,
}

/// Relationship between the report's recorded HEAD and the current artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportCommitBinding {
    Unbound,
    Bound,
    Stale,
    Unknown,
}

/// Stable snake_case kind of one verification refusal, parallel to the prose
/// in [`VerifyReport::reasons`] so supervisors need not string-match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyRefusal {
    UnpublishedReservation,
    WrongIdentity,
    Empty,
    TooLarge,
    TooManyLines,
    Binary,
    InvalidUtf8,
    ControlChars,
    Sensitive,
    Unreadable,
    WorktreeUnknown,
    Absent,
    Uncommitted,
    ReportMissing,
    GateUnproven,
    VerdictNotPass,
    ReportStale,
    ReportBindingUnknown,
    TrustedGateUnproven,
}

/// Classify whether a report filed at `report_head` still describes `head`.
/// Missing report binding is a legacy row; missing Git facts are uncertainty.
pub fn report_commit_binding(
    report_head: Option<&str>,
    head: Option<&str>,
    is_ancestor: Option<bool>,
    artifact_unchanged: Option<bool>,
) -> ReportCommitBinding {
    if report_head.is_none() {
        return ReportCommitBinding::Unbound;
    }
    if is_ancestor == Some(false) || artifact_unchanged == Some(false) {
        return ReportCommitBinding::Stale;
    }
    if head.is_none() || is_ancestor.is_none() || artifact_unchanged.is_none() {
        return ReportCommitBinding::Unknown;
    }
    ReportCommitBinding::Bound
}

/// The run-completion verdict for one roster row.
///
/// Rules, and why:
///
/// - `artifact == None && stage == None` ⇒ plain dispatch, `ok`.
/// - `artifact == None && stage != None` ⇒ unpublished pipeline reservation,
///   refused until its handoff path is assigned (or an operator forces done).
/// - Otherwise `ok` requires `exists && tracked && report_present`, an explicit
///   PASS, successful gate evidence, and a current report/artifact commit
///   binding when one is recorded. Each failed condition has a reason. The
///   tracked check is what catches the real pilot failure ("session
///   exit ≠ done": the worker wrote the file and never committed it) — git is
///   the source of truth, so an uncommitted artifact is not a handoff yet. The
///   report check gates on the worker filing a handoff summary via `thegn
///   dispatch report` — a row with an artifact set must also deliver a report.
///   The worktree status must also be observable for artifact-bearing rows; an
///   unknown status refuses completion until verification is retried or
///   explicitly overridden with `--force`. A plain dispatch without an
///   artifact does not require a worktree observation.
/// - A dirty worktree is **reported, never blocking**: it is legitimate
///   mid-review, and the tracked check already holds the line. An unknown
///   worktree status does block artifact-bearing completion because cleanliness
///   could not be established.
pub fn verify_report(f: &VerifyFacts) -> VerifyReport {
    let Some(a) = &f.artifact else {
        let reasons = if f.stage.is_some() {
            vec!["pipeline row has no artifact path; its handoff is not published (publish the session artifact; its path is assigned)".into()]
        } else {
            Vec::new()
        };
        let refusals = if reasons.is_empty() {
            Vec::new()
        } else {
            vec![VerifyRefusal::UnpublishedReservation]
        };
        return VerifyReport {
            ok: reasons.is_empty(),
            artifact: None,
            exists: f.exists,
            tracked: f.tracked,
            dirty: f.dirty,
            worktree_state: f.worktree_state.clone(),
            report_present: f.report_present,
            report_gate_valid: f.report_gate_valid,
            report_commit_binding: f.report_commit_binding,
            reasons,
            refusals,
            warnings: Vec::new(),
        };
    };
    let mut reasons = Vec::new();
    let mut kinds = Vec::new();
    let mut warnings = Vec::new();
    if f.stage.is_some()
        && let ArtifactIdentity::Mismatch { expected } = &f.artifact_identity
    {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::WrongIdentity,
            format!(
                "artifact {a:?} is not this row's handoff; a pipeline row's handoff is {expected:?}"
            ),
        );
    }
    if f.stage.is_some() && f.artifact_empty && f.exists {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::Empty,
            format!("artifact {a:?} is empty"),
        );
    }
    if f.stage.is_some() && f.exists {
        let content_reason = match f.artifact_content {
            ArtifactContent::NotRead | ArtifactContent::Valid => None,
            ArtifactContent::TooLarge => Some((
                VerifyRefusal::TooLarge,
                format!("artifact {a:?} is larger than {ARTIFACT_MAX_BYTES} bytes"),
            )),
            ArtifactContent::TooManyLines => Some((
                VerifyRefusal::TooManyLines,
                format!("artifact {a:?} has more than {ARTIFACT_MAX_LINES} lines"),
            )),
            ArtifactContent::Binary => Some((
                VerifyRefusal::Binary,
                format!("artifact {a:?} is binary (contains NUL)"),
            )),
            ArtifactContent::InvalidUtf8 => Some((
                VerifyRefusal::InvalidUtf8,
                format!("artifact {a:?} is not valid UTF-8"),
            )),
            ArtifactContent::Control { at } => Some((
                VerifyRefusal::ControlChars,
                format!(
                    "artifact {a:?} contains a terminal control or bidi override at character {at}"
                ),
            )),
            ArtifactContent::Unreadable => Some((
                VerifyRefusal::Unreadable,
                format!("could not read artifact {a:?}; retry verification"),
            )),
            ArtifactContent::Sensitive { kind } => Some((
                VerifyRefusal::Sensitive,
                format!(
                    "artifact {a:?} appears to contain a credential ({kind}); remove it, commit, and re-file the handoff"
                ),
            )),
        };
        if let Some((kind, reason)) = content_reason {
            refuse(&mut reasons, &mut kinds, kind, reason);
        }
    }
    if f.worktree_state == Some(WorktreeState::Unknown)
        || f.artifact_probe_unknown
        || f.artifact_snapshot_moved
    {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::WorktreeUnknown,
            "verification snapshot moved or could not be observed (HEAD, the artifact or `git status --porcelain` changed or could not be read while verifying); retry verification"
                .into(),
        );
    }
    let plain_relative = !a.is_empty()
        && std::path::Path::new(a)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)));
    if !plain_relative {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::Absent,
            format!(
                "artifact path must be relative to the worktree and stay inside it (got {a:?})"
            ),
        );
    } else if !f.exists && !f.artifact_snapshot_moved {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::Absent,
            format!("artifact {a:?} does not exist under the worktree"),
        );
    } else if !f.tracked && !f.artifact_probe_unknown && !f.artifact_snapshot_moved {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::Uncommitted,
            format!("artifact {a:?} exists but is not committed and clean in HEAD — commit it"),
        );
    }
    if !f.report_present {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::ReportMissing,
            format!(
                "row has artifact {a:?} but no report — file one with `thegn dispatch report <id>`"
            ),
        );
    }
    if f.report_present && !f.report_gate_valid {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::GateUnproven,
            "row claims PASS but cites no successful gate result — update it with `thegn dispatch report <id>`"
                .into(),
        );
    }
    if f.report_present && f.report_verdict != crate::pipeline_report::Verdict::Pass {
        refuse(
            &mut reasons,
            &mut kinds,
            VerifyRefusal::VerdictNotPass,
            format!(
                "report verdict is {} — a Lead must review the committed artifact and decide whether to close it",
                f.report_verdict
            ),
        );
    }
    if f.report_present {
        match f.report_commit_binding {
            ReportCommitBinding::Stale => refuse(
                &mut reasons,
                &mut kinds,
                VerifyRefusal::ReportStale,
                "report is bound to an older or changed artifact commit — file a fresh report at the current HEAD".into(),
            ),
            ReportCommitBinding::Unknown => refuse(
                &mut reasons,
                &mut kinds,
                VerifyRefusal::ReportBindingUnknown,
                "could not verify the report's commit binding — retry verification before completion".into(),
            ),
            ReportCommitBinding::Unbound => warnings.push(
                "report has no recorded HEAD binding (legacy row); commit binding was not verified".into(),
            ),
            ReportCommitBinding::Bound => {}
        }
    }
    VerifyReport {
        ok: reasons.is_empty(),
        artifact: f.artifact.clone(),
        exists: f.exists,
        tracked: f.tracked,
        dirty: f.dirty,
        worktree_state: f.worktree_state.clone(),
        report_present: f.report_present,
        report_gate_valid: f.report_gate_valid,
        report_commit_binding: f.report_commit_binding,
        reasons,
        refusals: kinds,
        warnings,
    }
}

/// Record one refusal as its prose reason and its typed kind, keeping
/// `reasons` and `refusals` parallel.
fn refuse(
    reasons: &mut Vec<String>,
    kinds: &mut Vec<VerifyRefusal>,
    kind: VerifyRefusal,
    text: String,
) {
    reasons.push(text);
    kinds.push(kind);
}

/// A row typed `stage` or `legacy_held` must keep its pipeline identity: a stage
/// row that lost its stage name or artifact path can never fall back to the
/// plain-dispatch (ungated) class. `None` kind (pre-v110 or unclassified) and
/// `plain` never refuse here; an unrecognised kind fails closed. Returns the refusal reason.
pub fn typed_kind_refusal(
    kind: Option<&str>,
    stage: Option<&str>,
    artifact: Option<&str>,
) -> Option<String> {
    let blank = |v: Option<&str>| v.is_none_or(|s| s.trim().is_empty());
    match kind {
        None | Some("plain") => None,
        Some(k @ ("stage" | "legacy_held")) if blank(stage) || blank(artifact) => Some(format!(
            "typed pipeline row ({k}) has no stage or artifact path; it cannot be completed as a plain dispatch (record it with `--force --why '<reason>'`)"
        )),
        Some("stage" | "legacy_held") => None,
        Some(other) => Some(format!(
            "unknown dispatch kind {other:?}; it cannot be completed as a plain dispatch (record it with `--force --why '<reason>'`)"
        )),
    }
}

/// The typed trust class a row with this stage/artifact pair belongs to (shared
/// with the v110 migration's backfill): a non-blank stage with a non-blank
/// artifact is "stage"; a non-blank stage with a blank artifact is
/// "legacy_held" (never plain); no stage is "plain".
pub fn classify_dispatch_kind(stage: Option<&str>, artifact: Option<&str>) -> &'static str {
    let blank = |v: Option<&str>| v.is_none_or(|s| s.trim().is_empty());
    if blank(stage) {
        "plain"
    } else if blank(artifact) {
        "legacy_held"
    } else {
        "stage"
    }
}

/// One row a wake step can wait on: its roster id, the daemon session whose
/// exit is the thing waited for, and the stage/issue context a wake message
/// needs to say what woke and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WaitTarget {
    pub id: i64,
    pub session_id: String,
    pub stage: Option<String>,
    pub issue_id: String,
}

/// Why a wait request has nothing (or nothing specific) to wait on.
/// Displayed in operator language; the host bails with these verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitSelectError {
    /// An explicit row id named a row the roster does not have.
    NoSuchRow(i64),
    /// An explicit row id named a row whose status is not waitable.
    NotActive(i64, &'static str),
    /// An explicit row id named a waitable row that has no session.
    NoSession(i64),
    /// The `--any` form found no waitable row with a live session.
    NoneActive,
}

impl std::fmt::Display for WaitSelectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitSelectError::NoSuchRow(id) => {
                write!(
                    f,
                    "roster row {id} does not exist (see `thegn dispatch list`)"
                )
            }
            WaitSelectError::NotActive(id, status) => write!(
                f,
                "roster row {id} is {status:?}, not spawning/running — only a live \
                 worker can be waited on"
            ),
            WaitSelectError::NoSession(id) => write!(
                f,
                "roster row {id} has no session to wait on (it was not opened through \
                 `thegn session open`)"
            ),
            WaitSelectError::NoneActive => write!(
                f,
                "no spawning or running roster row carries a live session — nothing to wait on"
            ),
        }
    }
}

impl std::error::Error for WaitSelectError {}

/// What a roster row's status plus its recorded exit actually say about it.
///
/// `status` alone cannot answer "is there a worker here?", and that gap is the
/// whole shape of the 2026-08-29 runaway: `running` covered both a live worker
/// and a worker that exited hours ago into a row nobody closed. A supervisor
/// filling slots from live sessions saw the latter as free capacity and
/// dispatched again, 121 times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLiveness {
    /// Occupies a slot and its worker has not been recorded as exited.
    Live,
    /// Occupies a slot, but the worker exited — nobody closed the row. This is
    /// the state that must never be counted as free capacity *or* as a live
    /// worker: it needs a supervisor decision (verify → done, or failed).
    ExitedUnverified {
        /// The worker's exit code, when it was reaped.
        exit_code: Option<i64>,
        /// Milliseconds since the exit was stamped, when known.
        since_ms: Option<i64>,
    },
    /// The row is waiting on a human or an open pull request. It remains
    /// active for duplicate/redispatch protection, but frees its worker slot.
    Parked,
    /// Reached a terminal status — done / failed / abandoned / merged.
    Closed,
}

impl RowLiveness {
    /// Whether this row still needs a supervisor decision before its slot is
    /// genuinely free. True for [`Self::Live`] and
    /// [`Self::ExitedUnverified`] — the point being that an exited row does
    /// **not** free a slot merely by having exited. Parked rows are active for
    /// duplicate protection, but their worker slot is free.
    pub fn occupies_slot(self) -> bool {
        matches!(self, Self::Live | Self::ExitedUnverified { .. })
    }

    /// A short operator-facing token for the CLI table.
    pub fn token(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::ExitedUnverified { .. } => "exited-unverified",
            Self::Parked => "parked",
            Self::Closed => "closed",
        }
    }
}

/// Classify one row. Pure: the exit stamp lives on the row (schema v63), so
/// this needs neither the daemon nor a process table.
///
/// `now_ms` is used only to age the exit; pass the caller's clock so the
/// decision stays testable.
pub fn row_liveness(row: &crate::issue::AgentDispatch, now_ms: i64) -> RowLiveness {
    if !row.status.is_active() {
        return RowLiveness::Closed;
    }
    if !row.status.holds_slot() {
        return RowLiveness::Parked;
    }
    // An exit stamp is the only positive evidence that the worker is gone. Its
    // ABSENCE means "unknown", never "exited" — a row from before v63, or one
    // whose host is unknown, must not be reported as finished. A run whose
    // daemon died gets its stamp from the next daemon
    // (`Db::reconcile_dispatch_epochs`).
    match (row.exit_code, row.exited_at_ms) {
        (None, None) => RowLiveness::Live,
        (exit_code, exited_at_ms) => RowLiveness::ExitedUnverified {
            exit_code,
            since_ms: exited_at_ms.map(|t| now_ms.saturating_sub(t)),
        },
    }
}

/// Select the rows a wake step (`dispatch wait`) can wait on.
///
/// - `Some(id)`: the row must exist, be waitable, and carry a non-empty
///   `session_id` — each miss is its own error variant so the message can name
///   the row and the reason.
/// - `None` (the `--any` case): every waitable row with a non-empty
///   `session_id`, in roster order. An empty selection is
///   [`WaitSelectError::NoneActive`].
///
/// **Waitable = `Spawning | Running` — deliberately narrower than
/// `AgentDispatchStatus::is_active`.** `Queued` has no session yet (it is a
/// row a supervisor re-drives, not a live worker), and `WaitingHuman`/`PrOpen`
/// are rows whose worker already finished: they are grouped under `is_active`
/// because that answers a different question — "don't re-dispatch this" — not
/// "is a process live to wait for". Including them would make `--any` return
/// instantly and forever, starving the real wait behind a parked row.
pub fn wait_candidates(
    rows: &[crate::issue::AgentDispatch],
    row: Option<i64>,
) -> Result<Vec<WaitTarget>, WaitSelectError> {
    let waitable = |s: crate::issue::AgentDispatchStatus| {
        matches!(
            s,
            crate::issue::AgentDispatchStatus::Spawning
                | crate::issue::AgentDispatchStatus::Running
        )
    };
    let target = |r: &crate::issue::AgentDispatch| WaitTarget {
        id: r.id,
        session_id: r.session_id.clone().unwrap_or_default(),
        stage: r.stage.clone(),
        issue_id: r.issue_id.clone(),
    };
    match row {
        Some(id) => {
            let r = rows
                .iter()
                .find(|r| r.id == id)
                .ok_or(WaitSelectError::NoSuchRow(id))?;
            if !waitable(r.status) {
                return Err(WaitSelectError::NotActive(id, r.status.as_str()));
            }
            let sid = r.session_id.as_deref().unwrap_or_default();
            if sid.trim().is_empty() {
                return Err(WaitSelectError::NoSession(id));
            }
            Ok(vec![target(r)])
        }
        None => {
            let got: Vec<WaitTarget> = rows
                .iter()
                .filter(|r| {
                    waitable(r.status)
                        && r.session_id
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                })
                .map(target)
                .collect();
            if got.is_empty() {
                Err(WaitSelectError::NoneActive)
            } else {
                Ok(got)
            }
        }
    }
}

/// One row of a join (`dispatch wait --rows … --all`): either a live worker
/// whose session exit must still be awaited, or a row whose worker is already
/// gone according to the roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinTarget {
    /// A spawning/running row with a session: wait for that session to exit.
    Live(WaitTarget),
    /// A row past spawning/running: its worker already finished, so the join
    /// counts it as exited at once with whatever exit code the roster recorded
    /// (`None` when no exit was stamped). `target.session_id` is empty when
    /// the row never carried a session.
    Exited {
        target: WaitTarget,
        exit_code: Option<i64>,
    },
}

impl JoinTarget {
    /// The row context shared by both variants.
    pub fn target(&self) -> &WaitTarget {
        match self {
            JoinTarget::Live(target) | JoinTarget::Exited { target, .. } => target,
        }
    }
}

/// Select the rows a join (`dispatch wait --rows … --all`) covers, in the
/// order they were listed; a repeated id is covered once.
///
/// Every id must name a roster row, so an unknown row is refused before any
/// waiting starts. Unlike the single-row form, a row that is already past
/// spawning/running is not an error: a join asks "have all of these finished",
/// and a worker that finished before the join began has. Two rows still have
/// nothing a join could ever observe and are refused by name: a `queued` row
/// (no worker started) and a spawning/running row without a session.
pub fn wait_all_candidates(
    rows: &[crate::issue::AgentDispatch],
    ids: &[i64],
) -> Result<Vec<JoinTarget>, WaitSelectError> {
    use crate::issue::AgentDispatchStatus as S;
    if ids.is_empty() {
        return Err(WaitSelectError::NoneActive);
    }
    // A mistyped id is reported first, whatever state the other rows are in.
    if let Some(&id) = ids.iter().find(|id| rows.iter().all(|r| r.id != **id)) {
        return Err(WaitSelectError::NoSuchRow(id));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for &id in ids {
        if !seen.insert(id) {
            continue;
        }
        let r = rows
            .iter()
            .find(|r| r.id == id)
            .ok_or(WaitSelectError::NoSuchRow(id))?;
        let session = r.session_id.as_deref().unwrap_or_default().trim();
        let target = WaitTarget {
            id: r.id,
            session_id: session.to_string(),
            stage: r.stage.clone(),
            issue_id: r.issue_id.clone(),
        };
        out.push(match r.status {
            S::Queued => return Err(WaitSelectError::NotActive(id, r.status.as_str())),
            S::Spawning | S::Running if session.is_empty() => {
                return Err(WaitSelectError::NoSession(id));
            }
            S::Spawning | S::Running => JoinTarget::Live(target),
            _ => JoinTarget::Exited {
                target,
                exit_code: r.exit_code,
            },
        });
    }
    Ok(out)
}

/// `base` with its launch registry replaced from `fresh`: the
/// agent/tool/pipeline registries, the `[env.*]` tables, and env selection
/// (`sandbox.default_env`, `sandbox.main_env`).
///
/// Deliberately narrow: a long-lived daemon's boot snapshot can carry settings
/// that must remain fixed for its lifetime. Re-reading the whole config for an
/// agent launch would make an unrelated on-disk edit silently change sandbox,
/// network, resource, or control-plane policy under that daemon. Only what is
/// consulted while resolving an agent/tool/stage and the env it launches in is
/// refreshed, matching the `NextUse` class of `env.*` in
/// [`crate::config::reload_class`]. Every other `[sandbox]`/`[daemon]` key
/// stays boot-fixed. `fresh` must be a generation the caller has already
/// authorized for launch (see `config_source::fresh` in thegn-host).
pub fn with_fresh_registry(
    base: &crate::config::Config,
    fresh: &crate::config::Config,
) -> crate::config::Config {
    let mut out = base.clone();
    out.agents = fresh.agents.clone();
    out.tools = fresh.tools.clone();
    out.pipeline = fresh.pipeline.clone();
    out.env = fresh.env.clone();
    out.sandbox.default_env = fresh.sandbox.default_env.clone();
    out.sandbox.main_env = fresh.sandbox.main_env.clone();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::{AgentDispatch, AgentDispatchStatus as S};

    // --- artifact paths ------------------------------------------------------

    #[test]
    fn artifact_directory_preserves_provider_identity() {
        assert_eq!(issue_key("linear:THE-76"), "THE-76");
        let p = artifact_path("linear:THE-76", "code", 5);
        assert_eq!(p, ".thegn/pipeline/linear~3ATHE~2D76/code/5.md");
        assert_eq!(issue_key("THE-76"), "THE-76");
        assert_ne!(
            artifact_path("linear:THE-76", "code", 5),
            artifact_path("jira:THE-76", "code", 5)
        );
        assert_ne!(artifact_issue_key("a-b:c"), artifact_issue_key("a:b-c"));
        assert!(artifact_path_matches(
            "linear:THE-76",
            "code",
            5,
            ".thegn/pipeline/THE-76/code/5.md"
        ));
    }

    /// The boundary property: whatever goes in, the joined path stays under
    /// `.thegn/pipeline/` — no `/` or `\` inside a component, no component
    /// that is `.` or `..`, and nothing empty.
    fn assert_cannot_escape(raw: &str) {
        for (what, path) in [
            ("issue", artifact_path(raw, "code", 1)),
            ("stage", artifact_path("linear:THE-76", raw, 1)),
        ] {
            let rest = path
                .strip_prefix(".thegn/pipeline/")
                .unwrap_or_else(|| panic!("{what}: {raw:?} produced {path:?} outside the root"));
            let parts: Vec<&str> = rest.split('/').collect();
            assert_eq!(parts.len(), 3, "{what}: {raw:?} produced {path:?}");
            for part in parts.iter() {
                assert!(!part.is_empty(), "{what}: {raw:?} produced {path:?}");
                assert!(
                    !part.contains(['/', '\\']),
                    "{what}: {raw:?} produced {path:?}"
                );
                assert_ne!(*part, "..", "{what}: {raw:?} produced {path:?}");
                assert_ne!(*part, ".", "{what}: {raw:?} produced {path:?}");
            }
        }
    }

    #[test]
    fn a_traversal_attempt_cannot_escape_the_worktree() {
        for raw in ["linear:../../etc", "..", "a/../../b", "linear:", ""] {
            assert_cannot_escape(raw);
        }
        // Empty/malformed keys fall back rather than disappearing…
        assert_eq!(issue_key(""), "issue");
        assert_eq!(issue_key("linear:"), "linear");
        assert_eq!(
            artifact_path("linear:", "code", 1),
            ".thegn/pipeline/linear~3A/code/1.md"
        );
        // …and a stage that sanitizes to nothing falls back too.
        assert_eq!(artifact_path("x", "..", 1), ".thegn/pipeline/x/stage/1.md");
    }

    #[test]
    fn the_row_id_disambiguates_two_coders_of_one_stage() {
        let a = artifact_path("linear:THE-76", "code", 5);
        let b = artifact_path("linear:THE-76", "code", 6);
        assert_ne!(a, b);
        assert!(a.ends_with("/5.md") && b.ends_with("/6.md"), "{a} {b}");
    }

    #[test]
    fn sanitization_is_idempotent() {
        for raw in [
            "linear:THE-76",
            "a b/c",
            "a/../../b",
            "..",
            "linear:",
            "??",
            "ok_name-2.0",
        ] {
            let once = issue_key(raw);
            assert_eq!(issue_key(&once), once, "issue_key({raw:?})");
        }
        for raw in ["code", "a b/c", "..", "??", "code-2"] {
            let once = sanitize(raw, "stage");
            assert_eq!(sanitize(&once, "stage"), once, "stage {raw:?}");
            // Through the public surface: the stage segment of the path is
            // already sanitized, so rebuilding it changes nothing.
            let p = artifact_path("linear:X", raw, 1);
            let seg = p.split('/').nth(3).unwrap(); // the stage segment
            assert_eq!(artifact_path("linear:X", seg, 1), p, "stage {raw:?}");
        }
    }

    // --- run-completion verdict ----------------------------------------------

    fn facts(artifact: Option<&str>, exists: bool, tracked: bool, dirty: bool) -> VerifyFacts {
        // Default report_present to true so existing tests on artifact/tracking
        // behavior are not affected by the report gate (THE-88 added the report
        // rule; the old tests test artifact/tracking/dirty, not report).
        facts_report(artifact, exists, tracked, dirty, true)
    }

    fn facts_report(
        artifact: Option<&str>,
        exists: bool,
        tracked: bool,
        dirty: bool,
        report_present: bool,
    ) -> VerifyFacts {
        VerifyFacts {
            stage: None,
            artifact: artifact.map(str::to_string),
            artifact_identity: ArtifactIdentity::NotPipeline,
            artifact_empty: false,
            artifact_content: ArtifactContent::NotRead,
            exists,
            tracked,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: false,
            dirty,
            worktree_state: artifact.map(|_| {
                if dirty {
                    WorktreeState::Dirty
                } else {
                    WorktreeState::Clean
                }
            }),
            report_present,
            report_gate_valid: true,
            report_verdict: crate::pipeline_report::Verdict::Pass,
            report_commit_binding: ReportCommitBinding::Unbound,
        }
    }

    #[test]
    fn classify_artifact_bytes_table() {
        let too_many_lines = b"x\n".repeat(ARTIFACT_MAX_LINES + 1);
        let max_lines = b"x\n".repeat(ARTIFACT_MAX_LINES);
        let ghp_line = format!("see ghp_{}\n", "a".repeat(36));
        let cases = [
            (b"# handoff\n".as_slice(), false, ArtifactContent::Valid),
            (b"".as_slice(), true, ArtifactContent::TooLarge),
            (b"a\0b".as_slice(), false, ArtifactContent::Binary),
            (b"\xff\xfe".as_slice(), false, ArtifactContent::InvalidUtf8),
            (&too_many_lines, false, ArtifactContent::TooManyLines),
            (&max_lines, false, ArtifactContent::Valid),
            (
                b"ok\x1b[2J".as_slice(),
                false,
                ArtifactContent::Control { at: 2 },
            ),
            (
                "a\u{202e}b".as_bytes(),
                false,
                ArtifactContent::Control { at: 1 },
            ),
            (
                "a\u{0085}b".as_bytes(),
                false,
                ArtifactContent::Control { at: 1 },
            ),
            (b"a\r\n\tb\n".as_slice(), false, ArtifactContent::Valid),
            ("\u{200d}".as_bytes(), false, ArtifactContent::Valid),
            (
                ghp_line.as_bytes(),
                false,
                ArtifactContent::Sensitive {
                    kind: "provider token",
                },
            ),
            (
                b"the token and password were rotated\n".as_slice(),
                false,
                ArtifactContent::Valid,
            ),
        ];
        for (bytes, over_limit, expected) in cases {
            assert_eq!(
                classify_artifact_bytes(bytes, over_limit),
                expected,
                "input {:?} over_limit={over_limit}",
                String::from_utf8_lossy(&bytes[..bytes.len().min(32)])
            );
        }
    }

    #[test]
    fn verify_report_refuses_each_bad_content_class_for_a_pipeline_row() {
        let cases = [
            (ArtifactContent::TooLarge, "is larger than 1048576 bytes"),
            (ArtifactContent::TooManyLines, "has more than 8192 lines"),
            (ArtifactContent::Binary, "is binary (contains NUL)"),
            (ArtifactContent::InvalidUtf8, "is not valid UTF-8"),
            (
                ArtifactContent::Control { at: 2 },
                "contains a terminal control or bidi override at character 2",
            ),
            (ArtifactContent::Unreadable, "could not read artifact"),
            (
                ArtifactContent::Sensitive { kind: "jwt" },
                "appears to contain a credential (jwt)",
            ),
        ];
        for (content, reason) in cases {
            let mut facts = facts_report(Some("x.md"), true, true, false, true);
            facts.stage = Some("code".into());
            facts.artifact_identity = ArtifactIdentity::Canonical;
            facts.artifact_content = content;
            let report = verify_report(&facts);
            assert!(!report.ok, "{content:?} must refuse completion");
            assert!(
                report.reasons.iter().any(|actual| actual.contains(reason)),
                "{report:?}"
            );
        }
    }

    #[test]
    fn sensitive_artifact_refuses_a_pipeline_row_without_echoing_the_value() {
        let mut facts = facts_report(Some("canonical.md"), true, true, false, true);
        facts.stage = Some("code".into());
        facts.artifact_identity = ArtifactIdentity::Canonical;
        let content = classify_artifact_bytes(b"see eyJabcdefghijk.abcde.lmnopqrstuv\n", false);
        assert_eq!(content, ArtifactContent::Sensitive { kind: "jwt" });
        facts.artifact_content = content;
        let report = verify_report(&facts);
        assert!(!report.ok);
        assert!(
            report
                .reasons
                .iter()
                .any(|r| r.contains("appears to contain a credential (jwt)"))
        );
        assert!(report.reasons.iter().all(|r| !r.contains("eyJabc")));
        assert!(!format!("{content:?}").contains("eyJabc"));
        assert!(!format!("{report:?}").contains("eyJabc"));
        // Control: the same content on a stage-less row stays ok.
        let mut plain = facts_report(Some("plain.md"), true, true, false, true);
        plain.artifact_content = ArtifactContent::Sensitive { kind: "jwt" };
        assert!(verify_report(&plain).ok);
    }

    #[test]
    fn verify_report_ignores_content_for_plain_rows() {
        let mut facts = facts_report(Some("plain.md"), true, true, false, true);
        facts.artifact_content = ArtifactContent::Binary;
        let report = verify_report(&facts);
        assert!(
            report.ok,
            "positive control: plain dispatch content is unchanged"
        );
    }

    /// Facts for a pipeline row that passes every gate.
    fn good_stage_facts() -> VerifyFacts {
        let mut f = facts_report(Some("canonical.md"), true, true, false, true);
        f.stage = Some("code".into());
        f.artifact_identity = ArtifactIdentity::Canonical;
        f.artifact_content = ArtifactContent::Valid;
        f.report_commit_binding = ReportCommitBinding::Bound;
        f
    }

    #[test]
    fn typed_refusals_name_each_failed_gate() {
        let mut cases: Vec<(VerifyRefusal, VerifyFacts, Option<&str>)> = Vec::new();
        let mut reserved = facts(None, false, false, false);
        reserved.stage = Some("code".into());
        cases.push((VerifyRefusal::UnpublishedReservation, reserved, None));
        let mut f = good_stage_facts();
        f.artifact_identity = ArtifactIdentity::Mismatch {
            expected: "x".into(),
        };
        cases.push((VerifyRefusal::WrongIdentity, f, None));
        let mut f = good_stage_facts();
        f.artifact_empty = true;
        cases.push((VerifyRefusal::Empty, f, None));
        for (kind, content) in [
            (VerifyRefusal::TooLarge, ArtifactContent::TooLarge),
            (VerifyRefusal::TooManyLines, ArtifactContent::TooManyLines),
            (VerifyRefusal::Binary, ArtifactContent::Binary),
            (VerifyRefusal::InvalidUtf8, ArtifactContent::InvalidUtf8),
            (
                VerifyRefusal::ControlChars,
                ArtifactContent::Control { at: 3 },
            ),
            (VerifyRefusal::Unreadable, ArtifactContent::Unreadable),
            (
                VerifyRefusal::Sensitive,
                ArtifactContent::Sensitive { kind: "jwt" },
            ),
        ] {
            let mut f = good_stage_facts();
            f.artifact_content = content;
            cases.push((kind, f, None));
        }
        let mut f = good_stage_facts();
        f.worktree_state = Some(WorktreeState::Unknown);
        cases.push((
            VerifyRefusal::WorktreeUnknown,
            f,
            Some("verification snapshot moved"),
        ));
        let mut f = good_stage_facts();
        f.exists = false;
        f.tracked = false;
        cases.push((VerifyRefusal::Absent, f, None));
        let mut f = good_stage_facts();
        f.tracked = false;
        cases.push((VerifyRefusal::Uncommitted, f, None));
        let mut f = good_stage_facts();
        f.report_present = false;
        cases.push((VerifyRefusal::ReportMissing, f, None));
        let mut f = good_stage_facts();
        f.report_gate_valid = false;
        cases.push((VerifyRefusal::GateUnproven, f, None));
        let mut f = good_stage_facts();
        f.report_verdict = crate::pipeline_report::Verdict::Fail;
        cases.push((VerifyRefusal::VerdictNotPass, f, None));
        let mut f = good_stage_facts();
        f.report_commit_binding = ReportCommitBinding::Stale;
        cases.push((VerifyRefusal::ReportStale, f, None));
        let mut f = good_stage_facts();
        f.report_commit_binding = ReportCommitBinding::Unknown;
        cases.push((VerifyRefusal::ReportBindingUnknown, f, None));
        for (kind, f, expected_reason) in &cases {
            let report = verify_report(f);
            assert!(!report.ok, "{kind:?}: {report:?}");
            assert!(report.refusals.contains(kind), "{kind:?}: {report:?}");
            if let Some(expected_reason) = expected_reason {
                assert!(
                    report
                        .reasons
                        .iter()
                        .any(|reason| reason.contains(expected_reason)),
                    "{kind:?}: expected {expected_reason:?} in {report:?}"
                );
            }
        }
    }

    #[test]
    fn typed_refusals_are_parallel_to_reasons() {
        let mut corpus = vec![
            facts(Some("a.md"), false, false, false),
            facts(Some("a.md"), true, false, false),
        ];
        let mut f = good_stage_facts();
        f.artifact_empty = true;
        corpus.push(f);
        let mut f = good_stage_facts();
        f.artifact_identity = ArtifactIdentity::Mismatch {
            expected: "x".into(),
        };
        corpus.push(f);
        for content in [
            ArtifactContent::TooLarge,
            ArtifactContent::TooManyLines,
            ArtifactContent::Binary,
            ArtifactContent::InvalidUtf8,
            ArtifactContent::Control { at: 1 },
            ArtifactContent::Unreadable,
            ArtifactContent::Sensitive { kind: "jwt" },
        ] {
            let mut f = good_stage_facts();
            f.artifact_content = content;
            corpus.push(f);
        }
        let mut f = good_stage_facts();
        f.report_present = false;
        corpus.push(f);
        let mut f = good_stage_facts();
        f.report_commit_binding = ReportCommitBinding::Stale;
        corpus.push(f);
        // Several failures at once keep the two lists aligned.
        let mut f = good_stage_facts();
        f.tracked = false;
        f.report_gate_valid = false;
        f.report_commit_binding = ReportCommitBinding::Unknown;
        corpus.push(f);
        assert!(corpus.len() >= 8);
        for f in &corpus {
            let report = verify_report(f);
            assert_eq!(report.refusals.len(), report.reasons.len(), "{report:?}");
            assert!(!report.ok && !report.refusals.is_empty(), "{report:?}");
        }
        let good = verify_report(&good_stage_facts());
        assert!(good.ok && good.refusals.is_empty(), "{good:?}");
    }

    #[test]
    fn typed_refusals_serialize_as_snake_case_in_json() {
        let mut f = good_stage_facts();
        f.exists = false;
        f.tracked = false;
        let value = serde_json::to_value(verify_report(&f)).unwrap();
        assert_eq!(value["refusals"][0], "absent");
    }

    #[test]
    fn typed_kind_refuses_a_stage_row_that_lost_its_identity() {
        for kind in ["stage", "legacy_held"] {
            assert!(typed_kind_refusal(Some(kind), None, Some("a.md")).is_some());
            assert!(typed_kind_refusal(Some(kind), Some("code"), None).is_some());
            assert!(typed_kind_refusal(Some(kind), Some("code"), Some("  ")).is_some());
            assert!(typed_kind_refusal(Some(kind), Some(" "), Some("a.md")).is_some());
        }
        let reason = typed_kind_refusal(Some("stage"), None, None).unwrap();
        assert!(reason.contains("typed pipeline row"));
        // Fail closed: an unrecognised non-NULL kind is refused even when complete.
        let unknown = typed_kind_refusal(Some("bogus"), Some("code"), Some("a.md")).unwrap();
        assert!(unknown.contains("unknown dispatch kind"));
    }

    #[test]
    fn typed_kind_tolerates_null_plain_and_complete_rows() {
        assert_eq!(typed_kind_refusal(None, None, None), None);
        assert_eq!(typed_kind_refusal(Some("plain"), None, None), None);
        assert_eq!(
            typed_kind_refusal(Some("stage"), Some("code"), Some("a.md")),
            None
        );
    }

    #[test]
    fn classify_kind_matches_the_migration_rules() {
        assert_eq!(classify_dispatch_kind(None, None), "plain");
        assert_eq!(classify_dispatch_kind(None, Some("a.md")), "plain");
        assert_eq!(classify_dispatch_kind(Some("code"), Some("a.md")), "stage");
        assert_eq!(classify_dispatch_kind(Some("code"), None), "legacy_held");
        assert_eq!(
            classify_dispatch_kind(Some("code"), Some("  ")),
            "legacy_held"
        );
        assert_eq!(classify_dispatch_kind(Some("  "), Some("a.md")), "plain");
    }

    #[test]
    fn a_row_without_an_artifact_is_never_gated() {
        let r = verify_report(&facts(None, false, false, true));
        assert!(r.ok);
        assert!(r.reasons.is_empty());
        assert_eq!(r.artifact, None);
    }

    #[test]
    fn a_pipeline_row_without_an_artifact_is_refused_until_publication() {
        let mut f = facts(None, false, false, false);
        f.stage = Some("code".into());
        let r = verify_report(&f);
        assert!(!r.ok);
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.contains("no artifact path") && reason.contains("publish")),
            "{r:?}"
        );
    }

    #[test]
    fn artifact_identity_mismatch_refuses_a_pipeline_row() {
        let mut f = facts_report(Some("wrong.md"), true, true, false, true);
        f.stage = Some("code".into());
        f.artifact_identity = ArtifactIdentity::Mismatch {
            expected: "x".into(),
        };
        let report = verify_report(&f);
        assert!(!report.ok);
        assert!(report.reasons.iter().any(|reason| {
            reason.contains("not this row's handoff") && reason.contains("\"x\"")
        }));
    }

    #[test]
    fn artifact_identity_empty_file_refuses() {
        let mut f = facts_report(Some("empty.md"), true, true, false, true);
        f.stage = Some("code".into());
        f.artifact_empty = true;
        let report = verify_report(&f);
        assert!(!report.ok);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("is empty"))
        );
    }

    #[test]
    fn artifact_identity_canonical_passes() {
        let mut f = facts_report(Some("canonical.md"), true, true, false, true);
        f.stage = Some("code".into());
        f.artifact_identity = ArtifactIdentity::Canonical;
        let report = verify_report(&f);
        assert!(report.ok, "positive control: canonical artifact passes");
    }

    #[test]
    fn artifact_identity_is_ignored_for_plain_rows() {
        let mut f = facts_report(Some("plain.md"), true, true, false, true);
        f.artifact_identity = ArtifactIdentity::Mismatch {
            expected: "canonical.md".into(),
        };
        let report = verify_report(&f);
        assert!(report.ok, "positive control: plain dispatch is unchanged");
    }

    #[test]
    fn a_missing_artifact_is_refused_with_a_reason() {
        let r = verify_report(&facts(
            Some(".thegn/pipeline/THE-76/code/5.md"),
            false,
            false,
            false,
        ));
        assert!(!r.ok);
        assert_eq!(r.reasons.len(), 1);
        assert!(
            r.reasons[0].contains("does not exist under the worktree")
                && r.reasons[0].contains(".thegn/pipeline/THE-76/code/5.md"),
            "{r:?}"
        );
    }

    #[test]
    fn an_absolute_artifact_path_is_refused_as_not_relative() {
        let abs = std::env::temp_dir().join("handoff.md");
        let r = verify_report(&facts(abs.to_str(), false, false, false));
        assert!(!r.ok);
        assert!(
            r.reasons
                .iter()
                .any(|m| m.contains("artifact path must be relative to the worktree")),
            "{r:?}"
        );
        assert!(
            !r.reasons
                .iter()
                .any(|m| m.contains("does not exist under the worktree")),
            "{r:?}"
        );
    }

    #[test]
    fn an_untracked_artifact_is_refused_and_the_reason_says_commit_it() {
        let r = verify_report(&facts(Some("a.md"), true, false, false));
        assert!(!r.ok);
        assert!(
            r.reasons[0].contains("not committed and clean in HEAD — commit it"),
            "{r:?}"
        );
    }

    #[test]
    fn a_dirty_worktree_is_reported_but_never_blocks() {
        let clean = verify_report(&facts(Some("a.md"), true, true, false));
        assert!(clean.ok);
        let dirty = verify_report(&facts(Some("a.md"), true, true, true));
        assert!(dirty.ok, "dirty must never block");
        assert!(dirty.dirty);
        assert!(dirty.reasons.is_empty(), "reasons are only the blockers");
        // …and a refusal's dirty flag is still just a report.
        let both = verify_report(&facts(Some("a.md"), true, false, true));
        assert!(!both.ok && both.dirty && both.reasons.len() == 1);
    }

    #[test]
    fn every_non_pass_report_verdict_requires_a_lead_decision() {
        for verdict in [
            crate::pipeline_report::Verdict::Fail,
            crate::pipeline_report::Verdict::Blocked,
            crate::pipeline_report::Verdict::Revise,
            crate::pipeline_report::Verdict::None,
        ] {
            let mut f = facts(Some("a.md"), true, true, false);
            f.report_verdict = verdict;
            let report = verify_report(&f);
            assert!(!report.ok, "accepted {verdict}");
            assert!(
                report
                    .reasons
                    .iter()
                    .any(|why| { why.contains(&verdict.to_string()) && why.contains("Lead") }),
                "{report:?}"
            );
        }
    }

    #[test]
    fn report_commit_binding_classifies_all_outcomes() {
        assert_eq!(
            report_commit_binding(None, Some("c1"), None, None),
            ReportCommitBinding::Unbound
        );
        assert_eq!(
            report_commit_binding(Some("c1"), Some("c1"), Some(true), Some(true)),
            ReportCommitBinding::Bound
        );
        assert_eq!(
            report_commit_binding(Some("c1"), Some("c2"), Some(true), Some(true)),
            ReportCommitBinding::Bound
        );
        assert_eq!(
            report_commit_binding(Some("c2"), Some("c1"), Some(false), Some(true)),
            ReportCommitBinding::Stale
        );
        assert_eq!(
            report_commit_binding(Some("c1"), Some("c2"), Some(true), Some(false)),
            ReportCommitBinding::Stale
        );
        assert_eq!(
            report_commit_binding(Some("c1"), None, None, None),
            ReportCommitBinding::Unknown
        );
    }

    #[test]
    fn verify_report_rejects_stale_and_unknown_bindings_and_warns_for_legacy() {
        let mut f = facts(Some("a.md"), true, true, false);

        f.report_commit_binding = ReportCommitBinding::Stale;
        let stale = verify_report(&f);
        assert!(!stale.ok);
        assert!(
            stale
                .reasons
                .iter()
                .any(|why| why.contains("older or changed artifact commit"))
        );

        f.report_commit_binding = ReportCommitBinding::Unknown;
        let unknown = verify_report(&f);
        assert!(!unknown.ok);
        assert!(
            unknown
                .reasons
                .iter()
                .any(|why| why.contains("could not verify the report's commit binding"))
        );

        f.report_commit_binding = ReportCommitBinding::Unbound;
        let legacy = verify_report(&f);
        assert!(legacy.ok);
        assert!(legacy.reasons.is_empty());
        assert!(
            legacy
                .warnings
                .iter()
                .any(|warning| warning.contains("legacy row"))
        );
    }

    #[test]
    fn an_existing_artifact_path_that_is_invalid_or_noncanonical_is_refused() {
        for invalid in ["/tmp/handoff.md", "../handoff.md", "./handoff.md"] {
            let mut f = good_stage_facts();
            f.artifact = Some(invalid.into());
            f.exists = true;
            f.tracked = true;
            let report = verify_report(&f);
            assert!(!report.ok, "{invalid:?} was accepted: {report:?}");
            assert!(
                report.refusals.contains(&VerifyRefusal::Absent),
                "{report:?}"
            );
        }
    }

    #[test]
    fn an_unknown_artifact_probe_refuses_as_unobservable_not_uncommitted() {
        let mut f = good_stage_facts();
        f.tracked = false;
        f.artifact_probe_unknown = true;
        let report = verify_report(&f);
        assert!(!report.ok);
        assert!(
            report.refusals.contains(&VerifyRefusal::WorktreeUnknown),
            "{report:?}"
        );
        assert!(
            !report.refusals.contains(&VerifyRefusal::Uncommitted),
            "an unobservable probe must not be reported as an uncommitted artifact: {report:?}"
        );
        assert!(
            !report
                .reasons
                .iter()
                .any(|reason| reason.contains("commit it")),
            "{report:?}"
        );

        let mut moved = good_stage_facts();
        moved.artifact_snapshot_moved = true;
        let moved = verify_report(&moved);
        assert!(!moved.ok);
        assert!(
            moved.refusals.contains(&VerifyRefusal::WorktreeUnknown),
            "{moved:?}"
        );
    }

    #[test]
    fn a_moved_snapshot_that_saw_no_artifact_refuses_as_unobservable() {
        let mut f = good_stage_facts();
        f.exists = false;
        f.tracked = false;
        f.artifact_snapshot_moved = true;
        let report = verify_report(&f);
        assert!(!report.ok);
        assert!(
            report.refusals.contains(&VerifyRefusal::WorktreeUnknown),
            "{report:?}"
        );
        assert!(
            !report.refusals.contains(&VerifyRefusal::Absent),
            "a moved snapshot must not be reported as a missing artifact: {report:?}"
        );
        assert!(
            !report.refusals.contains(&VerifyRefusal::Uncommitted),
            "{report:?}"
        );
        assert!(
            !report
                .reasons
                .iter()
                .any(|reason| reason.contains("does not exist")),
            "{report:?}"
        );
    }

    #[test]
    fn an_unknown_worktree_status_refuses_completion() {
        let mut f = facts_report(Some("a.md"), true, true, false, true);
        f.worktree_state = Some(WorktreeState::Unknown);
        let r = verify_report(&f);
        assert!(!r.ok);
        assert!(!r.dirty, "legacy boolean remains backward compatible");
        assert_eq!(r.worktree_state, Some(WorktreeState::Unknown));
        assert!(r.reasons.iter().any(|w| w.contains("retry verification")));
        assert!(
            r.reasons
                .iter()
                .any(|w| w.contains("verification snapshot moved")),
            "the reason names the moved snapshot, not only a failed git status"
        );
    }

    #[test]
    fn handoff_present_is_true_only_for_a_verified_handoff() {
        assert!(HandoffOutcome::VerifiedHandoff.handoff_present());
        assert!(!HandoffOutcome::UnverifiedCandidate.handoff_present());
        assert!(!HandoffOutcome::Absent.handoff_present());
        assert!(!HandoffOutcome::InfrastructureUnknown.handoff_present());
    }

    #[test]
    fn a_present_tracked_artifact_passes() {
        let r = verify_report(&facts(
            Some(".thegn/pipeline/THE-76/code/5.md"),
            true,
            true,
            false,
        ));
        assert!(r.ok);
        assert!(r.reasons.is_empty());
        assert_eq!(
            r.artifact.as_deref(),
            Some(".thegn/pipeline/THE-76/code/5.md")
        );
    }

    #[test]
    fn a_missing_report_blocks_when_artifact_is_set() {
        let r = verify_report(&facts_report(
            Some(".thegn/pipeline/THE-76/code/5.md"),
            true,
            true,
            false,
            false,
        ));
        assert!(!r.ok);
        assert_eq!(r.reasons.len(), 1);
        assert!(
            r.reasons[0].contains("no report") && r.reasons[0].contains("dispatch report"),
            "reason must name the fix: {r:?}"
        );
    }

    #[test]
    fn report_present_unblocks_the_verdict() {
        // The full positive case: artifact, tracked, and report filed.
        let r = verify_report(&facts_report(
            Some(".thegn/pipeline/THE-76/code/5.md"),
            true,
            true,
            false,
            true,
        ));
        assert!(r.ok);
        assert!(r.reasons.is_empty());
        assert!(r.report_present);
    }

    #[test]
    fn pass_without_successful_gate_evidence_is_refused() {
        let mut f = facts_report(Some("a.md"), true, true, false, true);
        f.report_gate_valid = false;
        let r = verify_report(&f);
        assert!(!r.ok);
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.contains("successful gate"))
        );
    }

    #[test]
    fn missing_report_is_reported_but_still_stacks_with_other_reasons() {
        // Both missing-report and untracked reasons appear.
        let r = verify_report(&facts_report(Some("a.md"), true, false, false, false));
        assert!(!r.ok);
        assert_eq!(r.reasons.len(), 2);
        assert!(r.reasons.iter().any(|s| s.contains("no report")), "{r:?}");
        assert!(r.reasons.iter().any(|s| s.contains("commit it")), "{r:?}");
    }

    // --- row liveness ----------------------------------------------------------

    #[test]
    fn an_unstamped_active_row_is_live_not_finished() {
        // The safe default: no exit stamp means UNKNOWN. A pre-v63 row, or one
        // whose daemon died before stamping, must never be reported as exited —
        // that would let a supervisor close work that is still running.
        let r = row(1, "linear:A-1", Some("code"), S::Running, Some("s1"));
        assert_eq!(row_liveness(&r, 1_000), RowLiveness::Live);
        assert!(row_liveness(&r, 1_000).occupies_slot());
    }

    #[test]
    fn an_exited_but_unclosed_row_is_neither_live_nor_free() {
        // The 2026-08-29 state: worker exited 0 hours ago, row still `running`.
        // It must be distinguishable from a live worker AND must still occupy a
        // slot — reading it as free capacity is what drove the re-dispatch loop.
        let mut r = row(1, "linear:A-1", Some("code"), S::Running, Some("s1"));
        r.exit_code = Some(0);
        r.exited_at_ms = Some(1_000);
        let l = row_liveness(&r, 3_600_000 + 1_000);
        assert_eq!(
            l,
            RowLiveness::ExitedUnverified {
                exit_code: Some(0),
                since_ms: Some(3_600_000),
            }
        );
        assert!(
            l.occupies_slot(),
            "an exited row still needs a supervisor decision — it is not a free slot"
        );
        assert_eq!(l.token(), "exited-unverified");
    }

    #[test]
    fn liveness_predicates_cross_every_status_and_exit_stamp() {
        let statuses = [
            (S::Queued, true, true, false),
            (S::Spawning, true, true, false),
            (S::Running, true, true, false),
            (S::WaitingHuman, true, false, false),
            (S::PrOpen, true, false, false),
            (S::Merged, false, false, true),
            (S::Abandoned, false, false, true),
            (S::Done, false, false, true),
            (S::Failed, false, false, true),
            (S::Unknown, false, false, false),
        ];
        for (status, active, holds_slot, terminal) in statuses {
            for stamped in [false, true] {
                let mut row = row(1, "linear:A-1", Some("code"), status, Some("s1"));
                if stamped {
                    row.exit_code = Some(0);
                    row.exited_at_ms = Some(500);
                }
                let liveness = row_liveness(&row, 1_500);
                assert_eq!(status.is_active(), active, "active: {status:?}");
                assert_eq!(status.holds_slot(), holds_slot, "slot: {status:?}");
                assert_eq!(status.is_terminal(), terminal, "terminal: {status:?}");
                assert_eq!(liveness.occupies_slot(), holds_slot, "liveness: {status:?}");
            }
        }
    }

    #[test]
    fn a_terminal_row_is_closed_whatever_its_exit_says() {
        for st in [S::Done, S::Failed, S::Abandoned] {
            let mut r = row(1, "linear:A-1", Some("code"), st, Some("s1"));
            r.exit_code = Some(1);
            r.exited_at_ms = Some(1_000);
            let l = row_liveness(&r, 2_000);
            assert_eq!(l, RowLiveness::Closed, "{st:?}");
            assert!(!l.occupies_slot(), "{st:?}");
        }
    }

    #[test]
    fn a_stamped_exit_without_a_code_still_counts_as_exited() {
        // An unreapable worker (relay lost, killed pane) has a timestamp but no
        // code. That is still positive evidence the worker is gone.
        let mut r = row(1, "linear:A-1", Some("code"), S::Running, Some("s1"));
        r.exited_at_ms = Some(500);
        assert_eq!(
            row_liveness(&r, 1_500),
            RowLiveness::ExitedUnverified {
                exit_code: None,
                since_ms: Some(1_000),
            }
        );
    }

    // --- wait-target selection -------------------------------------------------

    fn row(
        id: i64,
        issue: &str,
        stage: Option<&str>,
        status: S,
        session: Option<&str>,
    ) -> AgentDispatch {
        AgentDispatch {
            id,
            issue_id: issue.to_string(),
            worktree_path: format!("/wt/{id}"),
            agent_name: "claude".to_string(),
            dispatched_at_ms: id,
            status,
            stage: stage.map(str::to_string),
            parent_id: None,
            session_id: session.map(str::to_string),
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }
    }

    #[test]
    fn only_spawning_and_running_rows_are_waited_on() {
        let rows = vec![
            row(1, "linear:A-1", Some("code"), S::Queued, Some("s1")),
            row(2, "linear:A-1", Some("code"), S::Spawning, Some("s2")),
            row(3, "linear:A-1", Some("code"), S::Running, Some("s3")),
            row(4, "linear:A-1", Some("code"), S::WaitingHuman, Some("s4")),
            row(5, "linear:A-1", Some("code"), S::PrOpen, Some("s5")),
            row(6, "linear:A-1", Some("code"), S::Done, Some("s6")),
        ];
        let got = wait_candidates(&rows, None).unwrap();
        let ids: Vec<i64> = got.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![2, 3], "roster order, waitable only");
    }

    #[test]
    fn a_row_without_a_session_is_named_not_silently_skipped() {
        // An explicit id gets a specific error naming the row…
        let rows = vec![row(7, "linear:A-1", Some("code"), S::Running, None)];
        assert_eq!(
            wait_candidates(&rows, Some(7)),
            Err(WaitSelectError::NoSession(7))
        );
        // …while --any skips it silently (its wake would never fire anyway).
        assert!(wait_candidates(&rows, None).is_err());
    }

    #[test]
    fn a_whitespace_only_session_id_counts_as_no_session() {
        let rows = vec![row(7, "linear:A-1", Some("code"), S::Running, Some(" "))];
        assert_eq!(
            wait_candidates(&rows, Some(7)),
            Err(WaitSelectError::NoSession(7))
        );
        assert_eq!(
            wait_candidates(&rows, None),
            Err(WaitSelectError::NoneActive)
        );
    }

    #[test]
    fn an_empty_roster_reports_nothing_active() {
        assert_eq!(wait_candidates(&[], None), Err(WaitSelectError::NoneActive));
        assert_eq!(
            wait_candidates(&[], Some(3)),
            Err(WaitSelectError::NoSuchRow(3))
        );
    }

    #[test]
    fn selecting_one_row_reports_why_it_is_unwaitable() {
        let rows = vec![
            row(1, "linear:A-1", Some("code"), S::Running, Some("s1")),
            row(2, "linear:A-1", Some("code"), S::WaitingHuman, Some("s2")),
            row(3, "linear:A-1", Some("code"), S::Spawning, None),
        ];
        // Not a row at all.
        assert_eq!(
            wait_candidates(&rows, Some(99)),
            Err(WaitSelectError::NoSuchRow(99))
        );
        // A row whose worker already finished (parked, not live).
        assert_eq!(
            wait_candidates(&rows, Some(2)),
            Err(WaitSelectError::NotActive(2, "waiting_human"))
        );
        // A live row with no session to wait on.
        assert_eq!(
            wait_candidates(&rows, Some(3)),
            Err(WaitSelectError::NoSession(3))
        );
        // The happy path returns exactly that row.
        assert_eq!(wait_candidates(&rows, Some(1)).unwrap()[0].session_id, "s1");
    }

    #[test]
    fn a_join_refuses_an_unknown_row_before_anything_is_waited_on() {
        let rows = vec![
            row(1, "linear:A-1", Some("review"), S::Running, Some("s1")),
            row(2, "linear:A-1", Some("review"), S::Running, Some("s2")),
            row(3, "linear:A-1", Some("review"), S::Queued, None),
        ];
        // It is named even after a row that cannot be waited on either.
        assert_eq!(
            wait_all_candidates(&rows, &[3, 99]),
            Err(WaitSelectError::NoSuchRow(99))
        );
        // One unknown id poisons the whole selection, wherever it is listed.
        assert_eq!(
            wait_all_candidates(&rows, &[1, 99, 2]),
            Err(WaitSelectError::NoSuchRow(99))
        );
        assert_eq!(
            wait_all_candidates(&rows, &[]),
            Err(WaitSelectError::NoneActive)
        );
    }

    #[test]
    fn a_join_keeps_listed_order_and_covers_a_repeated_row_once() {
        let rows = vec![
            row(1, "linear:A-1", Some("review"), S::Running, Some("s1")),
            row(2, "linear:A-1", Some("review"), S::Spawning, Some("s2")),
        ];
        let got = wait_all_candidates(&rows, &[2, 1, 2]).unwrap();
        let ids: Vec<i64> = got.iter().map(|t| t.target().id).collect();
        assert_eq!(ids, vec![2, 1]);
        assert!(got.iter().all(|t| matches!(t, JoinTarget::Live(_))));
    }

    #[test]
    fn a_join_counts_a_finished_row_as_exited_with_its_recorded_code() {
        let mut done = row(3, "linear:A-1", Some("review"), S::Done, Some("s3"));
        done.exit_code = Some(1);
        let rows = vec![
            row(1, "linear:A-1", Some("review"), S::Running, Some("s1")),
            row(2, "linear:A-1", Some("review"), S::WaitingHuman, None),
            done,
        ];
        let got = wait_all_candidates(&rows, &[1, 2, 3]).unwrap();
        assert!(matches!(&got[0], JoinTarget::Live(t) if t.session_id == "s1"));
        // No exit stamp is "unknown", reported as no code rather than refused.
        assert!(matches!(
            &got[1],
            JoinTarget::Exited { target, exit_code: None } if target.session_id.is_empty()
        ));
        assert!(matches!(
            &got[2],
            JoinTarget::Exited { target, exit_code: Some(1) } if target.id == 3
        ));
    }

    #[test]
    fn a_join_refuses_rows_whose_exit_could_never_be_observed() {
        let rows = vec![
            row(1, "linear:A-1", Some("review"), S::Queued, None),
            row(2, "linear:A-1", Some("review"), S::Running, Some(" ")),
        ];
        assert_eq!(
            wait_all_candidates(&rows, &[1]),
            Err(WaitSelectError::NotActive(1, "queued"))
        );
        assert_eq!(
            wait_all_candidates(&rows, &[2]),
            Err(WaitSelectError::NoSession(2))
        );
    }

    #[test]
    fn candidates_carry_the_stage_and_issue_for_the_wake_message() {
        let rows = vec![
            row(1, "linear:A-1", None, S::Running, Some("s1")),
            row(2, "linear:B-2", Some("review"), S::Running, Some("s2")),
        ];
        let got = wait_candidates(&rows, None).unwrap();
        assert_eq!(got[0].stage, None);
        assert_eq!(got[0].issue_id, "linear:A-1");
        assert_eq!(got[1].stage.as_deref(), Some("review"));
        assert_eq!(got[1].issue_id, "linear:B-2");
    }

    #[test]
    fn wait_errors_and_liveness_tokens_are_stable_operator_language() {
        for (error, expected) in [
            (
                WaitSelectError::NoSuchRow(41),
                "roster row 41 does not exist (see `thegn dispatch list`)",
            ),
            (
                WaitSelectError::NotActive(42, "done"),
                "roster row 42 is \"done\", not spawning/running",
            ),
            (
                WaitSelectError::NoSession(43),
                "roster row 43 has no session to wait on",
            ),
            (
                WaitSelectError::NoneActive,
                "no spawning or running roster row carries a live session",
            ),
        ] {
            assert!(error.to_string().contains(expected), "{error}");
        }
        assert_eq!(RowLiveness::Live.token(), "live");
        assert_eq!(
            RowLiveness::ExitedUnverified {
                exit_code: None,
                since_ms: None,
            }
            .token(),
            "exited-unverified"
        );
        assert_eq!(RowLiveness::Parked.token(), "parked");
        assert_eq!(RowLiveness::Closed.token(), "closed");
    }

    #[test]
    fn registry_refresh_changes_only_the_launch_registry_and_env_tables() {
        let mut base: crate::config::Config = toml::from_str(
            r#"
[env.sprites]
placement = "provider"
[env.sprites.provider]
provider = "sprites"
exec = "cli"

[env.removed]
placement = "local"
"#,
        )
        .expect("base env config");
        base.sandbox.enabled = false;
        base.sandbox.main_env = "removed".into();
        base.daemon.idle_exit_secs = 17;

        let mut fresh: crate::config::Config = toml::from_str(
            r#"
[[agents]]
name = "fresh-agent"
command = "fresh-command"

[[tools]]
name = "fresh-tool"
command = "fresh-tool-command"

[[pipeline.stages]]
name = "fresh-stage"
agent = "fresh-agent"
prompt = "row {row}; thegn dispatch report {row}"

[env.sprites]
placement = "provider"
[env.sprites.provider]
provider = "sprites"
exec = "api"
"#,
        )
        .expect("fresh registry config");
        fresh.sandbox.enabled = true;
        fresh.sandbox.default_env = "sprites".into();
        fresh.daemon.idle_exit_secs = 99;

        let merged = with_fresh_registry(&base, &fresh);
        assert_eq!(merged.agents.len(), 1);
        assert_eq!(merged.agents[0].name, "fresh-agent");
        assert_eq!(merged.tools.len(), 1);
        assert_eq!(merged.tools[0].name, "fresh-tool");
        assert_eq!(merged.pipeline, fresh.pipeline);
        let sprites = merged.env.get("sprites").expect("fresh env merged");
        assert_eq!(sprites.provider.provider, "sprites");
        assert!(
            matches!(sprites.provider.exec, crate::config::ProviderExecMode::Api),
            "the fresh [env.sprites] exec wins over the boot one"
        );
        assert!(
            !merged.env.contains_key("removed"),
            "an env removed on disk is gone from the launch config"
        );
        assert_eq!(merged.sandbox.default_env, "sprites");
        assert_eq!(
            merged.sandbox.main_env, "",
            "env selection follows the fresh generation, including a cleared key"
        );
        assert!(!merged.sandbox.enabled, "sandbox remains boot-fixed");
        assert_eq!(
            merged.daemon.idle_exit_secs, 17,
            "daemon policy remains boot-fixed"
        );
    }

    #[test]
    fn a_plain_dispatch_with_unknown_status_is_unaffected() {
        let mut f = facts(None, false, false, false);
        f.worktree_state = Some(WorktreeState::Unknown);
        let report = verify_report(&f);
        assert!(report.ok);
        assert!(report.reasons.is_empty());
    }
}
