//! The Info screen (`open-info`): the daemon's report for the selected
//! worktree, in a read-only dialog.
//!
//! The daemon builds the report (`GET /v1/info`, the document `thegn info
//! --json` prints) and decides how much of it this connection may read; the
//! client only lays it out. A connection without admin rights is told what
//! was withheld, and the dialog says so rather than looking complete.

use serde_json::Value;

use super::reqs::ReqKind;
use super::{App, Effect, NetCmd};
use crate::app::dialog::Dialog;
use crate::surfaces::toast::Level;

/// Most report lines the dialog shows before it points at `thegn info`: the
/// dialog does not scroll.
const MAX_LINES: usize = 24;

impl App {
    /// Ask the daemon for placement inspection bound to the selected worktree.
    pub(super) fn inspect_placement(&mut self, fx: &mut Vec<Effect>) {
        let Some(worktree) = self.panel_worktree() else {
            self.notify(
                Level::Warn,
                "placement unavailable: select a worktree first",
            );
            return;
        };
        let req = self.surfaces.reqs.issue(ReqKind::Placement);
        fx.push(Effect::Net(NetCmd::ReadPlacementInspect { req, worktree }));
    }

    /// Apply a placement inspection only while the request and selection still match.
    pub(super) fn on_placement_inspect_read(
        &mut self,
        req: u64,
        worktree: &str,
        result: Result<thegn_proto::control_dto::PlacementInspectReply, String>,
    ) {
        if !self.surfaces.reqs.accepts(ReqKind::Placement, req) {
            return;
        }
        self.surfaces.reqs.retire(ReqKind::Placement);
        if self.panel_worktree().as_deref() != Some(worktree) {
            return;
        }
        match result {
            Ok(reply) if reply.worktree == worktree => {
                if self.dialog.is_some()
                    || self.palette.is_some()
                    || self.surfaces.overlay.is_some()
                {
                    return;
                }
                let mut lines = vec![format!("Worktree: {worktree}"), String::new()];
                match reply.plan {
                    Some(plan) => {
                        lines.push("Fresh plan (read-only dry run)".into());
                        lines.push(format!(
                            "  Decision: {} → {}",
                            plan.decision,
                            if plan.chosen.is_empty() {
                                "-"
                            } else {
                                &plan.chosen
                            }
                        ));
                        append_candidate_lines(&mut lines, &plan.candidates);
                    }
                    None => {
                        lines.push("Fresh plan unavailable (engine off or not applicable)".into())
                    }
                }
                lines.push(String::new());
                match reply.last_decision {
                    Some(decision) => {
                        lines.push("Last recorded decision".into());
                        lines.push(format!(
                            "  Decision: {} → {}",
                            decision.decision,
                            if decision.chosen.is_empty() {
                                "-"
                            } else {
                                &decision.chosen
                            }
                        ));
                        append_candidate_lines(&mut lines, &decision.candidates);
                    }
                    None => lines.push("Last recorded decision: no decisions recorded".into()),
                }
                self.open_dialog(Dialog::info_report("Placement inspection", lines));
            }
            Ok(_) => {}
            Err(error) => self.notify(
                Level::Warn,
                &format!("could not inspect placement: {error}"),
            ),
        }
    }

    /// `open-info`: ask the daemon for the selected worktree's report.
    pub(super) fn open_info(&mut self, fx: &mut Vec<Effect>) {
        let Some(worktree) = self.panel_worktree() else {
            self.notify(Level::Warn, "info unavailable: select a worktree first");
            return;
        };
        let req = self.surfaces.reqs.issue(ReqKind::Info);
        fx.push(Effect::Net(NetCmd::ReadInfo { req, worktree }));
    }

    /// The report arrived (or could not be read): open it, unless the user has
    /// opened something else while the read was out, or asked again since.
    pub(super) fn on_info_read(&mut self, req: u64, worktree: &str, result: Result<Value, String>) {
        if !self.surfaces.reqs.accepts(ReqKind::Info, req) {
            return;
        }
        self.surfaces.reqs.retire(ReqKind::Info);
        match result {
            Ok(reply) => {
                if self.dialog.is_some()
                    || self.palette.is_some()
                    || self.surfaces.overlay.is_some()
                {
                    return;
                }
                let name = self
                    .worktrees
                    .iter()
                    .find(|w| w.path == worktree)
                    .map_or_else(|| worktree.to_string(), |w| w.branch.clone());
                self.open_dialog(Dialog::info_report(
                    &format!("Info: {name}"),
                    report_lines(&reply),
                ));
            }
            Err(error) => {
                self.notify(
                    Level::Warn,
                    &format!("could not build the Info screen: {error}"),
                );
                self.input_chrome();
            }
        }
    }
}

fn append_candidate_lines(
    lines: &mut Vec<String>,
    candidates: &[thegn_proto::control_dto::PlacementCandidate],
) {
    if candidates.is_empty() {
        lines.push("  No candidate details".into());
        return;
    }
    for candidate in candidates {
        if candidate.outcome == "eligible" {
            lines.push(format!("  {}: eligible", candidate.host));
        } else {
            lines.push(format!(
                "  {}: excluded — {}",
                candidate.host, candidate.outcome
            ));
        }
    }
}

/// One report field as `  label: value`, in the words of `thegn info`. `None`
/// for a field this client does not understand: a newer daemon's extra shape
/// is skipped, never guessed at.
fn field_line(field: &Value) -> Option<String> {
    let label = field.get("label")?.as_str()?;
    let shown = field.get("shown")?;
    let value = match shown.get("state")?.as_str()? {
        "value" => shown.get("value")?.as_str()?.to_string(),
        "unset" => "(unset)".to_string(),
        "not_measured" => "not measured".to_string(),
        "unknown" => format!(
            "unknown: {}",
            shown.get("value").and_then(Value::as_str).unwrap_or("")
        ),
        _ => return None,
    };
    Some(format!("  {label}: {value}"))
}

/// The body lines of one section of fields, headed by `title`; empty when the
/// section has none.
fn field_section(report: &Value, key: &str, title: &str) -> Vec<String> {
    let rows: Vec<String> = report
        .get(key)
        .and_then(Value::as_array)
        .map(|fields| fields.iter().filter_map(field_line).collect())
        .unwrap_or_default();
    if rows.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![title.to_string()];
    lines.extend(rows);
    lines
}

/// Backend candidates: `  name: state, isolation (chosen)`.
fn backend_section(report: &Value) -> Vec<String> {
    let rows: Vec<String> = report
        .get("backends")
        .and_then(Value::as_array)
        .map(|backends| {
            backends
                .iter()
                .filter_map(|backend| {
                    let name = backend.get("name")?.as_str()?;
                    let state = backend.get("state")?.as_str()?;
                    let mut text = format!("  {name}: {state}");
                    if let Some(isolation) = backend.get("isolation").and_then(Value::as_str) {
                        text.push_str(", ");
                        text.push_str(isolation);
                    }
                    if backend.get("chosen").and_then(Value::as_bool) == Some(true) {
                        text.push_str(" (chosen)");
                    }
                    Some(text)
                })
                .collect()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["BACKEND CANDIDATES".to_string()];
    lines.extend(rows);
    lines
}

/// Live sessions: `  program: id, attached N`.
fn session_section(report: &Value) -> Vec<String> {
    let rows: Vec<String> = report
        .get("sessions")
        .and_then(Value::as_array)
        .map(|sessions| {
            sessions
                .iter()
                .filter_map(|session| {
                    Some(format!(
                        "  {}: {}, attached {}",
                        session.get("program")?.as_str()?,
                        session.get("id")?.as_str()?,
                        session.get("attached")?.as_u64()?
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["SESSIONS".to_string()];
    lines.extend(rows);
    lines
}

/// The dialog's lines for the daemon's `info.get` reply: the report's sections
/// in the order `thegn info` prints them, cut at [`MAX_LINES`] with a pointer
/// to the full report, then — always — what the daemon withheld.
pub(super) fn report_lines(reply: &Value) -> Vec<String> {
    let report = reply.get("report").unwrap_or(&Value::Null);
    let mut body = Vec::new();
    body.extend(field_section(report, "workspace", "WORKSPACE"));
    body.extend(field_section(report, "worktree", "WORKTREE"));
    body.extend(field_section(report, "settings", "EFFECTIVE SETTINGS"));
    body.extend(backend_section(report));
    body.extend(field_section(report, "overrides", "OVERRIDES"));
    body.extend(session_section(report));
    body.extend(field_section(report, "workspace_stats", "STATS"));

    let mut lines = if body.len() > MAX_LINES {
        let more = body.len() - MAX_LINES;
        body.truncate(MAX_LINES);
        body.push(format!(
            "and {more} more line{}: `thegn info` prints the whole report",
            if more == 1 { "" } else { "s" }
        ));
        body
    } else {
        body
    };
    if lines.is_empty() {
        lines.push("The daemon reported nothing for this worktree.".into());
    }
    let withheld = reply
        .get("redacted")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if withheld > 0 {
        lines.push(format!(
            "{withheld} fact{} withheld from this connection (settings, backends, overrides and notes need an admin token)",
            if withheld == 1 { "" } else { "s" }
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn field(label: &str, shown: Value) -> Value {
        json!({"key": format!("k.{label}"), "label": label, "shown": shown, "warn": false})
    }

    fn reply() -> Value {
        json!({
            "schema": 1,
            "report": {
                "workspace": [
                    field("Name", json!({"state": "value", "value": "app"})),
                    field("Origin", json!({"state": "unset"})),
                ],
                "worktree": [
                    field("Dirty", json!({"state": "not_measured"})),
                    field("Base", json!({"state": "unknown", "value": "no remote"})),
                ],
                "settings": [],
                "backends": [
                    {"name": "bwrap", "state": "ready", "isolation": "namespaces", "chosen": true},
                    {"name": "podman", "state": "absent", "chosen": false}
                ],
                "overrides": [],
                "sessions": [{"id": "s1", "program": "codex", "worktree": null, "attached": 2}],
                "workspace_stats": [],
                "notes": []
            },
        })
    }

    #[test]
    fn the_report_reads_in_the_order_and_words_of_thegn_info() {
        assert_eq!(
            report_lines(&reply()),
            [
                "WORKSPACE",
                "  Name: app",
                "  Origin: (unset)",
                "WORKTREE",
                "  Dirty: not measured",
                "  Base: unknown: no remote",
                "BACKEND CANDIDATES",
                "  bwrap: ready, namespaces (chosen)",
                "  podman: absent",
                "SESSIONS",
                "  codex: s1, attached 2",
            ]
        );
    }

    #[test]
    fn a_withheld_report_says_so_instead_of_looking_complete() {
        let mut reply = reply();
        reply["redacted"] = json!(["settings", "notes", "workspace.origin"]);
        let lines = report_lines(&reply);
        let last = lines.last().unwrap();
        assert!(
            last.starts_with("3 facts withheld from this connection"),
            "{last}"
        );
        reply["redacted"] = json!(["notes"]);
        assert!(
            report_lines(&reply)
                .last()
                .unwrap()
                .starts_with("1 fact withheld")
        );
    }

    #[test]
    fn a_long_report_is_cut_and_points_at_the_cli() {
        let fields: Vec<Value> = (0..40)
            .map(|i| field(&format!("F{i}"), json!({"state": "value", "value": "v"})))
            .collect();
        let lines = report_lines(&json!({"report": {"settings": fields}}));
        // 1 heading + 40 rows = 41 body lines; 24 kept plus the pointer.
        assert_eq!(lines.len(), MAX_LINES + 1);
        assert_eq!(
            lines.last().unwrap(),
            "and 17 more lines: `thegn info` prints the whole report"
        );
    }

    #[test]
    fn an_empty_or_unknown_shape_degrades_to_a_sentence_never_a_panic() {
        assert_eq!(
            report_lines(&json!({})),
            ["The daemon reported nothing for this worktree."]
        );
        let odd = json!({"report": {"workspace": [{"label": "X", "shown": {"state": "from-the-future"}}, 7, null]}});
        assert_eq!(
            report_lines(&odd),
            ["The daemon reported nothing for this worktree."]
        );
    }
}
