//! `thegn kaneo <action>` — Kaneo project-management CLI.
//!
//! `login`/`logout`/`status` manage the device-flow credential stored in the
//! local DB (`kaneo_auth`); the Kaneo issue backend falls back to that token
//! when no `[issues.kaneo].api_key` is configured. The project/board/task verbs
//! (P3) drive the same `KaneoBackend` the panel uses.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use thegn_core::config::Config;
use thegn_core::store::CacheStore;
use thegn_core::{msg, outln};
use thegn_svc::issue::kaneo_auth;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Authenticate to a Kaneo instance in the browser (OAuth device flow) and
    /// store the token locally. Waits at most one hour for approval (15 minutes
    /// when the server omits expiry).
    Login {
        /// Instance base URL (defaults to `[issues.kaneo].base_url`).
        #[arg(long)]
        base_url: Option<String>,
        /// OAuth device-flow client id (allowlisted by Kaneo).
        #[arg(long, default_value = kaneo_auth::DEFAULT_CLIENT_ID)]
        client_id: String,
    },
    /// Forget the stored device-flow token for a Kaneo instance.
    Logout {
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Show the resolved Kaneo instance and whether a token is stored.
    Status {
        #[arg(long)]
        base_url: Option<String>,
    },
    /// List projects in the configured Kaneo workspace.
    Projects {
        #[arg(long)]
        json: bool,
    },
    /// Show a project's board (columns and their tasks).
    Board {
        /// Project id (defaults to `[issues.kaneo].project_id`).
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Create a task in a project.
    Create {
        /// Project id (defaults to `[issues.kaneo].project_id`).
        #[arg(long)]
        project: Option<String>,
        title: String,
        #[arg(long)]
        body: Option<String>,
        /// urgent | high | medium | low | none
        #[arg(long, default_value = "none")]
        priority: String,
    },
    /// Add a comment to a task.
    Comment {
        /// Task id (with or without the `kaneo:` prefix).
        task: String,
        body: String,
    },
    /// Attach (or, with --remove, detach) a label on a task.
    Label {
        task: String,
        name: String,
        #[arg(long)]
        remove: bool,
    },
    /// Move a task to another project (and optionally a target column).
    Move {
        task: String,
        /// Destination project id.
        project: String,
        /// Destination column slug.
        #[arg(long)]
        status: Option<String>,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    run_in(cfg, action, std::env::current_dir().ok().as_deref())
}

/// `run` with the directory repo scoping resolves from made explicit.
/// `login`/`logout`/`status` stay global (credential management); the
/// provider-backed project/board/task verbs use the repo-resolved config.
fn run_in(cfg: &Config, action: Action, dir: Option<&std::path::Path>) -> Result<()> {
    let scoped = || crate::repo_issues::config_for_dir(cfg, dir);
    match action {
        Action::Login {
            base_url,
            client_id,
        } => login(cfg, base_url, client_id),
        Action::Logout { base_url } => logout(cfg, base_url),
        Action::Status { base_url } => status(cfg, base_url),
        Action::Projects { json } => projects(&scoped(), json),
        Action::Board { project, json } => board(&scoped(), project, json),
        Action::Create {
            project,
            title,
            body,
            priority,
        } => create(&scoped(), project, title, body, priority),
        Action::Comment { task, body } => comment(&scoped(), task, body),
        Action::Label { task, name, remove } => label(&scoped(), task, name, remove),
        Action::Move {
            task,
            project,
            status,
        } => move_task(&scoped(), task, project, status),
    }
}

fn router(cfg: &Config) -> thegn_svc::issue::IssueRouter {
    thegn_svc::issue::IssueRouter::from_config(&cfg.issues)
}

/// Normalize a user-supplied task id to the router's `"kaneo:<id>"` form.
fn kaneo_id(task: &str) -> String {
    if task.starts_with("kaneo:") {
        task.to_string()
    } else {
        format!("kaneo:{task}")
    }
}

fn parse_priority(s: &str) -> thegn_core::issue::IssuePriority {
    use thegn_core::issue::IssuePriority as P;
    match s.trim().to_ascii_lowercase().as_str() {
        "urgent" => P::Urgent,
        "high" => P::High,
        "medium" | "med" => P::Medium,
        "low" => P::Low,
        _ => P::None,
    }
}

fn projects(cfg: &Config, json: bool) -> Result<()> {
    let r = router(cfg);
    let Some(kaneo) = r.kaneo() else {
        bail!("no Kaneo provider configured (set providers = [\"kaneo\", …])");
    };
    match block(kaneo.list_projects()) {
        Ok(projects) => {
            if json {
                let rows: Vec<_> = projects
                    .iter()
                    .map(|p| serde_json::json!({ "id": p.id, "name": p.name, "slug": p.slug }))
                    .collect();
                outln!("{}", serde_json::to_string(&rows)?);
            } else {
                for line in project_lines(&projects) {
                    outln!("{line}");
                }
            }
            Ok(())
        }
        Err(e) => msg::die(&format!("kaneo projects failed: {e}")),
    }
}

fn resolve_project(cfg: &Config, project: Option<String>) -> Result<String> {
    project
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let p = cfg.issues.kaneo.project_id.clone();
            (!p.is_empty()).then_some(p)
        })
        .ok_or_else(|| {
            anyhow::anyhow!("no project id given and [issues.kaneo].project_id is empty")
        })
}

fn board(cfg: &Config, project: Option<String>, json: bool) -> Result<()> {
    let project = resolve_project(cfg, project)?;
    let r = router(cfg);
    let Some(kaneo) = r.kaneo() else {
        bail!("no Kaneo provider configured");
    };
    match block(kaneo.board(&project)) {
        Ok(cols) => {
            if json {
                outln!("{}", serde_json::to_string(&board_json(&cols))?);
            } else {
                for line in board_lines(&cols) {
                    outln!("{line}");
                }
            }
            Ok(())
        }
        Err(e) => msg::die(&format!("kaneo board failed: {e}")),
    }
}

/// Provider text made inert for the terminal: a project, column or task name
/// is server-controlled and must not carry escape sequences to the tty.
fn safe(value: &str) -> String {
    msg::terminal_safe(value).into_owned()
}

/// The text rows of `thegn kaneo projects`.
fn project_lines(projects: &[thegn_svc::issue::kaneo::KaneoProjectInfo]) -> Vec<String> {
    if projects.is_empty() {
        return vec!["No projects".to_owned()];
    }
    projects
        .iter()
        .map(|p| format!("{}  {} ({})", safe(&p.id), safe(&p.name), safe(&p.slug)))
        .collect()
}

/// The text rows of `thegn kaneo board`.
fn board_lines(cols: &[thegn_svc::issue::kaneo::KaneoColumnInfo]) -> Vec<String> {
    let mut lines = Vec::new();
    for c in cols {
        lines.push(format!(
            "\n▌ {} ({} task(s))",
            safe(&c.name),
            c.issues.len()
        ));
        for i in &c.issues {
            lines.push(format!(
                "  {} #{}  {}",
                i.status.glyph(),
                safe(&i.number),
                safe(&i.title)
            ));
        }
    }
    lines
}

fn board_json(cols: &[thegn_svc::issue::kaneo::KaneoColumnInfo]) -> serde_json::Value {
    serde_json::json!(
        cols.iter()
            .map(|c| serde_json::json!({
                "name": c.name,
                "slug": c.slug,
                "isFinal": c.is_final,
                "tasks": c.issues,
            }))
            .collect::<Vec<_>>()
    )
}

fn create(
    cfg: &Config,
    project: Option<String>,
    title: String,
    body: Option<String>,
    priority: String,
) -> Result<()> {
    let project = resolve_project(cfg, project)?;
    let draft = thegn_core::issue::IssueDraft {
        title,
        body,
        priority: parse_priority(&priority),
        project_id: Some(project),
        ..Default::default()
    };
    let r = router(cfg);
    match block(r.create_issue_on(
        &thegn_svc::issue::CreateTarget {
            provider: "kaneo".into(),
            account: None,
        },
        &draft,
    )) {
        Ok(issue) => {
            outln!("{}", create_success_line(&issue.number, &issue.title));
            Ok(())
        }
        Err(e) => msg::die(&format!("kaneo create failed: {e}")),
    }
}

fn create_success_line(number: &str, title: &str) -> String {
    format!("✓ Created {} — {}", safe(number), safe(title))
}

fn comment(cfg: &Config, task: String, body: String) -> Result<()> {
    let r = router(cfg);
    match block(r.add_comment(&kaneo_id(&task), &body)) {
        Ok(()) => {
            outln!("✓ Comment added to {task}");
            Ok(())
        }
        Err(e) => msg::die(&format!("kaneo comment failed: {e}")),
    }
}

fn label(cfg: &Config, task: String, name: String, remove: bool) -> Result<()> {
    let r = router(cfg);
    let id = kaneo_id(&task);
    let res = if remove {
        block(r.detach_label(&id, &name))
    } else {
        block(r.attach_label(&id, &name))
    };
    match res {
        Ok(()) => {
            let verb = if remove { "Removed" } else { "Attached" };
            outln!("✓ {verb} label {name:?} on {task}");
            Ok(())
        }
        Err(e) => msg::die(&format!("kaneo label failed: {e}")),
    }
}

fn move_task(cfg: &Config, task: String, project: String, status: Option<String>) -> Result<()> {
    let r = router(cfg);
    let Some(kaneo) = r.kaneo() else {
        bail!("no Kaneo provider configured");
    };
    match block(kaneo.move_task(&kaneo_id(&task), &project, status.as_deref())) {
        Ok(()) => {
            outln!("✓ Moved {task} → project {project}");
            Ok(())
        }
        Err(e) => msg::die(&format!("kaneo move failed: {e}")),
    }
}

/// Run a single future to completion on a throwaway current-thread runtime.
fn block<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime")
        .block_on(fut)
}

/// Resolve the Kaneo instance URL: an explicit flag wins, then the first
/// configured Kaneo account's `base_url`, then the legacy `[issues.kaneo]`
/// sub-table. Always returned without a trailing slash (the DB key form).
fn resolve_base(cfg: &Config, flag: Option<String>) -> Result<String> {
    let raw = if let Some(b) = flag.filter(|s| !s.trim().is_empty()) {
        b
    } else if let Some(b) = cfg
        .issues
        .active_accounts()
        .into_iter()
        .find(|a| {
            a.provider == thegn_core::config::IssueProviderKind::Kaneo && !a.base_url.is_empty()
        })
        .map(|a| a.base_url)
    {
        b
    } else if !cfg.issues.kaneo.base_url.is_empty() {
        cfg.issues.kaneo.base_url.clone()
    } else {
        bail!("no Kaneo base_url configured; set [issues.kaneo].base_url or pass --base-url");
    };
    Ok(raw.trim_end_matches('/').to_string())
}

fn login(cfg: &Config, base_url: Option<String>, client_id: String) -> Result<()> {
    let base = resolve_base(cfg, base_url)?;
    let token = block(async {
        let code = kaneo_auth::request_device_code(&base, &client_id).await?;
        for line in device_prompt_lines(&code) {
            outln!("{line}");
        }
        let timeout = device_flow_timeout(code.expires_in);
        kaneo_auth::poll_access_token(
            &base,
            &client_id,
            &code.device_code,
            code.interval,
            timeout,
            || {},
        )
        .await
    });

    match token {
        Ok(token) => match thegn_core::db::Db::open() {
            Ok(db) => {
                persist_kaneo_token(&db, &base, &token)?;
                outln!("✓ Logged in to {base}");
                Ok(())
            }
            Err(e) => bail!("authenticated, but could not open the DB to store the token: {e}"),
        },
        Err(e) => msg::die(&format!("kaneo login failed: {e}")),
    }
}

/// The longest `kaneo login` waits for browser approval, whatever the server
/// says.
const MAX_DEVICE_FLOW_WAIT: Duration = Duration::from_secs(60 * 60);

/// How long to poll for approval. `expires_in` is the server's number: an
/// absurd value overflowed the poll deadline (`Instant + Duration` panics) and
/// a merely large one kept the login waiting for as long as the server liked,
/// so it is capped. Zero (the field was omitted) keeps the 15 minute default.
fn device_flow_timeout(expires_in: u64) -> Duration {
    if expires_in == 0 {
        return Duration::from_secs(15 * 60);
    }
    Duration::from_secs(expires_in).min(MAX_DEVICE_FLOW_WAIT)
}

fn device_prompt_lines(code: &kaneo_auth::DeviceCode) -> Vec<String> {
    let mut lines = vec![
        "Authorize thegn in your browser:\n".to_owned(),
        format!("  URL:  {}", safe(&code.verification_uri)),
        format!("  Code: {}", safe(&code.user_code)),
    ];
    if let Some(complete) = &code.verification_uri_complete {
        lines.push(format!("\n  (or open directly: {})", safe(complete)));
    }
    lines.push("\nWaiting for approval…".to_owned());
    lines
}

/// Persist a freshly-obtained device-flow token WITHOUT putting the raw token in
/// the state DB (THE-66 hard rule: no secret material in the SQLite cache). The
/// raw token is stored in the broker as a `0600` file, and only the returned
/// `file:<path>` SecretRef is recorded in `kaneo_auth`. The svc-side reader
/// resolves that reference through the same typed resolver used for configured
/// account tokens, including broker-backed keyring references.
fn persist_kaneo_token(db: &thegn_core::db::Db, base: &str, token: &str) -> Result<()> {
    persist_kaneo_token_with(db, base, token, crate::secret::store_file)
}

/// `persist_kaneo_token` with the broker store injected, so a test can assert
/// the DB row holds a ref (never the raw token) with no keyring/filesystem.
fn persist_kaneo_token_with(
    db: &thegn_core::db::Db,
    base: &str,
    token: &str,
    store: impl Fn(&str, &str) -> Result<String>,
) -> Result<()> {
    let _fence = kaneo_instance_fence(base)?;
    let account = token_account(base);
    let secret_ref = store(&account, token)?;
    // Defensive: the broker must return a REF, never echo the raw value.
    anyhow::ensure!(
        secret_ref != token,
        "broker returned the raw token instead of a SecretRef"
    );
    db.put_kaneo_token(base, &secret_ref)?;
    Ok(())
}

/// The broker account a device-flow token for `base` is stored under.
fn token_account(base: &str) -> String {
    format!("kaneo-{base}")
}

fn logout(cfg: &Config, base_url: Option<String>) -> Result<()> {
    let base = resolve_base(cfg, base_url)?;
    let db = thegn_core::db::Db::open()?;
    let had = logout_with(&db, &base, crate::secret::forget_reference)?;
    if had {
        outln!("✓ Logged out of {base}");
    } else {
        outln!("No stored token for {base}");
    }
    Ok(())
}

/// Drop the DB ref AND the raw token the broker holds for it. Removing only
/// the row left the bearer token on disk (or in the keyring) after "Logged
/// out". Returns whether a ref was stored.
fn logout_with(
    db: &thegn_core::db::Db,
    base: &str,
    forget: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<bool> {
    let _fence = kaneo_instance_fence(base)?;
    let Some((secret_ref, _)) = db.get_kaneo_token(base)? else {
        return Ok(false);
    };
    forget(&secret_ref, &token_account(base))?;
    db.delete_kaneo_token(base)?;
    Ok(true)
}

/// Serialize the broker and DB halves of a Kaneo credential mutation across
/// processes. The DB row and its broker token describe one instance generation.
fn kaneo_instance_fence(base: &str) -> Result<std::fs::File> {
    use std::hash::{Hash, Hasher};
    let config_path = Config::path();
    let parent = config_path
        .parent()
        .context("config path has no parent for Kaneo mutation lock")?;
    std::fs::create_dir_all(parent)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    base.hash(&mut hasher);
    let path = parent.join(format!("kaneo-auth-{:016x}.lock", hasher.finish()));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open Kaneo credential lock {}", path.display()))?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context("lock Kaneo credential mutation");
            }
        }
    }
}

fn status(cfg: &Config, base_url: Option<String>) -> Result<()> {
    let base = resolve_base(cfg, base_url)?;
    outln!("Instance: {base}");
    let has_api_key = api_key_configured(&configured_api_key(cfg, &base));
    let stored = thegn_core::db::Db::open()
        .ok()
        .and_then(|db| db.get_kaneo_token(&base).ok().flatten());
    outln!(
        "API key:  {}",
        if has_api_key { "configured" } else { "not set" }
    );
    match stored {
        Some((_, at)) => outln!("Device token: stored (updated {}s ago)", age_secs(at)),
        None => outln!("Device token: none (run `thegn kaneo login`)"),
    }
    Ok(())
}

/// The API key reference configured for the instance at `base`: the token of
/// the first active Kaneo account whose `base_url` is that instance (even when
/// the token is empty, which selects the stored device-flow login), else the
/// legacy `[issues.kaneo].api_key` only when `[issues.kaneo].base_url` names
/// that same instance.
fn configured_api_key(cfg: &Config, base: &str) -> String {
    if let Some(account) = cfg.issues.active_accounts().into_iter().find(|a| {
        a.provider == thegn_core::config::IssueProviderKind::Kaneo
            && a.base_url.trim_end_matches('/') == base
    }) {
        return account.token;
    }
    if cfg.issues.kaneo.base_url.trim_end_matches('/') == base {
        cfg.issues.kaneo.api_key.clone()
    } else {
        String::new()
    }
}

/// Whether the configured Kaneo `api_key` resolves to a usable value. It uses
/// the issue backend's typed secret resolver, including its literal, env, file,
/// and keyring behavior.
fn api_key_configured(key: &str) -> bool {
    thegn_svc::secret::resolve(key, thegn_core::secretref::BareAs::Literal, "issues:kaneo")
        .is_some_and(|value| !value.trim().is_empty())
}

/// Seconds since `fetched_at`, which `put_kaneo_token` stamps with
/// `util::now()` (unix seconds, not milliseconds).
fn age_secs(fetched_at: i64) -> i64 {
    (thegn_core::util::now() - fetched_at).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_issues::test_support::{overlay_repo, two_account_config};

    /// The config `run_in` hands the provider verbs resolves the default
    /// project from the repo overlay inside a repo, and from the global
    /// config outside one.
    #[test]
    fn default_project_resolves_from_repo_overlay_inside_and_global_outside() {
        let repo = overlay_repo();
        let cfg = two_account_config();
        let inside = crate::repo_issues::config_for_dir(&cfg, Some(repo.path()));
        assert_eq!(resolve_project(&inside, None).unwrap(), "PROJECT-PIN");
        assert_eq!(inside.issues.issue_accounts.len(), 1);
        let outside = tempfile::tempdir().unwrap();
        let global = crate::repo_issues::config_for_dir(&cfg, Some(outside.path()));
        assert!(
            resolve_project(&global, None).is_err(),
            "unpinned global has no default"
        );
        assert_eq!(global.issues.issue_accounts.len(), 2);
        // An explicit project always wins.
        assert_eq!(resolve_project(&inside, Some("X".into())).unwrap(), "X");
    }

    /// THE-3298: an `env:` placeholder whose variable is unset is not a
    /// configured key, whatever the variable is called. Before the fix only the
    /// literal `env:KANEO_API_KEY` was special-cased, so `env:MY_KANEO_KEY`
    /// with the variable unset reported "configured".
    #[test]
    fn api_key_status_resolves_any_env_placeholder() {
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("THEGN_TEST_KANEO_UNSET_KEY", None),
            ("THEGN_TEST_KANEO_SET_KEY", Some("kaneo_live")),
            ("THEGN_TEST_KANEO_BLANK_KEY", Some("  ")),
            ("KANEO_API_KEY", None),
        ]);
        assert!(!api_key_configured("env:THEGN_TEST_KANEO_UNSET_KEY"));
        assert!(!api_key_configured("env:THEGN_TEST_KANEO_BLANK_KEY"));
        assert!(api_key_configured("env:THEGN_TEST_KANEO_SET_KEY"));
        assert!(api_key_configured("env: THEGN_TEST_KANEO_SET_KEY"));
        assert!(!api_key_configured("env:KANEO_API_KEY"));
        assert!(!api_key_configured("keyring:"));
        assert!(api_key_configured("kaneo_literal_key"));
        assert!(!api_key_configured(""));
    }

    /// `status` names the instance of the first active Kaneo account, so the
    /// key it reports must be that account's token (including an empty token,
    /// which means device-flow auth). It once read only the legacy
    /// `[issues.kaneo].api_key`, so a named account without a token borrowed a
    /// legacy key configured for another instance.
    #[test]
    fn status_reads_the_api_key_of_the_account_it_names() {
        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "work".into(),
                provider: thegn_core::config::IssueProviderKind::Kaneo,
                enabled: true,
                token: "kaneo_account_key".into(),
                base_url: "https://kaneo.example/".into(),
                ..Default::default()
            });
        let base = resolve_base(&cfg, None).unwrap();
        assert_eq!(base, "https://kaneo.example");
        assert_eq!(configured_api_key(&cfg, &base), "kaneo_account_key");
        assert!(api_key_configured(&configured_api_key(&cfg, &base)));

        // An unrelated explicit base URL borrows neither the account's key nor
        // a legacy key configured for another instance.
        cfg.issues.kaneo.base_url = "https://old.example".into();
        cfg.issues.kaneo.api_key = "kaneo_legacy_key".into();
        let other = resolve_base(&cfg, Some("https://other.example".into())).unwrap();
        assert_eq!(other, "https://other.example");
        assert_eq!(configured_api_key(&cfg, &other), "");
        assert!(!api_key_configured(&configured_api_key(&cfg, &other)));

        // An empty named token means device-flow auth: it stays empty instead
        // of falling through to the legacy key for another instance.
        cfg.issues.issue_accounts[0].token.clear();
        assert_eq!(configured_api_key(&cfg, &base), "");
        assert!(!api_key_configured(&configured_api_key(&cfg, &base)));

        // The first matching account wins even when its token is empty, rather
        // than skipping it for a later account at the same URL.
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "work-token".into(),
                provider: thegn_core::config::IssueProviderKind::Kaneo,
                enabled: true,
                token: "kaneo_second_key".into(),
                base_url: "https://kaneo.example".into(),
                ..Default::default()
            });
        assert_eq!(configured_api_key(&cfg, &base), "");

        // The legacy sub-table still answers for its own instance only.
        let mut legacy = Config::default();
        legacy.issues.kaneo.base_url = "https://kaneo.example".into();
        legacy.issues.kaneo.api_key = "kaneo_legacy_key".into();
        assert_eq!(
            configured_api_key(&legacy, "https://kaneo.example"),
            "kaneo_legacy_key"
        );
        assert_eq!(configured_api_key(&legacy, "https://other.example"), "");
    }

    use thegn_core::db::Db;
    use thegn_core::store::CacheStore;

    /// THE-66: a device-flow login must NOT write the raw bearer token into the
    /// state DB — it stores the token in the broker and records only the
    /// returned SecretRef. Injects a fake broker store so the assertion needs no
    /// keyring or filesystem.
    #[test]
    fn device_flow_token_is_stored_as_a_ref_never_raw_in_the_db() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let base = "https://kaneo.example";
        let raw = "kaneo_raw_device_flow_secret_do_not_persist";

        persist_kaneo_token_with(&db, base, raw, |account, tok| {
            assert_eq!(account, "kaneo-https://kaneo.example");
            assert_eq!(tok, raw); // the broker receives the raw value…
            Ok("file:/state/thegn/secrets/kaneo-x.token".to_string()) // …and hands back a ref
        })
        .unwrap();

        let (stored, _) = db.get_kaneo_token(base).unwrap().unwrap();
        // The DB row is the ref, and the raw token appears nowhere in it.
        assert_eq!(stored, "file:/state/thegn/secrets/kaneo-x.token");
        assert!(
            !stored.contains(raw),
            "raw bearer token leaked into the DB row: {stored}"
        );
    }

    /// `fetched_at` is unix seconds; the age used to be divided by 1000 as if
    /// it were milliseconds, so an hour-old token read "updated 3s ago".
    #[test]
    fn token_age_is_reported_in_seconds() {
        let an_hour_ago = thegn_core::util::now() - 3600;
        let age = age_secs(an_hour_ago);
        assert!((3600..3700).contains(&age), "age {age}");
        assert_eq!(age_secs(thegn_core::util::now() + 60), 0);
    }

    /// Logout removes only the broker entry named by the DB ref.
    #[test]
    fn logout_removes_the_recorded_broker_token() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let base = "https://kaneo.example";
        let account = token_account(base);
        let reference = crate::secret::store_file(&account, "device-token-secret").unwrap();
        assert_eq!(
            crate::secret::resolve(&reference).as_deref(),
            Some("device-token-secret")
        );
        db.put_kaneo_token(base, &reference).unwrap();
        let had = logout_with(&db, base, crate::secret::forget_reference).unwrap();
        assert!(had);
        assert!(db.get_kaneo_token(base).unwrap().is_none());
        assert_eq!(crate::secret::resolve(&reference), None);
    }

    #[test]
    fn refused_broker_deletion_preserves_the_db_reference() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let base = "https://kaneo.example";
        let reference = crate::secret::store_file(&token_account(base), "secret").unwrap();
        db.put_kaneo_token(base, &reference).unwrap();
        let error = logout_with(&db, base, |_, _| anyhow::bail!("deletion refused")).unwrap_err();
        assert!(error.to_string().contains("deletion refused"));
        assert_eq!(db.get_kaneo_token(base).unwrap().unwrap().0, reference);
        assert_eq!(
            crate::secret::resolve(&reference).as_deref(),
            Some("secret")
        );
    }

    #[test]
    fn logout_without_a_row_does_not_touch_a_shared_broker_account() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let called = std::cell::Cell::new(false);
        assert!(
            !logout_with(&db, "https://kaneo.example", |_, _| {
                called.set(true);
                Ok(())
            })
            .unwrap()
        );
        assert!(!called.get());
    }

    #[test]
    fn instance_fence_serializes_login_and_logout_mutations() {
        let _state = crate::testenv::IsolatedState::new();
        let base = "https://kaneo.example";
        let db = Db::open().unwrap();
        let old_ref = "file:old-kaneo-token";
        db.put_kaneo_token(base, old_ref).unwrap();
        let broker = std::sync::Arc::new(std::sync::Mutex::new(vec![old_ref.to_owned()]));
        let mut login_worker = None;
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let had = logout_with(&db, base, |reference, _| {
            broker.lock().unwrap().retain(|stored| stored != reference);
            let worker_broker = broker.clone();
            let worker_started = started_tx.clone();
            login_worker = Some(std::thread::spawn(move || {
                let db = Db::open().unwrap();
                worker_started.send(()).unwrap();
                persist_kaneo_token_with(&db, base, "replacement-token", |_, _| {
                    worker_broker
                        .lock()
                        .unwrap()
                        .push("file:replacement-kaneo-token".into());
                    Ok("file:replacement-kaneo-token".into())
                })
                .unwrap();
                done_tx.send(()).unwrap();
            }));
            started_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("replacement login starts during logout cleanup");
            assert!(done_rx.recv_timeout(Duration::from_millis(30)).is_err());
            Ok(())
        })
        .unwrap();
        assert!(had);
        login_worker.unwrap().join().unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("replacement login completes after logout releases the fence");
        assert_eq!(
            db.get_kaneo_token(base).unwrap().unwrap().0,
            "file:replacement-kaneo-token"
        );
        assert_eq!(*broker.lock().unwrap(), ["file:replacement-kaneo-token"]);
    }

    /// Server-controlled names reach the terminal only after escape sequences
    /// are made inert.
    #[test]
    fn board_and_project_rows_sanitise_provider_text() {
        use thegn_svc::issue::kaneo::{KaneoColumnInfo, KaneoProjectInfo};
        let projects = [KaneoProjectInfo {
            id: "p1".into(),
            name: "\x1b]0;pwned\x07name".into(),
            slug: "s\x1b[2J".into(),
        }];
        let cols = [KaneoColumnInfo {
            name: "To do\x1b[31m".into(),
            slug: "todo".into(),
            is_final: false,
            issues: vec![thegn_core::issue::Issue {
                number: "7\x1b[K".into(),
                title: "\x1b[2Jtitle\u{202e}".into(),
                ..Default::default()
            }],
        }];
        let lines: Vec<String> = project_lines(&projects)
            .into_iter()
            .chain(board_lines(&cols))
            .collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        for line in &lines {
            assert!(
                !line.contains('\x1b') && !line.contains('\x07') && !line.contains('\u{202e}'),
                "{line:?}"
            );
        }
        assert!(lines[2].contains("title"), "{lines:?}");
    }

    #[test]
    fn create_success_output_sanitises_provider_text() {
        let line = create_success_line("7\x1b[K", "title\x1b]0;owned\x07\u{202e}");
        assert!(!line.contains('\x1b') && !line.contains('\x07') && !line.contains('\u{202e}'));
        assert!(line.contains("Created 7"));
        assert!(line.contains("title"));
    }

    #[test]
    fn device_auth_prompt_sanitises_server_controlled_values() {
        let lines = device_prompt_lines(&kaneo_auth::DeviceCode {
            device_code: "device".into(),
            user_code: "AB\x1b[K12".into(),
            verification_uri: "https://kaneo.example/\x1b[2J".into(),
            verification_uri_complete: Some("https://kaneo.example/?code=\x1b]0;pwned\x07".into()),
            interval: 1,
            expires_in: 30,
        });
        for line in &lines {
            assert!(!line.contains('\x1b') && !line.contains('\x07'), "{line:?}");
        }
        assert!(lines.iter().any(|line| line.contains("kaneo.example")));
    }

    /// The server's `expires_in` is untrusted: `u64::MAX` seconds overflowed the
    /// poll deadline and panicked the login. It is capped; the default and
    /// ordinary values are unchanged.
    #[test]
    fn device_flow_wait_is_capped_whatever_the_server_claims() {
        assert_eq!(device_flow_timeout(0), Duration::from_secs(15 * 60));
        assert_eq!(device_flow_timeout(600), Duration::from_secs(600));
        assert_eq!(device_flow_timeout(u64::MAX), MAX_DEVICE_FLOW_WAIT);
        assert_eq!(device_flow_timeout(86_400 * 365), MAX_DEVICE_FLOW_WAIT);
        // The deadline the poll loop builds from it cannot overflow.
        assert!(
            std::time::Instant::now()
                .checked_add(device_flow_timeout(u64::MAX))
                .is_some()
        );
    }

    /// A broker that echoes the raw value back (a misbehaving store) is refused,
    /// so the raw token can never reach the DB via this path.
    #[test]
    fn a_store_that_echoes_the_raw_token_is_rejected() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let raw = "raw-echoed-token";
        let err = persist_kaneo_token_with(&db, "https://k", raw, |_a, t| Ok(t.to_string()));
        assert!(
            err.is_err(),
            "must reject a store that returns the raw token"
        );
        // Nothing was written.
        assert!(db.get_kaneo_token("https://k").unwrap().is_none());
    }
}
