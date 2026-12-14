//! Worker approval requests as inbox items. The item shows the exact command
//! the worker asks to run (secret-redacted, never paraphrased); Allow and Deny
//! both resolve through `workers.approve`.

use super::text;
use super::verbs::WorkerCommand;

/// One open approval request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalItem {
    pub worker: String,
    pub provider: String,
    pub request_id: String,
    /// The requested command, verbatim apart from secret redaction.
    pub command: String,
}

/// The operator's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalChoice {
    Allow,
    Deny,
}

impl ApprovalItem {
    /// Build from the ledger's open approvals (`(request_id, summary)` pairs,
    /// as `WorkerLedger::open_approvals` returns them).
    pub(crate) fn from_open(
        worker: &str,
        provider: &str,
        open: &[(String, String)],
    ) -> Vec<ApprovalItem> {
        open.iter()
            .map(|(request_id, summary)| ApprovalItem {
                worker: worker.to_string(),
                provider: provider.to_string(),
                request_id: request_id.clone(),
                command: text::redact(summary).trim().to_string(),
            })
            .collect()
    }

    /// Inbox source reference: stable per request, so a re-listed request
    /// updates its row instead of adding one.
    pub(crate) fn source_ref(&self) -> String {
        format!("worker:{}:approval:{}", self.worker, self.request_id)
    }

    /// The answer as a runtime command.
    pub(crate) fn resolve(&self, choice: ApprovalChoice) -> WorkerCommand {
        WorkerCommand::Approve {
            worker: self.worker.clone(),
            request_id: self.request_id.clone(),
            allow: choice == ApprovalChoice::Allow,
        }
    }

    /// Map an inbox key to a choice: `a` allows, `d` denies.
    pub(crate) fn choice_for_key(key: char) -> Option<ApprovalChoice> {
        match key {
            'a' | 'A' => Some(ApprovalChoice::Allow),
            'd' | 'D' => Some(ApprovalChoice::Deny),
            _ => None,
        }
    }

    /// The inbox item, `cols` cells wide: a title row, the exact command
    /// (wrapped, never truncated), and the action row.
    pub(crate) fn render(&self, cols: usize) -> Vec<String> {
        let mut out = vec![text::fit(
            &format!("{} wants to run ({})", self.provider, self.worker),
            cols,
        )];
        for line in self.command.lines() {
            for row in text::wrap(&format!("  $ {line}"), cols) {
                out.push(text::fit(&row, cols));
            }
        }
        out.push(text::fit("  [a] Allow   [d] Deny", cols));
        out
    }
}
