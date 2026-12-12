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
    /// Steps in stable declaration order.
    pub steps: Vec<Step>,
}

/// One named step in a workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Step {
    pub name: String,
    /// `agent`, `gate`, `review`, `finish`, or `lead_decision`.
    pub kind: String,
    pub agent: Option<String>,
    pub tasks: Vec<String>,
    pub inputs: Vec<String>,
    pub after: Vec<String>,
    pub verdict_of: Option<String>,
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
    pub harness: Option<String>,
    pub model: Option<String>,
    /// A string is the legacy unconditional edge; a list is an ordered rule set.
    pub next: Option<Next>,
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
    pub all: Vec<Condition>,
    pub any: Vec<Condition>,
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
        if selection.workflow.trim() != selection.workflow {
            errors.push(format!(
                "workflow.select[{index}].workflow: surrounding whitespace is not allowed"
            ));
        }
        if !config.workflows.contains_key(&selection.workflow) {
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
        if !config.workflows.contains_key(name) {
            errors.push(format!(
                "workflow.default: {name:?} names no configured workflow"
            ));
        }
    }

    for (workflow_name, workflow) in &config.workflows {
        let prefix = format!("workflows.{workflow_name}");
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
            if !matches!(
                step.kind.as_str(),
                "agent" | "gate" | "review" | "finish" | "lead_decision"
            ) {
                errors.push(format!(
                    "{prefix}.steps[{index}].kind: {:?} is not a supported workflow step kind",
                    step.kind
                ));
            }
            if step.kind == "lead_decision" && step.choices.is_empty() {
                errors.push(format!(
                    "{prefix}.steps[{index}].choices: lead_decision requires at least one choice"
                ));
            }
            if step.kind != "lead_decision" && !step.choices.is_empty() {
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
        let cyclic_steps = cyclic_step_names(workflow);
        if !cyclic_steps.is_empty()
            && !cyclic_steps.iter().any(|name| {
                workflow.steps.iter().any(|step| {
                    step.name == name.as_str()
                        && (step.max_visits.is_some() || step.max_step_runs.is_some())
                })
            })
        {
            errors.push(format!(
                "{prefix}.steps: workflow contains a cycle with no max_visits or max_step_runs bound"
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
    let combinators = usize::from(!condition.all.is_empty())
        + usize::from(!condition.any.is_empty())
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
    if !condition.all.is_empty() && condition.all.len() < 2 {
        errors.push(format!("{label}.all: requires at least two conditions"));
    }
    if !condition.any.is_empty() && condition.any.len() < 2 {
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
    if let Some(verdict) = condition.verdict.as_deref()
        && !matches!(verdict, "pass" | "fail" | "revise" | "blocked" | "none")
    {
        errors.push(format!("{label}.verdict: unknown verdict {verdict:?}"));
    }
    if let Some(tests) = condition.tests.as_deref()
        && !matches!(
            tests,
            "green"
                | "compile_error"
                | "test_failure"
                | "lint_finding"
                | "inconclusive"
                | "environment_error"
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
    for (key, children) in [("all", &condition.all), ("any", &condition.any)] {
        for (index, child) in children.iter().enumerate() {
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

fn cyclic_step_names(workflow: &Workflow) -> BTreeSet<String> {
    let names: BTreeSet<String> = workflow
        .steps
        .iter()
        .map(|step| step.name.clone())
        .collect();
    let mut cyclic = BTreeSet::new();
    for step in &workflow.steps {
        let targets: Vec<&str> = match &step.next {
            None => Vec::new(),
            Some(Next::Step(target)) => vec![target],
            Some(Next::Rules(rules)) => rules.iter().map(|rule| rule.goto.as_str()).collect(),
        };
        for target in targets {
            if names.contains(target)
                && can_reach(workflow, target, &step.name, &mut BTreeSet::new())
            {
                cyclic.insert(step.name.clone());
                cyclic.insert(target.to_string());
            }
        }
    }
    cyclic
}

fn can_reach(workflow: &Workflow, from: &str, goal: &str, seen: &mut BTreeSet<String>) -> bool {
    if from == goal {
        return true;
    }
    if !seen.insert(from.to_string()) {
        return false;
    }
    let Some(step) = workflow.steps.iter().find(|step| step.name == from) else {
        return false;
    };
    match &step.next {
        None => false,
        Some(Next::Step(target)) => can_reach(workflow, target, goal, seen),
        Some(Next::Rules(rules)) => rules
            .iter()
            .any(|rule| can_reach(workflow, &rule.goto, goal, seen)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            kind = "finish"
            [workflows.audit]
            [[workflows.audit.steps]]
            name = "done"
            kind = "finish"
            [workflows.urgent]
            [[workflows.urgent.steps]]
            name = "done"
            kind = "finish"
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
            kind = "finish"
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
            kind = "finish"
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
        assert!(
            errors
                .iter()
                .any(|error| error.contains("no max_visits or max_step_runs bound"))
        );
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
            kind = "finish"
            "#,
        )
        .unwrap();
        let errors = validate_workflows(&config);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("choices: lead_decision"))
        );
        assert!(errors.iter().any(|error| error.contains(".choices:")));
        assert!(errors.iter().any(|error| error.contains("on_exhausted")));
    }

    #[test]
    fn legacy_pipeline_chart_still_decodes_unchanged() {
        let config: crate::config::Config = toml::from_str(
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
        assert_eq!(config.pipeline.stage_names(), vec!["code", "review"]);
        assert_eq!(config.pipeline.stages[0].next_name(), Some("review"));
        assert!(config.workflows.is_empty());
        assert!(validate_workflows(&config).is_empty());
    }
}
