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
    /// Status text for the most recent key or runtime response.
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
                self.status = None;
                self.scroll = 0;
                Some(WorkerCommand::Send {
                    worker: self.row.id.clone(),
                    message,
                })
            }
            PaneKey::Esc => match row_action(WorkerVerb::Interrupt, &self.row) {
                Ok(command) => {
                    self.status = Some("interrupt pending".into());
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

    /// Apply an asynchronous runtime response. Draft text and sent echoes are
    /// updated only after the provider accepts the operation.
    pub(crate) fn command_result(
        &mut self,
        command: &WorkerCommand,
        result: Result<(), String>,
    ) {
        match result {
            Ok(()) => match command {
                WorkerCommand::Send { message, .. } => {
                    if self.input.as_str() == message {
                        self.input.clear();
                    }
                    self.transcript.push_sent(message);
                    self.status = Some("message sent".into());
                }
                WorkerCommand::Interrupt { .. } => {
                    self.status = Some("interrupt accepted".into());
                }
                _ => self.status = Some(format!("{} complete", command_name(command))),
            },
            Err(reason) => self.status = Some(format!("{} failed: {reason}", command_name(command))),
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
        hints.join(&format!(" {} ", crate::caps::active_glyphs().middot))
    }

    /// The pane as `rows` rows of exactly `cols` cells.
    pub(crate) fn render(&self, cols: usize, rows: usize) -> Vec<String> {
        let mut right = format!("{} {}", self.row.chip.label(), self.row.spend());
        if let Some(badge) = self.row.badge {
            right.push(' ');
            right.push_str(badge.label());
        }
        let glyphs = crate::caps::active_glyphs();
        let mut out = vec![
            text::spread(&format!("{} {}", self.row.id, self.row.who()), &right, cols),
            glyphs.box_h.repeat(cols),
        ];
        let body = rows.saturating_sub(CHROME_ROWS);
        out.extend(self.transcript.render(cols, body, self.scroll));
        let status = self.status.clone().unwrap_or_else(|| self.hints());
        out.push(text::fit(&format!("{} {status}", glyphs.box_h), cols));
        let input = match availability(WorkerVerb::Send, &self.row) {
            Availability::Enabled => format!("> {}", self.input),
            Availability::Disabled(reason) => format!("(send disabled: {reason})"),
        };
        out.push(text::fit(&input, cols));
        out.truncate(rows);
        out
    }
}

fn command_name(command: &WorkerCommand) -> &'static str {
    match command {
        WorkerCommand::Send { .. } => "send",
        WorkerCommand::Interrupt { .. } => "interrupt",
        WorkerCommand::Approve { .. } => "approval",
        WorkerCommand::Collect { .. } => "collect",
        WorkerCommand::Cancel { .. } => "cancel",
        WorkerCommand::RaiseBudget { .. } => "raise budget",
        WorkerCommand::OpenUrl { .. } => "open on provider",
    }
}
