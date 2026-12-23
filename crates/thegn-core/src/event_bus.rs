//! Event bus for aggregating and broadcasting events across the application.
//!
//! The event bus centralizes notifications from multiple sources:
//! - Git events (PR opened/closed/checks failed)
//! - Agent events (dispatch complete/failed)
//! - Test events (failures)
//! - System events (log errors, worktree created)
//!
//! Subscribers can receive events via broadcast channel, and desktop notifications
//! are dispatched for user-visible events.

use serde::{Deserialize, Serialize};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

/// Maximum number of desktop notifications waiting behind the active helper.
/// The producer must never block on a desktop integration.
pub const MAX_PENDING_DESKTOP: usize = 32;

/// Urgency level for desktop notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationUrgency {
    /// Low urgency: PR state changes, info messages.
    Low,
    /// Normal urgency: mentions, assignments.
    Normal,
    /// Critical urgency: test failures, agent failures, errors.
    Critical,
}

impl NotificationUrgency {
    /// Numeric rank for ordering/threshold comparison (higher = more urgent).
    pub fn rank(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Normal => 1,
            Self::Critical => 2,
        }
    }

    /// Parse an urgency from a config string (`"low"`, `"normal"`, `"critical"`).
    /// Unknown values fall back to `Normal`.
    pub fn parse(s: &str) -> Self {
        Self::parse_known(s).unwrap_or(Self::Normal)
    }

    /// Parse an urgency, case-insensitively; `None` for an unknown value.
    pub fn parse_known(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }

    /// Whether an event at this urgency meets the given threshold.
    pub fn meets(self, threshold: NotificationUrgency) -> bool {
        self.rank() >= threshold.rank()
    }

    /// Get urgency from event type.
    pub fn from_event(event: &Event) -> Self {
        match event {
            Event::PrOpened { .. } => Self::Low,
            Event::PrClosed { .. } => Self::Low,
            Event::PrChecksFailed { .. } => Self::Normal,
            Event::AgentDone { success, .. } => {
                if *success {
                    Self::Low
                } else {
                    Self::Critical
                }
            }
            Event::AgentFailed { .. } => Self::Critical,
            Event::TestsFailed { .. } => Self::Critical,
            Event::LogError { .. } => Self::Critical,
            Event::WorktreeCreated { .. } => Self::Low,
            Event::PrThreadUnresolved(_) => Self::Low,
            // Toast urgency follows the effective attention priority
            // (Alert→Critical, Notice→Normal, Info→Low) after config and rule
            // overrides, per the notifications spec, so an Info row such as a
            // landed queue branch never toasts at the default threshold and a
            // promoted row clears a `critical` one.
            Event::NotificationReceived { priority, .. } => (*priority).urgency(),
            // A failed non-agent process is worth a toast (Normal); a clean
            // task completion only updates the inbox/badge (Low, below the
            // default desktop threshold).
            Event::ProcessExited { failed, .. } => {
                if *failed {
                    Self::Normal
                } else {
                    Self::Low
                }
            }
        }
    }
}

impl crate::notification::Priority {
    /// The desktop-toast urgency for this attention priority, so the inbox
    /// priority and the desktop threshold stay coherent: `Alert` is `Critical`,
    /// `Notice` is `Normal`, `Info` is `Low` (below the default `Normal`
    /// threshold, so informational events never pop a toast).
    pub fn urgency(self) -> NotificationUrgency {
        match self {
            Self::Alert => NotificationUrgency::Critical,
            Self::Notice => NotificationUrgency::Normal,
            Self::Info => NotificationUrgency::Low,
        }
    }
}

/// How aggressively non-agent pane exits route into the attention model
/// (item 524). Parsed from `[notifications] process_exit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessExitPolicy {
    /// Never route non-agent pane exits.
    Off,
    /// Route only crashes / non-zero exits.
    FailuresOnly,
    /// Route failures, plus clean exits of non-shell ("task-like") panes.
    /// The default — best signal-to-noise.
    FailuresAndTasks,
    /// Route every non-agent pane exit, including clean interactive shells.
    All,
}

impl ProcessExitPolicy {
    /// Parse the config string; unknown values fall back to the default
    /// `FailuresAndTasks`.
    pub fn parse(s: &str) -> Self {
        Self::parse_known(s).unwrap_or(Self::FailuresAndTasks)
    }

    /// Parse the config string, case-insensitively; `None` for an unknown value.
    pub fn parse_known(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "failures" | "failures_only" => Some(Self::FailuresOnly),
            "failures_and_tasks" => Some(Self::FailuresAndTasks),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// What a classified non-agent pane exit should surface as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessOutcome {
    /// A crash / non-zero exit — drives the red alert badge + a desktop toast.
    Failed,
    /// A clean exit of a task-like pane — inbox + unread badge only.
    TaskDone,
}

/// Decide whether (and how) a non-agent pane exit joins the attention model.
///
/// Two exits are deliberately treated as *non-failures* under every policy
/// except the explicit opt-in `All`, because both are indistinguishable from
/// routine teardown and would otherwise spam the sidebar with spurious "process
/// failed" alerts:
///
/// - **Routine interactive shells** (`is_shell`): a shell exit carries no
///   actionable failure context (the pane's `program` is the spawn argv, not
///   the foreground job), and a shell torn down by SIGHUP on close/quit exits
///   non-zero exactly like a crash. Genuine shell crashes are already surfaced
///   interactively (the host's relaunch overlay + "keeps crashing" status,
///   driven independently of this classifier).
/// - **`None` exit codes**: the child status couldn't be reaped, or a remote
///   Stream pane's relay lost its bridge. An *unconfirmed* exit must not mint a
///   persistent red alert.
///
/// So a genuine failure surfaces only for a **task-like** pane (`is_shell ==
/// false`, i.e. spawned as a concrete command) that exited with a real non-zero
/// code. `All` still routes everything (its whole purpose). Returns `None` to
/// suppress.
pub fn classify_process_exit(
    exit_code: Option<i32>,
    is_shell: bool,
    policy: ProcessExitPolicy,
) -> Option<ProcessOutcome> {
    // A *confirmed* application failure: a real, reaped, non-zero code. An
    // unreapable `None` is "unknown", not a confirmed failure (see above).
    let failed = matches!(exit_code, Some(c) if c != 0);
    // Routine shells and unconfirmed (`None`) exits never count as failures
    // outside the explicit `All` policy.
    let suppressed = is_shell || exit_code.is_none();
    match policy {
        ProcessExitPolicy::Off => None,
        ProcessExitPolicy::FailuresOnly => {
            (!suppressed && failed).then_some(ProcessOutcome::Failed)
        }
        ProcessExitPolicy::FailuresAndTasks => {
            if suppressed {
                None
            } else if failed {
                Some(ProcessOutcome::Failed)
            } else {
                Some(ProcessOutcome::TaskDone)
            }
        }
        ProcessExitPolicy::All => Some(if exit_code == Some(0) {
            ProcessOutcome::TaskDone
        } else {
            ProcessOutcome::Failed
        }),
    }
}

/// Desktop notification payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopNotification {
    /// Notification title.
    pub title: String,
    /// Notification body/message.
    pub body: String,
    /// Urgency level.
    pub urgency: NotificationUrgency,
    /// Worktree this notification relates to (may be empty).
    pub worktree: String,
}

impl DesktopNotification {
    /// Create a notification from an event.
    pub fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::PrOpened {
                pr_number, title, ..
            } => Some(Self {
                title: "PR Opened".into(),
                body: format!("#{}: {}", pr_number, title),
                urgency: NotificationUrgency::Low,
                worktree: String::new(),
            }),
            Event::PrClosed {
                pr_number, merged, ..
            } => Some(Self {
                title: if *merged {
                    "PR Merged".into()
                } else {
                    "PR Closed".into()
                },
                body: format!(
                    "#{} {}",
                    pr_number,
                    if *merged { "merged" } else { "closed" }
                ),
                urgency: NotificationUrgency::Low,
                worktree: String::new(),
            }),
            Event::PrChecksFailed { pr_number, .. } => Some(Self {
                title: "PR Checks Failed".into(),
                body: format!("#{} checks failed", pr_number),
                urgency: NotificationUrgency::Normal,
                worktree: String::new(),
            }),
            Event::AgentDone {
                agent,
                success,
                worktree,
            } => Some(Self {
                title: if *success {
                    "Agent Complete".into()
                } else {
                    "Agent Failed".into()
                },
                body: format!(
                    "{} {}",
                    agent,
                    if *success { "succeeded" } else { "failed" }
                ),
                urgency: if *success {
                    NotificationUrgency::Low
                } else {
                    NotificationUrgency::Critical
                },
                worktree: worktree.clone(),
            }),
            Event::AgentFailed {
                agent,
                error,
                worktree,
            } => Some(Self {
                title: format!("{} Error", agent),
                body: error.clone(),
                urgency: NotificationUrgency::Critical,
                worktree: worktree.clone(),
            }),
            Event::TestsFailed { count, worktree } => Some(Self {
                title: "Tests Failed".into(),
                body: format!(
                    "{} test{} failed",
                    count,
                    if *count == 1 { "" } else { "s" }
                ),
                urgency: NotificationUrgency::Critical,
                worktree: worktree.clone(),
            }),
            Event::LogError { message } => Some(Self {
                title: "Log Error".into(),
                body: message.clone(),
                urgency: NotificationUrgency::Critical,
                worktree: String::new(),
            }),
            Event::WorktreeCreated { branch, .. } => Some(Self {
                title: "Worktree Created".into(),
                body: format!("Created branch: {}", branch),
                urgency: NotificationUrgency::Low,
                worktree: String::new(),
            }),
            // This is an internal automation event. Its user-facing attention
            // path is the separate once-keyed queued notification.
            Event::PrThreadUnresolved(_) => None,
            Event::NotificationReceived {
                notification,
                priority,
            } => Some(Self {
                title: notification.kind.label().into(),
                body: notification.message.clone(),
                urgency: (*priority).urgency(),
                worktree: notification.worktree_path.clone(),
            }),
            Event::ProcessExited {
                program,
                exit_code,
                failed,
                worktree,
            } => Some(Self {
                title: if *failed {
                    "Process Failed".into()
                } else {
                    "Process Exited".into()
                },
                body: match exit_code {
                    Some(c) => format!("{program} exited ({c})"),
                    None => format!("{program} exited"),
                },
                urgency: if *failed {
                    NotificationUrgency::Normal
                } else {
                    NotificationUrgency::Low
                },
                worktree: worktree.clone(),
            }),
        }
    }
}

/// Event types that flow through the bus.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum Event {
    /// A PR was opened.
    PrOpened {
        worktree: String,
        pr_number: u32,
        title: String,
    },
    /// A PR was closed (merged or not).
    PrClosed {
        worktree: String,
        pr_number: u32,
        merged: bool,
    },
    /// PR checks failed.
    PrChecksFailed { worktree: String, pr_number: u32 },
    /// An agent dispatch finished.
    AgentDone {
        worktree: String,
        agent: String,
        success: bool,
    },
    /// An agent dispatch failed with an error.
    AgentFailed {
        worktree: String,
        agent: String,
        error: String,
    },
    /// Tests failed.
    TestsFailed { worktree: String, count: usize },
    /// A log error was detected.
    LogError { message: String },
    /// A new worktree was created.
    WorktreeCreated { path: String, branch: String },
    /// A bounded watched-review task was durably created or revised. This is
    /// deliberately separate from the inbox/desktop notification event.
    #[serde(rename = "pr.thread_unresolved")]
    PrThreadUnresolved(Box<crate::pr_review_tasks::ReviewTaskEvent>),
    /// A notification was received from the DB. `priority` is the routed
    /// effective priority (config overrides and rules applied), which drives
    /// the desktop toast urgency.
    NotificationReceived {
        notification: crate::notification::Notification,
        priority: crate::notification::Priority,
    },
    /// A non-agent pane's process exited (item 524). `failed` is true for a
    /// crash / non-zero exit (or an unreapable status); `program` is the pane's
    /// short program name.
    ProcessExited {
        worktree: String,
        program: String,
        exit_code: Option<i32>,
        failed: bool,
    },
}

impl Event {
    /// Get the worktree path associated with this event (if any).
    pub fn worktree(&self) -> Option<&str> {
        match self {
            Event::PrOpened { worktree, .. } => Some(worktree),
            Event::PrClosed { worktree, .. } => Some(worktree),
            Event::PrChecksFailed { worktree, .. } => Some(worktree),
            Event::AgentDone { worktree, .. } => Some(worktree),
            Event::AgentFailed { worktree, .. } => Some(worktree),
            Event::TestsFailed { worktree, .. } => Some(worktree),
            Event::LogError { .. } => None,
            Event::WorktreeCreated { path, .. } => Some(path),
            Event::PrThreadUnresolved(payload) => {
                (!payload.worktree_path.is_empty()).then_some(payload.worktree_path.as_str())
            }
            Event::NotificationReceived { notification, .. } => {
                if notification.worktree_path.is_empty() {
                    None
                } else {
                    Some(&notification.worktree_path)
                }
            }
            Event::ProcessExited { worktree, .. } => Some(worktree),
        }
    }
}

/// A subscriber to the event bus.
pub struct EventSubscriber {
    rx: Receiver<Event>,
}

impl EventSubscriber {
    /// Try to receive an event (non-blocking).
    pub fn try_recv(&self) -> Option<Event> {
        self.rx.try_recv().ok()
    }

    /// Receive an event (blocking).
    pub fn recv(&self) -> Option<Event> {
        self.rx.recv().ok()
    }
}

/// Internal state for the event bus.
struct EventBusState {
    subscribers: Vec<Sender<Event>>,
    desktop_receivers: Vec<SyncSender<DesktopNotification>>,
    /// Receivers of the audible-cue channel: a published
    /// [`Event::NotificationReceived`] is forwarded here so the host can route
    /// it through `notify::emit_sound`. Typed events (test/process/worktree)
    /// keep their inline emit-sound sites and are not forwarded here.
    sound_receivers: Vec<Sender<crate::notification::Notification>>,
}

/// The event bus - a simple pub/sub for events with desktop notification support.
#[derive(Clone)]
pub struct EventBus {
    state: Arc<Mutex<EventBusState>>,
}

impl EventBus {
    /// Create a new event bus.
    pub fn new() -> Self {
        let state = Arc::new(Mutex::new(EventBusState {
            subscribers: Vec::new(),
            desktop_receivers: Vec::new(),
            sound_receivers: Vec::new(),
        }));
        Self { state }
    }

    /// Subscribe to events. Returns a subscriber that will receive events.
    pub fn subscribe(&self) -> EventSubscriber {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut state) = self.state.lock() {
            state.subscribers.push(tx);
        }
        EventSubscriber { rx }
    }

    /// Publish an event to all subscribers.
    ///
    /// A subscriber whose receiver was dropped is removed, so it no longer
    /// costs an event clone on every later publish.
    pub fn publish(&self, event: &Event) {
        if let Ok(mut state) = self.state.lock() {
            // A failed send means the subscriber went away: drop its sender.
            state
                .subscribers
                .retain(|tx| tx.send(event.clone()).is_ok());
        }
    }

    /// Publish an event and also queue a desktop notification if applicable.
    pub fn publish_with_notification(&self, event: &Event) {
        // Always publish the event
        self.publish(event);

        // Queue desktop notification if applicable
        if let Some(notif) = DesktopNotification::from_event(event)
            && let Ok(mut state) = self.state.lock()
        {
            let mut dropped = 0usize;
            state
                .desktop_receivers
                .retain(|tx| match tx.try_send(notif.clone()) {
                    Ok(()) => true,
                    Err(TrySendError::Full(_)) => {
                        dropped += 1;
                        true
                    }
                    Err(TrySendError::Disconnected(_)) => false,
                });
            if dropped > 0 {
                tracing::debug!(
                    target: "thegn::desktop_notify",
                    dropped,
                    "desktop notification queue is full"
                );
            }
        }
    }

    /// Close the desktop sender owner so a dispatcher blocked in `recv` wakes.
    /// The production host has one desktop subscription; clearing the stored
    /// owners also removes any disconnected test or replacement subscribers.
    pub fn close_desktop_receivers(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.desktop_receivers.clear();
        }
    }

    /// Forward a notification to the audible-cue channel so the host can route
    /// it through `notify::emit_sound`, off the event loop. Used by emit sites
    /// that live in core (the MCP router's agent needs-you / subtask requests)
    /// and so cannot reach the host's sound engine directly. Host-side emit
    /// sites already call `emit_sound` inline and must NOT call this (it would
    /// double-fire).
    pub fn notify_sound(&self, notification: &crate::notification::Notification) {
        if let Ok(mut state) = self.state.lock() {
            // A failed send means the receiver went away: drop its sender.
            state
                .sound_receivers
                .retain(|tx| tx.send(notification.clone()).is_ok());
        }
    }

    /// Get a receiver for desktop notifications.
    pub fn desktop_receiver(&self) -> Receiver<DesktopNotification> {
        let (tx, rx) = mpsc::sync_channel(MAX_PENDING_DESKTOP);
        if let Ok(mut state) = self.state.lock() {
            state.desktop_receivers.push(tx);
        }
        rx
    }

    /// Get a receiver for the audible-cue channel (see [`notify_sound`]). The
    /// host drives `emit_sound` from it.
    ///
    /// [`notify_sound`]: EventBus::notify_sound
    pub fn sound_receiver(&self) -> Receiver<crate::notification::Notification> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut state) = self.state.lock() {
            state.sound_receivers.push(tx);
        }
        rx
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_accepts_documented_values_and_rejects_others() {
        assert_eq!(
            NotificationUrgency::parse_known("LOW"),
            Some(NotificationUrgency::Low)
        );
        assert_eq!(
            NotificationUrgency::parse_known("Normal"),
            Some(NotificationUrgency::Normal)
        );
        assert_eq!(
            NotificationUrgency::parse_known("critical"),
            Some(NotificationUrgency::Critical)
        );
        assert_eq!(NotificationUrgency::parse_known("urgent"), None);
        assert_eq!(
            NotificationUrgency::parse("urgent"),
            NotificationUrgency::Normal
        );
        assert_eq!(
            ProcessExitPolicy::parse_known("off"),
            Some(ProcessExitPolicy::Off)
        );
        assert_eq!(
            ProcessExitPolicy::parse_known("Failures"),
            Some(ProcessExitPolicy::FailuresOnly)
        );
        assert_eq!(
            ProcessExitPolicy::parse_known("failures_only"),
            Some(ProcessExitPolicy::FailuresOnly)
        );
        assert_eq!(
            ProcessExitPolicy::parse_known("FAILURES_AND_TASKS"),
            Some(ProcessExitPolicy::FailuresAndTasks)
        );
        assert_eq!(
            ProcessExitPolicy::parse_known("ALL"),
            Some(ProcessExitPolicy::All)
        );
        assert_eq!(ProcessExitPolicy::parse_known("sometimes"), None);
        assert_eq!(
            ProcessExitPolicy::parse("sometimes"),
            ProcessExitPolicy::FailuresAndTasks
        );
    }

    #[test]
    fn event_worktree_extraction() {
        let event = Event::PrOpened {
            worktree: "/wt/app".into(),
            pr_number: 42,
            title: "Test PR".into(),
        };
        assert_eq!(event.worktree(), Some("/wt/app"));

        let event = Event::TestsFailed {
            worktree: "/wt/app".into(),
            count: 3,
        };
        assert_eq!(event.worktree(), Some("/wt/app"));

        let event = Event::LogError {
            message: "error".into(),
        };
        assert_eq!(event.worktree(), None);
    }

    #[test]
    fn desktop_notification_from_event() {
        let event = Event::PrOpened {
            worktree: "/wt/app".into(),
            pr_number: 42,
            title: "Test PR".into(),
        };
        let notif = DesktopNotification::from_event(&event).unwrap();
        assert_eq!(notif.title, "PR Opened");
        assert_eq!(notif.urgency, NotificationUrgency::Low);

        let event = Event::TestsFailed {
            worktree: "/wt/app".into(),
            count: 5,
        };
        let notif = DesktopNotification::from_event(&event).unwrap();
        assert_eq!(notif.title, "Tests Failed");
        assert_eq!(notif.urgency, NotificationUrgency::Critical);
    }

    #[test]
    fn event_bus_publish_subscribe() {
        let bus = EventBus::new();
        let sub = bus.subscribe();

        bus.publish(&Event::PrOpened {
            worktree: "/wt/app".into(),
            pr_number: 1,
            title: "Test".into(),
        });

        // Should receive the event
        let received = sub.try_recv();
        assert!(received.is_some());
    }

    #[test]
    fn urgency_from_event() {
        assert_eq!(
            NotificationUrgency::from_event(&Event::PrOpened {
                worktree: "".into(),
                pr_number: 1,
                title: "".into()
            }),
            NotificationUrgency::Low
        );

        assert_eq!(
            NotificationUrgency::from_event(&Event::TestsFailed {
                worktree: "".into(),
                count: 1
            }),
            NotificationUrgency::Critical
        );
    }

    #[test]
    fn priority_maps_to_urgency_coherently() {
        use crate::notification::{NotificationKind, Priority};
        assert_eq!(Priority::Alert.urgency(), NotificationUrgency::Critical);
        assert_eq!(Priority::Notice.urgency(), NotificationUrgency::Normal);
        assert_eq!(Priority::Info.urgency(), NotificationUrgency::Low);
        // The user-relevant property: Info-priority kinds stay below the default
        // desktop threshold, so a worktree-created / process-exited never toasts.
        let default_threshold = NotificationUrgency::parse("normal");
        for kind in [
            NotificationKind::WorktreeCreated,
            NotificationKind::ProcessExited,
        ] {
            assert!(
                !kind.default_priority().urgency().meets(default_threshold),
                "{kind:?} must not reach the desktop"
            );
        }
        // Failures clear the threshold.
        assert!(
            NotificationKind::TestFailed
                .default_priority()
                .urgency()
                .meets(default_threshold)
        );
    }

    #[test]
    fn urgency_parse_and_threshold() {
        assert_eq!(NotificationUrgency::parse("low"), NotificationUrgency::Low);
        assert_eq!(
            NotificationUrgency::parse("CRITICAL"),
            NotificationUrgency::Critical
        );
        // Unknown → Normal.
        assert_eq!(
            NotificationUrgency::parse("bogus"),
            NotificationUrgency::Normal
        );

        // Critical meets a normal threshold; low does not.
        assert!(NotificationUrgency::Critical.meets(NotificationUrgency::Normal));
        assert!(NotificationUrgency::Normal.meets(NotificationUrgency::Normal));
        assert!(!NotificationUrgency::Low.meets(NotificationUrgency::Normal));
        // Everything meets a low threshold.
        assert!(NotificationUrgency::Low.meets(NotificationUrgency::Low));
    }

    #[test]
    fn desktop_notification_carries_worktree() {
        let event = Event::AgentFailed {
            worktree: "/wt/app".into(),
            agent: "claude".into(),
            error: "boom".into(),
        };
        let notif = DesktopNotification::from_event(&event).unwrap();
        assert_eq!(notif.worktree, "/wt/app");
        assert_eq!(notif.urgency, NotificationUrgency::Critical);
        assert!(notif.body.contains("boom"));
    }

    #[test]
    fn publish_with_notification_reaches_desktop_receiver() {
        let bus = EventBus::new();
        let desktop_rx = bus.desktop_receiver();
        bus.publish_with_notification(&Event::TestsFailed {
            worktree: "/wt/app".into(),
            count: 2,
        });
        let notif = desktop_rx.try_recv().expect("desktop notification queued");
        assert_eq!(notif.title, "Tests Failed");
        assert_eq!(notif.urgency, NotificationUrgency::Critical);
    }

    #[test]
    fn desktop_channel_is_bounded_and_close_wakes_receiver() {
        let bus = EventBus::new();
        let desktop_rx = bus.desktop_receiver();
        let event = Event::TestsFailed {
            worktree: "/wt/app".into(),
            count: 2,
        };
        for _ in 0..=MAX_PENDING_DESKTOP {
            bus.publish_with_notification(&event);
        }
        let mut queued = 0;
        while desktop_rx.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, MAX_PENDING_DESKTOP);
        bus.close_desktop_receivers();
        assert!(matches!(desktop_rx.recv(), Err(mpsc::RecvError)));
    }

    #[test]
    fn multiple_subscribers() {
        let bus = EventBus::new();
        let sub1 = bus.subscribe();
        let sub2 = bus.subscribe();

        bus.publish(&Event::PrOpened {
            worktree: "/wt/app".into(),
            pr_number: 1,
            title: "Test".into(),
        });

        // Both subscribers should receive the event
        assert!(sub1.try_recv().is_some());
        assert!(sub2.try_recv().is_some());
    }

    // HUNT2-perf-core-49: a dropped subscriber's sender was kept forever and
    // every publish cloned the event into its closed channel.
    #[test]
    fn dropped_subscribers_are_pruned_on_publish() {
        use crate::notification::{Notification, NotificationKind};
        let bus = EventBus::new();
        let live = bus.subscribe();
        for _ in 0..3 {
            drop(bus.subscribe());
        }
        drop(bus.sound_receiver());
        let live_sound = bus.sound_receiver();
        bus.publish(&Event::LogError {
            message: "x".into(),
        });
        bus.notify_sound(&Notification {
            id: 1,
            kind: NotificationKind::Mentioned,
            source_ref: "x".into(),
            message: "m".into(),
            created_at_ms: 0,
            read: false,
            worktree_path: String::new(),
        });
        let state = bus.state.lock().unwrap();
        assert_eq!(state.subscribers.len(), 1);
        assert_eq!(state.sound_receivers.len(), 1);
        drop(state);
        assert!(live.try_recv().is_some());
        assert!(live_sound.try_recv().is_ok());
    }

    /// Build one of every event variant for exhaustive coverage.
    fn all_events() -> Vec<Event> {
        use crate::notification::{Notification, NotificationKind};
        vec![
            Event::PrOpened {
                worktree: "/wt".into(),
                pr_number: 1,
                title: "t".into(),
            },
            Event::PrClosed {
                worktree: "/wt".into(),
                pr_number: 2,
                merged: true,
            },
            Event::PrClosed {
                worktree: "/wt".into(),
                pr_number: 3,
                merged: false,
            },
            Event::PrChecksFailed {
                worktree: "/wt".into(),
                pr_number: 4,
            },
            Event::AgentDone {
                worktree: "/wt".into(),
                agent: "claude".into(),
                success: true,
            },
            Event::AgentDone {
                worktree: "/wt".into(),
                agent: "claude".into(),
                success: false,
            },
            Event::AgentFailed {
                worktree: "/wt".into(),
                agent: "claude".into(),
                error: "boom".into(),
            },
            Event::TestsFailed {
                worktree: "/wt".into(),
                count: 1,
            },
            Event::LogError {
                message: "err".into(),
            },
            Event::WorktreeCreated {
                path: "/wt".into(),
                branch: "feat".into(),
            },
            Event::NotificationReceived {
                notification: Notification {
                    id: 1,
                    kind: NotificationKind::Assigned,
                    source_ref: "linear:A-1".into(),
                    message: "assigned".into(),
                    created_at_ms: 0,
                    read: false,
                    worktree_path: "/wt".into(),
                },
                priority: NotificationKind::Assigned.default_priority(),
            },
            Event::ProcessExited {
                worktree: "/wt".into(),
                program: "cargo".into(),
                exit_code: Some(1),
                failed: true,
            },
            Event::ProcessExited {
                worktree: "/wt".into(),
                program: "make".into(),
                exit_code: Some(0),
                failed: false,
            },
        ]
    }

    #[test]
    fn every_event_maps_to_a_desktop_notification() {
        for event in all_events() {
            let notif = DesktopNotification::from_event(&event);
            assert!(notif.is_some(), "{event:?} should map to a notification");
            let notif = notif.unwrap();
            assert!(!notif.title.is_empty(), "{event:?} title is empty");
            // Urgency from_event matches the notification's urgency.
            assert_eq!(notif.urgency, NotificationUrgency::from_event(&event));
        }
    }

    #[test]
    fn pr_closed_merged_vs_closed_titles() {
        let merged = DesktopNotification::from_event(&Event::PrClosed {
            worktree: "/wt".into(),
            pr_number: 1,
            merged: true,
        })
        .unwrap();
        assert_eq!(merged.title, "PR Merged");
        let closed = DesktopNotification::from_event(&Event::PrClosed {
            worktree: "/wt".into(),
            pr_number: 1,
            merged: false,
        })
        .unwrap();
        assert_eq!(closed.title, "PR Closed");
    }

    #[test]
    fn agent_done_success_is_low_failure_is_critical() {
        let ok = DesktopNotification::from_event(&Event::AgentDone {
            worktree: "/wt".into(),
            agent: "a".into(),
            success: true,
        })
        .unwrap();
        assert_eq!(ok.urgency, NotificationUrgency::Low);
        assert_eq!(ok.title, "Agent Complete");
        let bad = DesktopNotification::from_event(&Event::AgentDone {
            worktree: "/wt".into(),
            agent: "a".into(),
            success: false,
        })
        .unwrap();
        assert_eq!(bad.urgency, NotificationUrgency::Critical);
        assert_eq!(bad.title, "Agent Failed");
    }

    #[test]
    fn every_event_worktree_accessor() {
        for event in all_events() {
            match &event {
                Event::LogError { .. } => assert_eq!(event.worktree(), None),
                _ => assert!(
                    event.worktree().is_some(),
                    "{event:?} should carry a worktree"
                ),
            }
        }
    }

    #[test]
    fn notification_received_with_empty_worktree_has_none() {
        use crate::notification::{Notification, NotificationKind};
        let event = Event::NotificationReceived {
            notification: Notification {
                id: 1,
                kind: NotificationKind::Mentioned,
                source_ref: "x".into(),
                message: "m".into(),
                created_at_ms: 0,
                read: false,
                worktree_path: String::new(),
            },
            priority: NotificationKind::Mentioned.default_priority(),
        };
        assert_eq!(event.worktree(), None);
        // Still produces a desktop notification (normal urgency).
        let notif = DesktopNotification::from_event(&event).unwrap();
        assert_eq!(notif.urgency, NotificationUrgency::Normal);
    }

    #[test]
    fn notification_received_toast_urgency_follows_kind_priority() {
        use crate::notification::{Notification, NotificationKind};
        let event = |kind| Event::NotificationReceived {
            notification: Notification {
                id: 0,
                kind,
                source_ref: "wt".into(),
                message: "m".into(),
                created_at_ms: 0,
                read: false,
                worktree_path: "/wt".into(),
            },
            priority: kind.default_priority(),
        };
        let default_threshold = NotificationUrgency::parse("normal");
        for kind in NotificationKind::ALL.iter().copied() {
            let ev = event(kind);
            let expected = kind.default_priority().urgency();
            assert_eq!(NotificationUrgency::from_event(&ev), expected, "{kind:?}");
            let notif = DesktopNotification::from_event(&ev).unwrap();
            assert_eq!(notif.urgency, expected, "{kind:?}");
        }
        // Info rows stay below the default desktop threshold; Alert rows
        // clear a `critical` one.
        let landed =
            DesktopNotification::from_event(&event(NotificationKind::QueueLanded)).unwrap();
        assert!(!landed.urgency.meets(default_threshold));
        let held =
            DesktopNotification::from_event(&event(NotificationKind::QueueNeedsHuman)).unwrap();
        assert!(held.urgency.meets(NotificationUrgency::Critical));
    }

    #[test]
    fn notification_received_toast_uses_effective_priority() {
        use crate::config::{NotificationRule, NotificationsConfig};
        use crate::notification::{Notification, NotificationKind, Priority};
        use crate::notification_route::{RouteCtx, decide};

        let event = |kind, priority| Event::NotificationReceived {
            notification: Notification {
                id: 0,
                kind,
                source_ref: "wt".into(),
                message: "m".into(),
                created_at_ms: 0,
                read: false,
                worktree_path: "/wt".into(),
            },
            priority,
        };
        let default_threshold = NotificationUrgency::parse("normal");

        // A `[notifications.priority]` override promotes an Info kind to Alert:
        // the routed toast clears the default desktop threshold.
        let mut promoted = NotificationsConfig::default();
        promoted
            .priority
            .insert("queue_landed".into(), "alert".into());
        let promoted_decision = decide(
            NotificationKind::QueueLanded,
            "wt",
            "landed",
            "/wt",
            &promoted,
            &RouteCtx::default(),
        );
        assert_eq!(promoted_decision.effective_priority, Priority::Alert);
        let promoted_event = event(
            NotificationKind::QueueLanded,
            promoted_decision.effective_priority,
        );
        assert_eq!(
            NotificationUrgency::from_event(&promoted_event),
            NotificationUrgency::Critical
        );
        let promoted_toast = DesktopNotification::from_event(&promoted_event).unwrap();
        assert!(promoted_toast.urgency.meets(default_threshold));

        // A rule override demotes an Alert kind to Info: the routed toast is
        // suppressed even at a `critical` threshold.
        let mut demoted = NotificationsConfig::default();
        demoted.rules.push(NotificationRule {
            kind: Some("queue_needs_human".into()),
            set_priority: Some("info".into()),
            ..Default::default()
        });
        let demoted_decision = decide(
            NotificationKind::QueueNeedsHuman,
            "wt",
            "needs human",
            "/wt",
            &demoted,
            &RouteCtx::default(),
        );
        assert_eq!(demoted_decision.effective_priority, Priority::Info);
        let demoted_event = event(
            NotificationKind::QueueNeedsHuman,
            demoted_decision.effective_priority,
        );
        assert_eq!(
            NotificationUrgency::from_event(&demoted_event),
            NotificationUrgency::Low
        );
        let demoted_toast = DesktopNotification::from_event(&demoted_event).unwrap();
        assert!(!demoted_toast.urgency.meets(default_threshold));
        assert!(!demoted_toast.urgency.meets(NotificationUrgency::Critical));
    }

    #[test]
    fn blocking_recv_returns_published_event() {
        let bus = EventBus::new();
        let sub = bus.subscribe();
        bus.publish(&Event::LogError {
            message: "x".into(),
        });
        // recv() (blocking) returns the event since one is already queued.
        let ev = sub.recv();
        assert!(matches!(ev, Some(Event::LogError { .. })));
    }

    #[test]
    fn watched_review_event_has_the_documented_wire_name_and_payload() {
        let event = Event::PrThreadUnresolved(Box::new(crate::pr_review_tasks::ReviewTaskEvent {
            event: crate::pr_review_tasks::REVIEW_THREAD_EVENT.into(),
            source_key: "source".into(),
            source_revision: "revision".into(),
            forge: "github".into(),
            repository: "acme/widget".into(),
            pr_number: 22,
            pr_url: "https://example.test/pr/22".into(),
            pr_title: "Review".into(),
            branch: "feature".into(),
            base: "main".into(),
            head_oid: "head".into(),
            thread_id: "thread".into(),
            path: "src/lib.rs".into(),
            line: Some(7),
            role: "coder".into(),
            prompt: "fix it".into(),
            worktree_path: "/wt/feature".into(),
        }));
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["type"], "pr.thread_unresolved");
        assert_eq!(wire["payload"]["source_revision"], "revision");
        let bus = EventBus::new();
        let sub = bus.subscribe();
        bus.publish(&event);
        assert!(matches!(sub.try_recv(), Some(Event::PrThreadUnresolved(_))));
    }

    #[test]
    fn default_bus_constructs() {
        let bus = EventBus::default();
        let sub = bus.subscribe();
        bus.publish(&Event::LogError {
            message: "x".into(),
        });
        assert!(sub.try_recv().is_some());
    }

    #[test]
    fn urgency_ranks_are_ordered() {
        assert!(NotificationUrgency::Low.rank() < NotificationUrgency::Normal.rank());
        assert!(NotificationUrgency::Normal.rank() < NotificationUrgency::Critical.rank());
    }

    #[test]
    fn process_exit_policy_parse() {
        assert_eq!(ProcessExitPolicy::parse("off"), ProcessExitPolicy::Off);
        assert_eq!(
            ProcessExitPolicy::parse("failures"),
            ProcessExitPolicy::FailuresOnly
        );
        assert_eq!(
            ProcessExitPolicy::parse("failures_only"),
            ProcessExitPolicy::FailuresOnly
        );
        assert_eq!(ProcessExitPolicy::parse("ALL"), ProcessExitPolicy::All);
        // Default + unknown.
        assert_eq!(
            ProcessExitPolicy::parse("failures_and_tasks"),
            ProcessExitPolicy::FailuresAndTasks
        );
        assert_eq!(
            ProcessExitPolicy::parse("bogus"),
            ProcessExitPolicy::FailuresAndTasks
        );
    }

    #[test]
    fn classify_process_exit_truth_table() {
        use ProcessExitPolicy::*;
        use ProcessOutcome::*;

        // Off: always suppress.
        for code in [Some(0), Some(1), None] {
            for shell in [true, false] {
                assert_eq!(classify_process_exit(code, shell, Off), None);
            }
        }

        // FailuresOnly: only a CONFIRMED non-zero exit of a TASK-like pane. A
        // routine shell (any code) and an unconfirmed `None` are suppressed —
        // both are indistinguishable from routine teardown.
        assert_eq!(classify_process_exit(Some(0), false, FailuresOnly), None);
        assert_eq!(classify_process_exit(Some(0), true, FailuresOnly), None);
        assert_eq!(
            classify_process_exit(Some(2), false, FailuresOnly),
            Some(Failed)
        );
        // Was Some(Failed): a shell / unreapable exit no longer flags.
        assert_eq!(classify_process_exit(None, true, FailuresOnly), None);
        assert_eq!(classify_process_exit(Some(1), true, FailuresOnly), None);
        assert_eq!(classify_process_exit(None, false, FailuresOnly), None);

        // FailuresAndTasks (the default): a confirmed non-zero TASK exit fails;
        // a clean task exit = TaskDone; shells and `None` are suppressed.
        // Was Some(Failed): a failed shell no longer flags.
        assert_eq!(classify_process_exit(Some(1), true, FailuresAndTasks), None);
        // Was Some(Failed): an unreapable (relay-lost / unknown) exit no longer flags.
        assert_eq!(classify_process_exit(None, false, FailuresAndTasks), None);
        assert_eq!(classify_process_exit(None, true, FailuresAndTasks), None);
        assert_eq!(
            classify_process_exit(Some(2), false, FailuresAndTasks),
            Some(Failed)
        );
        assert_eq!(
            classify_process_exit(Some(0), false, FailuresAndTasks),
            Some(TaskDone)
        );
        assert_eq!(classify_process_exit(Some(0), true, FailuresAndTasks), None);

        // All: every exit routes; clean → TaskDone, else Failed (even shells
        // and unreapable `None`).
        assert_eq!(classify_process_exit(Some(0), true, All), Some(TaskDone));
        assert_eq!(classify_process_exit(Some(0), false, All), Some(TaskDone));
        assert_eq!(classify_process_exit(Some(5), true, All), Some(Failed));
        assert_eq!(classify_process_exit(None, false, All), Some(Failed));
    }

    #[test]
    fn process_exited_event_urgency_and_desktop() {
        let failed = Event::ProcessExited {
            worktree: "/wt/app".into(),
            program: "cargo".into(),
            exit_code: Some(101),
            failed: true,
        };
        assert_eq!(failed.worktree(), Some("/wt/app"));
        assert_eq!(
            NotificationUrgency::from_event(&failed),
            NotificationUrgency::Normal
        );
        let n = DesktopNotification::from_event(&failed).unwrap();
        assert_eq!(n.title, "Process Failed");
        assert!(n.body.contains("cargo") && n.body.contains("101"));

        let done = Event::ProcessExited {
            worktree: "/wt/app".into(),
            program: "make".into(),
            exit_code: Some(0),
            failed: false,
        };
        assert_eq!(
            NotificationUrgency::from_event(&done),
            NotificationUrgency::Low
        );
        let n = DesktopNotification::from_event(&done).unwrap();
        assert_eq!(n.title, "Process Exited");
        // A clean exit (Low) stays below the default Normal desktop threshold.
        assert!(!n.urgency.meets(NotificationUrgency::Normal));

        // Unknown exit code still renders a body.
        let unknown = Event::ProcessExited {
            worktree: String::new(),
            program: "srv".into(),
            exit_code: None,
            failed: true,
        };
        let n = DesktopNotification::from_event(&unknown).unwrap();
        assert!(n.body.contains("srv"));
    }
}
