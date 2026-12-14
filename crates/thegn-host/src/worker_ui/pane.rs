//! The worker pane: header, event-backed transcript, status row and input
//! line. Enter sends the input (`send`), Esc interrupts (`interrupt`); a verb
//! the provider or the worker's state does not allow shows why instead.

use super::row::WorkerRowView;
use super::text;
use super::transcript::WorkerTranscript;
use super::verbs::{Availability, WorkerCommand, WorkerVerb, availability, row_action};

/// Rows the pane spends on chrome (header, rule, status, input).
const CHROME_ROWS: usize = 4;

/// A key the worker pane handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneKey {
    Char(char),
    Backspace,
    Enter,
    Esc,
    ScrollUp(usize),
    ScrollDown(usize),
    OpenOnProvider,
}

#[derive(Debug, Clone)]
pub(crate) struct WorkerPane {
    pub row: WorkerRowView,
    pub transcript: WorkerTranscript,
    input: String,
    scroll: usize,
    /// One-shot status text (a disabled verb's reason); cleared by the next
    /// accepted key.
    status: Option<String>,
}

impl WorkerPane {
    pub(crate) fn new(row: WorkerRowView) -> Self {
        Self {
            row,
            transcript: WorkerTranscript::default(),
            input: String::new(),
            scroll: 0,
            status: None,
        }
    }

    pub(crate) fn input(&self) -> &str {
        &self.input
    }

    pub(crate) fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    fn refuse(&mut self, verb: WorkerVerb, reason: &str) -> Option<WorkerCommand> {
        self.status = Some(format!("{} unavailable: {reason}", verb.label()));
        None
    }

    /// Handle one key; returns the command to run, if any.
    pub(crate) fn handle_key(&mut self, key: PaneKey) -> Option<WorkerCommand> {
        match key {
            PaneKey::Char(ch) => {
                if let Availability::Disabled(reason) = availability(WorkerVerb::Send, &self.row) {
                    return self.refuse(WorkerVerb::Send, reason);
                }
                self.status = None;
                self.input.push(ch);
                None
            }
            PaneKey::Backspace => {
                self.input.pop();
                None
            }
            PaneKey::Enter => {
                if let Availability::Disabled(reason) = availability(WorkerVerb::Send, &self.row) {
                    return self.refuse(WorkerVerb::Send, reason);
                }
                let message = self.input.trim().to_string();
                if message.is_empty() {
                    return None;
                }
                self.input.clear();
                self.status = None;
                self.scroll = 0;
                self.transcript.push_sent(&message);
                Some(WorkerCommand::Send {
                    worker: self.row.id.clone(),
                    message,
                })
            }
            PaneKey::Esc => match row_action(WorkerVerb::Interrupt, &self.row) {
                Ok(command) => {
                    self.status = Some("interrupt sent".into());
                    Some(command)
                }
                Err(reason) => self.refuse(WorkerVerb::Interrupt, reason),
            },
            PaneKey::OpenOnProvider => match row_action(WorkerVerb::OpenOnProvider, &self.row) {
                Ok(command) => Some(command),
                Err(reason) => self.refuse(WorkerVerb::OpenOnProvider, reason),
            },
            PaneKey::ScrollUp(n) => {
                self.scroll = self.scroll.saturating_add(n);
                None
            }
            PaneKey::ScrollDown(n) => {
                self.scroll = self.scroll.saturating_sub(n);
                None
            }
        }
    }

    fn hints(&self) -> String {
        let mut hints = Vec::new();
        for (verb, key) in [
            (WorkerVerb::Send, "Enter send"),
            (WorkerVerb::Interrupt, "Esc interrupt"),
            (WorkerVerb::OpenOnProvider, "^O open on provider"),
        ] {
            if availability(verb, &self.row).is_enabled() {
                hints.push(key);
            }
        }
        hints.join(" · ")
    }

    /// The pane as `rows` rows of exactly `cols` cells.
    pub(crate) fn render(&self, cols: usize, rows: usize) -> Vec<String> {
        let mut right = format!("{} {}", self.row.chip.label(), self.row.spend());
        if let Some(badge) = self.row.badge {
            right.push(' ');
            right.push_str(badge.label());
        }
        let mut out = vec![
            text::spread(&format!("{} {}", self.row.id, self.row.who()), &right, cols),
            "─".repeat(cols),
        ];
        let body = rows.saturating_sub(CHROME_ROWS);
        out.extend(self.transcript.render(cols, body, self.scroll));
        let status = self.status.clone().unwrap_or_else(|| self.hints());
        out.push(text::fit(&format!("─ {status}"), cols));
        let input = match availability(WorkerVerb::Send, &self.row) {
            Availability::Enabled => format!("> {}", self.input),
            Availability::Disabled(reason) => format!("(send disabled: {reason})"),
        };
        out.push(text::fit(&input, cols));
        out.truncate(rows);
        out
    }
}
