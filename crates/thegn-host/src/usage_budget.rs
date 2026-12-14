//! Host-edge formatting and routing facts for model-proxy budget-cap alerts.

use thegn_core::budget_alert::BudgetBreachFact;
use thegn_core::notification::NotificationKind;
use thegn_core::terminal_text::is_terminal_sensitive;

/// A bounded notification projection: exactly one stable fact per breached
/// scope/window/dimension, with no changing spend value in its identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BudgetNotification {
    pub kind: &'static str,
    pub source_ref: String,
    pub message: String,
    pub worktree: String,
}

/// Notification strings eventually reach termwiz `Change::Text`, where CR/LF
/// are cursor movement rather than inert glyphs. Scope names are configured
/// text (and worktree paths are valid Unix strings), so make controls visible
/// instead of letting them escape the notification's clip rectangle.
fn safe_scope_text(scope: &str) -> String {
    let mut safe = String::with_capacity(scope.len());
    for c in scope.chars() {
        if c == '\\' {
            safe.push_str("\\\\");
        } else if is_terminal_sensitive(c) {
            safe.extend(c.escape_default());
        } else {
            safe.push(c);
        }
    }
    safe
}

pub(crate) fn notification(fact: &BudgetBreachFact) -> BudgetNotification {
    let dimension = fact.dimension.as_str();
    let safe_scope = safe_scope_text(&fact.scope);
    let scope = if safe_scope.is_empty() {
        "unknown scope".to_string()
    } else {
        safe_scope
    };
    BudgetNotification {
        kind: NotificationKind::UsageLimit.as_str(),
        source_ref: format!(
            "model-proxy-budget:{scope}:{}:{dimension}",
            fact.window_start_ms
        ),
        message: format!("Model-proxy {dimension} budget reached for {scope}"),
        worktree: fact
            .scope
            .strip_prefix("worktree:")
            .filter(|path| !path.is_empty() && !path.chars().any(is_terminal_sensitive))
            .unwrap_or("")
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::budget_alert::BudgetDimension;

    fn fact(scope: &str, dimension: BudgetDimension) -> BudgetBreachFact {
        BudgetBreachFact {
            scope: scope.into(),
            window_start_ms: 1234,
            spent_tokens: 99,
            spent_cost: 1.25,
            dimension,
        }
    }

    #[test]
    fn source_key_is_stable_and_dimension_specific() {
        let token = notification(&fact("agent:alice", BudgetDimension::Tokens));
        let cost = notification(&fact("agent:alice", BudgetDimension::Cost));
        assert_eq!(token.kind, "usage_limit");
        assert_eq!(
            token.source_ref,
            "model-proxy-budget:agent:alice:1234:tokens"
        );
        assert_eq!(cost.source_ref, "model-proxy-budget:agent:alice:1234:cost");
        assert_eq!(
            notification(&fact("agent:alice", BudgetDimension::Tokens)),
            token
        );
    }

    #[test]
    fn message_distinguishes_token_and_cost_caps() {
        assert_eq!(
            notification(&fact("global", BudgetDimension::Tokens)).message,
            "Model-proxy tokens budget reached for global"
        );
        assert_eq!(
            notification(&fact("global", BudgetDimension::Cost)).message,
            "Model-proxy cost budget reached for global"
        );
    }

    #[test]
    fn only_nonempty_worktree_scopes_route_to_a_worktree() {
        assert_eq!(
            notification(&fact("worktree:/repo/wt", BudgetDimension::Tokens)).worktree,
            "/repo/wt"
        );
        assert!(
            notification(&fact("worktree:", BudgetDimension::Tokens))
                .worktree
                .is_empty()
        );
        assert!(
            notification(&fact("workspace:/repo", BudgetDimension::Tokens))
                .worktree
                .is_empty()
        );
    }

    #[test]
    fn empty_and_unknown_scopes_degrade_safely() {
        let empty = notification(&fact("", BudgetDimension::Cost));
        assert_eq!(
            empty.message,
            "Model-proxy cost budget reached for unknown scope"
        );
        assert!(empty.worktree.is_empty());

        let unknown = notification(&fact("custom", BudgetDimension::Tokens));
        assert_eq!(
            unknown.message,
            "Model-proxy tokens budget reached for custom"
        );
        assert!(unknown.worktree.is_empty());
    }

    #[test]
    fn control_characters_cannot_escape_notification_rendering() {
        let alert = notification(&fact(
            "worktree:/repo/evil\r\nname",
            BudgetDimension::Tokens,
        ));
        assert_eq!(
            alert.source_ref,
            "model-proxy-budget:worktree:/repo/evil\\r\\nname:1234:tokens"
        );
        assert_eq!(
            alert.message,
            "Model-proxy tokens budget reached for worktree:/repo/evil\\r\\nname"
        );
        assert!(!alert.source_ref.chars().any(char::is_control));
        assert!(!alert.message.chars().any(char::is_control));
        assert!(alert.worktree.is_empty());
    }

    #[test]
    fn unicode_format_characters_are_escaped_and_cannot_route_to_a_worktree() {
        let alert = notification(&fact("worktree:/repo/\u{202e}evil", BudgetDimension::Tokens));

        assert_eq!(
            alert.source_ref,
            "model-proxy-budget:worktree:/repo/\\u{202e}evil:1234:tokens"
        );
        assert_eq!(
            alert.message,
            "Model-proxy tokens budget reached for worktree:/repo/\\u{202e}evil"
        );
        assert!(!alert.source_ref.chars().any(is_terminal_sensitive));
        assert!(!alert.message.chars().any(is_terminal_sensitive));
        assert!(alert.worktree.is_empty());
    }

    #[test]
    fn escaped_scope_identities_distinguish_format_characters_from_escape_text() {
        let actual = notification(&fact(
            "worktree:/repo/\u{202e}evil",
            BudgetDimension::Tokens,
        ));
        let literal = notification(&fact(
            r"worktree:/repo/\u{202e}evil",
            BudgetDimension::Tokens,
        ));

        assert_ne!(actual.source_ref, literal.source_ref);
        assert_ne!(actual.message, literal.message);
        assert!(actual.worktree.is_empty());
        assert_eq!(literal.worktree, r"/repo/\u{202e}evil");
        assert_eq!(
            actual.source_ref,
            "model-proxy-budget:worktree:/repo/\\u{202e}evil:1234:tokens"
        );
        assert_eq!(
            literal.source_ref,
            "model-proxy-budget:worktree:/repo/\\\\u{202e}evil:1234:tokens"
        );
    }
}
