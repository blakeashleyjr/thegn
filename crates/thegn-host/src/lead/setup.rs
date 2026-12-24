//! In-app Lead setup (THE-2725): the guided flow Alt i opens when the Lead is
//! not configured or not ready, replacing hand-edited config, `thegn daemon
//! stop`, `thegn lead login` and `thegn doctor` typed in a shell.
//!
//! The flow is a pure state machine over [`Facts`] (what is true on disk and on
//! the host right now) and a [`Plan`] (what the user has chosen so far, carried
//! in each menu row's confirm arg). [`next_step`] derives the step from those
//! two, so the flow is resumable: pressing Alt i again re-derives it from the
//! files, never from hidden state.
//!
//! Nothing on the event loop touches a file. [`apply`] turns one confirmed row
//! into a menu, a tab or a [`Job`], reading only the facts already in memory
//! ([`FactsCache`]); the hydration worker keeps that cache warm for the jump
//! key, and every probe or config write runs as a [`Job`] off the loop. Its
//! [`Async`] result comes back through the refresh channel to [`deliver`]. The
//! login tab is watched ([`LoginWait`]), so its exit probes again and shows the
//! next step without a key press.
//!
//! On the stable channel the Lead is a labelled preview: the flow writes
//! `[lead] preview = true`, the marker the channel clamp honours, so nothing
//! else changes for users who never run it.
//!
//! The login steps do not reimplement `thegn lead login`: they open the very
//! same verb in a thegn pane, so its isolation guarantees (fresh temp dir, host
//! network, credentials copied back with missing `.claude.json` seeded,
//! and refusal for a Lead or pipeline caller) hold unchanged.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::menu::{ChoiceRow, MenuOverlay, choice_menu, confirm_menu};

/// The menu confirm tag every setup row resolves to.
pub(crate) const TAG: &str = "lead-setup";

fn sandbox_hint(platform: &str) -> String {
    match platform {
        "linux" => "Install bubblewrap: apt install bubblewrap (Debian/Ubuntu), \
             dnf install bubblewrap (Fedora), pacman -S bubblewrap (Arch), or add \
             pkgs.bubblewrap on Nix. The Lead needs Linux."
            .to_owned(),
        "macos" => "The Lead uses /usr/bin/sandbox-exec, which is provided by macOS.".to_owned(),
        other => format!("The Lead sandbox is unavailable on {other}."),
    }
}

/// One agent the flow can offer for the Lead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentOption {
    /// The `[lead] agent` value: an `[[agents]]` entry or a built-in harness.
    pub name: String,
    /// The resolved harness id (`claude`, `codex`, ...).
    pub harness: String,
    /// Whether its binary resolves on `PATH`.
    pub on_path: bool,
}

impl AgentOption {
    /// Only claude is supported as the Lead's agent today (login, harness home
    /// and the sandbox bind are claude-specific).
    pub(crate) fn supported(&self) -> bool {
        self.harness == "claude"
    }
}

/// What was true when a worker last probed ([`Effects::probe`]). Gathering it
/// reads files, asks the daemon and can spawn a sandbox or keychain probe, so
/// it never happens on the event loop. The config fields are the effective
/// config (every layer), not the text of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// Whether this process runs the dev channel. On stable the Lead is a
    /// preview and needs the `[lead] preview = true` marker.
    pub dev_channel: bool,
    /// `[lead] preview = true` in the effective config.
    pub preview: bool,
    /// Detected and configured agents.
    pub agents: Vec<AgentOption>,
    /// `[lead] agent` in the effective config.
    pub agent: Option<String>,
    /// `[lead] network = "host"` in the effective config. The Lead
    /// refuses it, so the flow rewrites it to `isolated`.
    pub host_network: bool,
    /// `[lead] macos_keychain` when some layer states it; `None` means nobody
    /// chose yet and the default `true` applies.
    pub macos_keychain: Option<bool>,
    /// `[daemon] enabled = true` in the effective config.
    pub daemon_enabled: bool,
    /// Whether the platform's supported Lead sandbox is available.
    pub sandbox_available: bool,
    /// Whether the daemon runs and its Lead control listener answers.
    pub listener_up: bool,
    /// Whether the Lead's agent has a login (a file in its private home, or
    /// the macOS keychain).
    pub logged_in: bool,
    /// Servers in the Lead's `mcp_profile`.
    pub mcp_servers: Vec<String>,
    /// The config file cannot be edited in place (a home-manager link, a
    /// read-only file): show the TOML instead of offering a write.
    pub config_read_only: bool,
    /// The effective config could not be loaded or admitted (the reload's
    /// refusal, verbatim). Nothing else here is known to be true, so the flow
    /// shows this instead of guessing from defaults.
    pub config_error: Option<String>,
    /// The [`FactsCache`] epoch these facts were probed under. A result whose
    /// epoch is not the cache's current one was probed against a config or
    /// setup state that has since changed.
    pub epoch: u64,
}

/// The user's choices so far, carried in every row's arg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The chosen `[lead] agent` (empty until picked).
    pub agent: String,
    /// Whether the macOS Lead profile may use the login keychain.
    pub macos_keychain: bool,
    /// The macOS setup prompt has recorded this value for the current plan.
    pub macos_keychain_chosen: bool,
    /// The daemon stop was already issued in this run.
    pub restarted: bool,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            agent: String::new(),
            macos_keychain: true,
            macos_keychain_chosen: false,
            restarted: false,
        }
    }
}

impl Plan {
    /// The plan a fresh run starts from: what the config file already says.
    pub(crate) fn from_facts(f: &Facts) -> Self {
        Plan {
            agent: f.agent.clone().unwrap_or_default(),
            macos_keychain: f.macos_keychain.unwrap_or(true),
            macos_keychain_chosen: f.macos_keychain.is_some(),
            restarted: false,
        }
    }

    fn encode(&self) -> String {
        let agent = self
            .agent
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        format!(
            "{agent}|{}|{}|{}",
            u8::from(self.restarted),
            u8::from(self.macos_keychain),
            u8::from(self.macos_keychain_chosen)
        )
    }

    fn decode(s: &str) -> Option<Plan> {
        let (prefix, macos_keychain_chosen) = s.rsplit_once('|')?;
        let (prefix, macos_keychain) = prefix.rsplit_once('|')?;
        let (agent, restarted) = prefix.rsplit_once('|')?;
        if agent.len() % 2 != 0 {
            return None;
        }
        let bytes = agent
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let pair = std::str::from_utf8(pair).ok()?;
                u8::from_str_radix(pair, 16).ok()
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Plan {
            agent: String::from_utf8(bytes).ok()?,
            restarted: restarted == "1",
            macos_keychain: macos_keychain == "1",
            macos_keychain_chosen: macos_keychain_chosen == "1",
        })
    }

    /// The exact lines the config write adds, shown as a preview first. Valid
    /// TOML as it stands: a read-only config's owner pastes it.
    pub(crate) fn preview(&self, f: &Facts) -> Vec<String> {
        let mut lines = vec![
            "[lead]".to_string(),
            format!("agent = {}", toml::Value::String(self.agent.clone())),
            "preview = true".to_string(),
        ];
        if f.host_network {
            lines.push("network = \"isolated\"".into());
        }
        if self.macos_keychain_chosen {
            lines.push(format!("macos_keychain = {}", self.macos_keychain));
        }
        lines.push("[daemon]".into());
        lines.push("enabled = true".into());
        lines
    }
}

/// One step of the flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// Pick the Lead's agent.
    ChooseAgent,
    /// The platform sandbox is missing: nothing can proceed.
    NeedSandbox,
    /// Write `[lead]` and `[daemon] enabled` (with a preview).
    WriteConfig,
    /// Stop the daemon so it restarts with the Lead's listener.
    Restart,
    /// Log the agent in (a pane running `thegn lead login`).
    Login,
    /// Everything is ready: checks, MCP logins, open, reset.
    Review,
}

/// Pure: the next step given the facts and the choices so far.
pub(crate) fn next_step(f: &Facts, plan: &Plan) -> Step {
    if plan.agent.is_empty() {
        return Step::ChooseAgent;
    }
    if !f.sandbox_available {
        return Step::NeedSandbox;
    }
    // A keychain answer the user gave must be what the effective config says,
    // or an opt-out would launch with the access the user declined.
    let keychain_agrees =
        !plan.macos_keychain_chosen || f.macos_keychain.unwrap_or(true) == plan.macos_keychain;
    let written = f.agent.as_deref() == Some(plan.agent.as_str())
        && !f.host_network
        && f.daemon_enabled
        && (f.dev_channel || f.preview)
        && keychain_agrees;
    if !written {
        return Step::WriteConfig;
    }
    if !f.listener_up && !plan.restarted {
        return Step::Restart;
    }
    if !f.logged_in {
        return Step::Login;
    }
    Step::Review
}

/// Whether the Lead still needs setup before its first open: not logged in, or
/// the daemon's listener is not up. The jump key sends the user to the flow
/// instead of opening a Lead that would fail.
pub(crate) fn incomplete(f: &Facts) -> bool {
    !f.logged_in || !f.listener_up
}

/// What the event loop needs from its surroundings. Neither call may do I/O.
pub(crate) trait Host {
    /// The last probed facts.
    fn facts(&self) -> Facts;
    /// argv for a thegn verb, run in a pane (`["lead","login"]`), with this
    /// process's channel carried over (never forced). `None` when the
    /// executable is unknown.
    fn pane_argv(&self, verb: &[&str]) -> Option<Vec<String>>;
}

/// The blocking half, run only on a worker. Tests supply a fake.
pub(crate) trait Effects {
    /// Probe fresh facts.
    fn probe(&mut self) -> Facts;
    /// Write `[lead]` and `[daemon] enabled` through the config writer.
    fn write_config(&mut self, plan: &Plan) -> Result<(), WriteError>;
    /// Remove the `[lead]` section.
    fn reset_config(&mut self) -> Result<(), String>;
}

/// Why the config write did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriteError {
    /// The file or its directory refuses writes: the user must add the lines.
    ReadOnly,
    Failed(String),
}

/// The outcome of one confirmed row.
#[derive(Default)]
pub(crate) struct Applied {
    /// A status line.
    pub status: Option<String>,
    /// The next menu.
    pub menu: Option<MenuOverlay>,
    /// argv to run in a new visible tab.
    pub tab: Option<Vec<String>>,
    /// `tab` is the agent login: arm [`LoginWait`] with this plan.
    pub login: Option<Plan>,
    /// Open the Lead now.
    pub open_lead: bool,
    /// Work to run off the event loop; its result reopens a menu.
    pub job: Option<Job>,
}

/// What to do with freshly probed facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Then {
    /// Decide the Lead jump again, now on fresh facts.
    Jump,
    /// Open the flow at its first menu.
    Begin,
    /// Show the step this plan is at.
    Step(Plan),
    /// The login tab exited: report the outcome and show the next step.
    LoginExited(Plan),
    /// The daemon was just stopped: reopen the Lead when it is logged in, else
    /// continue setup past the restart.
    Reopen,
}

/// Work the flow needs but must not do on the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Job {
    /// Probe the facts.
    Probe(Then),
    /// Write the config, then probe.
    Write(Plan),
    /// Remove `[lead]` from the config.
    Reset,
    /// Run the doctor's Lead checks.
    Doctor(Plan),
    /// Count the daemon's live sessions before a restart.
    Sessions(Plan),
    /// Stop the daemon off the event loop before retrying Lead.
    Restart(Plan),
}

/// A finished [`Job`], delivered through the event loop's refresh channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Async {
    Probed {
        then: Then,
        facts: Facts,
    },
    /// The config write, with the facts probed after it.
    Written {
        plan: Plan,
        result: Result<(), WriteError>,
        facts: Facts,
    },
    Reset(Result<(), String>),
    /// The Lead checks, as report lines.
    Doctor {
        plan: Plan,
        lines: Vec<String>,
        facts: Facts,
    },
    /// Live daemon sessions (`None`: the count failed).
    Sessions {
        plan: Plan,
        live: Option<usize>,
    },
    /// Daemon stop result, with the facts probed after it; success means the
    /// caller can reopen Lead.
    Restarted {
        result: Result<(), String>,
        facts: Facts,
    },
}

/// What the event loop does with an [`Async`] result.
#[derive(Default)]
pub(crate) struct Delivered {
    pub status: Option<String>,
    pub menu: Option<MenuOverlay>,
    /// Jump to the Lead with these facts.
    pub jump: Option<Jump>,
}

/// A Lead jump decided on facts a worker just probed.
pub(crate) struct Jump {
    pub facts: Facts,
    /// The daemon was just stopped: the launch itself starts the new one, so
    /// its listener being down is expected.
    pub after_restart: bool,
}

/// Status while a probe that will open the Lead or its setup is running.
pub(crate) const CHECKING: &str = "checking the Lead…";

/// How often routine hydration re-probes the facts of a configured Lead.
// mechanism: probe pacing of cached facts
const ROUTINE_PROBE_EVERY: Duration = Duration::from_secs(30);
/// How old cached facts may be and still open the Lead without a new probe.
// mechanism: staleness bound of cached facts
const JUMP_MAX_AGE: Duration = Duration::from_secs(60);

/// The facts workers probed last, read by the event loop without any I/O.
pub(crate) struct FactsCache(Mutex<CacheState>);

struct CacheState {
    /// Tickets order probes by when they started, so a slow old probe never
    /// replaces the result of a newer one.
    next_ticket: u64,
    /// Results of tickets below this predate a known change.
    valid_from: u64,
    /// Counts known changes (a config reload, a write, a restart): every
    /// result carries the epoch it started under, so a consumer can tell a
    /// result that was overtaken by one.
    epoch: u64,
    stored: Option<(u64, Instant, Facts)>,
    last_routine: Option<Instant>,
}

impl FactsCache {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(CacheState {
            next_ticket: 0,
            valid_from: 0,
            epoch: 0,
            stored: None,
            last_routine: None,
        }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Run `probe` and keep its result, unless a later probe already stored
    /// one. The probe must read everything it describes (the config included)
    /// itself: its ticket and epoch are taken before it runs, so a change that
    /// lands meanwhile marks the result superseded (`is_current`).
    pub(crate) fn refresh(&self, probe: impl FnOnce() -> Facts) -> Facts {
        self.refresh_some(|| Some(probe())).unwrap_or_default()
    }

    /// `refresh` for a probe that may decide there is nothing to
    /// describe (`None`: nothing is stored).
    pub(crate) fn refresh_some(&self, probe: impl FnOnce() -> Option<Facts>) -> Option<Facts> {
        let (ticket, epoch) = {
            let mut state = self.state();
            state.next_ticket += 1;
            (state.next_ticket - 1, state.epoch)
        };
        let mut facts = probe()?;
        facts.epoch = epoch;
        let mut state = self.state();
        if state.stored.as_ref().is_none_or(|(t, ..)| *t < ticket) {
            state.stored = Some((ticket, Instant::now(), facts.clone()));
        }
        Some(facts)
    }

    /// Something the facts describe changed: no jump trusts them, or a probe
    /// already running, until the next probe.
    pub(crate) fn invalidate(&self) {
        let mut state = self.state();
        state.valid_from = state.next_ticket;
        state.epoch += 1;
        state.last_routine = None;
    }

    /// Whether `facts` were probed after the latest known change.
    pub(crate) fn is_current(&self, facts: &Facts) -> bool {
        facts.epoch == self.state().epoch
    }

    /// The facts a jump may act on: valid and recent.
    pub(crate) fn for_jump(&self) -> Option<Facts> {
        self.for_jump_at(Instant::now())
    }

    fn for_jump_at(&self, now: Instant) -> Option<Facts> {
        let state = self.state();
        state
            .stored
            .as_ref()
            .filter(|(ticket, at, _)| {
                *ticket >= state.valid_from && now.saturating_duration_since(*at) <= JUMP_MAX_AGE
            })
            .map(|(.., facts)| facts.clone())
    }

    /// The last facts, however old: what an open setup menu was drawn from.
    fn last(&self) -> Option<Facts> {
        self.state().stored.as_ref().map(|(.., f)| f.clone())
    }

    /// Whether a routine probe is due; claims the slot when it is.
    fn claim_routine(&self, now: Instant) -> bool {
        let mut state = self.state();
        let due = state
            .last_routine
            .is_none_or(|at| now.saturating_duration_since(at) >= ROUTINE_PROBE_EVERY);
        if due {
            state.last_routine = Some(now);
        }
        due
    }
}

/// This process's facts.
pub(crate) static FACTS: FactsCache = FactsCache::new();

/// Keep [`FACTS`] warm from a hydration worker (blocking; needs the runtime
/// handle a `spawn_blocking` thread carries). Free when `[lead]` is not
/// configured, and adds no wake: it rides on a hydration that ran anyway.
pub(crate) fn refresh_on_hydration() {
    if !FACTS.claim_routine(Instant::now()) {
        return;
    }
    // The config is read inside the probe, after the cache took its ticket and
    // epoch: a reload that lands in between supersedes this result instead of
    // letting facts from the old config stand for the new one.
    FACTS.refresh_some(|| {
        let cfg = crate::hydrate::load_hydration_config();
        super::enabled(&cfg).then(|| probe_facts(Ok(cfg)))
    });
}

/// How long a jump's probe may be pending before another key press starts a
/// new one (a worker that died never answers).
// mechanism: recovers from a probe worker that died
const JUMP_PROBE_WAIT: Duration = Duration::from_secs(10);

/// Whether a jump probe started at `since` is still expected to answer. A key
/// press while it is joins it instead of starting a second probe.
pub(crate) fn jump_probe_pending(since: Option<Instant>, now: Instant) -> bool {
    since.is_some_and(|at| now.saturating_duration_since(at) < JUMP_PROBE_WAIT)
}

/// The job that redoes a result whose facts were probed before a config reload
/// or setup change (`cache` is where the loop's probes are recorded): acting on
/// it would use the old login, sandbox or listener facts with the new config, or
/// reopen a menu that a newer result already replaced.
pub(crate) fn superseded(done: &Async, cache: &FactsCache) -> Option<Job> {
    match done {
        Async::Probed { then, facts } if !cache.is_current(facts) => Some(Job::Probe(then.clone())),
        Async::Written {
            plan,
            result: Ok(()),
            facts,
        } if !cache.is_current(facts) => Some(Job::Probe(Then::Step(plan.clone()))),
        Async::Restarted {
            result: Ok(()),
            facts,
        } if !cache.is_current(facts) => Some(Job::Probe(Then::Reopen)),
        _ => None,
    }
}

/// The login tab the setup flow opened, until it exits.
#[derive(Default)]
pub(crate) struct LoginWait(Option<(u32, Plan)>);

impl LoginWait {
    pub(crate) fn arm(&mut self, pane: u32, plan: Plan) {
        self.0 = Some((pane, plan));
    }

    /// The job that continues setup when the login tab is among `exited`.
    pub(crate) fn on_exit(&mut self, exited: &[u32]) -> Option<Job> {
        let (_, plan) = self.0.take_if(|(pane, _)| exited.contains(pane))?;
        Some(Job::Probe(Then::LoginExited(plan)))
    }
}

impl Applied {
    fn status(s: impl Into<String>) -> Self {
        Applied {
            status: Some(s.into()),
            ..Applied::default()
        }
    }
}

fn arg(verb: &str, plan: &Plan, extra: &str) -> String {
    format!("{verb};{};{extra}", plan.encode())
}

fn row(key: char, label: impl Into<String>, arg: String) -> ChoiceRow {
    ChoiceRow {
        key: Some(key),
        label: label.into(),
        arg: Some(arg),
    }
}

fn cancel() -> ChoiceRow {
    ChoiceRow {
        key: Some('n'),
        label: "close".into(),
        arg: None,
    }
}

/// [`choice_menu`] with one painted row per line of `body` (a menu body is a
/// single row, so text after its first line break would be clipped).
fn lines_menu(title: &str, body: &str, rows: Vec<ChoiceRow>) -> MenuOverlay {
    let mut lines = body.lines().map(str::to_owned);
    choice_menu(title, lines.next().unwrap_or_default(), TAG, rows).with_body_lines(lines)
}

const TITLE: &str = "Set up the Lead";

/// The first menu for Alt i: the preview note on stable, else the step the
/// facts call for.
pub(crate) fn begin(f: &Facts) -> MenuOverlay {
    let plan = Plan::from_facts(f);
    if f.dev_channel || f.config_error.is_some() {
        return step_menu(f, &plan);
    }
    choice_menu(
        TITLE,
        "The Lead is a preview on the stable channel. Setting it up writes `preview = true` \
         under [lead], the marker that lets this build keep it; nothing changes for anyone \
         who does not run this. Undo any time from the last step's reset row.",
        TAG,
        vec![row('c', "continue setup", arg("go", &plan, "")), cancel()],
    )
}

/// Continue setup after a confirmed daemon stop without offering the same
/// restart again. In particular, an unauthenticated Lead must finish login
/// before the retry can open it.
fn after_restart(facts: &Facts) -> MenuOverlay {
    let plan = Plan {
        restarted: true,
        ..Plan::from_facts(facts)
    };
    step_menu(facts, &plan)
}

/// The menu for `plan` given fresh facts.
pub(crate) fn step_menu(f: &Facts, plan: &Plan) -> MenuOverlay {
    step_menu_for_platform(f, plan, std::env::consts::OS)
}

fn step_menu_for_platform(f: &Facts, plan: &Plan, platform: &str) -> MenuOverlay {
    if let Some(error) = &f.config_error {
        return config_error_menu(error, plan);
    }
    let next = next_step(f, plan);
    if platform == "macos"
        && !plan.macos_keychain_chosen
        && !plan.agent.is_empty()
        && f.sandbox_available
        && next != Step::ChooseAgent
        && next != Step::NeedSandbox
    {
        return keychain_menu(plan);
    }
    match next {
        Step::ChooseAgent => agent_menu(f, plan),
        Step::NeedSandbox => choice_menu(
            "Lead sandbox is unavailable",
            format!(
                "The Lead runs in a platform sandbox and refuses to open without it. {}",
                sandbox_hint(platform)
            ),
            TAG,
            vec![row('r', "check again", arg("go", plan, "")), cancel()],
        ),
        Step::WriteConfig => write_menu(f, plan),
        Step::Restart => choice_menu(
            "Restart the daemon?",
            "The Lead needs the daemon to restart so it carries the Lead's control listener. \
             This stops the daemon: terminals it hosts (including Lead tabs) end, and thegn \
             starts a fresh daemon on the next attach. Windows you have open are not closed. \
             The next screen says how many sessions would end.",
            TAG,
            vec![
                row(
                    'y',
                    "restart the daemon and retry the Lead",
                    arg("restartask", plan, ""),
                ),
                row('s', "skip: I will restart it later", arg("skip", plan, "")),
                cancel(),
            ],
        ),
        Step::Login => lines_menu(
            "Log the Lead's agent in",
            "Opens a tab running the Lead's own login on the host network, from a fresh\n\
             temporary directory. Credentials are copied into the Lead's private home, and\n\
             `.claude.json` is seeded only when absent.\n\
             Type /login there, finish in your browser, then exit: setup continues here.",
            vec![
                row('y', "open the login tab", arg("login", plan, "")),
                cancel(),
            ],
        ),
        Step::Review => review_menu(f, plan),
    }
}

/// Confirm the config write, or, when the file cannot be edited in place, show
/// the TOML to add wherever the file is generated.
fn write_menu(f: &Facts, plan: &Plan) -> MenuOverlay {
    let lines = plan.preview(f).join("\n");
    if f.config_read_only {
        return lines_menu(
            "Add the Lead to your config",
            &format!(
                "Your config.toml is read-only or a link (home-manager does this),\n\
                 so thegn will not edit it. Add this TOML where the file is generated\n\
                 (your Nix module or dotfiles) and apply it. thegn does not load a config\n\
                 that is itself a link: install the generated file as a regular file (a\n\
                 copy), or start thegn with --config pointing at one. Then check again:\n\
                 \n{lines}\n\n"
            ),
            vec![row('r', "check again", arg("go", plan, "")), cancel()],
        );
    }
    lines_menu(
        "Write the Lead config?",
        &format!(
            "Adds to your config file, keeping everything else:\n{lines}\nUndo any time from \
             this flow's reset row."
        ),
        vec![row('y', "write config", arg("write", plan, "")), cancel()],
    )
}

/// The config did not load or admit: say why, as the reload reported it, and
/// let the user check again once it is fixed. Setup guesses nothing from it.
fn config_error_menu(error: &str, plan: &Plan) -> MenuOverlay {
    let shown = error.lines().take(6).collect::<Vec<_>>().join("\n");
    lines_menu(
        "Your config cannot be loaded",
        &format!(
            "thegn could not load your config, so Lead setup cannot tell what is set up:\n\
             {shown}\n\
             Fix it, then check again."
        ),
        vec![row('r', "check again", arg("go", plan, "")), cancel()],
    )
}

fn keychain_menu(plan: &Plan) -> MenuOverlay {
    choice_menu(
        "Lead login keychain access",
        "Let the Lead's agent use your login keychain (needed for keychain-based sign-in)?",
        TAG,
        vec![
            row(
                'y',
                "yes, allow keychain access (default)",
                arg("keychain", plan, "1"),
            ),
            row('d', "no, deny keychain access", arg("keychain", plan, "0")),
            cancel(),
        ],
    )
}

fn agent_menu(f: &Facts, plan: &Plan) -> MenuOverlay {
    let supported: Vec<&AgentOption> = f.agents.iter().filter(|a| a.supported()).collect();
    let unsupported: Vec<String> = f
        .agents
        .iter()
        .filter(|a| !a.supported())
        .map(|a| a.name.clone())
        .collect();
    let mut body = if supported.is_empty() {
        "No supported agent was found. Install Claude Code (the `claude` binary), then check \
         again."
            .to_string()
    } else {
        "Pick the agent the Lead runs.".to_string()
    };
    if !unsupported.is_empty() {
        body.push_str(&format!(
            " Not offered: {} (only claude is supported as the Lead's agent today).",
            unsupported.join(", ")
        ));
    }
    let mut rows: Vec<ChoiceRow> = Vec::new();
    let keys = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h'];
    for (a, key) in supported.iter().zip(keys) {
        let label = if a.on_path {
            a.name.clone()
        } else {
            format!("{} (binary not on PATH)", a.name)
        };
        rows.push(row(key, label, arg("pick", plan, &a.name)));
    }
    rows.push(row('r', "check again", arg("go", plan, "")));
    rows.push(cancel());
    choice_menu("Lead: choose the agent", body, TAG, rows)
}

fn mark(ok: bool) -> &'static str {
    if ok { "ok  " } else { "todo" }
}

fn review_menu(f: &Facts, plan: &Plan) -> MenuOverlay {
    review_menu_with(f, plan, None)
}

/// The last step; `checks` is the Lead checks report once they have run.
fn review_menu_with(f: &Facts, plan: &Plan, checks: Option<&[String]>) -> MenuOverlay {
    let mut body = format!(
        "{} agent {}\n{} platform sandbox\n{} daemon enabled, Lead listener \
         up\n{} agent login",
        mark(true),
        plan.agent,
        mark(f.sandbox_available),
        mark(f.daemon_enabled && f.listener_up),
        mark(f.logged_in),
    );
    if let Some(lines) = checks {
        body.push_str("\n\n");
        body.push_str(&lines.join("\n"));
    }
    let mut rows = vec![
        row('o', "open the Lead", arg("open", plan, "")),
        row(
            'd',
            if checks.is_some() {
                "run the Lead checks again"
            } else {
                "run the Lead checks"
            },
            arg("doctor", plan, ""),
        ),
    ];
    for server in &f.mcp_servers {
        rows.push(ChoiceRow {
            key: None,
            label: format!("log in MCP server {server}"),
            arg: Some(arg("mcp", plan, server)),
        });
    }
    rows.push(row(
        'x',
        "disable: reset the Lead config",
        arg("reset", plan, ""),
    ));
    rows.push(cancel());
    lines_menu("The Lead is ready", &body, rows)
}

/// The restart confirm's note: how many live daemon sessions the stop ends.
pub(crate) fn restart_body(live: Option<usize>) -> String {
    match live {
        Some(0) => "The daemon has no live sessions, so nothing ends. It restarts on the next \
                    attach."
            .to_string(),
        Some(n) => format!(
            "{n} live daemon session{} would end (terminals, agent runs and Lead tabs the daemon \
             hosts). Windows you have open are not closed, and the daemon restarts on the next \
             attach.",
            if n == 1 { "" } else { "s" }
        ),
        None => "The daemon's live sessions could not be counted; any it hosts would end. \
                 Windows you have open are not closed."
            .to_string(),
    }
}

/// Turn a finished background [`Job`] into the next thing on screen. Pure.
pub(crate) fn deliver(done: Async) -> Delivered {
    let menu = |menu| Delivered {
        menu: Some(menu),
        ..Delivered::default()
    };
    match done {
        Async::Probed { then, facts } => match then {
            Then::Jump => Delivered {
                jump: Some(Jump {
                    facts,
                    after_restart: false,
                }),
                ..Delivered::default()
            },
            Then::Begin => menu(begin(&facts)),
            Then::Step(plan) => menu(step_menu(&facts, &plan)),
            Then::LoginExited(plan) => {
                let status = if facts.config_error.is_some() {
                    "Lead login: your config could not be loaded, so setup cannot check it"
                } else if facts.logged_in {
                    "Lead login saved"
                } else {
                    "Lead login: no login was saved; open the tab again and type /login"
                };
                // The login tab normally brought the daemon back. If its
                // listener is still down, offer the restart again rather than
                // calling the Lead ready.
                let plan = Plan {
                    restarted: plan.restarted && (facts.listener_up || !facts.logged_in),
                    ..plan
                };
                Delivered {
                    status: Some(status.into()),
                    ..menu(step_menu(&facts, &plan))
                }
            }
            Then::Reopen => reopened(facts),
        },
        Async::Written {
            plan,
            result,
            mut facts,
        } => match result {
            Ok(()) => {
                let status = if next_step(&facts, &plan) == Step::WriteConfig {
                    "Lead config written, but a profile, THEGN_* variable or --set overrides it"
                } else {
                    "Lead config written"
                };
                Delivered {
                    status: Some(status.into()),
                    ..menu(step_menu(&facts, &plan))
                }
            }
            Err(WriteError::ReadOnly) => {
                facts.config_read_only = true;
                menu(write_menu(&facts, &plan))
            }
            Err(WriteError::Failed(e)) => Delivered {
                status: Some(format!("Lead config not written: {e}")),
                ..Delivered::default()
            },
        },
        Async::Reset(result) => Delivered {
            status: Some(match result {
                Ok(()) => "Lead disabled: [lead] removed from the config".into(),
                Err(e) => format!("Lead not disabled: {e}"),
            }),
            ..Delivered::default()
        },
        Async::Doctor { plan, lines, facts } => menu(review_menu_with(&facts, &plan, Some(&lines))),
        Async::Sessions { plan, live } => menu(confirm_menu(
            "Restart the daemon?",
            restart_body(live),
            TAG,
            arg("restart", &plan, ""),
            true,
        )),
        Async::Restarted { result, facts } => match result {
            Ok(()) => reopened(facts),
            Err(error) => Delivered {
                status: Some(format!("daemon not restarted: {error}")),
                ..menu(begin(&facts))
            },
        },
    }
}

/// After the daemon stopped: open the Lead when it is logged in (its launch
/// starts the new daemon), else carry on with setup past the restart.
fn reopened(facts: Facts) -> Delivered {
    if facts.logged_in && facts.config_error.is_none() {
        return Delivered {
            status: Some("daemon stopped; reopening the Lead".into()),
            jump: Some(Jump {
                facts,
                after_restart: true,
            }),
            ..Delivered::default()
        };
    }
    Delivered {
        menu: Some(after_restart(&facts)),
        ..Delivered::default()
    }
}

/// Run a [`Job`] off the event loop; its [`Async`] result arrives as
/// `RefreshKind::LeadSetup`.
pub(crate) fn spawn_job(
    job: Job,
    cfg: &thegn_core::config::Config,
    tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) {
    let (tx, waker, cfg) = (tx.clone(), waker.clone(), cfg.clone());
    tokio::spawn(async move {
        let done = if let Job::Sessions(plan) = job {
            let live = match crate::daemon::client::connect_daemon(&cfg.daemon).await {
                Some(c) => c
                    .sessions()
                    .await
                    .ok()
                    .map(|v| v.iter().filter(|s| s.exited_at_ms.is_none()).count()),
                None => Some(0),
            };
            Async::Sessions { plan, live }
        } else {
            match tokio::task::spawn_blocking(move || run_blocking(&mut RealEffects, job, &cfg))
                .await
            {
                Ok(done) => done,
                Err(error) => {
                    tracing::warn!(target: "thegn::lead", %error, "lead setup: worker failed");
                    return;
                }
            }
        };
        if tx
            .send(crate::hydrate::RefreshKind::LeadSetup(Box::new(done)))
            .is_ok()
            && let Err(error) = waker.wake()
        {
            // Best-effort: the loop also wakes on its own ticker.
            tracing::debug!(target: "thegn::lead", %error, "lead setup: waker pulse failed");
        }
    });
}

/// The blocking jobs, on a worker thread.
fn run_blocking(fx: &mut dyn Effects, job: Job, cfg: &thegn_core::config::Config) -> Async {
    match job {
        Job::Probe(then) => Async::Probed {
            then,
            facts: fx.probe(),
        },
        Job::Write(plan) => {
            let result = fx.write_config(&plan);
            FACTS.invalidate();
            Async::Written {
                plan,
                result,
                facts: fx.probe(),
            }
        }
        Job::Reset => {
            let result = fx.reset_config();
            FACTS.invalidate();
            Async::Reset(result)
        }
        Job::Doctor(plan) => Async::Doctor {
            plan,
            lines: crate::cmd::doctor_lead::lines(&crate::cmd::doctor_lead::inspect(cfg)),
            facts: fx.probe(),
        },
        Job::Sessions(plan) => Async::Sessions { plan, live: None },
        Job::Restart(_) => {
            let result = stop_daemon();
            FACTS.invalidate();
            Async::Restarted {
                result,
                facts: fx.probe(),
            }
        }
    }
}

/// The config source this process runs with (`--config` and `--set`). The
/// verbs setup launches carry it, so they read the same effective config the
/// setup wrote to and probed: a login that checks `[lead]`, or a daemon stop
/// that finds its daemon, must not use a different file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ConfigArgs {
    pub config: Option<PathBuf>,
    pub overrides: Vec<String>,
}

impl ConfigArgs {
    /// What this process was started with.
    fn current() -> Self {
        Self {
            config: crate::hydrate::config_source_path(),
            overrides: crate::hydrate::config_source_overrides(),
        }
    }

    /// The global flags, in the order the CLI accepts them before a verb.
    fn argv(&self) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(path) = &self.config {
            argv.push("--config".to_string());
            argv.push(path.to_string_lossy().into_owned());
        }
        for over in &self.overrides {
            argv.push("--set".to_string());
            argv.push(over.clone());
        }
        argv
    }
}

/// The `thegn daemon stop` arguments, with this process's config source.
fn stop_argv(source: &ConfigArgs) -> Vec<String> {
    let mut argv = source.argv();
    argv.push("daemon".to_string());
    argv.push("stop".to_string());
    argv
}

fn stop_daemon() -> Result<(), String> {
    let exe = thegn_core::util::self_exe_path()
        .ok_or_else(|| "cannot find the thegn executable".to_string())?;
    #[expect(
        clippy::disallowed_methods,
        reason = "daemon stop runs on a spawn_blocking worker"
    )]
    let output = std::process::Command::new(exe)
        .args(stop_argv(&ConfigArgs::current()))
        .env("THEGN_CHANNEL", crate::channel_state::current().as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("could not run `thegn daemon stop`: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("`thegn daemon stop` exited with {}", output.status))
    }
}

/// Run one confirmed row (`arg` is its confirm arg). Unknown args are ignored
/// with a status line, never an error.
pub(crate) fn apply(host: &dyn Host, arg_str: &str) -> Applied {
    let mut parts = arg_str.splitn(3, ';');
    let verb = parts.next().unwrap_or_default();
    let Some(plan) = parts.next().and_then(Plan::decode) else {
        return Applied::status("Lead setup: unreadable step, press Alt i to start again");
    };
    let extra = parts.next().unwrap_or_default();
    match verb {
        "go" => Applied {
            status: Some(CHECKING.into()),
            job: Some(Job::Probe(Then::Step(plan))),
            ..Applied::default()
        },
        "pick" => {
            let facts = host.facts();
            let ok = facts
                .agents
                .iter()
                .any(|a| a.name == extra && a.supported());
            if !ok {
                return Applied::status(format!("Lead setup: {extra:?} is not a supported agent"));
            }
            let plan = Plan {
                agent: extra.to_string(),
                ..plan
            };
            Applied {
                menu: Some(step_menu(&facts, &plan)),
                ..Applied::default()
            }
        }
        "write" => Applied {
            status: Some("writing the Lead config…".into()),
            job: Some(Job::Write(plan)),
            ..Applied::default()
        },
        "keychain" => {
            let plan = Plan {
                macos_keychain: extra == "1",
                macos_keychain_chosen: true,
                ..plan
            };
            Applied {
                menu: Some(write_menu(&host.facts(), &plan)),
                ..Applied::default()
            }
        }
        "restartask" => Applied {
            status: Some("checking the daemon's live sessions…".into()),
            job: Some(Job::Sessions(plan)),
            ..Applied::default()
        },
        "restart" => Applied {
            status: Some("stopping the daemon; Lead will reopen when it has stopped…".into()),
            job: Some(Job::Restart(plan)),
            ..Applied::default()
        },
        "skip" => {
            let plan = Plan {
                restarted: true,
                ..plan
            };
            Applied {
                menu: Some(step_menu(&host.facts(), &plan)),
                ..Applied::default()
            }
        }
        "login" => match host.pane_argv(&["lead", "login"]) {
            Some(argv) => Applied {
                status: Some(
                    "Lead login: type /login in the new tab, then exit; setup continues here"
                        .into(),
                ),
                tab: Some(argv),
                login: Some(plan),
                ..Applied::default()
            },
            None => Applied::status("Lead login: cannot find the thegn executable"),
        },
        "mcp" => {
            let facts = host.facts();
            if !facts.mcp_servers.iter().any(|s| s == extra) {
                return Applied::status(format!(
                    "Lead setup: {extra:?} is not in the Lead's MCP profile"
                ));
            }
            match host.pane_argv(&["lead", "login", "--mcp", extra]) {
                Some(argv) => Applied {
                    status: Some(format!(
                        "MCP login for {extra}: open the URL it prints, then press Ctrl-C"
                    )),
                    tab: Some(argv),
                    ..Applied::default()
                },
                None => Applied::status("Lead login: cannot find the thegn executable"),
            }
        }
        "doctor" => Applied {
            status: Some("running the Lead checks…".into()),
            job: Some(Job::Doctor(plan)),
            ..Applied::default()
        },
        "open" => Applied {
            open_lead: true,
            ..Applied::default()
        },
        "reset" => Applied {
            menu: Some(confirm_menu(
                "Disable the Lead?",
                "Removes the [lead] section from your config. [daemon] enabled and the Lead's \
                 saved login are left alone. Run this flow again to set up afresh.",
                TAG,
                arg("resetdo", &plan, ""),
                true,
            )),
            ..Applied::default()
        },
        "resetdo" => Applied {
            job: Some(Job::Reset),
            ..Applied::default()
        },
        other => Applied::status(format!("Lead setup: unknown step {other:?}")),
    }
}

/// The event loop's host: the facts cache and this executable.
pub(crate) struct RealHost;

/// The worker's effects: files, config writer, daemon, keychain.
struct RealEffects;

/// The config file setup edits: the one this process loads (`--config`).
fn config_file() -> PathBuf {
    crate::hydrate::config_source_path().unwrap_or_else(thegn_core::config::Config::path)
}

/// Whether the config writer could not (or should not) replace `path`: a link,
/// as home-manager and dotfile managers install, or a read-only file.
fn is_read_only_config(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_type().is_symlink() || m.permissions().readonly())
}

/// Whether a failed write means the location refuses writes at all.
fn refused_as_read_only(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        })
    })
}

/// Whether config text states `[lead] macos_keychain`. Whether the user chose
/// is a question about the text: the effective value has a default.
fn states_keychain_choice(text: &str) -> bool {
    text.parse::<toml::Table>().is_ok_and(|v| {
        v.get("lead")
            .and_then(toml::Value::as_table)
            .is_some_and(|lead| lead.contains_key("macos_keychain"))
    })
}

/// The most config text setup reads from one layer file.
// mechanism: read bound on one config layer
const MAX_CONFIG_TEXT_BYTES: u64 = 1024 * 1024;

/// Whether any layer states `[lead] macos_keychain`: the user file, the active
/// profile's overlay (`profile`) or a `--set` override. The effective value
/// cannot say: it has a default, so an explicit `true` looks like none.
fn any_layer_states_keychain_choice(
    base: &str,
    profile: Option<&str>,
    overrides: &[String],
) -> bool {
    states_keychain_choice(base)
        || profile.is_some_and(states_keychain_choice)
        || overrides.iter().any(|over| {
            over.split_once('=')
                .is_some_and(|(key, _)| key.trim() == "lead.macos_keychain")
        })
}

/// The active profile's overlay file, where the config loader looks for it.
fn profile_overlay_file() -> Option<PathBuf> {
    let name =
        thegn_core::profile::normalize_name(&std::env::var("THEGN_PROFILE").unwrap_or_default());
    (name != "default").then(|| {
        thegn_core::util::thegn_config_dir()
            .join("profiles")
            .join(name)
            .join("config.toml")
    })
}

/// Whether this process's config layers state `[lead] macos_keychain`.
/// Blocking: reads the layer files (bounded, regular files only).
fn keychain_choice_stated() -> bool {
    let read = |path: &Path| {
        thegn_core::fsperm::read_regular_text_bounded(path, MAX_CONFIG_TEXT_BYTES).ok()
    };
    any_layer_states_keychain_choice(
        &read(&config_file()).unwrap_or_default(),
        profile_overlay_file()
            .and_then(|path| read(&path))
            .as_deref(),
        &crate::hydrate::config_source_overrides(),
    )
}

/// The config half of the facts, from the effective config; `keychain_stated`
/// is whether any layer states `[lead] macos_keychain`.
fn config_facts(cfg: &thegn_core::config::Config, keychain_stated: bool) -> Facts {
    let lead = cfg.lead.as_ref();
    let agents = agent_options(cfg);
    Facts {
        preview: lead.is_some_and(|l| l.preview),
        agents,
        agent: lead
            .map(|l| l.agent.clone())
            .filter(|a| !a.trim().is_empty()),
        host_network: lead.is_some_and(|l| l.network == thegn_core::config_lead::LeadNetwork::Host),
        macos_keychain: lead
            .map(|l| l.macos_keychain)
            .filter(|allowed| !allowed || keychain_stated),
        daemon_enabled: cfg.daemon.enabled,
        mcp_servers: cfg
            .mcp_proxy
            .profiles
            .get(lead.map_or("lead", |l| l.mcp_profile.as_str()))
            .cloned()
            .unwrap_or_default(),
        ..Facts::default()
    }
}

/// Whether `GET /health` answers at `addr` (it needs no token, and the Lead
/// listener hands out nothing here).
async fn health_answers(addr: std::net::SocketAddr) -> bool {
    use thegn_svc::control::client::{ControlAddr, ControlClient};
    let client = ControlClient::new(ControlAddr::Tcp {
        addr: addr.to_string(),
        token: String::new(),
    });
    matches!(
        tokio::time::timeout(Duration::from_secs(2), client.health()).await,
        Ok(Ok(()))
    )
}

/// The Lead listener the verified daemon says it serves: `None` when no daemon
/// of this state dir answers, `Some(None)` when one does but serves no Lead
/// listener (it started before `[lead]` was configured).
async fn verified_daemon_listener(
    dcfg: &thegn_core::config::DaemonConfig,
) -> Option<Option<std::net::SocketAddr>> {
    use crate::daemon::client::{StopProbe, daemon_lead_listener, probe_stop_target};
    use thegn_svc::control::client::{ControlAddr, ControlClient};
    let client = ControlClient::new(ControlAddr::Unix(crate::daemon::socket_path(dcfg)));
    let probe = tokio::time::timeout(
        Duration::from_secs(5),
        probe_stop_target(&client, &crate::daemon::scope_aliases()),
    )
    .await;
    match probe {
        Ok(StopProbe::Ours) => Some(daemon_lead_listener(&client).await),
        _ => None,
    }
}

/// Whether the Lead listener is really there, and where. The address file
/// proves nothing (a dead daemon leaves it behind, and another service may
/// since answer there), so the daemon itself must vouch for the endpoint:
/// `daemon` is what the verified daemon says (see `verified_daemon_listener`),
/// it must name the published address, and that address must answer.
async fn lead_listener<H, Fut>(
    published: Result<std::net::SocketAddr, String>,
    daemon: Option<Option<std::net::SocketAddr>>,
    health: H,
) -> Result<std::net::SocketAddr, String>
where
    H: FnOnce(std::net::SocketAddr) -> Fut,
    Fut: Future<Output = bool>,
{
    let published = published?;
    let Some(reported) = daemon else {
        return Err("the daemon is not running".into());
    };
    let Some(reported) = reported else {
        return Err(
            "the running daemon serves no Lead listener (it started before [lead] was set up)"
                .into(),
        );
    };
    if reported != published {
        return Err(format!(
            "the daemon's Lead listener is at {reported}, not the published {published}"
        ));
    }
    if health(published).await {
        Ok(published)
    } else {
        Err(format!("nothing answers at {published}"))
    }
}

/// `lead_listener` over the real files, daemon and socket: the one readiness
/// source setup and `thegn doctor` share. Blocking: it runs its own small
/// runtime, so call it from a worker or a CLI, never the event loop.
pub(crate) fn lead_listener_blocking(
    state_home: &Path,
    dcfg: &thegn_core::config::DaemonConfig,
) -> Result<std::net::SocketAddr, String> {
    let published = crate::lead::mcp::read_published_addr(state_home).map_err(|e| format!("{e:#}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not start the listener check: {error}"))?;
    runtime.block_on(async {
        let daemon = if published.is_ok() {
            verified_daemon_listener(dcfg).await
        } else {
            None
        };
        lead_listener(published, daemon, health_answers).await
    })
}

/// The effective config setup reasons from, or why there is none. In a
/// process that ran startup admission this is the admitted generation, the one
/// the running host uses, so a config startup or reload refuses (a final link
/// such as a home-manager one, an invalid file) is refused here too, with the
/// refusal itself. `reload` re-admits first: a worker that just wrote the file,
/// or the user pressing "check again", must see the file as it is now. Blocking.
fn effective_config(reload: bool) -> Result<thegn_core::config::Config, String> {
    use crate::config_startup::{self, ReloadOutcome};
    if config_startup::store().is_none() {
        // Only a process without startup admission (unit tests) reads the file
        // directly.
        return crate::hydrate::load_config_source();
    }
    if reload {
        match config_startup::reload() {
            ReloadOutcome::Failed(error) => return Err(error.to_string()),
            ReloadOutcome::FailedCoalesced => {
                return Err(config_startup::banner().unwrap_or_else(|| {
                    "the configuration did not reload; the last admitted one is display-only"
                        .to_string()
                }));
            }
            ReloadOutcome::Published(_)
            | ReloadOutcome::Superseded
            | ReloadOutcome::Unavailable => {}
        }
    }
    config_startup::display()
        .map(|admitted| admitted.config().clone())
        .ok_or_else(|| "no configuration has been admitted".to_string())
}

/// Probe everything from `cfg`, the effective config or why there is none.
/// Blocking: worker threads only.
fn probe_facts(cfg: Result<thegn_core::config::Config, String>) -> Facts {
    let dev_channel = crate::channel_state::current() == thegn_core::channel::Channel::Dev;
    let config_read_only = is_read_only_config(&config_file());
    let cfg = match cfg {
        Ok(cfg) => cfg,
        Err(error) => {
            return Facts {
                dev_channel,
                config_read_only,
                config_error: Some(error),
                ..Facts::default()
            };
        }
    };
    let state = thegn_core::util::xdg_state_home();
    let facts = config_facts(&cfg, keychain_choice_stated());
    let harness = facts
        .agent
        .as_deref()
        .and_then(|a| thegn_core::agent_task::effective_agent(&cfg, a, None).ok())
        .map_or_else(|| "claude".to_string(), |e| e.harness);
    let listener_up = cfg.daemon.enabled && lead_listener_blocking(&state, &cfg.daemon).is_ok();
    Facts {
        dev_channel,
        sandbox_available: crate::platform::lead_sandbox_available().is_ok(),
        listener_up,
        logged_in: super::login::logged_in(&harness, &state, facts.macos_keychain.unwrap_or(true)),
        config_read_only,
        ..facts
    }
}

fn write_config_prefix<E>(
    plan: &Plan,
    mut set: impl FnMut(&str, &str) -> Result<(), E>,
) -> Result<(), E> {
    if plan.macos_keychain_chosen {
        set(
            "lead.macos_keychain",
            if plan.macos_keychain { "true" } else { "false" },
        )?;
    }
    set("lead.agent", &plan.agent)?;
    set("lead.preview", "true")
}

/// Agent options: configured `[[agents]]` entries plus built-in harnesses whose
/// binary is on `PATH` (when no entry already carries the name).
fn agent_options(cfg: &thegn_core::config::Config) -> Vec<AgentOption> {
    let mut out: Vec<AgentOption> = Vec::new();
    for name in cfg.agents.iter().map(|a| a.name.clone()) {
        if let Ok(eff) = thegn_core::agent_task::effective_agent(cfg, &name, None) {
            let on_path = eff
                .interactive_command()
                .ok()
                .and_then(|c| c.split_whitespace().next().map(str::to_owned))
                .is_some_and(|w| thegn_core::util::which_path(&w).is_some());
            out.push(AgentOption {
                name,
                harness: eff.harness,
                on_path,
            });
        }
    }
    for builtin in ["claude", "codex", "gemini"] {
        if out.iter().all(|a| a.name != builtin) && thegn_core::util::which_path(builtin).is_some()
        {
            out.push(AgentOption {
                name: builtin.into(),
                harness: builtin.into(),
                on_path: true,
            });
        }
    }
    out
}

fn write_setup_config(path: &Path, plan: &Plan, host_network: bool) -> anyhow::Result<()> {
    use thegn_core::config_write::{set_key, set_key_string};

    // `lead.agent` is always a TOML string (an agent named `2` or `true`
    // must not be parsed as a number or boolean).
    write_config_prefix(plan, |key, value| {
        if key == "lead.agent" {
            set_key_string(path, key, value)
        } else {
            set_key(path, key, value)
        }
    })?;
    if host_network {
        set_key(path, "lead.network", "isolated")?;
    }
    set_key(path, "daemon.enabled", "true")
}

impl Effects for RealEffects {
    fn probe(&mut self) -> Facts {
        // Re-admitted now, through the admission startup and reload use, and
        // before the channel clamp: right after a write the running config has
        // not reloaded yet, and on stable the clamp drops a `[lead]` that only
        // lacks its preview marker. A refusal is the answer (never defaults).
        // The read happens inside the probe, after the cache took its epoch.
        FACTS.refresh(|| probe_facts(effective_config(true)))
    }

    fn write_config(&mut self, plan: &Plan) -> Result<(), WriteError> {
        let path = config_file();
        if is_read_only_config(&path) {
            return Err(WriteError::ReadOnly);
        }
        let host_network = effective_config(false).is_ok_and(|cfg| {
            cfg.lead
                .is_some_and(|l| l.network == thegn_core::config_lead::LeadNetwork::Host)
        });
        write_setup_config(&path, plan, host_network).map_err(|e| {
            if refused_as_read_only(&e) {
                WriteError::ReadOnly
            } else {
                WriteError::Failed(format!("{e:#}"))
            }
        })
    }

    fn reset_config(&mut self) -> Result<(), String> {
        let path = config_file();
        if is_read_only_config(&path) {
            return Err(
                "config.toml is read-only or a link; remove [lead] where the file is generated \
                 (your Nix module or dotfiles)"
                    .into(),
            );
        }
        thegn_core::config_write::remove_key(&path, "lead").map_err(|e| format!("{e:#}"))
    }
}

impl Host for RealHost {
    fn facts(&self) -> Facts {
        FACTS.last().unwrap_or_default()
    }

    fn pane_argv(&self, verb: &[&str]) -> Option<Vec<String>> {
        let exe = thegn_core::util::self_exe_path()?;
        let dev = crate::channel_state::current() == thegn_core::channel::Channel::Dev;
        Some(pane_argv_for(
            &exe.to_string_lossy(),
            dev,
            &ConfigArgs::current(),
            verb,
        ))
    }
}

/// A pane starts from a scrubbed env: carry a dev channel over so the verb
/// sees `[lead]` the way this process does, and the config source (`--config`,
/// `--set`) so it reads the config setup wrote. Stable needs no channel (the
/// setup's `preview = true` marker keeps `[lead]`), and nothing here forces dev.
pub(crate) fn pane_argv_for(
    exe: &str,
    dev: bool,
    source: &ConfigArgs,
    verb: &[&str],
) -> Vec<String> {
    let mut argv = Vec::new();
    if dev {
        argv.push("env".to_string());
        argv.push("THEGN_CHANNEL=dev".to_string());
    }
    argv.push(exe.to_string());
    argv.extend(source.argv());
    argv.extend(verb.iter().map(|s| (*s).to_string()));
    argv
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu::{MenuChoice, MenuOutcome};
    use termwiz::input::{KeyCode, Modifiers};

    const NO_MODIFIERS: Modifiers = Modifiers::NONE;

    #[derive(Default)]
    struct Fake {
        facts: Facts,
        wrote: Vec<Plan>,
        resets: usize,
        fail_write: bool,
    }

    impl Host for Fake {
        fn facts(&self) -> Facts {
            self.facts.clone()
        }
        fn pane_argv(&self, verb: &[&str]) -> Option<Vec<String>> {
            Some(verb.iter().map(|s| (*s).to_string()).collect())
        }
    }

    impl Effects for Fake {
        fn probe(&mut self) -> Facts {
            self.facts.clone()
        }
        fn write_config(&mut self, plan: &Plan) -> Result<(), WriteError> {
            if self.fail_write {
                return Err(WriteError::Failed("denied".into()));
            }
            self.wrote.push(plan.clone());
            self.facts.agent = Some(plan.agent.clone());
            self.facts.host_network = false;
            if plan.macos_keychain_chosen {
                self.facts.macos_keychain = Some(plan.macos_keychain);
            }
            self.facts.daemon_enabled = true;
            Ok(())
        }
        fn reset_config(&mut self) -> Result<(), String> {
            self.resets += 1;
            self.facts.agent = None;
            Ok(())
        }
    }

    /// Run `job` as the worker would and deliver its result.
    fn finish(host: &mut Fake, job: Job) -> Delivered {
        deliver(run_blocking(host, job, &Default::default()))
    }

    /// Confirm a row and see its config or probe job through.
    fn drive(host: &mut Fake, arg: &str) -> Delivered {
        let applied = apply(host, arg);
        match applied.job {
            Some(job) => finish(host, job),
            None => Delivered {
                status: applied.status,
                menu: applied.menu,
                jump: None,
            },
        }
    }

    /// Every painted body row.
    fn text(m: &MenuOverlay) -> String {
        std::iter::once(m.body().unwrap_or_default())
            .chain(m.body_lines().iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn claude() -> AgentOption {
        AgentOption {
            name: "claude".into(),
            harness: "claude".into(),
            on_path: true,
        }
    }

    fn ready() -> Facts {
        Facts {
            dev_channel: true,
            preview: true,
            agents: vec![claude()],
            agent: Some("claude".into()),
            host_network: false,
            // A configured Lead has recorded its keychain answer, so on macOS
            // the flow goes on to the next step instead of asking again.
            macos_keychain: Some(true),
            daemon_enabled: true,
            sandbox_available: true,
            listener_up: true,
            logged_in: true,
            mcp_servers: vec!["todoist".into()],
            config_read_only: false,
            config_error: None,
            epoch: 0,
        }
    }

    fn plan(f: &Facts) -> Plan {
        Plan::from_facts(f)
    }

    fn args(m: &MenuOverlay) -> Vec<Option<String>> {
        m.items()
            .iter()
            .map(|i| match &i.choice {
                crate::menu::MenuChoice::Confirm { arg, .. } => Some(arg.clone()),
                _ => None,
            })
            .collect()
    }

    fn first_arg(m: &MenuOverlay) -> String {
        args(m).into_iter().flatten().next().expect("a confirm row")
    }

    #[test]
    fn plan_round_trips_and_rejects_garbage() {
        let p = Plan {
            agent: "my;claude|custom".into(),
            macos_keychain: true,
            macos_keychain_chosen: true,
            restarted: true,
        };
        assert_eq!(Plan::decode(&p.encode()), Some(p));
        assert_eq!(Plan::decode("nopipes"), None);
        assert_eq!(Plan::decode("é|0"), None);
    }

    #[test]
    fn configured_claude_agent_with_row_delimiters_resumes_setup_and_can_reset() {
        let name = "my;claude";
        let option = AgentOption {
            name: name.into(),
            harness: "claude".into(),
            on_path: false,
        };
        let mut f = ready();
        f.agents = vec![option];
        f.agent = Some(name.into());
        f.listener_up = false;
        let mut host = Fake {
            facts: f,
            ..Fake::default()
        };
        let menu = begin(&host.facts);
        assert_eq!(menu.title, "Restart the daemon?");
        // `ready()` has a recorded keychain answer, so the plan carries it.
        let plan = Plan {
            agent: name.into(),
            macos_keychain_chosen: true,
            restarted: false,
            ..Plan::default()
        };
        let restart_ask = apply(&host, &first_arg(&menu));
        assert_eq!(restart_ask.job, Some(Job::Sessions(plan.clone())));
        let confirm = deliver(Async::Sessions {
            plan: plan.clone(),
            live: Some(0),
        })
        .menu
        .expect("confirm");
        let confirmed = apply(&host, &first_arg(&confirm));
        assert_eq!(confirmed.job, Some(Job::Restart(plan)));

        host.facts.listener_up = true;
        host.facts.logged_in = true;
        let ready_menu = begin(&host.facts);
        assert_eq!(ready_menu.title, "The Lead is ready");
        let reset = args(&ready_menu)
            .into_iter()
            .flatten()
            .find(|arg| arg.starts_with("reset;"))
            .expect("reset row");
        // Reset asks for confirmation; the confirmed row carries the plan.
        let reset = apply(&host, &reset);
        assert_eq!(host.resets, 0);
        let confirm = first_arg(&reset.menu.expect("confirm"));
        assert!(confirm.starts_with("resetdo;"));
        let reset = drive(&mut host, &confirm);
        assert_eq!(host.resets, 1);
        assert_eq!(
            reset.status.as_deref(),
            Some("Lead disabled: [lead] removed from the config")
        );
    }

    #[test]
    fn setup_writer_round_trips_boolean_integer_and_float_agent_names() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        for name in ["true", "2", "1.5"] {
            let plan = Plan {
                agent: name.into(),
                restarted: false,
                macos_keychain: true,
                macos_keychain_chosen: false,
            };
            write_setup_config(&path, &plan, false).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let parsed: thegn_core::config::Config = toml::from_str(&text).unwrap();
            assert_eq!(
                parsed.lead.as_ref().map(|lead| lead.agent.as_str()),
                Some(name)
            );
        }
    }

    #[test]
    fn steps_follow_the_order_of_what_is_missing() {
        let mut f = Facts {
            dev_channel: true,
            agents: vec![claude()],
            ..Facts::default()
        };
        let mut p = plan(&f);
        assert_eq!(next_step(&f, &p), Step::ChooseAgent);
        p.agent = "claude".into();
        assert_eq!(next_step(&f, &p), Step::NeedSandbox);
        f.sandbox_available = true;
        assert_eq!(next_step(&f, &p), Step::WriteConfig);
        f.agent = Some("claude".into());
        f.daemon_enabled = true;
        assert_eq!(next_step(&f, &p), Step::Restart);
        p.restarted = true;
        assert_eq!(next_step(&f, &p), Step::Login);
        f.logged_in = true;
        assert_eq!(next_step(&f, &p), Step::Review);
    }

    #[test]
    fn setup_steps_follow_remaining_prerequisites() {
        let mut f = ready();
        f.agent = None;
        f.daemon_enabled = false;
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        assert_eq!(next_step(&f, &p), Step::WriteConfig);
    }

    #[test]
    fn a_written_config_that_disagrees_with_the_plan_is_rewritten() {
        let f = ready();
        let p = Plan {
            agent: "other".into(),
            ..plan(&f)
        };
        assert_eq!(next_step(&f, &p), Step::WriteConfig);
        let mut f = f;
        f.host_network = true;
        assert_eq!(next_step(&f, &plan(&f)), Step::WriteConfig);
    }

    #[test]
    fn stable_channel_needs_the_preview_marker_then_carries_on_without_a_relaunch() {
        let mut f = ready();
        f.dev_channel = false;
        f.preview = false;
        f.listener_up = false;
        // A config without the marker would be clamped off on stable: rewrite it.
        assert_eq!(next_step(&f, &plan(&f)), Step::WriteConfig);
        f.preview = true;
        // No "relaunch on dev" step: straight on to the daemon restart.
        assert_eq!(next_step(&f, &plan(&f)), Step::Restart);
        f.listener_up = true;
        f.logged_in = true;
        assert_eq!(next_step(&f, &plan(&f)), Step::Review);
    }

    #[test]
    fn stable_begin_describes_the_preview_not_a_relaunch() {
        let host = Fake {
            facts: Facts {
                agents: vec![claude()],
                ..Facts::default()
            },
            ..Fake::default()
        };
        let m = begin(&host.facts);
        let body = m.body().unwrap_or_default().to_string();
        assert!(body.contains("preview"), "{body}");
        assert!(!body.contains("THEGN_CHANNEL"), "{body}");
    }

    #[test]
    fn pane_argv_never_forces_the_dev_channel() {
        let default = ConfigArgs::default();
        assert_eq!(
            pane_argv_for("/bin/thegn", false, &default, &["lead", "login"]),
            ["/bin/thegn", "lead", "login"]
        );
        assert_eq!(
            pane_argv_for("/bin/thegn", true, &default, &["lead", "login"]),
            ["env", "THEGN_CHANNEL=dev", "/bin/thegn", "lead", "login"]
        );
    }

    /// Regression: the login verb and the daemon stop used the default config
    /// while setup wrote to `--config` and read `--set`, so a login could be
    /// refused for an unconfigured Lead or stop another daemon.
    #[test]
    fn a_nondefault_config_source_reaches_the_login_and_the_daemon_stop() {
        let source = ConfigArgs {
            config: Some(PathBuf::from("/etc/alt/config.toml")),
            overrides: vec!["lead.agent=claude".into(), "daemon.enabled=true".into()],
        };
        let flags = [
            "--config",
            "/etc/alt/config.toml",
            "--set",
            "lead.agent=claude",
            "--set",
            "daemon.enabled=true",
        ];
        let login = pane_argv_for("/bin/thegn", false, &source, &["lead", "login"]);
        let mut want = vec!["/bin/thegn"];
        want.extend(flags);
        want.extend(["lead", "login"]);
        assert_eq!(login, want);
        let mcp = pane_argv_for(
            "/bin/thegn",
            true,
            &source,
            &["lead", "login", "--mcp", "x"],
        );
        assert_eq!(mcp[..3], ["env", "THEGN_CHANNEL=dev", "/bin/thegn"]);
        assert_eq!(mcp[3..9], flags);
        let mut want = flags.to_vec();
        want.extend(["daemon", "stop"]);
        assert_eq!(stop_argv(&source), want);
        assert_eq!(stop_argv(&ConfigArgs::default()), ["daemon", "stop"]);
    }

    #[test]
    fn restart_asks_for_a_session_count_then_confirms_with_it() {
        let host = Fake {
            facts: ready(),
            ..Fake::default()
        };
        let p = plan(&host.facts);
        let asked = apply(&host, &arg("restartask", &p, ""));
        assert_eq!(asked.job, Some(Job::Sessions(p.clone())));
        assert!(asked.menu.is_none());
        let menu = deliver(Async::Sessions {
            plan: p.clone(),
            live: Some(3),
        })
        .menu
        .expect("confirm");
        assert_eq!(menu.title, "Restart the daemon?");
        assert!(
            menu.body()
                .unwrap_or_default()
                .to_string()
                .contains("3 live daemon sessions would end")
        );
        let confirm = first_arg(&menu);
        assert!(confirm.starts_with("restart;"), "{confirm}");
        let restart = apply(&host, &confirm);
        assert_eq!(restart.job, Some(Job::Restart(p)));
        assert!(restart.menu.is_none());
    }

    #[test]
    fn restart_body_counts_and_pluralises() {
        assert!(restart_body(Some(0)).contains("nothing ends"));
        assert!(restart_body(Some(1)).contains("1 live daemon session would end"));
        assert!(restart_body(Some(2)).contains("2 live daemon sessions would end"));
        assert!(restart_body(None).contains("could not be counted"));
    }

    #[test]
    fn doctor_runs_as_a_job_and_the_result_lands_in_the_last_step() {
        let host = Fake {
            facts: ready(),
            ..Fake::default()
        };
        let p = plan(&host.facts);
        let out = apply(&host, &arg("doctor", &p, ""));
        assert_eq!(out.job, Some(Job::Doctor(p.clone())));
        assert!(out.tab.is_none(), "no separate tab");
        let menu = deliver(Async::Doctor {
            plan: p,
            lines: vec!["Lead readiness".into(), "ok    daemon answers".into()],
            facts: host.facts.clone(),
        })
        .menu
        .expect("review");
        assert_eq!(menu.title, "The Lead is ready");
        let body = text(&menu);
        assert!(body.contains("Lead readiness") && body.contains("daemon answers"));
    }

    #[test]
    fn a_ready_lead_with_a_live_listener_skips_restart() {
        let mut f = ready();
        f.logged_in = false;
        assert_eq!(next_step(&f, &plan(&f)), Step::Login);
        assert!(incomplete(&f));
        f.logged_in = true;
        f.listener_up = false;
        assert!(incomplete(&f));
        assert_eq!(next_step(&f, &plan(&f)), Step::Restart);
        f.listener_up = true;
        assert!(!incomplete(&f));
    }

    #[test]
    fn only_claude_is_a_supported_agent() {
        let codex = AgentOption {
            name: "codex".into(),
            harness: "codex".into(),
            on_path: true,
        };
        assert!(claude().supported());
        assert!(!codex.supported());
        let odd = AgentOption {
            name: "a;b".into(),
            harness: "claude".into(),
            on_path: true,
        };
        assert!(odd.supported());
        let f = Facts {
            agents: vec![claude(), codex],
            ..Facts::default()
        };
        let m = agent_menu(&f, &Plan::default());
        let rows: Vec<&str> = m.items().iter().map(|i| i.label.as_str()).collect();
        assert_eq!(rows, ["claude", "check again", "close"]);
    }

    #[test]
    fn begin_explains_the_dev_channel_on_stable_and_continues() {
        let mut host = Fake {
            facts: Facts {
                agents: vec![claude()],
                ..Facts::default()
            },
            ..Fake::default()
        };
        let m = begin(&host.facts);
        assert!(m.title.contains("Lead"));
        let go = first_arg(&m);
        assert!(go.starts_with("go;"), "{go}");
        let next = drive(&mut host, &go);
        let menu = next.menu.expect("agent step");
        assert_eq!(menu.title, "Lead: choose the agent");
    }

    #[test]
    fn begin_on_dev_goes_straight_to_the_step() {
        let host = Fake {
            facts: Facts {
                dev_channel: true,
                agents: vec![claude()],
                ..Facts::default()
            },
            ..Fake::default()
        };
        assert_eq!(begin(&host.facts).title, "Lead: choose the agent");
    }

    #[test]
    fn pick_then_write_runs_the_whole_config_path() {
        let mut host = Fake {
            facts: Facts {
                dev_channel: true,
                sandbox_available: true,
                agents: vec![claude()],
                ..Facts::default()
            },
            ..Fake::default()
        };
        let m = begin(&host.facts);
        let pick = first_arg(&m);
        assert!(pick.starts_with("pick;"), "{pick}");
        let step = apply(&host, &pick);
        let mut write_menu = step.menu.expect("next setup step");
        if std::env::consts::OS == "macos" {
            assert_eq!(write_menu.title, "Lead login keychain access");
            let MenuOutcome::Pick(MenuChoice::Confirm { arg, .. }) =
                write_menu.handle_key(&KeyCode::Char('y'), NO_MODIFIERS)
            else {
                panic!("yes hotkey should record the default choice");
            };
            write_menu = apply(&host, &arg).menu.expect("write confirmation");
        }
        assert_eq!(write_menu.title, "Write the Lead config?");
        // The preview is in the body of the menu the user confirms.
        let write = first_arg(&write_menu);
        let done = drive(&mut host, &write);
        assert_eq!(host.wrote.len(), 1);
        assert_eq!(host.wrote[0].agent, "claude");
        assert_eq!(
            host.wrote[0].macos_keychain_chosen,
            std::env::consts::OS == "macos"
        );
        assert_eq!(done.status.as_deref(), Some("Lead config written"));
        assert_eq!(
            done.menu.expect("restart step").title,
            "Restart the daemon?"
        );
    }

    #[test]
    fn a_failed_write_reports_and_keeps_no_menu() {
        let mut host = Fake {
            facts: ready(),
            fail_write: true,
            ..Fake::default()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let out = drive(&mut host, &arg("write", &p, ""));
        assert!(out.menu.is_none());
        assert!(out.status.is_some_and(|s| s.contains("denied")));
    }

    #[test]
    fn failed_opt_out_write_keeps_the_lead_unexposed() {
        let mut config = std::collections::BTreeMap::new();
        let mut writes = 0;
        let p = Plan {
            agent: "claude".into(),
            macos_keychain: false,
            macos_keychain_chosen: true,
            ..Plan::default()
        };
        let result = write_config_prefix(&p, |key, value| {
            writes += 1;
            if writes == 2 {
                return Err("agent write denied");
            }
            config.insert(key.to_owned(), value.to_owned());
            Ok(())
        });

        assert_eq!(result, Err("agent write denied"));
        assert_eq!(
            config.get("lead.macos_keychain").map(String::as_str),
            Some("false")
        );
        assert!(!config.contains_key("lead.agent"));
        assert!(!config.contains_key("lead.preview"));
    }

    #[test]
    fn pick_refuses_an_unsupported_or_unknown_agent() {
        let host = Fake {
            facts: Facts {
                agents: vec![
                    claude(),
                    AgentOption {
                        name: "codex".into(),
                        harness: "codex".into(),
                        on_path: true,
                    },
                ],
                ..Facts::default()
            },
            ..Fake::default()
        };
        for who in ["codex", "ghost"] {
            let out = apply(&host, &arg("pick", &Plan::default(), who));
            assert!(out.menu.is_none(), "{who}");
            assert!(out.status.is_some_and(|s| s.contains("not a supported")));
        }
    }

    #[test]
    fn setup_proceeds_after_platform_sandbox_check() {
        let host = Fake {
            facts: Facts {
                dev_channel: true,
                sandbox_available: true,
                agents: vec![claude()],
                ..Facts::default()
            },
            ..Fake::default()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let m = step_menu_for_platform(&host.facts, &p, "linux");
        assert_eq!(m.title, "Write the Lead config?");
    }

    #[test]
    fn macos_setup_prompts_for_keychain_access_with_yes_preselected() {
        let f = Facts {
            dev_channel: true,
            sandbox_available: true,
            agents: vec![claude()],
            ..Facts::default()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let menu = step_menu_for_platform(&f, &p, "macos");
        assert_eq!(menu.title, "Lead login keychain access");
        assert!(menu.body().unwrap().contains(
            "Let the Lead's agent use your login keychain (needed for keychain-based sign-in)?"
        ));
        assert_eq!(menu.selected(), 0);
        let labels: Vec<&str> = menu
            .items()
            .iter()
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(labels[0], "yes, allow keychain access (default)");
    }

    #[test]
    fn macos_setup_persists_a_keychain_opt_out() {
        let mut host = Fake {
            facts: Facts {
                dev_channel: true,
                sandbox_available: true,
                agents: vec![claude()],
                ..Facts::default()
            },
            ..Fake::default()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let menu = step_menu_for_platform(&host.facts, &p, "macos");
        let mut menu = menu;
        assert_eq!(menu.items()[1].key, Some('d'));
        let MenuOutcome::Pick(MenuChoice::Confirm { arg: no, .. }) =
            menu.handle_key(&KeyCode::Char('d'), NO_MODIFIERS)
        else {
            panic!("deny hotkey should select the no row");
        };
        let out = apply(&host, &no);
        let preview = out.menu.expect("write confirmation after keychain choice");
        let body = text(&preview);
        assert!(body.contains("macos_keychain = false"), "{body}");
        assert_eq!(host.wrote.len(), 0, "choice alone must not write config");
        let write = first_arg(&preview);
        let out = drive(&mut host, &write);
        assert!(out.status.is_some_and(|s| s.contains("config written")));
        assert!(!host.wrote[0].macos_keychain);
    }

    #[test]
    fn macos_setup_previews_both_keychain_answers_before_writing() {
        for (hotkey, expected) in [('y', true), ('d', false)] {
            let facts = Facts {
                sandbox_available: true,
                ..Facts::default()
            };
            let mut host = Fake {
                facts: facts.clone(),
                ..Fake::default()
            };
            let plan = Plan {
                agent: "claude".into(),
                ..Plan::default()
            };
            let mut menu = step_menu_for_platform(&facts, &plan, "macos");
            let MenuOutcome::Pick(MenuChoice::Confirm { arg, .. }) =
                menu.handle_key(&KeyCode::Char(hotkey), NO_MODIFIERS)
            else {
                panic!("keychain hotkey should select its row");
            };
            let preview = apply(&host, &arg).menu.expect("config preview");
            let body = text(&preview);
            assert!(
                body.contains(&format!("macos_keychain = {expected}")),
                "{body}"
            );
            assert!(host.wrote.is_empty());
            let done = drive(&mut host, &first_arg(&preview));
            assert!(done.status.is_some_and(|s| s.contains("config written")));
            assert_eq!(host.wrote[0].macos_keychain, expected);
        }
    }

    #[test]
    fn macos_setup_resume_prompts_when_config_has_no_keychain_choice() {
        let facts = Facts {
            dev_channel: true,
            sandbox_available: true,
            agent: Some("claude".into()),
            daemon_enabled: true,
            listener_up: true,
            logged_in: true,
            ..Facts::default()
        };
        let plan = Plan::from_facts(&facts);

        assert_eq!(
            step_menu_for_platform(&facts, &plan, "macos").title,
            "Lead login keychain access"
        );
    }

    #[test]
    fn closing_keychain_prompt_does_not_write_config() {
        let f = Facts {
            sandbox_available: true,
            ..Facts::default()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let mut menu = step_menu_for_platform(&f, &p, "macos");
        assert_eq!(menu.items()[2].key, Some('n'));
        assert_eq!(
            menu.handle_key(&KeyCode::Char('n'), NO_MODIFIERS),
            MenuOutcome::Pick(MenuChoice::Dismiss)
        );
        let host = Fake {
            facts: f,
            ..Fake::default()
        };
        assert!(host.wrote.is_empty());
    }

    #[test]
    fn missing_platform_sandbox_blocks_with_a_platform_specific_hint() {
        let f = Facts {
            agents: vec![claude()],
            ..Facts::default()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let m = step_menu_for_platform(&f, &p, "linux");
        assert_eq!(m.title, "Lead sandbox is unavailable");
        assert!(m.body().unwrap().contains("bubblewrap"));
    }

    #[test]
    fn mac_setup_menu_uses_platform_data_for_both_probe_outcomes() {
        let mut f = Facts {
            agents: vec![claude()],
            ..Facts::default()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let missing = step_menu_for_platform(&f, &p, "macos");
        let body = missing.body().unwrap();
        assert!(body.contains("sandbox-exec"));
        assert!(!body.contains("bwrap") && !body.contains("pasta"));
        f.sandbox_available = true;
        assert_eq!(
            step_menu_for_platform(&f, &p, "macos").title,
            "Lead login keychain access"
        );
    }

    #[test]
    fn restart_runs_off_loop_and_retries_only_after_stop_completes() {
        let mut f = ready();
        f.listener_up = false;
        f.logged_in = false;
        let host = Fake {
            facts: f,
            ..Fake::default()
        };
        let p = plan(&host.facts);
        assert_eq!(step_menu(&host.facts, &p).title, "Restart the daemon?");
        let out = apply(&host, &arg("restart", &p, ""));
        assert_eq!(out.job, Some(Job::Restart(p.clone())));
        assert!(out.menu.is_none());
        // Skipping moves on without stopping it.
        let out = apply(&host, &arg("skip", &p, ""));
        assert_eq!(out.menu.expect("login").title, "Log the Lead's agent in");
    }

    #[test]
    fn post_restart_continues_to_login_without_offering_another_stop() {
        let mut facts = ready();
        facts.listener_up = false;
        facts.logged_in = false;
        let host = Fake {
            facts,
            ..Fake::default()
        };

        let menu = after_restart(&host.facts);

        assert_eq!(menu.title, "Log the Lead's agent in");
    }

    #[test]
    fn login_and_mcp_login_open_the_lead_verbs_in_a_tab() {
        let host = Fake {
            facts: ready(),
            ..Fake::default()
        };
        let p = plan(&host.facts);
        let out = apply(&host, &arg("login", &p, ""));
        assert_eq!(out.tab, Some(vec!["lead".to_string(), "login".to_string()]));
        let out = apply(&host, &arg("mcp", &p, "todoist"));
        assert_eq!(
            out.tab,
            Some(
                ["lead", "login", "--mcp", "todoist"]
                    .map(String::from)
                    .to_vec()
            )
        );
        // A server outside the Lead's profile never reaches a pane.
        let out = apply(&host, &arg("mcp", &p, "other"));
        assert!(out.tab.is_none());
    }

    #[test]
    fn review_lists_mcp_logins_and_open_opens_the_lead() {
        let host = Fake {
            facts: ready(),
            ..Fake::default()
        };
        let p = plan(&host.facts);
        let m = step_menu(&host.facts, &p);
        assert_eq!(m.title, "The Lead is ready");
        let labels: Vec<&str> = m.items().iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"log in MCP server todoist"), "{labels:?}");
        assert!(apply(&host, &arg("open", &p, "")).open_lead);
    }

    #[test]
    fn reset_confirms_before_removing_the_config() {
        let mut host = Fake {
            facts: ready(),
            ..Fake::default()
        };
        let p = plan(&host.facts);
        let out = apply(&host, &arg("reset", &p, ""));
        assert_eq!(host.resets, 0);
        let confirm = first_arg(&out.menu.expect("confirm"));
        assert!(confirm.starts_with("resetdo;"));
        let out = drive(&mut host, &confirm);
        assert_eq!(host.resets, 1);
        assert!(out.status.is_some_and(|s| s.contains("disabled")));
        assert_eq!(host.facts.agent, None);
    }

    #[test]
    fn unreadable_args_never_panic() {
        let host = Fake::default();
        assert!(apply(&host, "").status.is_some());
        assert!(apply(&host, "go;garbage").status.is_some());
        assert!(apply(&host, "weird;a|0|0;").status.is_some());
    }

    fn effective(text: &str) -> thegn_core::config::Config {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn config_facts_read_the_effective_config() {
        let text = "[lead]\nagent = \"claude\"\nnetwork = \"host\"\npreview = true\n\
                    [daemon]\nenabled = false\n";
        let f = config_facts(&effective(text), states_keychain_choice(text));
        assert_eq!(f.agent.as_deref(), Some("claude"));
        assert!(f.host_network && f.preview && !f.daemon_enabled);
        assert_eq!(f.macos_keychain, None, "a default is not a choice");
        for (value, want) in [("true", Some(true)), ("false", Some(false))] {
            let text = format!("[lead]\nmacos_keychain = {value}");
            let facts = config_facts(&effective(&text), states_keychain_choice(&text));
            assert_eq!(facts.macos_keychain, want);
        }
        assert_eq!(
            config_facts(&effective("[lead]\nagent = \"\"\n"), false).agent,
            None
        );
    }

    /// An explicit `macos_keychain = true` is a choice wherever a layer states
    /// it, not only in the base file.
    #[test]
    fn an_explicit_keychain_choice_counts_in_any_layer() {
        let none: &[String] = &[];
        assert!(!any_layer_states_keychain_choice("", None, none));
        let stated = "[lead]\nmacos_keychain = true\n";
        assert!(any_layer_states_keychain_choice(stated, None, none));
        assert!(any_layer_states_keychain_choice("", Some(stated), none));
        assert!(any_layer_states_keychain_choice(
            "",
            None,
            &["lead.macos_keychain=true".to_string()]
        ));
        assert!(!any_layer_states_keychain_choice(
            "",
            None,
            &["lead.agent=claude".to_string()]
        ));
        // The effective true plus a statement in a profile is an explicit true.
        let mut cfg = effective("[lead]\nagent = \"claude\"\n");
        thegn_core::config::Config::apply_toml_overlay(&mut cfg, stated).unwrap();
        let stated_somewhere = any_layer_states_keychain_choice("", Some(stated), none);
        assert_eq!(
            config_facts(&cfg, stated_somewhere).macos_keychain,
            Some(true)
        );
    }

    /// Regression: a macOS opt-out the config cannot hold (a read-only file,
    /// or a profile/`--set` that says true) must not read as written, or setup
    /// would carry on and launch with the access the user declined.
    #[test]
    fn a_declined_keychain_is_not_written_while_the_effective_config_allows_it() {
        let mut f = ready();
        f.macos_keychain = Some(true);
        let declined = Plan {
            agent: "claude".into(),
            macos_keychain: false,
            macos_keychain_chosen: true,
            restarted: true,
        };
        assert_eq!(next_step(&f, &declined), Step::WriteConfig);
        // The same with the default standing in (no layer states it).
        f.macos_keychain = None;
        assert_eq!(next_step(&f, &declined), Step::WriteConfig);
        // Read-only: the TOML to add carries the user's answer.
        f.config_read_only = true;
        let shown = text(&step_menu_for_platform(&f, &declined, "linux"));
        assert!(shown.contains("macos_keychain = false"), "{shown}");
        // Once the effective config agrees, setup moves on.
        f.macos_keychain = Some(false);
        assert_eq!(next_step(&f, &declined), Step::Review);
        // An allow that the config also allows needs no write.
        let allowed = Plan {
            macos_keychain: true,
            ..declined
        };
        f.macos_keychain = Some(true);
        assert_eq!(next_step(&f, &allowed), Step::Review);
    }

    /// An override that wins over a successful write is reported, for the
    /// keychain answer as for the other keys.
    #[test]
    fn a_write_the_keychain_override_beats_says_so() {
        let mut facts = ready();
        facts.macos_keychain = Some(true);
        let plan = Plan {
            agent: "claude".into(),
            macos_keychain: false,
            macos_keychain_chosen: true,
            restarted: true,
        };
        let out = deliver(Async::Written {
            plan,
            result: Ok(()),
            facts,
        });
        assert!(out.status.is_some_and(|s| s.contains("overrides it")));
    }

    /// Regression: `written` looked for the keys in the text of the user file,
    /// so a config that gets them from a profile, a default or a generated
    /// file was asked to write them for ever.
    #[test]
    fn written_is_decided_by_the_effective_config_not_the_file_text() {
        // The user file says nothing; a profile overlay carries `[lead]`, and
        // `[daemon] enabled` is on by default.
        let mut cfg = effective("");
        thegn_core::config::Config::apply_toml_overlay(
            &mut cfg,
            "[lead]\nagent = \"claude\"\npreview = true\n",
        )
        .unwrap();
        let f = Facts {
            sandbox_available: true,
            ..config_facts(&cfg, false)
        };
        assert_eq!(next_step(&f, &plan(&f)), Step::Restart);
    }

    #[test]
    fn a_write_that_another_layer_overrides_says_so() {
        let mut facts = ready();
        facts.host_network = true;
        let out = deliver(Async::Written {
            plan: plan(&facts),
            result: Ok(()),
            facts,
        });
        assert!(out.status.is_some_and(|s| s.contains("overrides it")));
    }

    #[test]
    fn finishing_login_and_exiting_shows_the_next_step_without_a_key() {
        let mut facts = ready();
        facts.logged_in = false;
        let mut host = Fake {
            facts,
            ..Fake::default()
        };
        let login = first_arg(&begin(&host.facts));
        let applied = apply(&host, &login);
        assert!(applied.tab.is_some());
        let mut wait = LoginWait::default();
        wait.arm(7, applied.login.expect("the login tab is watched"));

        assert_eq!(wait.on_exit(&[3, 4]), None, "other panes do not count");
        // The user logs in, then the tab exits. Nothing is pressed.
        host.facts.logged_in = true;
        let job = wait.on_exit(&[3, 7]).expect("the exit continues setup");
        let out = finish(&mut host, job);
        assert_eq!(out.menu.expect("next step").title, "The Lead is ready");
        assert_eq!(out.status.as_deref(), Some("Lead login saved"));
        assert_eq!(wait.on_exit(&[7]), None, "one exit, one probe");
    }

    #[test]
    fn a_login_tab_that_saved_nothing_offers_the_login_again() {
        let mut facts = ready();
        facts.logged_in = false;
        let mut host = Fake {
            facts,
            ..Fake::default()
        };
        let p = plan(&host.facts);
        let out = finish(&mut host, Job::Probe(Then::LoginExited(p)));
        assert_eq!(out.menu.unwrap().title, "Log the Lead's agent in");
        assert!(out.status.is_some_and(|s| s.contains("no login was saved")));
    }

    #[test]
    fn a_login_with_the_listener_still_down_is_not_called_ready() {
        let mut facts = ready();
        facts.listener_up = false;
        let p = Plan {
            restarted: true,
            ..plan(&facts)
        };
        let out = deliver(Async::Probed {
            then: Then::LoginExited(p),
            facts,
        });
        assert_eq!(out.menu.unwrap().title, "Restart the daemon?");
    }

    #[test]
    fn a_restart_reopens_a_logged_in_lead_and_sends_others_to_login() {
        let mut facts = ready();
        facts.listener_up = false;
        let out = deliver(Async::Restarted {
            result: Ok(()),
            facts: facts.clone(),
        });
        assert!(out.jump.is_some_and(|j| j.after_restart));
        facts.logged_in = false;
        let out = deliver(Async::Restarted {
            result: Ok(()),
            facts,
        });
        assert!(out.jump.is_none());
        assert_eq!(out.menu.unwrap().title, "Log the Lead's agent in");
    }

    fn publish(state: &Path, addr: std::net::SocketAddr) {
        crate::lead::mcp::write_control_addr(state, addr).unwrap();
    }

    /// A local service that answers `GET /health` with 200, whatever it is.
    async fn healthy_stranger() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 1024];
                let _read = stream.read(&mut request).await;
                let _sent = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                          content-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}",
                    )
                    .await;
            }
        });
        (addr, server)
    }

    /// The published address as setup reads it from the state dir.
    fn published(state: &Path) -> Result<std::net::SocketAddr, String> {
        crate::lead::mcp::read_published_addr(state).map_err(|e| format!("{e:#}"))
    }

    /// Regression: the address file's existence alone read as "up".
    #[tokio::test]
    async fn a_stale_address_file_with_no_daemon_is_not_up() {
        let state = tempfile::tempdir().unwrap();
        let always = |_| async { true };
        assert!(
            lead_listener(published(state.path()), Some(None), always)
                .await
                .is_err(),
            "no file"
        );
        // A port that was bound once and has no listener any more.
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = gone.local_addr().unwrap();
        drop(gone);
        publish(state.path(), addr);
        // No daemon at all.
        assert!(
            lead_listener(published(state.path()), None, always)
                .await
                .is_err()
        );
        // A daemon that names the address, but nothing answers there.
        assert!(
            lead_listener(published(state.path()), Some(Some(addr)), health_answers)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_listener_is_up_only_when_its_daemon_names_it_and_it_answers() {
        let state = tempfile::tempdir().unwrap();
        let (addr, server) = healthy_stranger().await;
        publish(state.path(), addr);
        assert_eq!(
            lead_listener(published(state.path()), Some(Some(addr)), health_answers).await,
            Ok(addr)
        );
        server.abort();
    }

    /// Regression: after the daemon restarted without a Lead listener, an
    /// unrelated healthy local service answering at the stale published
    /// address read as the Lead's listener.
    #[tokio::test]
    async fn an_unrelated_service_at_a_stale_address_is_not_the_lead_listener() {
        let state = tempfile::tempdir().unwrap();
        let (stranger, server) = healthy_stranger().await;
        publish(state.path(), stranger);
        // The stranger answers /health, so a bare health check would pass.
        assert!(health_answers(stranger).await);
        // A live daemon that serves no Lead listener.
        let verdict = lead_listener(published(state.path()), Some(None), health_answers).await;
        assert!(verdict.is_err_and(|e| e.contains("serves no Lead listener")));
        // A live daemon whose listener is elsewhere.
        let elsewhere: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        let verdict = lead_listener(
            published(state.path()),
            Some(Some(elsewhere)),
            health_answers,
        )
        .await;
        assert!(verdict.is_err_and(|e| e.contains("not the published")));
        server.abort();
    }

    /// The address file is read like every file the Lead's writable state
    /// could have replaced: no link followed, nothing oversized.
    #[test]
    fn the_published_address_is_read_without_following_links() {
        let state = tempfile::tempdir().unwrap();
        assert!(published(state.path()).is_err(), "nothing published");
        let addr: std::net::SocketAddr = "127.0.0.1:4242".parse().unwrap();
        publish(state.path(), addr);
        assert_eq!(published(state.path()), Ok(addr));
        let file = state
            .path()
            .join(crate::lead::mcp::CONTROL_DIR_REL)
            .join(crate::lead::mcp::CONTROL_ADDR_FILE);
        let outside = state.path().join("elsewhere.json");
        std::fs::rename(&file, &outside).unwrap();
        if thegn_core::fsperm::create_symlink(&outside, &file, false).is_ok() {
            assert!(published(state.path()).is_err(), "a link is refused");
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::write(&file, vec![b' '; 64 * 1024]).unwrap();
        assert!(published(state.path()).is_err(), "oversized is refused");
    }

    #[test]
    fn a_read_only_config_shows_the_toml_instead_of_a_write() {
        let mut f = ready();
        f.agent = None;
        f.host_network = true;
        f.config_read_only = true;
        let p = Plan {
            agent: "claude".into(),
            macos_keychain_chosen: true,
            ..Plan::default()
        };
        let menu = step_menu(&f, &p);
        let shown = text(&menu);
        let snippet = p.preview(&f).join("\n");
        assert!(shown.contains(&snippet), "{shown}");
        assert!(shown.contains("Nix module"), "{shown}");
        assert!(
            args(&menu)
                .iter()
                .flatten()
                .all(|a| !a.starts_with("write;")),
            "no write row"
        );
        // Every line is painted on its own row, and the lines are the config.
        assert!(menu.body_lines().iter().any(|l| l == "preview = true"));
        let parsed = effective(&snippet);
        let lead = parsed.lead.unwrap();
        assert_eq!(lead.agent, "claude");
        assert!(lead.preview && parsed.daemon.enabled);
        // Checking again is a fresh probe, not the cached answer.
        let again = apply(&Fake::default(), &first_arg(&menu));
        assert_eq!(again.job, Some(Job::Probe(Then::Step(p))));
    }

    #[test]
    fn a_write_refused_as_read_only_falls_back_to_the_toml() {
        let facts = Facts {
            agent: None,
            ..ready()
        };
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        let out = deliver(Async::Written {
            plan: p,
            result: Err(WriteError::ReadOnly),
            facts,
        });
        assert!(text(&out.menu.unwrap()).contains("agent = \"claude\""));
        let refused =
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem))
                .context("create private config writer lock");
        assert!(refused_as_read_only(&refused));
        assert!(!refused_as_read_only(&anyhow::anyhow!("parse error")));
    }

    #[test]
    fn a_linked_or_read_only_config_file_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("generated.toml");
        assert!(!is_read_only_config(&real), "a missing file can be created");
        std::fs::write(&real, "").unwrap();
        assert!(!is_read_only_config(&real));
        let link = dir.path().join("config.toml");
        if thegn_core::fsperm::create_symlink(&real, &link, false).is_ok() {
            assert!(is_read_only_config(&link));
        }
        let mut perms = std::fs::metadata(&real).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&real, perms).unwrap();
        assert!(is_read_only_config(&real));
    }

    #[test]
    fn cached_facts_serve_a_jump_only_while_valid_and_recent() {
        let cache = FactsCache::new();
        assert_eq!(cache.for_jump(), None);
        cache.refresh(ready);
        assert_eq!(cache.for_jump(), Some(ready()));
        let later = Instant::now() + JUMP_MAX_AGE + Duration::from_secs(1);
        assert_eq!(cache.for_jump_at(later), None, "too old");

        // A probe that started before a change must not vouch for after it,
        // but an open menu still has the facts it was drawn from.
        cache.refresh(|| {
            cache.invalidate();
            ready()
        });
        assert_eq!(cache.for_jump(), None);
        assert_eq!(cache.last(), Some(ready()));

        // A slow probe does not replace a newer one.
        cache.refresh(|| {
            cache.refresh(ready);
            Facts::default()
        });
        let newer = Facts {
            epoch: 1,
            ..ready()
        };
        assert_eq!(cache.for_jump(), Some(newer));
    }

    /// Regression: an invalidated probe's facts were still delivered as fresh,
    /// so a jump could open (or create) a Lead from the old login, sandbox and
    /// listener facts against a changed config. Completion order is reversed
    /// on purpose: the newer probe lands first.
    #[test]
    fn a_probe_overtaken_by_a_config_change_is_probed_again_not_acted_on() {
        let cache = FactsCache::new();
        let started_before = std::cell::RefCell::new(None);
        // Probe A starts (the old config), the config reloads, probe B starts
        // and finishes first, then A finishes.
        let a = cache.refresh(|| {
            cache.invalidate();
            let b = cache.refresh(ready);
            *started_before.borrow_mut() = Some(b);
            Facts {
                logged_in: false,
                ..ready()
            }
        });
        let b = started_before.into_inner().expect("probe B ran");
        let jump = |facts: Facts| Async::Probed {
            then: Then::Jump,
            facts,
        };
        // B (newer) is current: it is delivered and opens the Lead.
        assert_eq!(superseded(&jump(b.clone()), &cache), None);
        assert!(deliver(jump(b)).jump.is_some());
        // A (older) is not: it is redone, never delivered as a jump.
        assert_eq!(
            superseded(&jump(a), &cache),
            Some(Job::Probe(Then::Jump)),
            "a stale jump is probed again"
        );

        // The same for the other results that carry facts.
        let stale = Facts::default();
        cache.invalidate();
        let step = plan(&ready());
        assert_eq!(
            superseded(
                &Async::Written {
                    plan: step.clone(),
                    result: Ok(()),
                    facts: stale.clone(),
                },
                &cache
            ),
            Some(Job::Probe(Then::Step(step))),
        );
        assert_eq!(
            superseded(
                &Async::Restarted {
                    result: Ok(()),
                    facts: stale.clone(),
                },
                &cache
            ),
            Some(Job::Probe(Then::Reopen)),
        );
        // A failed write has nothing to redo.
        assert_eq!(
            superseded(
                &Async::Written {
                    plan: plan(&ready()),
                    result: Err(WriteError::ReadOnly),
                    facts: stale,
                },
                &cache
            ),
            None
        );
    }

    #[test]
    fn a_reopen_probe_continues_like_a_finished_restart() {
        let out = deliver(Async::Probed {
            then: Then::Reopen,
            facts: ready(),
        });
        assert!(out.jump.is_some_and(|j| j.after_restart));
        let mut facts = ready();
        facts.logged_in = false;
        let out = deliver(Async::Probed {
            then: Then::Reopen,
            facts,
        });
        assert!(out.jump.is_none());
        assert_eq!(out.menu.unwrap().title, "Log the Lead's agent in");
    }

    #[test]
    fn a_second_jump_press_joins_the_pending_probe() {
        let now = Instant::now();
        assert!(!jump_probe_pending(None, now));
        assert!(
            jump_probe_pending(Some(now), now),
            "joins the pending probe"
        );
        let later = now + JUMP_PROBE_WAIT;
        assert!(
            !jump_probe_pending(Some(now), later),
            "a probe that never answered is not waited on for ever"
        );
    }

    /// A config the loader refuses is shown as such: no defaults are guessed
    /// and nothing is called written.
    #[test]
    fn a_config_that_cannot_load_is_shown_not_guessed_from_defaults() {
        let facts = probe_facts(Err("configuration file is a final symlink".into()));
        assert_eq!(
            facts.config_error.as_deref(),
            Some("configuration file is a final symlink")
        );
        for out in [
            deliver(Async::Probed {
                then: Then::Begin,
                facts: facts.clone(),
            }),
            deliver(Async::Probed {
                then: Then::Jump,
                facts: facts.clone(),
            }),
        ] {
            if let Some(jump) = out.jump {
                assert_eq!(
                    begin(&jump.facts).title,
                    "Your config cannot be loaded",
                    "a jump on facts like these opens the setup"
                );
            } else {
                let menu = out.menu.expect("the error menu");
                assert_eq!(menu.title, "Your config cannot be loaded");
                assert!(text(&menu).contains("final symlink"));
                assert!(
                    args(&menu)
                        .iter()
                        .flatten()
                        .all(|a| !a.starts_with("write;")),
                    "no write row"
                );
            }
        }
        // And a reopen after a restart does not open the Lead on them.
        let out = deliver(Async::Probed {
            then: Then::Reopen,
            facts: Facts {
                logged_in: true,
                ..facts
            },
        });
        assert!(out.jump.is_none());
    }

    /// Regression: setup read a home-manager link through its own tolerant
    /// loader, so a config the host refuses reported as written. The real
    /// startup admission refuses a final link, and setup shows that refusal.
    #[cfg(unix)]
    #[test]
    fn a_generated_config_link_is_refused_by_the_real_admission_and_shown() {
        let dir = tempfile::tempdir().unwrap();
        let generated = dir.path().join("generated.toml");
        std::fs::write(
            &generated,
            "[lead]\nagent = \"claude\"\npreview = true\n[daemon]\nenabled = true\n",
        )
        .unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&generated, &link).unwrap();
        let Err(refused) = crate::config_startup::check_sources(Some(link.as_path()), &[]) else {
            panic!("admission refuses a final link");
        };
        assert!(!refused.is_empty());

        let facts = probe_facts(Err(refused.clone()));
        let menu = step_menu(&facts, &Plan::from_facts(&facts));
        assert_eq!(menu.title, "Your config cannot be loaded");
        let first = refused.lines().next().unwrap_or_default();
        assert!(text(&menu).contains(first), "{}", text(&menu));
    }

    #[test]
    fn routine_probes_are_throttled_until_something_changes() {
        let cache = FactsCache::new();
        let now = Instant::now();
        assert!(cache.claim_routine(now));
        assert!(!cache.claim_routine(now));
        cache.invalidate();
        assert!(cache.claim_routine(now));
        assert!(cache.claim_routine(now + ROUTINE_PROBE_EVERY));
    }

    #[test]
    fn preview_shows_exactly_what_is_written() {
        let mut f = ready();
        let p = Plan {
            agent: "claude".into(),
            ..Plan::default()
        };
        assert_eq!(
            p.preview(&f),
            [
                "[lead]",
                "agent = \"claude\"",
                "preview = true",
                "[daemon]",
                "enabled = true"
            ]
        );
        f.host_network = true;
        assert!(
            p.preview(&f)
                .contains(&"network = \"isolated\"".to_string())
        );
    }
}
