//! ControlApi sessions verbs for `DaemonService` (moved out of service.rs, THE-4491).

use super::*;

impl DaemonService {
    pub(super) fn admit_layout_impl<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        Box::pin(self.admit_layout(ctx, client_id, session))
    }

    pub(super) fn apply_shared_layout_impl<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        update: LayoutUpdate,
    ) -> BoxFuture<'a, ControlResult<LayoutSnapshot>> {
        Box::pin(self.shared_layout_write(ctx, update))
    }

    pub(super) fn attach_impl<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        // The un-principled entry is the local one (in-process host, tests).
        self.attach_as(
            LOCAL_PRINCIPAL,
            client_id,
            session,
            kind,
            rows,
            cols,
            history,
        )
    }

    pub(super) fn attach_admission_impl(
        &self,
    ) -> Option<&thegn_svc::control::stream_guard::AttachAdmission> {
        // Process-global for the same reason as `ws_tickets`: one daemon
        // process serves exactly one `DaemonService`, and a field would touch
        // every construction site.
        static ADMISSION: std::sync::LazyLock<thegn_svc::control::stream_guard::AttachAdmission> =
            std::sync::LazyLock::new(Default::default);
        Some(&ADMISSION)
    }

    // Mirrors the trait method, whose signature clippy exempts.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn attach_as_impl<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        Box::pin(async move {
            check_pty_size(rows, cols)?;
            let tx = self.live_tx(session).await?;
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(SessionMsg::Attach {
                    principal: principal.to_string(),
                    client_id: client_id.to_string(),
                    kind,
                    rows,
                    cols,
                    history,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                return Err(self.closed_session_error(session).await);
            }
            let reply = match reply_rx.await {
                Ok(reply) => reply?,
                Err(_) => return Err(self.closed_session_error(session).await),
            };
            // Attaching cancels the relay grace period — but ONLY for an
            // interactive attach. An Observer never resizes the PTY and must not
            // hold the relay lease open (the AttachKind contract), so a watcher
            // attaching/detaching must not extend a detached session's life.
            if !matches!(kind, AttachKind::Observer) {
                self.on_session_busy(session).await;
            }
            Ok(reply)
        })
    }

    pub(super) fn detach_impl<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_subscription_as(LOCAL_PRINCIPAL, client_id, session, None)
    }

    pub(super) fn detach_as_impl<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_subscription_as(principal, client_id, session, None)
    }

    pub(super) fn detach_attachment_impl<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_attachment_as(LOCAL_PRINCIPAL, client_id, session, attachment_id)
    }

    pub(super) fn detach_attachment_as_impl<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let tx = self.entry_tx(session).await?;
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = tx
                .send(SessionMsg::DetachAttachment {
                    principal: principal.to_string(),
                    client_id: client_id.to_string(),
                    attachment_id,
                })
                .await;
            Ok(())
        })
    }

    pub(super) fn detach_subscription_impl<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_subscription_as(LOCAL_PRINCIPAL, client_id, session, subscription)
    }

    pub(super) fn detach_subscription_as_impl<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let tx = self.entry_tx(session).await?;
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = tx
                .send(SessionMsg::Detach {
                    principal: principal.to_string(),
                    client_id: client_id.to_string(),
                    subscription,
                })
                .await;
            Ok(())
        })
    }

    pub(super) fn feed_admission_impl(
        &self,
    ) -> Option<&thegn_svc::control::stream_guard::FeedAdmission> {
        static ADMISSION: std::sync::LazyLock<thegn_svc::control::stream_guard::FeedAdmission> =
            std::sync::LazyLock::new(thegn_svc::control::stream_guard::AttachAdmission::feeds);
        Some(&ADMISSION)
    }

    pub(super) fn fork_impl(&self, spec: ForkSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        crate::daemon::fork::run(self, spec)
    }

    pub(super) fn kill_impl<'a>(&'a self, session: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            match self.lookup(session).await {
                Lookup::Live(tx) => {
                    // best-effort: a closed mailbox means the actor is already
                    // tearing down, which is what Kill asked for.
                    let _ = tx.send(SessionMsg::Kill).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    self.on_session_busy(session).await; // drop any lease with it
                    // Closing a session closes the sessions it opened (a hosted
                    // TUI's panes), so they are not left running unowned. A
                    // parent that merely EXITS does not cascade: its children
                    // follow the ordinary detach / relay-lease rule, exactly as
                    // when a TUI quits normally.
                    let children: Vec<String> = self
                        .sessions
                        .lock()
                        .await
                        .iter()
                        .filter(|(_, entry)| entry.meta.parent_session.as_deref() == Some(session))
                        .map(|(id, _)| id.clone())
                        .collect();
                    for child in children {
                        if let Err(error) = self.kill(&child).await {
                            tracing::warn!(target: "thegn::daemon", parent = %session, %child, %error, "could not close a child session");
                        }
                    }
                    Ok(())
                }
                // Killing something already dead is what the caller wanted.
                Lookup::Dead(_) => Ok(()),
                Lookup::Unknown => Err(Self::not_found(session)),
            }
        })
    }

    pub(super) fn lead_input_precheck_impl<'a>(
        &'a self,
        session: &'a str,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let _mailbox = self.lead_input_precheck(session, b"x\r", &caller).await?;
            thegn_svc::control::http::audit_lead_allowed(
                &caller.pairing_id,
                &caller.label,
                thegn_core::control::Verb::SendInput,
                session,
            );
            Ok(())
        })
    }

    pub(super) fn list_sessions_impl(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        Box::pin(async move {
            let daemon_id = self.daemon_id.clone();
            let leases: Vec<LeaseRow> = self
                .with_db(move |db| db.leases(&daemon_id))
                .await
                .unwrap_or_default();
            let sessions = self.sessions.lock().await;
            let mut out: Vec<SessionInfo> = sessions
                .values()
                .map(|e| {
                    let lease = leases
                        .iter()
                        .find(|l| l.session_id == e.meta.id && l.kind == "relay")
                        .and_then(|l| l.expires_at);
                    let live = e.live.lock().expect("live meta lock");
                    e.meta.info(&live, lease)
                })
                .collect();
            // The actor buries its tombstone before it leaves the live table,
            // so an id can briefly be in both maps; live is the fresher row.
            let live_ids: std::collections::HashSet<String> = sessions.keys().cloned().collect();
            drop(sessions);
            // Recently-finished sessions belong in the roster too: a supervisor
            // asking "which of my workers are done?" must not have to race the
            // moment of exit. They carry `exited_at_ms`, so a caller that wants
            // only live sessions filters on it (the split lookup below does).
            let now = now_ms();
            let mut tombs = self.tombs.lock().await;
            tombs.sweep(now);
            out.extend(
                tombs
                    .iter(now)
                    .filter(|(id, _)| !live_ids.contains(*id))
                    .map(|(_, t)| t.info()),
            );
            drop(tombs);
            out.sort_by_key(|s| s.created_at_ms);
            Ok(out)
        })
    }

    pub(super) fn open_impl(&self, spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        crate::daemon::producers::rearm_debounced();
        self.open_with(spec, None)
    }

    pub(super) fn open_confined_impl(
        &self,
        spec: OpenSpec,
        caller: LeadCaller,
    ) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        self.open_with(spec, Some(caller))
    }

    pub(super) fn paste_impl<'a>(
        &'a self,
        session: &'a str,
        text: String,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            if text.len() > thegn_svc::control::MAX_PASTE_BYTES {
                return Err(ControlError::ResourceExhausted(format!(
                    "paste exceeds {} bytes",
                    thegn_svc::control::MAX_PASTE_BYTES
                )));
            }
            // Same takeover rule as `send_input`: a paste is never a
            // Lead-confined input (the Lead cannot attach), so a human pasting
            // into a Lead-opened worker takes it over.
            if let Some(entry) = self.sessions.lock().await.get_mut(session)
                && entry.lead_opener.take().is_some()
            {
                tracing::info!(target: "thegn::daemon", session, "non-Lead input: Lead input to this session is now refused");
            }
            let tx = self.live_tx(session).await?;
            tx.send(SessionMsg::Paste { text })
                .await
                .map_err(|_| Self::not_found(session))
        })
    }

    pub(super) fn record_session_impl<'a>(
        &'a self,
        session: &'a str,
        spec: RecordSpec,
    ) -> BoxFuture<'a, ControlResult<RecordStatus>> {
        Box::pin(async move {
            let tx = match self.lookup(session).await {
                Lookup::Live(tx) => tx,
                // A finished session can't record, but its tombstone still knows
                // where the finalized `.cast` was written.
                Lookup::Dead(t) => {
                    return Ok(RecordStatus {
                        recording: false,
                        path: t
                            .recording
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned()),
                        bytes: 0,
                        capped: false,
                        // A tombstone only knows where the file went; the live
                        // actor already logged/reported any finalize failure.
                        truncated: None,
                        dropped_bytes: 0,
                        stopping: false,
                    });
                }
                Lookup::Unknown => return Err(Self::not_found(session)),
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(SessionMsg::Record {
                spec,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Self::not_found(session))?;
            reply_rx.await.map_err(|_| Self::not_found(session))?
        })
    }

    pub(super) fn release_layout_impl<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        client_id: &'a str,
        session: &'a str,
        admission_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.release_layout(ctx, client_id, session, admission_id);
        Box::pin(async { Ok(()) })
    }

    pub(super) fn resize_impl<'a>(
        &'a self,
        session: &'a str,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            check_pty_size(rows, cols)?;
            let tx = self.live_tx(session).await?;
            tx.send(SessionMsg::Resize { rows, cols })
                .await
                .map_err(|_| Self::not_found(session))
        })
    }

    pub(super) fn search_sessions_impl<'a>(
        &'a self,
        query: &'a str,
        worktree: Option<&'a str>,
        regex: bool,
    ) -> BoxFuture<'a, ControlResult<SessionSearchReply>> {
        Box::pin(async move {
            let sessions = self.sessions.lock().await;
            let targets: Vec<(String, Option<String>, mpsc::Sender<SessionMsg>)> = sessions
                .values()
                .filter(|entry| {
                    session_search_scope_matches(worktree, entry.meta.worktree.as_deref())
                })
                .map(|entry| {
                    (
                        entry.meta.id.clone(),
                        entry.meta.worktree.clone(),
                        entry.msg_tx.clone(),
                    )
                })
                .collect();
            drop(sessions);

            let mut hits = Vec::new();
            let mut histories = Vec::new();
            // Every actor is asked at once, each under its own deadline, so one
            // wedged session costs at most one timeout and never the request.
            let replies = futures::future::join_all(targets.into_iter().map(
                |(session_id, worktree, tx)| async move {
                    let ask = async {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        tx.send(SessionMsg::SearchHistory { reply: reply_tx })
                            .await
                            .ok()?;
                        reply_rx.await.ok()
                    };
                    let reply = tokio::time::timeout(SESSION_SEARCH_ACTOR_TIMEOUT, ask).await;
                    (session_id, worktree, reply)
                },
            ))
            .await;
            let mut missed_actor = false;
            for (session_id, worktree, reply) in replies {
                match reply {
                    Ok(Some(history)) => histories.push((session_id, worktree, history, None)),
                    // The actor ended mid-search: its tombstone tail below
                    // stands in for it.
                    Ok(None) => {}
                    Err(_) => {
                        tracing::warn!(
                            target: "thegn::daemon",
                            session = %session_id,
                            "sessions.search skipped an actor that did not answer in time"
                        );
                        missed_actor = true;
                    }
                }
            }
            // Tombstones already retain a small, bounded plain-text tail. Add
            // that existing memory to the same off-loop matcher; do not read
            // recordings or create any new persistent history here.
            let tombstones: Vec<_> = self
                .tombs
                .lock()
                .await
                .iter(now_ms())
                .filter(|(_, tomb)| {
                    session_search_scope_matches(worktree, tomb.meta.worktree.as_deref())
                })
                .map(|(_, tomb)| {
                    (
                        tomb.meta.id.clone(),
                        tomb.meta.worktree.clone(),
                        tomb.exited_at_ms,
                        tomb.history_tail.clone(),
                    )
                })
                .collect();
            let existing: std::collections::HashSet<String> =
                histories.iter().map(|(id, _, _, _)| id.clone()).collect();
            for (session_id, worktree, closed_at_ms, lines) in tombstones {
                if existing.contains(&session_id) {
                    continue;
                }
                let mut history = thegn_core::history::HistoryBuffer::new(lines.len().max(1));
                for line in lines {
                    // Tombstones do not retain per-line clocks. The result
                    // reports the exact close time separately and omits the
                    // unavailable capture time.
                    history.push_line_at(line, std::time::SystemTime::UNIX_EPOCH);
                }
                histories.push((session_id, worktree, history, Some(closed_at_ms)));
            }
            let query = query.to_string();
            let regex_mode = regex;
            let max_results = self
                .config
                .search
                .max_results
                .clamp(1, SESSION_SEARCH_MAX_RESULTS);
            tokio::task::spawn_blocking(move || {
                let mut bytes = 0usize;
                let mut metadata = Vec::with_capacity(histories.len());
                let mut owned_sources = Vec::with_capacity(histories.len());
                for (index, (session_id, worktree, history, closed_at_ms)) in
                    histories.into_iter().enumerate()
                {
                    let Ok(pane_id) = u32::try_from(index) else {
                        break;
                    };
                    let label = worktree.as_deref().unwrap_or("workspace").to_string();
                    metadata.push((session_id, worktree, closed_at_ms));
                    owned_sources.push((pane_id, label, history));
                }
                let sources: Vec<(u32, &str, &thegn_core::history::HistoryBuffer)> = owned_sources
                    .iter()
                    .map(|(id, label, history)| (*id, label.as_str(), history))
                    .collect();
                let mut engine = thegn_core::search::SearchEngine::new(
                    thegn_core::search::SearchScope::Workspace,
                    max_results,
                );
                if regex_mode {
                    engine.queue_mode(thegn_core::search::MatchMode::Regex);
                }
                engine.set_query(&query, &sources);
                if let Some(error) = engine.error() {
                    return Err(ControlError::InvalidArgument(error.to_string()));
                }
                let mut truncated = engine.truncated() || missed_actor;
                for matched in engine.matches() {
                    let Some((session_id, worktree, closed_at_ms)) =
                        metadata.get(matched.pane_id as usize)
                    else {
                        continue;
                    };
                    let captured_at_ms = closed_at_ms
                        .is_none()
                        .then(|| {
                            matched
                                .captured_at
                                .duration_since(std::time::UNIX_EPOCH)
                                .ok()
                                .map(|duration| {
                                    duration.as_millis().min(u128::from(u64::MAX)) as u64
                                })
                        })
                        .flatten();
                    let closed_at_ms = (*closed_at_ms).and_then(|ms| u64::try_from(ms).ok());
                    let hit = SessionSearchHit {
                        session_id: session_id.clone(),
                        worktree: worktree.clone(),
                        pane: session_id.clone(),
                        line: redact_session_search_line(&matched.line),
                        captured_at_ms,
                        closed_at_ms,
                    };
                    if !admit_session_search_hit(&mut hits, &mut bytes, hit)
                        .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
                    {
                        truncated = true;
                        break;
                    }
                }
                Ok(SessionSearchReply { hits, truncated })
            })
            .await
            .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
        })
    }

    pub(super) fn search_tombstones_impl<'a>(
        &'a self,
        query: &'a str,
        worktree: Option<&'a str>,
        regex: bool,
    ) -> BoxFuture<'a, ControlResult<TombstoneSearchReply>> {
        Box::pin(async move {
            if let Some(worktree) = worktree {
                self.confine_worktree(worktree).await?;
            }
            // A session actor buries its tombstone before removing its live
            // entry. Hold both maps while taking this snapshot so that overlap
            // is consistently treated as live and cannot produce an
            // immediately-unresolvable search result.
            let sessions = self.sessions.lock().await;
            let tombstones: Vec<_> = self
                .tombs
                .lock()
                .await
                .iter(now_ms())
                .filter(|(id, _)| !sessions.contains_key(*id))
                .filter(|(_, tomb)| {
                    session_search_scope_matches(worktree, tomb.meta.worktree.as_deref())
                })
                .filter_map(|(_, tomb)| {
                    let closed_at_ms = u64::try_from(tomb.exited_at_ms).ok()?;
                    Some((
                        tomb.meta.id.clone(),
                        tomb.meta.worktree.clone(),
                        tomb.meta.program.clone(),
                        closed_at_ms,
                        tomb.history_tail.clone(),
                    ))
                })
                .collect();
            drop(sessions);
            let query = query.to_string();
            let regex_mode = regex;
            let daemon_id = self.daemon_id.clone();
            let max_results = self
                .config
                .search
                .max_results
                .clamp(1, SESSION_SEARCH_MAX_RESULTS);
            tokio::task::spawn_blocking(move || {
                let mut metadata = Vec::with_capacity(tombstones.len());
                let mut owned_sources = Vec::with_capacity(tombstones.len());
                for (index, (session_id, worktree, label, closed_at_ms, lines)) in
                    tombstones.into_iter().enumerate()
                {
                    let Ok(pane_id) = u32::try_from(index) else {
                        break;
                    };
                    let mut history = thegn_core::history::HistoryBuffer::new(lines.len().max(1));
                    for line in lines {
                        history.push_line_at(line, std::time::SystemTime::UNIX_EPOCH);
                    }
                    metadata.push((session_id, worktree, label, closed_at_ms));
                    owned_sources.push((pane_id, history));
                }
                let sources: Vec<(u32, &str, &thegn_core::history::HistoryBuffer)> = owned_sources
                    .iter()
                    .enumerate()
                    .map(|(index, (id, history))| (*id, metadata[index].2.as_str(), history))
                    .collect();
                let mut engine = thegn_core::search::SearchEngine::new(
                    thegn_core::search::SearchScope::Workspace,
                    max_results,
                );
                if regex_mode {
                    engine.queue_mode(thegn_core::search::MatchMode::Regex);
                }
                engine.set_query(&query, &sources);
                if let Some(error) = engine.error() {
                    return Err(ControlError::InvalidArgument(error.to_string()));
                }
                let mut hits = Vec::new();
                let mut bytes = 0usize;
                let mut truncated = engine.truncated();
                for matched in engine.matches() {
                    let Some((session_id, worktree, label, closed_at_ms)) =
                        metadata.get(matched.pane_id as usize)
                    else {
                        continue;
                    };
                    let hit = TombstoneSearchHit {
                        session_id: session_id.clone(),
                        worktree: worktree.clone(),
                        pane: session_id.clone(),
                        label: label.clone(),
                        line: redact_session_search_line(&matched.line),
                        closed_at_ms: *closed_at_ms,
                        locator: TombstoneMatchLocator {
                            daemon_id: daemon_id.clone(),
                            session_id: session_id.clone(),
                            closed_at_ms: *closed_at_ms,
                            line_index: matched.line_idx,
                        },
                    };
                    if !admit_tombstone_search_hit(&mut hits, &mut bytes, hit)
                        .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
                    {
                        truncated = true;
                        break;
                    }
                }
                Ok(TombstoneSearchReply { hits, truncated })
            })
            .await
            .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
        })
    }

    pub(super) fn send_input_impl<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            self.wait_for_injected_input(session).await;
            self.send_input_unheld(session, bytes).await
        })
    }

    pub(super) fn send_input_confined_impl<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            self.wait_for_injected_input(session).await;
            let tx = self.lead_input_precheck(session, &bytes, &caller).await?;
            thegn_svc::control::http::audit_lead_allowed(
                &caller.pairing_id,
                &caller.label,
                thegn_core::control::Verb::SendInput,
                session,
            );
            tx.send(SessionMsg::Stdin(bytes))
                .await
                .map_err(|_| Self::not_found(session))
        })
    }

    pub(super) fn send_input_sequenced_impl<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        seq: u64,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        Box::pin(async move {
            // Same takeover rule as `send_input`: a sequenced input is never a
            // Lead-confined one, so the user typing through an attach stream
            // takes the session over and the Lead may no longer type into it.
            if let Some(entry) = self.sessions.lock().await.get_mut(session)
                && entry.lead_opener.take().is_some()
            {
                tracing::info!(target: "thegn::daemon", session, "non-Lead input: Lead input to this session is now refused");
            }
            let tx = self.live_tx(session).await?;
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(SessionMsg::SequencedStdin {
                principal: principal.to_owned(),
                client_id: client_id.to_owned(),
                seq,
                bytes,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Self::not_found(session))?;
            reply_rx.await.map_err(|_| Self::not_found(session))
        })
    }

    pub(super) fn send_typed_input_impl<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            // The user's own keystrokes: record them so an injected send to
            // this pane waits out an unfinished draft (`thegn_core::input_hold`).
            let now = std::time::Instant::now();
            if let Some(entry) = self.sessions.lock().await.get_mut(session) {
                entry.draft.note_keys(&bytes, now);
            }
            self.send_input_unheld(session, bytes).await
        })
    }

    pub(super) fn session_facts_impl<'a>(
        &'a self,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<SessionFacts>> {
        Box::pin(async move {
            // During teardown an id may briefly exist in both maps; the live
            // entry is the fresher answer.
            let live = self.sessions.lock().await.get(session).map(|entry| {
                let actor_identified = entry.live.lock().map(|live| live.agent).unwrap_or(false);
                (
                    entry.meta.worktree.clone(),
                    entry.meta.program.clone(),
                    entry.meta.agent_launch || actor_identified,
                )
            });
            let (worktree, program, agent_launch, live) = match live {
                Some((worktree, program, agent_launch)) => (worktree, program, agent_launch, true),
                None => {
                    let tombs = self.tombs.lock().await;
                    match tombs.get(session, now_ms()) {
                        Some(tomb) => (
                            tomb.meta.worktree.clone(),
                            tomb.meta.program.clone(),
                            tomb.meta.agent_launch,
                            false,
                        ),
                        None => return Err(Self::not_found(session)),
                    }
                }
            };
            let is_agent_pane =
                agent_launch || crate::daemon::session::is_agent_program(&program, &self.config);
            Ok(SessionFacts {
                worktree,
                is_agent_pane,
                live,
            })
        })
    }

    pub(super) fn shared_layout_impl<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<LayoutSnapshot>> {
        Box::pin(self.shared_layout_read(ctx, session))
    }

    pub(super) fn snapshot_impl<'a>(
        &'a self,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<EventFrame>> {
        Box::pin(async move {
            let tx = match self.lookup(session).await {
                Lookup::Live(tx) => tx,
                // The whole point of a tombstone: reading an agent's last words
                // a moment after it exited is the common case, not an error.
                Lookup::Dead(t) => return Ok(t.final_screen.clone()),
                Lookup::Unknown => return Err(Self::not_found(session)),
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(SessionMsg::Snapshot { reply: reply_tx })
                .await
                .is_err()
            {
                return self
                    .tombstone(session)
                    .await
                    .map(|t| t.final_screen)
                    .ok_or_else(|| Self::not_found(session));
            }
            match reply_rx.await {
                Ok(frame) => Ok(frame),
                Err(_) => self
                    .tombstone(session)
                    .await
                    .map(|t| t.final_screen)
                    .ok_or_else(|| Self::not_found(session)),
            }
        })
    }

    pub(super) fn split_impl<'a>(
        &'a self,
        session: &'a str,
        _dir: thegn_svc::control::SplitDir,
        spec: OpenSpec,
    ) -> BoxFuture<'a, ControlResult<SessionInfo>> {
        Box::pin(async move {
            let target = self
                .list_sessions()
                .await?
                .into_iter()
                .find(|info| info.id == session && info.exited_at_ms.is_none())
                .ok_or_else(|| ControlError::NotFound(format!("session {session}")))?;
            let sibling = thegn_svc::control::split_spec(spec.clone(), target.clone());
            check_pty_size(sibling.rows, sibling.cols)?;
            if !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
                return Err(ControlError::Conflict("daemon is shutting down".into()));
            }
            // Hold the migration fence before any config or placement resolution,
            // through `open`'s registration, so the target cannot migrate in the gap.
            let _migration_guard = thegn_core::profile::acquire_session_open_guard_at(
                &self.profile_root,
                sibling.worktree.as_deref().or(sibling.cwd.as_deref()),
            )
            .map_err(|error| ControlError::Conflict(error.to_string()))?;

            let Some(worktree) = sibling.worktree.as_deref() else {
                return self.open(local_split_shell(sibling)).await;
            };
            let worktree = worktree.to_string();
            let snapshot = self.config.clone();
            let shared_db = self.db.clone();
            let placement_worktree = worktree.clone();
            let placement = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let db = {
                    let db = shared_db
                        .lock()
                        .map_err(|_| anyhow::anyhow!("daemon db lock poisoned"))?;
                    db.open_peer()?
                };
                let cfg = crate::config_source::fresh(&snapshot)
                    .map_err(anyhow::Error::msg)?
                    .unwrap_or_else(|| thegn_core::config::Config::clone(&snapshot));
                let (remote, target_workdir) = split_placement_is_remote(&cfg, &db, &placement_worktree)?;
                Ok((cfg, remote, target_workdir))
            })
            .await
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split placement task failed");
                map_launch_resolution_error(anyhow::anyhow!("split placement task failed"))
            })?
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split placement resolution failed");
                map_launch_resolution_error(error)
            })?;
            if !placement.1 {
                return self.open(local_split_shell(sibling)).await;
            }

            let command = (!spec.argv.is_empty()).then(|| {
                format!(
                    "exec {}",
                    spec.argv
                        .iter()
                        .map(|arg| thegn_core::util::sh_quote(arg))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            });
            let identity = format!("thegn-split-{}", fresh_id());
            let launch_worktree = worktree.clone();
            let requested_cwd = spec.cwd.clone().or(placement.2);
            let requested_env = spec.env.clone();
            let launch = tokio::task::spawn_blocking(move || {
                resolve_split_launch(
                    command.as_deref(),
                    requested_cwd.as_deref(),
                    &requested_env,
                    &identity,
                    |extras| {
                        crate::agent::launch_spec_center_with(
                            &placement.0,
                            &launch_worktree,
                            None,
                            "shell",
                            extras,
                        )
                    },
                )
            })
            .await
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split launch task failed");
                map_launch_resolution_error(anyhow::anyhow!("split launch task failed"))
            })?
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split launch resolution failed");
                map_launch_resolution_error(error)
            })?;
            if !launch.remote {
                return Err(map_launch_resolution_error(anyhow::anyhow!(
                    "remote split placement resolved to a local launch"
                )));
            }
            self.open(remote_split_spec(sibling, launch)).await
        })
    }

    pub(super) fn tombstone_replay_tail_impl(
        &self,
        locator: TombstoneMatchLocator,
    ) -> BoxFuture<'_, ControlResult<TombstoneReplayTail>> {
        Box::pin(async move {
            if locator.daemon_id != self.daemon_id {
                return Err(DaemonService::not_found(&locator.session_id));
            }
            let sessions = self.sessions.lock().await;
            if sessions.contains_key(&locator.session_id) {
                return Err(DaemonService::not_found(&locator.session_id));
            }
            let tombstones = self.tombs.lock().await;
            let Some(tombstone) = tombstones.get(&locator.session_id, now_ms()) else {
                return Err(DaemonService::not_found(&locator.session_id));
            };
            let closed_at_ms = u64::try_from(tombstone.exited_at_ms)
                .map_err(|_| DaemonService::not_found(&locator.session_id))?;
            if closed_at_ms != locator.closed_at_ms
                || locator.line_index >= tombstone.history_tail.len()
            {
                return Err(DaemonService::not_found(&locator.session_id));
            }
            Ok(TombstoneReplayTail {
                session_id: locator.session_id,
                closed_at_ms,
                lines: tombstone.history_tail.clone(),
                match_line_index: locator.line_index,
            })
        })
    }

    pub(super) fn wait_impl<'a>(
        &'a self,
        session: &'a str,
        cond: WaitCondition,
        timeout_ms: Option<i64>,
    ) -> BoxFuture<'a, ControlResult<WaitOutcome>> {
        Box::pin(async move {
            // Subscribe FIRST, always. Everything below re-checks the world
            // afterwards, so a transition that lands during the check is still
            // waiting on the feed rather than lost in the gap.
            let mut rx = self.events.subscribe();
            let exit_result = self.exit_result_slot(session).await;

            // ONE lookup, and every branch below works off its answer. A second
            // lookup would race the actor's teardown: a session that buries its
            // tombstone and leaves the table in between would read as a 404 or a
            // conflict, though a closed session still answers. The live sender
            // stays valid for the whole call (a send to a gone actor simply
            // fails), and the feed was subscribed first, so a later exit is seen.
            //
            // A dead session answers every condition at once. No supervisor
            // should ever block on a corpse, and the exit code is the answer it
            // actually wanted.
            let tx = match self.lookup(session).await {
                Lookup::Live(tx) => tx,
                Lookup::Unknown => return Err(Self::not_found(session)),
                Lookup::Dead(t) => {
                    if let WaitCondition::OutputMatches { regex } = &cond {
                        // ...except a pattern that genuinely appears in the retained
                        // tail: it did match, and saying "exited" would be a lie.
                        let re = thegn_core::output_match::compile_wait_regex(regex)
                            .map_err(|e| ControlError::Conflict(e.to_string()))?;
                        if thegn_core::output_match::first_match_line(
                            &re,
                            t.history_tail.iter().map(String::as_str),
                        )
                        .is_some()
                        {
                            return Ok(WaitOutcome {
                                matched: true,
                                condition: "output_matches".into(),
                                exit_code: t.exit_code,
                            });
                        }
                    }
                    return Ok(Self::exited_outcome(&t));
                }
            };

            // The actor inserts its tombstone before broadcasting SessionExit.
            // If this request subscribed just after that broadcast but looked
            // up the still-present live entry before teardown removed it, the
            // feed cannot deliver the frame retroactively. Recheck only the
            // tombstone (never the session table) to close that handoff.
            if let Some(t) = self.tombstone(session).await {
                if let WaitCondition::OutputMatches { regex } = &cond {
                    let re = thegn_core::output_match::compile_wait_regex(regex)
                        .map_err(|e| ControlError::Conflict(e.to_string()))?;
                    if thegn_core::output_match::first_match_line(
                        &re,
                        t.history_tail.iter().map(String::as_str),
                    )
                    .is_some()
                    {
                        return Ok(WaitOutcome {
                            matched: true,
                            condition: "output_matches".into(),
                            exit_code: t.exit_code,
                        });
                    }
                }
                return Ok(Self::exited_outcome(&t));
            }

            match cond {
                // Event-driven, never polled: block on the feed until the
                // target session exits. The session was live at the lookup and
                // the feed predates it, so its exit frame is still ahead of us.
                WaitCondition::Exited => {
                    drop(tx);
                    let retained = exit_result.clone();
                    let feed = async {
                        loop {
                            match rx.recv().await {
                                Ok(frame) => {
                                    if let EventFrame::SessionExit { session: s, code } = &*frame
                                        && s == session
                                    {
                                        return WaitOutcome {
                                            matched: true,
                                            condition: "exited".into(),
                                            exit_code: *code,
                                        };
                                    }
                                }
                                // A lagging receiver skipped events, maybe this
                                // session's exit. A corpse sends nothing more, so
                                // level-check before going back to `recv`
                                // (THE-3646).
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    if let Some(out) =
                                        retained.as_deref().and_then(Self::retained_exit)
                                    {
                                        return out;
                                    }
                                    if let Some(out) = self.exit_level_check(session).await {
                                        return out;
                                    }
                                }
                                Err(broadcast::error::RecvError::Closed) => {
                                    return WaitOutcome {
                                        matched: true,
                                        condition: "exited".into(),
                                        exit_code: None,
                                    };
                                }
                            }
                        }
                    };
                    match timeout_ms {
                        Some(ms) if ms >= 0 => {
                            let dur = std::time::Duration::from_millis(ms as u64);
                            Ok(tokio::time::timeout(dur, feed)
                                .await
                                .unwrap_or(WaitOutcome {
                                    matched: false,
                                    condition: "exited".into(),
                                    exit_code: None,
                                }))
                        }
                        _ => Ok(feed.await),
                    }
                }
                // The agent-state conditions, off the daemon's per-session
                // observer of the activity FSM.
                WaitCondition::Idle | WaitCondition::Blocked | WaitCondition::Done => {
                    let want = match cond {
                        WaitCondition::Idle => PaneAgentState::Idle,
                        WaitCondition::Blocked => PaneAgentState::Blocked,
                        _ => PaneAgentState::Done,
                    };
                    let label = state_label(want);

                    // Level check before blocking: a condition that is ALREADY
                    // true must resolve now, not wait for a transition that has
                    // already happened.
                    if let Some(p) = probe(&tx).await
                        && satisfied(&p, want)
                    {
                        return Ok(WaitOutcome {
                            matched: true,
                            condition: label.into(),
                            exit_code: None,
                        });
                    }

                    drop(tx);
                    let feed = await_state(self, &mut rx, session, want, label, exit_result);
                    Ok(with_timeout(feed, timeout_ms, label).await)
                }
                // Output matching lives in the actor: it owns the ANSI-stripped
                // scrollback, and the event feed carries no text.
                WaitCondition::OutputMatches { ref regex } => {
                    let re = thegn_core::output_match::compile_wait_regex(regex)
                        // Compiled here, not in the actor: a bad pattern is the
                        // caller's mistake and deserves a 4xx, not an internal
                        // error raised from a task nobody is awaiting.
                        .map_err(|e| ControlError::Conflict(e.to_string()))?;
                    let (reply_tx, reply_rx) = oneshot::channel();
                    let sent = tx
                        .send(SessionMsg::WatchOutput {
                            re: Box::new(re),
                            reply: reply_tx,
                        })
                        .await;
                    drop(tx);
                    if sent.is_err() {
                        // If the tombstone is not visible yet, wait for the
                        // actor's exit frame; publication follows the tombstone.
                        let feed =
                            self.exited_after_live_feed(&mut rx, session, exit_result.clone());
                        return Ok(with_timeout(feed, timeout_ms, "output_matches").await);
                    }

                    // The actor checks the retained scrollback on receipt, so a
                    // pattern that already scrolled past resolves immediately;
                    // otherwise this waits for a future line. A closed channel
                    // means the session ended first.
                    let feed = async {
                        match reply_rx.await {
                            Ok(_) => WaitOutcome {
                                matched: true,
                                condition: "output_matches".into(),
                                exit_code: None,
                            },
                            // The session ended before the pattern appeared.
                            // Its tombstone was buried before the exit became
                            // observable, so the outcome is knowable here — and
                            // a supervisor that waited on a line it never got
                            // still has to tell a clean finish from a crash.
                            // The actor buries the tombstone before dropping
                            // the matcher, so read it first; fall back to the
                            // exit frame only if it is not visible yet.
                            Err(_) => match self.tombstone(session).await {
                                Some(t) => Self::exited_outcome(&t),
                                None => {
                                    self.exited_after_live_feed(
                                        &mut rx,
                                        session,
                                        exit_result.clone(),
                                    )
                                    .await
                                }
                            },
                        }
                    };
                    Ok(with_timeout(feed, timeout_ms, "output_matches").await)
                }
            }
        })
    }
}
