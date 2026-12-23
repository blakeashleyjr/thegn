//! Named declarative workflow configuration and its structural validation.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Global `[workflow]` selection and pause policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorkflowConfig {
    /// Fallback chart when no explicit workflow or selection rule matches.
    pub default: Option<String>,
    /// Ordered label rules. The first matching rule wins before `default`.
    pub select: Vec<WorkflowSelection>,
    /// Pause automatic workflow actions while leaving plans and inspection available.
    pub paused: bool,
}

/// A first-match workflow selection rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorkflowSelection {
    /// Any one of these issue labels selects the named workflow.
    pub labels_any: Vec<String>,
    /// Name from `[workflows.<name>]`.
    pub workflow: String,
}

/// A `[workflows.<name>]` chart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Workflow {
    /// First step to plan; omitted means the first declared step.
    pub start: Option<String>,
    /// Maximum total step executions allowed in one workflow run.
    pub max_total_step_runs: Option<u32>,
    /// Steps in stable declaration order.
    pub steps: Vec<Step>,
    /// Marks the reserved in-memory chart synthesized from legacy pipeline config.
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) reserved: bool,
    /// Legacy supervisor policy retained as planner input for the reserved chart.
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) legacy_supervisor: Option<crate::config_pipeline::Supervisor>,
}

/// One named step in a workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Step {
    pub name: String,
    /// The kind of work performed by this step.
    #[schemars(with = "WorkflowStepKindSchema")]
    pub kind: WorkflowStepKind,
    /// Run this step only when the recorded facts satisfy this condition.
    pub when: Option<Condition>,
    pub agent: Option<String>,
    pub prompt: Option<String>,
    pub tasks: Vec<String>,
    pub verdicts: Vec<String>,
    pub block_verdict: Option<String>,
    pub block_severity: Option<String>,
    pub failover: Option<String>,
    pub inputs: Vec<String>,
    pub after: Vec<String>,
    pub verdict_of: Option<String>,
    pub requires: Vec<String>,
    #[serde(rename = "use")]
    pub use_step: Option<String>,
    /// Maximum number of times this step may be visited; exhaustion follows `on_exhausted`.
    pub max_visits: Option<u32>,
    /// Maximum executions for this step in a workflow run.
    pub max_step_runs: Option<u32>,
    /// Destination used when `max_visits` is reached.
    pub on_exhausted: Option<String>,
    /// Valid destination names required for `lead_decision` steps.
    pub choices: Vec<String>,
    /// A string is the legacy unconditional edge; a list is an ordered rule set.
    pub next: Option<Next>,
    /// Legacy stage execution policy, present only on synthesized pipeline steps.
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) legacy: Option<LegacyStepInputs>,
}

/// Resolved launch and execution settings needed while planning a legacy stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegacyStepInputs {
    pub on_blocked: crate::config_pipeline::OnBlocked,
    pub concurrency: u32,
    pub timeout_secs: u64,
    pub exec_env: Option<String>,
    pub launch: Result<crate::agent_task::EffectiveAgent, String>,
}

/// Supported workflow step kinds. `custom` remains an alias for legacy agent steps.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStepKind {
    Implement,
    Review,
    Docs,
    #[default]
    #[serde(alias = "custom")]
    Agent,
    Gate,
    Approval,
    LeadDecision,
    Land,
}

#[derive(schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[expect(
    dead_code,
    reason = "schema-only mirror of WorkflowStepKind; never constructed"
)]
enum WorkflowStepKindSchema {
    Implement,
    Review,
    Docs,
    Agent,
    #[serde(rename = "custom")]
    Custom,
    Gate,
    Approval,
    LeadDecision,
    Land,
}

/// Accepted forms for a step's `next` field.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum Next {
    /// Unconditional destination.
    Step(String),
    /// Ordered conditional rules, with an optional final unconditional fallback.
    Rules(Vec<Transition>),
}

/// One conditional transition rule.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    #[serde(rename = "if", alias = "when")]
    pub condition: Option<Condition>,
    pub goto: String,
}

/// A condition expression. Exactly one atom or combinator is allowed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Condition {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all: Option<Vec<Condition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub any: Option<Vec<Condition>>,
    pub not: Option<Box<Condition>>,
    pub label: Option<String>,
    pub path: Option<String>,
    pub verdict: Option<String>,
    pub tests: Option<String>,
    pub cost: Option<String>,
    pub visits: Option<String>,
}

/// Named workflows keyed by their `[workflows.<name>]` table name.
pub type Workflows = BTreeMap<String, Workflow>;

/// Omit synthesized workflow charts from config serialization and layer merges.
pub(crate) fn serialize_user_workflows<S>(
    workflows: &Workflows,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    workflows
        .iter()
        .filter(|(_, workflow)| !workflow.reserved)
        .collect::<BTreeMap<_, _>>()
        .serialize(serializer)
}

/// The minimal chart shipped when no legacy pipeline stages are configured.
pub fn default_pipeline_workflow() -> Workflow {
    let names = ["implement", "review", "gate", "land"];
    let kinds = [
        WorkflowStepKind::Implement,
        WorkflowStepKind::Review,
        WorkflowStepKind::Gate,
        WorkflowStepKind::Land,
    ];
    let steps = names
        .iter()
        .zip(kinds)
        .enumerate()
        .map(|(index, (name, kind))| Step {
            name: (*name).to_string(),
            kind,
            // The shipped gate is task-free by default; repositories can add
            // configured task names without making the global default depend
            // on a repository-specific task registry.
            tasks: Vec::new(),
            next: names
                .get(index + 1)
                .map(|next| Next::Step((*next).to_string())),
            ..Step::default()
        })
        .collect();
    Workflow {
        start: Some(names[0].to_string()),
        steps,
        reserved: true,
        ..Workflow::default()
    }
}

/// Convert the legacy pipeline chart into the reserved workflow representation.
/// Empty legacy charts use the shipped minimal workflow.
pub fn desugar_legacy_pipeline(config: &crate::config::Config) -> Workflow {
    let pipeline = &config.pipeline;
    let mut workflow = if pipeline.stages.is_empty() {
        default_pipeline_workflow()
    } else {
        let steps = pipeline
            .stages
            .iter()
            .map(|stage| {
                let launch = crate::config_pipeline::effective_stage_launch(config, stage);
                Step {
                    name: stage.name.clone(),
                    kind: WorkflowStepKind::Agent,
                    prompt: Some(stage.prompt.clone()),
                    requires: stage
                        .requires
                        .iter()
                        .map(|requirement| requirement.trim().to_string())
                        .collect(),
                    agent: Some(stage.agent.clone()),
                    tasks: stage
                        .validate_tasks()
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                    next: stage.next_name().map(|name| Next::Step(name.to_string())),
                    legacy: Some(LegacyStepInputs {
                        on_blocked: stage.on_blocked,
                        concurrency: stage.concurrency,
                        timeout_secs: stage.timeout_secs,
                        exec_env: stage.effective_exec_env(pipeline),
                        launch,
                    }),
                    ..Step::default()
                }
            })
            .collect();
        Workflow {
            start: pipeline.stages.first().map(|stage| stage.name.clone()),
            steps,
            legacy_supervisor: Some(pipeline.supervisor.clone()),
            reserved: true,
            ..Workflow::default()
        }
    };
    workflow.reserved = true;
    workflow
}

/// Install the legacy projection unless the config supplied the reserved name.
pub(crate) fn install_pipeline_workflow(config: &mut crate::config::Config) {
    let pipeline_is_internal = config
        .workflows
        .get("pipeline")
        .is_some_and(|workflow| workflow.reserved);
    if pipeline_is_internal || !config.workflows.contains_key("pipeline") {
        config
            .workflows
            .insert("pipeline".to_string(), desugar_legacy_pipeline(config));
    }
    if config.workflow.default.is_none() {
        config.workflow.default = Some("pipeline".to_string());
    }
}

/// Rebuild the synthesized chart after config-key overrides round-trip through
/// JSON, unless the override explicitly targets the reserved name.
pub(crate) fn preserve_internal_pipeline(
    current: &crate::config::Config,
    next: &mut crate::config::Config,
    overridden_key: &str,
) {
    let overrides_reserved_chart =
        overridden_key == "workflows.pipeline" || overridden_key.starts_with("workflows.pipeline.");
    let whole_map_contains_reserved =
        overridden_key == "workflows" && next.workflows.contains_key("pipeline");
    if !overrides_reserved_chart
        && !whole_map_contains_reserved
        && current
            .workflows
            .get("pipeline")
            .is_some_and(|workflow| workflow.reserved)
    {
        next.workflows.insert(
            "pipeline".to_string(),
            desugar_legacy_pipeline(next),
        );
    }
}

const MAX_CONDITION_DEPTH: usize = 8;
const CONDITION_OPERATORS: [&str; 6] = [">=", "<=", "==", "!=", ">", "<"];

/// Resolve an explicit choice first, then the first matching label rule, then the default.
pub fn select_workflow<'a>(
    explicit: Option<&'a str>,
    labels: &[String],
    policy: &'a WorkflowConfig,
) -> Option<&'a str> {
    explicit.or_else(|| {
        policy
            .select
            .iter()
            .find(|rule| rule.labels_any.iter().any(|label| labels.contains(label)))
            .map(|rule| rule.workflow.as_str())
            .or(policy.default.as_deref())
    })
}

/// Validate workflow names, references, conditions, and finite loop policies.
pub fn validate_workflows(config: &crate::config::Config) -> Vec<String> {
    let mut errors = Vec::new();
    for (index, selection) in config.workflow.select.iter().enumerate() {
        if selection.labels_any.is_empty()
            || selection
                .labels_any
                .iter()
                .any(|label| label.trim().is_empty())
        {
            errors.push(format!(
                "workflow.select[{index}].labels_any: must contain non-empty labels"
            ));
        }
        if selection.workflow.trim().is_empty() {
            errors.push(format!(
                "workflow.select[{index}].workflow: must name a workflow"
            ));
        } else if selection.workflow.trim() != selection.workflow {
            errors.push(format!(
                "workflow.select[{index}].workflow: surrounding whitespace is not allowed"
            ));
        }
        if selection.workflow != "pipeline" && !config.workflows.contains_key(&selection.workflow) {
            errors.push(format!(
                "workflow.select[{index}].workflow: {:?} names no configured workflow",
                selection.workflow
            ));
        }
    }
    if let Some(name) = config.workflow.default.as_deref() {
        if name.trim() != name {
            errors.push("workflow.default: surrounding whitespace is not allowed".to_string());
        }
        if name != "pipeline" && !config.workflows.contains_key(name) {
            errors.push(format!(
                "workflow.default: {name:?} names no configured workflow"
            ));
        }
    }

    for (workflow_name, workflow) in &config.workflows {
        let prefix = format!("workflows.{workflow_name}");
        if workflow_name == "pipeline" && !workflow.reserved {
            errors.push(
                "workflows.pipeline: reserved for the in-memory legacy pipeline chart".to_string(),
            );
        }
        if workflow_name.trim().is_empty() {
            errors.push("workflows: chart name must not be empty".to_string());
        } else if workflow_name.trim() != workflow_name {
            errors.push(format!(
                "{prefix}: surrounding whitespace in chart name is not allowed"
            ));
        }
        if workflow.max_total_step_runs == Some(0) {
            errors.push(format!("{prefix}.max_total_step_runs: must be at least 1"));
        }
        if workflow.steps.is_empty() {
            errors.push(format!(
                "{prefix}.steps: a workflow must contain at least one step"
            ));
        }
        let mut names = BTreeSet::new();
        for (index, step) in workflow.steps.iter().enumerate() {
            if step.name.trim().is_empty() {
                errors.push(format!("{prefix}.steps[{index}].name: required"));
            } else if step.name.trim() != step.name {
                errors.push(format!(
                    "{prefix}.steps[{index}].name: surrounding whitespace is not allowed"
                ));
            } else if !names.insert(step.name.clone()) {
                errors.push(format!(
                    "{prefix}.steps[{index}].name: duplicate {:?}",
                    step.name
                ));
            }
            if let Some(condition) = &step.when {
                validate_condition(
                    condition,
                    0,
                    &format!("{prefix}.steps[{index}].when"),
                    &mut errors,
                );
            }
            if step.kind == WorkflowStepKind::LeadDecision && step.choices.len() < 2 {
                errors.push(format!(
                    "{prefix}.steps[{index}].choices: lead_decision requires at least two choices"
                ));
            }
            if step.kind != WorkflowStepKind::LeadDecision && !step.choices.is_empty() {
                errors.push(format!(
                    "{prefix}.steps[{index}].choices: only valid for lead_decision"
                ));
            }
            if step.max_visits == Some(0) {
                errors.push(format!(
                    "{prefix}.steps[{index}].max_visits: must be at least 1"
                ));
            }
            if step.max_step_runs == Some(0) {
                errors.push(format!(
                    "{prefix}.steps[{index}].max_step_runs: must be at least 1"
                ));
            }
        }
        let step_names: BTreeSet<String> = workflow
            .steps
            .iter()
            .map(|step| step.name.clone())
            .collect();
        if let Some(start) = workflow.start.as_deref()
            && !step_names.contains(start)
        {
            errors.push(format!("{prefix}.start: {start:?} names no step"));
        }
        for (index, step) in workflow.steps.iter().enumerate() {
            let label = format!("{prefix}.steps[{index}] ({:?})", step.name);
            for dependency in &step.after {
                if !step_names.contains(dependency) {
                    errors.push(format!("{label}.after: {dependency:?} names no step"));
                }
            }
            for (field, target) in [
                ("verdict_of", step.verdict_of.as_deref()),
                ("use", step.use_step.as_deref()),
            ] {
                if let Some(target) = target
                    && !step_names.contains(target)
                {
                    errors.push(format!("{label}.{field}: {target:?} names no step"));
                }
            }
            if let Some(target) = step.on_exhausted.as_deref()
                && !step_names.contains(target)
            {
                errors.push(format!("{label}.on_exhausted: {target:?} names no step"));
            }
            if step.max_visits.is_some() && step.on_exhausted.is_none() {
                errors.push(format!(
                    "{label}.on_exhausted: required when max_visits is set"
                ));
            }
            if step.max_visits.is_none() && step.on_exhausted.is_some() {
                errors.push(format!("{label}.on_exhausted: requires max_visits"));
            }
            for choice in &step.choices {
                if !step_names.contains(choice.as_str()) {
                    errors.push(format!("{label}.choices: {choice:?} names no step"));
                }
            }
            let targets: Vec<&str> = match &step.next {
                None => Vec::new(),
                Some(Next::Step(target)) => vec![target],
                Some(Next::Rules(rules)) => {
                    if rules.is_empty() {
                        errors.push(format!("{label}.next: rule list must not be empty"));
                    }
                    let mut fallback_seen = false;
                    for (rule_index, rule) in rules.iter().enumerate() {
                        if fallback_seen {
                            errors.push(format!(
                                "{label}.next[{rule_index}]: no rules may follow the unconditional rule"
                            ));
                        }
                        match &rule.condition {
                            Some(condition) => validate_condition(
                                condition,
                                0,
                                &format!("{label}.next[{rule_index}].if"),
                                &mut errors,
                            ),
                            None => fallback_seen = true,
                        }
                    }
                    rules.iter().map(|rule| rule.goto.as_str()).collect()
                }
            };
            for target in targets {
                if !step_names.contains(target) {
                    errors.push(format!("{label}.next: {target:?} names no step"));
                }
            }
        }
        if workflow.max_total_step_runs.is_none() && has_unbounded_cycle(workflow) {
            errors.push(format!(
                "{prefix}.steps: workflow contains a cycle with no max_visits, max_step_runs, or max_total_step_runs bound"
            ));
        }
        if workflow.max_total_step_runs.is_none() && has_exhaustion_cycle(workflow) {
            errors.push(format!(
                "{prefix}.steps: exhaustion transition can re-enter a cycle after its bound is exhausted"
            ));
        }
    }
    errors
}

fn validate_condition(condition: &Condition, depth: usize, label: &str, errors: &mut Vec<String>) {
    if depth >= MAX_CONDITION_DEPTH {
        errors.push(format!(
            "{label}: condition nesting exceeds {MAX_CONDITION_DEPTH}"
        ));
        return;
    }
    let combinators = usize::from(condition.all.is_some())
        + usize::from(condition.any.is_some())
        + usize::from(condition.not.is_some());
    let atoms = [
        condition.label.as_deref(),
        condition.path.as_deref(),
        condition.verdict.as_deref(),
        condition.tests.as_deref(),
        condition.cost.as_deref(),
        condition.visits.as_deref(),
    ];
    let atom_count = atoms.iter().filter(|atom| atom.is_some()).count();
    if combinators + atom_count != 1 {
        errors.push(format!(
            "{label}: must contain exactly one atom or combinator"
        ));
        return;
    }
    if condition.all.as_ref().is_some_and(|all| all.len() < 2) {
        errors.push(format!("{label}.all: requires at least two conditions"));
    }
    if condition.any.as_ref().is_some_and(|any| any.len() < 2) {
        errors.push(format!("{label}.any: requires at least two conditions"));
    }
    for (key, value) in [
        ("label", condition.label.as_deref()),
        ("path", condition.path.as_deref()),
        ("verdict", condition.verdict.as_deref()),
        ("tests", condition.tests.as_deref()),
    ] {
        if value.is_some_and(|value| value.trim().is_empty()) {
            errors.push(format!("{label}.{key}: must not be empty"));
        }
    }
    if let Some(path) = condition.path.as_deref()
        && crate::pipeline_chunk::canonical_repo_relative_path(path).as_deref() != Some(path)
    {
        errors.push(format!(
            "{label}.path: expected a repository-relative path glob"
        ));
    }
    if let Some(tests) = condition.tests.as_deref()
        && !matches!(
            tests,
            "green"
                | "compile-error"
                | "test-failure"
                | "lint-finding"
                | "inconclusive"
                | "environment-error"
        )
    {
        errors.push(format!("{label}.tests: unknown test class {tests:?}"));
    }
    for (key, value, numeric) in [
        ("cost", condition.cost.as_deref(), true),
        ("visits", condition.visits.as_deref(), false),
    ] {
        if let Some(value) = value
            && !valid_comparison(value, numeric)
        {
            errors.push(format!(
                "{label}.{key}: expected a comparison operator and non-negative number"
            ));
        }
    }
    for (key, children) in [
        ("all", condition.all.as_ref()),
        ("any", condition.any.as_ref()),
    ] {
        for (index, child) in children.into_iter().flatten().enumerate() {
            validate_condition(child, depth + 1, &format!("{label}.{key}[{index}]"), errors);
        }
    }
    if let Some(child) = condition.not.as_deref() {
        validate_condition(child, depth + 1, &format!("{label}.not"), errors);
    }
}

fn valid_comparison(value: &str, allow_decimal: bool) -> bool {
    let Some(number) = CONDITION_OPERATORS
        .iter()
        .find_map(|operator| value.trim().strip_prefix(operator).map(str::trim))
    else {
        return false;
    };
    if allow_decimal {
        number
            .parse::<f64>()
            .is_ok_and(|n| n.is_finite() && n >= 0.0)
    } else {
        number.parse::<u64>().is_ok()
    }
}

/// Detect a cycle that contains no locally bounded step. Removing bounded
/// vertices turns the question into a linear-time cycle check on the remaining
/// indexed graph. All possible edges participate, including decisions and
/// exhaustion transitions.
fn has_unbounded_cycle(workflow: &Workflow) -> bool {
    let indices: BTreeMap<&str, usize> = workflow
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| (step.name.as_str(), index))
        .collect();
    let mut edges = vec![Vec::new(); workflow.steps.len()];
    for (index, step) in workflow.steps.iter().enumerate() {
        let mut add_target = |target: &str| {
            if let Some(&target_index) = indices.get(target) {
                edges[index].push(target_index);
            }
        };
        match &step.next {
            None => {}
            Some(Next::Step(target)) => add_target(target),
            Some(Next::Rules(rules)) => {
                for rule in rules {
                    add_target(&rule.goto);
                }
            }
        }
        for choice in &step.choices {
            add_target(choice);
        }
        if let Some(target) = step.on_exhausted.as_deref() {
            add_target(target);
        }
    }

    let is_bounded: Vec<bool> = workflow
        .steps
        .iter()
        .map(|step| step.max_visits.is_some() || step.max_step_runs.is_some())
        .collect();
    let mut indegree = vec![0usize; workflow.steps.len()];
    for (from, targets) in edges.iter().enumerate() {
        if !is_bounded[from] {
            for &to in targets {
                if !is_bounded[to] {
                    indegree[to] += 1;
                }
            }
        }
    }
    let mut queue: std::collections::VecDeque<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(index, &degree)| (!is_bounded[index] && degree == 0).then_some(index))
        .collect();
    let mut removed = 0usize;
    while let Some(from) = queue.pop_front() {
        removed += 1;
        for &to in &edges[from] {
            if !is_bounded[to] {
                indegree[to] -= 1;
                if indegree[to] == 0 {
                    queue.push_back(to);
                }
            }
        }
    }
    removed != is_bounded.iter().filter(|bounded| !**bounded).count()
}

/// An exhaustion transition runs after its step's local limit is spent. If it
/// can reach a cycle, that cycle no longer has that local bound available.
fn has_exhaustion_cycle(workflow: &Workflow) -> bool {
    let indices: BTreeMap<&str, usize> = workflow
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| (step.name.as_str(), index))
        .collect();
    let step_count = workflow.steps.len();
    let is_bounded: Vec<bool> = workflow
        .steps
        .iter()
        .map(|step| step.max_visits.is_some() || step.max_step_runs.is_some())
        .collect();
    let state_for = |step_index: usize| {
        if is_bounded[step_index] {
            step_index + step_count
        } else {
            step_index
        }
    };
    let mut edges = vec![Vec::new(); step_count * 2];
    let mut starts = Vec::new();

    for (index, step) in workflow.steps.iter().enumerate() {
        let mut regular_targets = Vec::new();
        match &step.next {
            None => {}
            Some(Next::Step(target)) => regular_targets.push(target.as_str()),
            Some(Next::Rules(rules)) => {
                regular_targets.extend(rules.iter().map(|rule| rule.goto.as_str()));
            }
        }
        regular_targets.extend(step.choices.iter().map(String::as_str));

        if !is_bounded[index] {
            for target in regular_targets {
                if let Some(&target_index) = indices.get(target) {
                    edges[index].push(state_for(target_index));
                }
            }
        }
        if let Some(target) = step.on_exhausted.as_deref()
            && let Some(&target_index) = indices.get(target)
        {
            let expired_state = index + step_count;
            edges[expired_state].push(state_for(target_index));
            starts.push(state_for(target_index));
        }
    }

    let mut reachable = vec![false; edges.len()];
    let mut stack = starts;
    while let Some(index) = stack.pop() {
        if std::mem::replace(&mut reachable[index], true) {
            continue;
        }
        stack.extend(edges[index].iter().copied());
    }
    let mut indegree = vec![0usize; edges.len()];
    for (from, targets) in edges.iter().enumerate() {
        if reachable[from] {
            for &to in targets {
                if reachable[to] {
                    indegree[to] += 1;
                }
            }
        }
    }
    let mut queue: std::collections::VecDeque<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(index, &degree)| (reachable[index] && degree == 0).then_some(index))
        .collect();
    let mut removed = 0usize;
    let count = reachable.iter().filter(|value| **value).count();
    while let Some(from) = queue.pop_front() {
        removed += 1;
        for &to in &edges[from] {
            if reachable[to] {
                indegree[to] -= 1;
                if indegree[to] == 0 {
                    queue.push_back(to);
                }
            }
        }
    }
    removed != count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_section(start: &str, end: &str) -> String {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/config.toml.example");
        let example = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let mut section = String::new();
        let mut active = false;
        let mut in_multiline = false;
        for line in example.lines() {
            if line.contains(start) {
                active = true;
                continue;
            }
            if active && line.contains(end) {
                break;
            }
            if active && let Some(comment) = line.strip_prefix('#') {
                let source = comment.strip_prefix(' ').unwrap_or(comment);
                let candidate = source.trim_start();
                let is_header = if let Some(rest) = candidate.strip_prefix("[[") {
                    rest.find("]]")
                        .is_some_and(|end| header_suffix_is_valid(&rest[end + 2..]))
                } else if let Some(rest) = candidate.strip_prefix('[') {
                    rest.find(']')
                        .is_some_and(|end| header_suffix_is_valid(&rest[end + 1..]))
                } else {
                    false
                };
                let is_config = in_multiline
                    || is_header
                    || candidate.starts_with('[')
                    // Inline-table rows carry `=`; prose such as
                    // `{issue_number} {branch}` placeholders does not.
                    || (candidate.starts_with('{') && candidate.contains('='))
                    || candidate.starts_with('}')
                    || candidate.starts_with(']')
                    || candidate.starts_with(',')
                    || candidate.split_once('=').is_some_and(|(key, _)| {
                        !key.trim().is_empty()
                            && key.trim().chars().all(|character| {
                                character.is_ascii_alphanumeric() || character == '_'
                            })
                    });
                if !is_config {
                    section.push_str("# ");
                }
                section.push_str(source);
                section.push('\n');
                if source.contains("= \"\"\"") {
                    in_multiline = true;
                } else if in_multiline && source.contains("\"\"\"") {
                    in_multiline = false;
                }
            }
        }
        section
    }

    fn header_suffix_is_valid(suffix: &str) -> bool {
        let suffix = suffix.trim();
        suffix.is_empty() || suffix.starts_with('#')
    }

    #[test]
    fn select_uses_explicit_then_first_matching_rule_then_default() {
        let source = r#"
            [workflow]
            default = "project"
            select = [
                { labels_any = ["security"], workflow = "audit" },
                { labels_any = ["security", "urgent"], workflow = "urgent" },
            ]
            [workflows.project]
            [[workflows.project.steps]]
            name = "done"
            kind = "land"
            [workflows.audit]
            [[workflows.audit.steps]]
            name = "done"
            kind = "land"
            [workflows.urgent]
            [[workflows.urgent.steps]]
            name = "done"
            kind = "land"
        "#;
        let config: crate::config::Config = toml::from_str(source).unwrap();
        assert!(validate_workflows(&config).is_empty());
        let labels = vec!["security".to_string(), "urgent".to_string()];
        assert_eq!(
            select_workflow(None, &labels, &config.workflow),
            Some("audit"),
            "the first matching select entry wins"
        );
        assert_eq!(
            select_workflow(Some("urgent"), &labels, &config.workflow),
            Some("urgent"),
            "an explicit workflow takes precedence over label selection"
        );
        assert_eq!(
            select_workflow(None, &[], &config.workflow),
            Some("project"),
            "default is the final fallback"
        );
    }

    #[test]
    fn workflow_pause_policy_deserializes_and_selection_targets_are_checked() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflow]
            paused = true
            default = "missing"
            select = [{ labels_any = ["   "], workflow = "also-missing" }]
            "#,
        )
        .unwrap();
        assert!(config.workflow.paused);
        let errors = validate_workflows(&config);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("workflow.default"))
        );
        assert!(errors.iter().any(|error| error.contains("labels_any")));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("workflow.select[0].workflow"))
        );
    }

    #[test]
    fn invalid_when_expressions_are_rejected() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "check"
            kind = "gate"
            next = [
                { when = { label = "security", path = "src/**" }, goto = "done" },
                { when = { cost = "about five" }, goto = "done" },
            ]
            [[workflows.demo.steps]]
            name = "done"
            kind = "land"
            "#,
        )
        .unwrap();
        let errors = validate_workflows(&config);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("exactly one atom"))
        );
        assert!(errors.iter().any(|error| error.contains(".cost:")));
    }

    #[test]
    fn ordered_transition_fallback_must_be_last() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "check"
            kind = "gate"
            next = [
                { goto = "done" },
                { if = { verdict = "pass" }, goto = "done" },
            ]
            [[workflows.demo.steps]]
            name = "done"
            kind = "land"
            "#,
        )
        .unwrap();
        let errors = validate_workflows(&config);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("no rules may follow"))
        );
    }

    #[test]
    fn transition_choices_and_loop_bounds_must_name_valid_steps() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            start = "decide"
            [[workflows.demo.steps]]
            name = "decide"
            kind = "lead_decision"
            choices = ["missing"]
            after = ["absent"]
            verdict_of = "absent"
            use = "absent"
            next = "decide"
            [[workflows.demo.steps]]
            name = "other"
            kind = "agent"
            on_exhausted = "missing"
            "#,
        )
        .unwrap();
        let errors = validate_workflows(&config);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("choices: \"missing\""))
        );
        assert!(errors.iter().any(|error| {
            error.contains("no max_visits, max_step_runs, or max_total_step_runs bound")
        }));
        assert!(errors.iter().any(|error| error.contains("on_exhausted")));
    }

    #[test]
    fn lead_decision_requires_choices_and_bounded_loops_need_exhaustion_targets() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "decide"
            kind = "lead_decision"
            next = "decide"
            max_visits = 3
            [[workflows.demo.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        let errors = validate_workflows(&config);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("choices: lead_decision"))
        );
        assert!(errors.iter().any(|error| error.contains("on_exhausted")));
    }

    #[test]
    fn step_when_is_deserialized_and_validated_at_config_boundary() {
        let valid: crate::config::Config = toml::from_str(
            r#"
            [workflows.audit]
            [[workflows.audit.steps]]
            name = "audit"
            kind = "review"
            when = { label = "security" }
            [[workflows.audit.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        assert!(validate_workflows(&valid).is_empty());

        let malformed: crate::config::Config = toml::from_str(
            r#"
            [workflows.audit]
            [[workflows.audit.steps]]
            name = "audit"
            kind = "review"
            when = { label = "security", verdict = "pass" }
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&malformed)
                .iter()
                .any(|error| error.contains("steps[0].when") && error.contains("exactly one atom"))
        );
        let entry_point_errors = crate::config_validate::validate_str(
            r#"
            [workflows.audit]
            [[workflows.audit.steps]]
            name = "audit"
            kind = "review"
            when = { label = "security", verdict = "pass" }
            "#,
        );
        assert!(
            entry_point_errors
                .iter()
                .any(|error| error.contains("steps[0].when") && error.contains("exactly one atom"))
        );
    }

    #[test]
    fn empty_condition_combinators_are_rejected_alone_and_with_atoms() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "check"
            kind = "gate"
            next = [
                { if = { all = [] }, goto = "finish" },
                { if = { any = [] }, goto = "finish" },
                { if = { all = [], label = "security" }, goto = "finish" },
                { if = { any = [], label = "security" }, goto = "finish" },
            ]
            [[workflows.demo.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        let errors = validate_workflows(&config);
        assert!(errors.iter().any(|error| error.contains("next[0].if.all")));
        assert!(errors.iter().any(|error| error.contains("next[1].if.any")));
        assert!(errors.iter().any(|error| {
            error.contains("next[2].if") && error.contains("exactly one atom or combinator")
        }));
        assert!(errors.iter().any(|error| {
            error.contains("next[3].if") && error.contains("exactly one atom or combinator")
        }));
    }

    #[test]
    fn path_globs_and_recorded_validation_classes_use_the_shared_contract() {
        let valid: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "check"
            kind = "gate"
            when = { path = "src/**/*.rs" }
            next = [{ if = { tests = "test-failure" }, goto = "finish" }]
            [[workflows.demo.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        assert!(validate_workflows(&valid).is_empty());

        let invalid: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "check"
            kind = "gate"
            when = { path = "/src/**" }
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&invalid)
                .iter()
                .any(|error| error.contains(".when.path: expected a repository-relative"))
        );
    }

    #[test]
    fn every_cycle_needs_a_bound_and_all_possible_edges_are_checked() {
        let bounded: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "loop"
            kind = "review"
            max_visits = 2
            on_exhausted = "finish"
            next = "loop"
            [[workflows.demo.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        assert!(validate_workflows(&bounded).is_empty());

        let bypass: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "bounded"
            kind = "review"
            max_visits = 2
            on_exhausted = "finish"
            next = "bounded"
            [[workflows.demo.steps]]
            name = "loose-a"
            kind = "agent"
            next = "loose-b"
            [[workflows.demo.steps]]
            name = "loose-b"
            kind = "agent"
            next = "loose-a"
            [[workflows.demo.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&bypass)
                .iter()
                .any(|error| error.contains("cycle with no max_visits"))
        );

        let choice_cycle: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "decide"
            kind = "lead_decision"
            choices = ["decide"]
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&choice_cycle)
                .iter()
                .any(|error| error.contains("cycle with no max_visits"))
        );

        let exhaustion_cycle: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            [[workflows.demo.steps]]
            name = "bounded"
            kind = "review"
            max_visits = 1
            on_exhausted = "again"
            next = "finish"
            [[workflows.demo.steps]]
            name = "again"
            kind = "agent"
            next = "bounded"
            [[workflows.demo.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&exhaustion_cycle)
                .iter()
                .any(|error| error.contains("exhaustion transition can re-enter a cycle"))
        );
    }

    #[test]
    fn workflow_run_ceiling_must_be_positive() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflows.demo]
            max_total_step_runs = 0
            [[workflows.demo.steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&config)
                .iter()
                .any(|error| error.contains("max_total_step_runs: must be at least 1"))
        );
    }

    #[test]
    fn blank_chart_names_and_implicit_selection_targets_are_rejected() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [[workflow.select]]
            labels_any = ["security"]
            [workflows.""]
            [[workflows."".steps]]
            name = "finish"
            kind = "land"
            "#,
        )
        .unwrap();
        let errors = validate_workflows(&config);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("chart name must not be empty"))
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("workflow.select[0].workflow: must name"))
        );
    }

    #[test]
    fn undefined_transition_targets_are_rejected_for_both_forms() {
        for transition in [
            "next = \"missing-string-target\"",
            "next = [{ goto = \"missing-rule-target\" }]",
        ] {
            let source = format!(
                "[workflows.demo]\n[[workflows.demo.steps]]\nname = \"start\"\nkind = \"agent\"\n{transition}\n"
            );
            let errors = crate::config_validate::validate_str(&source);
            assert!(errors.iter().any(|error| {
                error.contains("names no step")
                    && (error.contains("missing-string-target")
                        || error.contains("missing-rule-target"))
            }));
        }
    }

    #[test]
    fn workflow_contract_keeps_json_round_trip_coverage() {
        let workflow: Workflow = toml::from_str(
            r#"
            max_total_step_runs = 12
            [[steps]]
            name = "check"
            kind = "gate"
            tasks = ["nextest"]
            when = { all = [{ label = "security" }, { tests = "test-failure" }] }
            next = [{ if = { verdict = "needs_human" }, goto = "check" }, { goto = "land" }]
            [[steps]]
            name = "land"
            kind = "land"
            "#,
        )
        .unwrap();
        let encoded = serde_json::to_string(&workflow).unwrap();
        let decoded: Workflow = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, workflow);
    }

    #[test]
    fn legacy_pipeline_chart_still_decodes_unchanged() {
        let mut config: crate::config::Config = toml::from_str(
            r#"
            [pipeline]
            [[pipeline.stages]]
            name = "code"
            agent = "codex"
            prompt = "Implement the change."
            next = "review"
            [[pipeline.stages]]
            name = "review"
            agent = "claude"
            prompt = "Review the change."
            "#,
        )
        .unwrap();
        config.post_process();
        assert_eq!(config.pipeline.stage_names(), vec!["code", "review"]);
        assert_eq!(config.pipeline.stages[0].next_name(), Some("review"));
        assert_eq!(
            config.workflows["pipeline"]
                .steps
                .iter()
                .map(|step| step.name.as_str())
                .collect::<Vec<_>>(),
            vec!["code", "review"]
        );
        assert!(validate_workflows(&config).is_empty());
    }

    #[test]
    fn user_defined_pipeline_workflow_is_rejected_as_reserved() {
        let config: crate::config::Config = toml::from_str(
            r#"
            [workflows.pipeline]
            [[workflows.pipeline.steps]]
            name = "custom"
            kind = "agent"
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&config)
                .iter()
                .any(|error| error.contains("workflows.pipeline: reserved"))
        );
    }

    #[test]
    fn workflow_value_types_round_trip_through_json() {
        let step: Step = toml::from_str(
            r#"name = "check"
kind = "custom"
when = { all = [{ label = "security" }, { verdict = "needs_human" }] }
agent = "reviewer"
prompt = "Check the change."
tasks = ["nextest"]
verdicts = ["pass", "fail", "needs_human"]
block_verdict = "needs_human"
block_severity = "high"
failover = "coder"
requires = ["parent_artifact"]
next = [{ if = { verdict = "needs_human" }, goto = "implement" }, { goto = "land" }]
"#,
        )
        .unwrap();
        let value = serde_json::to_value(&step).unwrap();
        assert_eq!(serde_json::from_value::<Step>(value).unwrap(), step);

        let transition: Transition = toml::from_str(
            r#"if = { label = "security" }
goto = "review"
"#,
        )
        .unwrap();
        let value = serde_json::to_value(&transition).unwrap();
        assert_eq!(
            serde_json::from_value::<Transition>(value).unwrap(),
            transition
        );

        let condition: Condition = toml::from_str(r#"all = [{ label = "security" }]"#).unwrap();
        let value = serde_json::to_value(&condition).unwrap();
        assert_eq!(
            serde_json::from_value::<Condition>(value).unwrap(),
            condition
        );
    }

    #[test]
    fn workflow_types_accept_supported_shapes_and_reject_unknown_fields() {
        let schema = serde_json::to_value(schemars::schema_for!(Step)).unwrap();
        assert!(schema.to_string().contains("\"custom\""));
        assert!(!schema.to_string().contains("\"finish\""));
        assert!(toml::from_str::<Step>("name='code'\nkind='agent'\nnext='review'").is_ok());
        assert!(toml::from_str::<Step>("name='code'\nkind='custom'").is_ok());
        assert!(toml::from_str::<Step>("name='code'\nkind='finish'").is_err());
        assert!(toml::from_str::<Step>(
            "name='code'\nkind='agent'\nnext=[{if={label='security'},goto='review'},{goto='land'}]"
        )
        .is_ok());
        assert!(toml::from_str::<Step>("name='code'\nkind='agent'\nunknown=true").is_err());
        assert!(toml::from_str::<Transition>("goto='review'\nunknown=true").is_err());
        assert!(toml::from_str::<Condition>("label='security'\nunknown=true").is_err());
    }

    #[test]
    fn documented_workflow_passes_generated_schema_and_config_validation() {
        let workflow = example_section("Declarative workflows", "Headless transport-error retry");
        let diagnostics = crate::config_validate::validate_str(&workflow);
        assert!(
            diagnostics.is_empty(),
            "documented chart errors: {diagnostics:#?}"
        );
    }

    #[test]
    fn validation_condition_accepts_inconclusive_but_rejects_unknown_test_class() {
        let accepted: crate::config::Config = toml::from_str(
            r#"
                [workflows.example]
                [[workflows.example.steps]]
                name = "finish"
                kind = "land"
                when = { tests = "inconclusive" }
            "#,
        )
        .unwrap();
        assert!(validate_workflows(&accepted).is_empty());

        let rejected: crate::config::Config = toml::from_str(
            r#"
                [workflows.example]
                [[workflows.example.steps]]
                name = "finish"
                kind = "land"
                when = { tests = "future-class" }
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&rejected)
                .iter()
                .any(|error| error.contains("unknown test class \"future-class\""))
        );
    }

    #[test]
    fn legacy_pipeline_chart_desugars_every_example_stage() {
        let pipeline_chart = example_section("Agent pipeline", "Declarative workflows");
        let mut config: crate::config::Config = toml::from_str(&pipeline_chart).unwrap();
        install_pipeline_workflow(&mut config);
        let workflow = &config.workflows["pipeline"];
        assert_eq!(
            workflow
                .steps
                .iter()
                .map(|step| step.name.as_str())
                .collect::<Vec<_>>(),
            vec!["architect", "code", "review", "integration-fixup"]
        );
        assert_eq!(workflow.steps[1].tasks, vec!["clippy", "nextest"]);
        assert_eq!(
            workflow
                .steps
                .iter()
                .map(|step| step.next.clone())
                .collect::<Vec<_>>(),
            vec![
                Some(Next::Step("code".to_string())),
                Some(Next::Step("review".to_string())),
                None,
                None,
            ]
        );
        assert!(
            workflow.steps[0]
                .prompt
                .as_deref()
                .is_some_and(|prompt| prompt.contains("Design the change for issue"))
        );
        assert!(
            workflow.steps[2]
                .prompt
                .as_deref()
                .is_some_and(|prompt| prompt.contains("Review stage"))
        );
        assert_eq!(
            workflow.steps[2].requires,
            vec![
                "parent_artifact".to_string(),
                "validation:green".to_string(),
                "approval".to_string(),
            ]
        );
        assert_eq!(workflow.start.as_deref(), Some("architect"));
        assert!(workflow.reserved);
    }

    #[test]
    fn shipped_help_legacy_charts_desugar() {
        let fixtures = [
            ("../../docs/help/workflows-engine.md", vec![vec!["implement", "review"]]),
            ("../../docs/help/configuration.md", vec![vec!["code", "review"]]),
            (
                "../../extensions/skills/pipeline/SKILL.md",
                vec![vec!["architect", "code", "review"]],
            ),
        ];
        for (relative_path, expected_charts) in fixtures {
            let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative_path);
            let markdown = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            let mut in_toml = false;
            let mut block = String::new();
            let mut charts = Vec::new();
            for line in markdown.lines() {
                if !in_toml && line.trim() == "```toml" {
                    in_toml = true;
                    block.clear();
                } else if in_toml && line.trim() == "```" {
                    if block.contains("[[pipeline.stages]]") {
                        charts.push(block.clone());
                    }
                    in_toml = false;
                } else if in_toml {
                    block.push_str(line);
                    block.push('\n');
                }
            }
            assert_eq!(charts.len(), expected_charts.len(), "{}", path.display());
            for (chart, expected_names) in charts.iter().zip(expected_charts) {
                let mut config: crate::config::Config =
                    toml::from_str(chart).unwrap_or_else(|error| {
                        panic!("invalid legacy chart in {}: {error}", path.display())
                    });
                let legacy_stages = config.pipeline.stages.clone();
                install_pipeline_workflow(&mut config);
                let workflow = &config.workflows["pipeline"];
                assert!(workflow.reserved, "{}", path.display());
                assert_eq!(
                    workflow.steps.iter().map(|step| step.name.as_str()).collect::<Vec<_>>(),
                    expected_names,
                    "{}",
                    path.display()
                );
                for (index, step) in workflow.steps.iter().enumerate() {
                    let legacy = &legacy_stages[index];
                    let expected_next = expected_names.get(index + 1).copied();
                    assert_eq!(
                        step.next,
                        expected_next.map(|next| Next::Step(next.to_string())),
                        "{}: {} next edge",
                        path.display(),
                        step.name
                    );
                    assert_eq!(step.agent.as_deref(), Some(legacy.agent.as_str()));
                    assert_eq!(step.prompt.as_deref(), Some(legacy.prompt.as_str()));
                    assert_eq!(step.requires, legacy.requires);
                    assert_eq!(step.tasks, legacy.validate);
                }
            }
        }
    }

    #[test]
    fn legacy_pipeline_lowering_preserves_policy_and_effective_launch() {
        let mut config: crate::config::Config = toml::from_str(
            r#"
            [pipeline]
            exec_env = "pipeline-env"

            [pipeline.supervisor]
            enabled = true
            validate_on_exit = false
            advance = true
            land = false
            approval_ttl_secs = 4321
            max_validations = 7
            land_requires = ["approval", "parent_report"]

            [[agents]]
            name = "worker"
            command = "codex"
            harness = "codex"
            model = "entry-model"
            permissions = ["Read", "Edit"]
            env = { SHARED = "agent", AGENT_ONLY = "yes" }

            [env.pipeline-env]
            [env." stage-env "]

            [[pipeline.stages]]
            name = "code"
            agent = "worker"
            prompt = "Implement."
            next = " review "
            requires = [" parent_artifact ", "approval"]
            validate = [" nextest ", "clippy"]
            concurrency = 3
            timeout_secs = 0
            on_blocked = "escalate"
            exec_env = " stage-env "
            harness = "claude"
            model = "stage-model"
            permissions = ["Bash", "Read"]
            env = { SHARED = "stage", STAGE_ONLY = "yes" }

            [[pipeline.stages]]
            name = "review"
            agent = "claude"
            prompt = "Review."
            "#,
        )
        .unwrap();

        install_pipeline_workflow(&mut config);
        let workflow = &config.workflows["pipeline"];
        assert_eq!(workflow.start.as_deref(), Some("code"));
        let supervisor = workflow.legacy_supervisor.as_ref().unwrap();
        assert!(supervisor.enabled);
        assert!(!supervisor.validate_on_exit);
        assert!(supervisor.advance);
        assert!(!supervisor.land);
        assert_eq!(supervisor.approval_ttl_secs, 4321);
        assert_eq!(supervisor.max_validations, 7);
        assert_eq!(supervisor.land_requires, vec!["approval", "parent_report"]);

        let lowered = &workflow.steps[0];
        assert_eq!(lowered.next, Some(Next::Step("review".to_string())));
        assert_eq!(lowered.requires, vec!["parent_artifact", "approval"]);
        assert_eq!(lowered.tasks, vec!["nextest", "clippy"]);
        let legacy = lowered.legacy.as_ref().unwrap();
        assert_eq!(
            legacy.on_blocked,
            crate::config_pipeline::OnBlocked::Escalate
        );
        assert_eq!(legacy.concurrency, 3);
        assert_eq!(legacy.timeout_secs, 0, "zero timeout is preserved");
        assert_eq!(legacy.exec_env.as_deref(), Some(" stage-env "));

        let launch = legacy.launch.as_ref().unwrap();
        assert_eq!(launch.harness, "claude");
        assert_eq!(launch.model.as_deref(), Some("stage-model"));
        assert_eq!(launch.permissions, vec!["Bash", "Read"]);
        assert_eq!(launch.env["SHARED"], "stage");
        assert_eq!(launch.env["AGENT_ONLY"], "yes");
        assert_eq!(launch.env["STAGE_ONLY"], "yes");
        assert_eq!(
            launch,
            &crate::agent_task::effective_agent(&config, "worker", Some("code")).unwrap()
        );

        let defaulted = workflow.steps[1].legacy.as_ref().unwrap();
        assert_eq!(defaulted.concurrency, 1);
        assert_eq!(defaulted.timeout_secs, 3600);
        assert_eq!(defaulted.exec_env.as_deref(), Some("pipeline-env"));
        assert_eq!(defaulted.launch.as_ref().unwrap().harness, "claude");
    }

    #[test]
    fn preserving_internal_pipeline_rebuilds_from_the_updated_config() {
        let mut current: crate::config::Config = toml::from_str(
            r#"
            [[pipeline.stages]]
            name = "code"
            prompt = "Original prompt."
            "#,
        )
        .unwrap();
        install_pipeline_workflow(&mut current);

        let mut next = current.clone();
        next.pipeline.stages[0].prompt = "Updated prompt.".to_string();
        preserve_internal_pipeline(&current, &mut next, "pipeline.stages.0.prompt");

        assert_eq!(
            next.workflows["pipeline"].steps[0].prompt.as_deref(),
            Some("Updated prompt.")
        );
    }

    #[test]
    fn legacy_pipeline_lowering_keeps_launch_errors_and_empty_chart_inert() {
        let mut invalid: crate::config::Config = toml::from_str(
            r#"
            [[agents]]
            name = "worker"
            command = "codex"

            [[pipeline.stages]]
            name = "code"
            agent = "worker"
            prompt = "Implement."
            harness = "unknown-harness"
            "#,
        )
        .unwrap();
        install_pipeline_workflow(&mut invalid);
        let launch_error = invalid.workflows["pipeline"].steps[0]
            .legacy
            .as_ref()
            .unwrap()
            .launch
            .as_ref()
            .unwrap_err();
        let legacy_error =
            crate::agent_task::effective_agent(&invalid, "worker", Some("code")).unwrap_err();
        assert_eq!(launch_error, &legacy_error);

        let mut invalid_permissions: crate::config::Config = toml::from_str(
            r#"
            [[pipeline.stages]]
            name = "code"
            agent = "codex"
            prompt = "Implement."
            permissions = ["Read"]
            "#,
        )
        .unwrap();
        install_pipeline_workflow(&mut invalid_permissions);
        let permission_error = invalid_permissions.workflows["pipeline"].steps[0]
            .legacy
            .as_ref()
            .unwrap()
            .launch
            .as_ref()
            .unwrap_err();
        let legacy_permission_error =
            crate::agent_task::effective_agent(&invalid_permissions, "codex", Some("code"))
                .unwrap()
                .permission_args()
                .unwrap_err();
        assert_eq!(permission_error, &legacy_permission_error);

        let mut empty = crate::config::Config::default();
        install_pipeline_workflow(&mut empty);
        let workflow = &empty.workflows["pipeline"];
        assert!(workflow.reserved);
        assert!(workflow.legacy_supervisor.is_none());
        assert!(workflow.steps.iter().all(|step| step.legacy.is_none()));
    }

    #[test]
    fn legacy_pipeline_lowering_uses_post_processed_agent_defaults() {
        let mut config: crate::config::Config = toml::from_str(
            r#"
            [[tools]]
            name = "claude"
            command = "claude"
            harness = "claude"
            model = "tool-model"

            [[pipeline.stages]]
            name = "code"
            agent = "claude"
            prompt = "Implement."
            "#,
        )
        .unwrap();

        config.post_process();
        let lowered = config.workflows["pipeline"].steps[0]
            .legacy
            .as_ref()
            .unwrap()
            .launch
            .as_ref()
            .unwrap();
        let legacy = crate::agent_task::effective_agent(&config, "claude", Some("code")).unwrap();
        assert_eq!(lowered, &legacy);
        assert_eq!(lowered.model, None);
    }

    #[test]
    fn validation_condition_accepts_known_classes_and_rejects_unknown_classes() {
        let accepted: crate::config::Config = toml::from_str(
            r#"
                [workflows.example]
                [[workflows.example.steps]]
                name = "finish"
                kind = "land"
                when = { tests = "inconclusive" }
            "#,
        )
        .unwrap();
        assert!(validate_workflows(&accepted).is_empty());

        let rejected: crate::config::Config = toml::from_str(
            r#"
                [workflows.example]
                [[workflows.example.steps]]
                name = "finish"
                kind = "land"
                when = { tests = "future-class" }
            "#,
        )
        .unwrap();
        assert!(
            validate_workflows(&rejected)
                .iter()
                .any(|error| error.contains("unknown test class \"future-class\""))
        );
    }

    #[test]
    fn shipped_pipeline_workflow_golden_has_minimal_stages_and_edges() {
        let workflow = default_pipeline_workflow();
        assert_eq!(
            workflow
                .steps
                .iter()
                .map(|step| step.name.as_str())
                .collect::<Vec<_>>(),
            vec!["implement", "review", "gate", "land"]
        );
        assert_eq!(
            workflow.steps[0].next,
            Some(Next::Step("review".to_string()))
        );
        assert_eq!(workflow.steps[1].next, Some(Next::Step("gate".to_string())));
        assert_eq!(workflow.steps[2].next, Some(Next::Step("land".to_string())));
        assert_eq!(workflow.steps[3].next, None);
        assert!(workflow.steps[2].tasks.is_empty());
    }

    #[test]
    fn default_config_pipeline_gate_does_not_require_a_repository_task_name() {
        let config = crate::config::Config::default();
        let gate = config.workflows["pipeline"]
            .steps
            .iter()
            .find(|step| step.kind == WorkflowStepKind::Gate)
            .expect("default pipeline has its gate step");
        assert!(gate.tasks.is_empty());
        assert!(validate_workflows(&config).is_empty());
    }
}
