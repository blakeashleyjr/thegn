//! Request generations, validation and guarded replacement for global search.
//!
//! A reply is applied only while its generation is the overlay's current one:
//! every edit, option toggle and new request bumps it, so an answer to an old
//! question never replaces the screen of a newer one. A replacement is two
//! requests the user asks for separately (preview, then apply the previewed
//! plan id); the daemon refuses an apply whose plan no longer matches the
//! files, and the overlay says so and asks for a fresh preview, never retrying
//! on its own.

use thegn_proto::control_dto::{
    SearchQueryReply, SearchQueryReq, SearchReplaceReply, SearchReplaceReq,
};

use super::{App, Effect, NetCmd};
use crate::net::fault::Resolver;
use crate::net::{Affects, MutationError};
use crate::surfaces::search::{ApplyOutcome, Mode, Scope, SearchState};
use crate::surfaces::search_rules::{self as rules, Kind, Op};

/// Rows asked for per page; the daemon clamps this to its own page maximum.
const PAGE_SIZE: usize = 100;
/// The daemon's cap on rows in all.
const RESULT_CAP: usize = 2000;

/// The text field `field` names.
fn field_mut(state: &mut SearchState, field: usize) -> &mut crate::ui::text_input::TextInput {
    match field {
        rules::QUERY => &mut state.query,
        rules::REPLACEMENT => &mut state.replacement,
        rules::INCLUDE => &mut state.include,
        _ => &mut state.exclude,
    }
}

/// Move the keyboard to the next (or previous) field that is drawn.
fn cycle_field(state: &mut SearchState, backwards: bool, fields: &[usize]) {
    if fields.is_empty() {
        return;
    }
    let current = fields
        .iter()
        .position(|field| *field == state.focused_field)
        .unwrap_or(0);
    let next = if backwards {
        current.checked_sub(1).unwrap_or(fields.len() - 1)
    } else {
        (current + 1) % fields.len()
    };
    state.focused_field = fields[next];
}

/// Flip one option (`r`, `c`, `w`, or `a` for the scope) and drop what the old
/// setting produced. `false` for a letter that is not an option or one the
/// mode does not have.
fn toggle_option(state: &mut SearchState, which: char) -> bool {
    match which {
        'r' => state.regex = !state.regex,
        'c' => state.case_sensitive = !state.case_sensitive,
        'w' => state.whole_word = !state.whole_word,
        'a' if state.mode == Mode::Search => {
            state.scope = if state.scope == Scope::All {
                Scope::Selected
            } else {
                Scope::All
            };
        }
        _ => return false,
    }
    invalidate(state, true);
    true
}

/// What changed under the displayed answer: it no longer describes the
/// fields, so drop it and ignore any reply still in flight.
fn invalidate(state: &mut SearchState, query_changed: bool) {
    state.generation = state.generation.wrapping_add(1);
    state.in_flight = false;
    state.apply_pending = false;
    state.outcome = None;
    if query_changed || state.mode == Mode::Search {
        state.results.clear();
        state.offset = 0;
        state.truncated = false;
    }
    if state.mode != Mode::Search {
        state.mode = Mode::Replace;
        state.preview = None;
        state.preview_worktree = None;
        state.confirm_apply = false;
    }
    state.message = None;
}

/// How many rows the list under the fields shows.
pub(super) fn list_len(state: &SearchState) -> usize {
    match state.mode {
        Mode::Search => state.results.len(),
        Mode::Applied => state.outcome.as_ref().map_or(0, |o| o.files.len()),
        Mode::Replace | Mode::Confirm => state.preview.as_ref().map_or(0, |p| p.replacements.len()),
    }
}

impl App {
    pub(super) fn search_overlay_key(
        &mut self,
        key: &crate::app::KeyInput,
        fx: &mut Vec<Effect>,
    ) -> bool {
        if !matches!(
            self.surfaces.overlay,
            Some(crate::surfaces::Overlay::Search(_))
        ) {
            return false;
        }
        let Some(ok) = crate::surfaces::keys::okey(key) else {
            return true;
        };
        let mut submit_query = false;
        let mut preview = false;
        let mut apply = false;
        let mut close = false;
        let mut page = None;
        let fields = self.search_fields();
        if let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay {
            if key.mods.contains(thegn_term::input::Mods::ALT)
                && let Some(thegn_term::input::Key::Char(ch)) = key.key
            {
                toggle_option(state, ch.to_ascii_lowercase());
                self.input_chrome();
                return true;
            }
            use crate::surfaces::keys::OKey;
            let len = list_len(state);
            match ok {
                OKey::Close if state.mode == Mode::Confirm => {
                    state.mode = Mode::Replace;
                    state.confirm_apply = false;
                }
                OKey::Close => close = true,
                OKey::Left | OKey::Right | OKey::Space if state.mode == Mode::Confirm => {
                    state.confirm_apply = !state.confirm_apply;
                }
                OKey::Enter if state.mode == Mode::Confirm => {
                    if state.confirm_apply {
                        apply = true;
                    } else {
                        state.mode = Mode::Replace;
                    }
                }
                // After an apply, Enter starts the next replacement.
                OKey::Enter if state.mode == Mode::Applied => {
                    state.mode = Mode::Replace;
                    state.outcome = None;
                    state.selected = 0;
                }
                OKey::Enter
                    if state.mode == Mode::Replace
                        && state
                            .preview
                            .as_ref()
                            .is_some_and(|p| !p.replacements.is_empty()) =>
                {
                    state.mode = Mode::Confirm;
                    state.confirm_apply = false;
                }
                OKey::Enter if state.mode == Mode::Replace => preview = true,
                OKey::Enter if state.mode == Mode::Search && len > 0 => {
                    if let Some(row) = state.results.get(state.selected) {
                        fx.push(Effect::WriteClipboard(format!("{}:{}", row.path, row.line)));
                        state.message = Some(format!(
                            "Copied {}:{} (there is no path-aware editor action here)",
                            row.path, row.line
                        ));
                    }
                }
                OKey::Enter => submit_query = true,
                OKey::Down | OKey::Up | OKey::PageDown | OKey::PageUp
                    if state.mode == Mode::Confirm =>
                {
                    state.confirm_apply = matches!(ok, OKey::Down | OKey::PageDown);
                }
                OKey::Down | OKey::PageDown | OKey::Up | OKey::PageUp => {
                    let step = if matches!(ok, OKey::Down | OKey::Up) {
                        1
                    } else {
                        10
                    };
                    if matches!(ok, OKey::Down | OKey::PageDown) {
                        state.selected = state
                            .selected
                            .saturating_add(step)
                            .min(len.saturating_sub(1));
                    } else {
                        state.selected = state.selected.saturating_sub(step);
                    }
                    if state.mode == Mode::Search
                        && state.truncated
                        && !state.in_flight
                        && state.results.len() < RESULT_CAP
                        && state.selected + 1 >= state.results.len()
                    {
                        page = Some(state.results.len());
                    }
                }
                OKey::Tab => cycle_field(state, false, &fields),
                OKey::BackTab => cycle_field(state, true, &fields),
                OKey::Paste => fx.push(Effect::ReadClipboard),
                OKey::Space | OKey::Edit(_) => {
                    let edit = match ok {
                        OKey::Edit(edit) => edit,
                        _ => crate::ui::text_input::Edit::Insert(" ".into()),
                    };
                    let field = state.focused_field;
                    field_mut(state, field).apply(edit);
                    invalidate(state, field == rules::QUERY);
                }
                _ => {}
            }
        }
        if close {
            self.close_overlay();
        }
        if submit_query {
            self.submit_global_search(0, fx);
        }
        if preview {
            self.preview_global_replace(fx);
        }
        if apply {
            self.apply_global_replace(fx);
        }
        if let Some(offset) = page {
            self.submit_global_search(offset, fx);
        }
        self.input_chrome();
        true
    }

    /// The text fields the box draws now, in Tab order: a short window draws
    /// fewer, and the keyboard never goes to one that is not on screen.
    pub(super) fn search_fields(&self) -> Vec<usize> {
        let Some(crate::surfaces::Overlay::Search(state)) = &self.surfaces.overlay else {
            return Vec::new();
        };
        match self.surface_geom() {
            Some(g) => {
                crate::surfaces::search::plan(g.body.h / self.scale.max(0.001), state.mode).fields()
            }
            None => vec![
                rules::QUERY,
                rules::REPLACEMENT,
                rules::INCLUDE,
                rules::EXCLUDE,
            ],
        }
    }

    /// A click on one of the option buttons.
    pub(super) fn search_option_click(&mut self, code: u8) {
        use crate::surfaces::search::option;
        let which = match code {
            option::REGEX => 'r',
            option::CASE => 'c',
            option::WORD => 'w',
            option::SCOPE => 'a',
            _ => return,
        };
        if let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay {
            toggle_option(state, which);
        }
        self.input_chrome();
    }

    /// The pasted text, into the focused field.
    pub(super) fn search_overlay_paste(&mut self, text: &str) -> bool {
        let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay else {
            return false;
        };
        let field = state.focused_field;
        field_mut(state, field).apply(crate::ui::text_input::Edit::Insert(text.into()));
        invalidate(state, field == rules::QUERY);
        self.input_chrome();
        true
    }

    /// The checks every request starts with. `Err` carries what to show.
    fn search_gate(
        &self,
        state: &SearchState,
        need_worktree: bool,
        selected: &Option<String>,
        stale: bool,
    ) -> Result<(), String> {
        if !self.daemon_features.search_v1 {
            return Err("not available on this daemon".into());
        }
        if stale {
            return Err("worktree data is stale; wait for a live update".into());
        }
        if state.query.text().is_empty() {
            return Err("Enter a search query first".into());
        }
        if let Some(problem) = state.problem() {
            return Err(problem.text);
        }
        if (need_worktree || state.scope == Scope::Selected) && selected.is_none() {
            return Err("select a worktree first".into());
        }
        Ok(())
    }

    pub(super) fn submit_global_search(&mut self, offset: usize, fx: &mut Vec<Effect>) {
        let stale = self.worktrees_stale();
        let selected = self.panel_worktree();
        let gate = match &self.surfaces.overlay {
            Some(crate::surfaces::Overlay::Search(state)) => {
                self.search_gate(state, false, &selected, stale)
            }
            _ => return,
        };
        let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay else {
            return;
        };
        state.stale = stale;
        if let Err(message) = gate {
            state.message = Some(message);
            self.input_chrome();
            return;
        }
        if state.in_flight {
            return;
        }
        if offset == 0 {
            state.generation = state.generation.wrapping_add(1);
            state.results.clear();
            state.selected = 0;
            state.truncated = false;
        }
        state.offset = offset;
        state.in_flight = true;
        state.apply_pending = false;
        state.outcome = None;
        state.message = None;
        let body = SearchQueryReq {
            worktree: if state.scope == Scope::All {
                None
            } else {
                selected
            },
            all_worktrees: state.scope == Scope::All,
            query: state.query.text().to_string(),
            regex: state.regex,
            case_sensitive: state.case_sensitive,
            whole_word: state.whole_word,
            include_globs: rules::parse_globs(state.include.text()),
            exclude_globs: rules::parse_globs(state.exclude.text()),
            offset,
            limit: PAGE_SIZE,
        };
        fx.push(Effect::Net(NetCmd::SearchQuery {
            body,
            generation: state.generation,
        }));
        self.input_chrome();
    }

    pub(super) fn preview_global_replace(&mut self, fx: &mut Vec<Effect>) {
        let stale = self.worktrees_stale();
        let selected = self.panel_worktree();
        let gate = match &self.surfaces.overlay {
            Some(crate::surfaces::Overlay::Search(state)) if state.in_flight => {
                Err("request in progress".to_string())
            }
            Some(crate::surfaces::Overlay::Search(state)) => {
                self.search_gate(state, true, &selected, stale)
            }
            _ => return,
        };
        let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay else {
            return;
        };
        state.stale = stale;
        if let Err(message) = gate {
            state.message = Some(message);
            self.input_chrome();
            return;
        }
        state.generation = state.generation.wrapping_add(1);
        state.in_flight = true;
        state.apply_pending = false;
        state.outcome = None;
        state.mode = Mode::Replace;
        state.preview = None;
        state.selected = 0;
        state.preview_worktree = selected.clone();
        // A "preview again" notice stays until the new preview lands.
        if !state
            .message
            .as_deref()
            .is_some_and(|m| m.starts_with("The files changed"))
        {
            state.message = Some("Building replacement preview…".into());
        }
        let body = SearchReplaceReq {
            worktree: selected.unwrap_or_default(),
            query: state.query.text().to_string(),
            replacement: state.replacement.text().to_string(),
            regex: state.regex,
            case_sensitive: state.case_sensitive,
            whole_word: state.whole_word,
            include_globs: rules::parse_globs(state.include.text()),
            exclude_globs: rules::parse_globs(state.exclude.text()),
            plan_id: None,
        };
        fx.push(Effect::Net(NetCmd::SearchReplace {
            body,
            generation: state.generation,
        }));
        self.input_chrome();
    }

    pub(super) fn apply_global_replace(&mut self, fx: &mut Vec<Effect>) {
        let stale = self.worktrees_stale();
        let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if !self.daemon_features.search_v1
            || stale
            || state.stale
            || state.in_flight
            || state.mode != Mode::Confirm
            || !state.confirm_apply
        {
            return;
        }
        let Some(plan_id) = state.preview.as_ref().map(|p| p.plan_id.clone()) else {
            return;
        };
        if state
            .preview
            .as_ref()
            .is_some_and(|p| p.replacements.is_empty())
        {
            return;
        }
        let Some(worktree) = state.preview_worktree.clone() else {
            return;
        };
        state.generation = state.generation.wrapping_add(1);
        state.in_flight = true;
        state.apply_pending = true;
        state.message = Some("Applying the previewed replacement…".into());
        let body = SearchReplaceReq {
            worktree,
            query: state.query.text().to_string(),
            replacement: state.replacement.text().to_string(),
            regex: state.regex,
            case_sensitive: state.case_sensitive,
            whole_word: state.whole_word,
            include_globs: rules::parse_globs(state.include.text()),
            exclude_globs: rules::parse_globs(state.exclude.text()),
            plan_id: Some(plan_id),
        };
        fx.push(Effect::Net(NetCmd::SearchReplace {
            body,
            generation: state.generation,
        }));
        self.input_chrome();
    }

    pub(super) fn search_query_result(
        &mut self,
        generation: u64,
        result: Result<SearchQueryReply, MutationError>,
    ) {
        let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if generation != state.generation {
            return;
        }
        state.in_flight = false;
        state.apply_pending = false;
        match result {
            Ok(mut reply) => {
                crate::surfaces::search::sort_rows(&mut reply.results);
                if reply.offset == 0 {
                    state.results = reply.results;
                } else {
                    state.results.extend(reply.results);
                }
                state.offset = state.results.len();
                state.truncated = reply.truncated;
                state.message = None;
            }
            Err(error) => state.message = Some(rules::explain(Op::Query, &error).text),
        }
        self.input_chrome();
    }

    pub(super) fn search_replace_result(
        &mut self,
        generation: u64,
        result: Result<SearchReplaceReply, MutationError>,
        fx: &mut Vec<Effect>,
    ) {
        let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay else {
            return;
        };
        if generation != state.generation {
            return;
        }
        state.in_flight = false;
        let applying = std::mem::take(&mut state.apply_pending);
        // What the overlay says when the reply to an apply was lost, and that a
        // preview (a read) answered, which settles it.
        let mut lost_apply: Option<String> = None;
        let mut preview_arrived = false;
        match result {
            Ok(reply) if applying => {
                let outcome = ApplyOutcome::from_reply(&reply);
                state.message = Some(outcome.headline());
                state.outcome = Some(outcome);
                state.preview = None;
                state.preview_worktree = None;
                state.results.clear();
                state.selected = 0;
                state.mode = Mode::Applied;
                state.confirm_apply = false;
            }
            Ok(mut reply) => {
                preview_arrived = true;
                crate::surfaces::search::sort_rows(&mut reply.replacements);
                state.message = reply
                    .replacements
                    .is_empty()
                    .then(|| "Nothing matches; there is nothing to replace".into());
                state.preview = Some(reply);
                state.mode = Mode::Replace;
                state.confirm_apply = false;
                state.selected = 0;
            }
            Err(error) => {
                let op = if applying { Op::Apply } else { Op::Preview };
                let lost = applying && error.is_outcome_unknown();
                let explained = rules::explain(op, &error);
                if explained.kind == Kind::Stale {
                    // The plan is dead: drop it so Enter asks for a new one.
                    state.mode = Mode::Replace;
                    state.preview = None;
                    state.preview_worktree = None;
                    state.confirm_apply = false;
                    // `preview_global_replace` keeps a message with this prefix.
                    state.message = Some(explained.text);
                } else {
                    // A busy or interrupted apply leaves the preview in place:
                    // Esc steps back, Enter asks again.
                    if applying {
                        state.mode = Mode::Replace;
                        state.confirm_apply = false;
                    }
                    if lost {
                        lost_apply = Some(explained.text.clone());
                    }
                    state.message = Some(explained.text);
                }
            }
        }
        if let Some(text) = lost_apply {
            // Files may have been written. Re-read them (a preview, never the
            // apply again) and keep the words on screen while it runs.
            self.on_outcome_unknown(Affects::Replace, "replace".into(), fx);
            if let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay {
                state.message = Some(text);
            }
        }
        if preview_arrived {
            self.settle_outcomes(Resolver::SearchReply);
        }
        self.input_chrome();
    }
}
