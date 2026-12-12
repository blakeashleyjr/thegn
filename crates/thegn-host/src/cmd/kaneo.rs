//! `thegn kaneo <action>` — Kaneo project-management CLI.
//!
//! `login`/`logout`/`status` manage the device-flow credential stored in the
//! local DB (`kaneo_auth`); the Kaneo issue backend falls back to that token
//! when no `[issues.kaneo].api_key` is configured. The project/board/task verbs
//! (P3) drive the same `KaneoBackend` the panel uses.

use std::time::Duration;

use anyhow::{Result, bail};
use thegn_core::config::Config;
use thegn_core::store::CacheStore;
use thegn_core::{msg, outln};
use thegn_svc::issue::kaneo_auth;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Authenticate to a Kaneo instance in the browser (OAuth device flow) and
    /// store the token locally.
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

/// [`run`] with the directory repo scoping resolves from made explicit.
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
            outln!("✓ Created {} — {}", safe(&issue.number), safe(&issue.title));
            Ok(())
        }
        Err(e) => msg::die(&format!("kaneo create failed: {e}")),
    }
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
        outln!("Authorize thegn in your browser:\n");
        outln!("  URL:  {}", code.verification_uri);
        outln!("  Code: {}", code.user_code);
        if let Some(complete) = &code.verification_uri_complete {
            outln!("\n  (or open directly: {complete})");
        }
        outln!("\nWaiting for approval…");
        let timeout = if code.expires_in > 0 {
            Duration::from_secs(code.expires_in)
        } else {
            Duration::from_secs(15 * 60)
        };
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

/// Persist a freshly-obtained device-flow token WITHOUT putting the raw token in
/// the state DB (THE-66 hard rule: no secret material in the SQLite cache). The
/// raw token is stored in the broker as a `0600` file — chosen over the keyring
/// so the svc-side read path (`kaneo_stored_token` → `expand_env_ref`) can
/// resolve it today, before the svc keyring-capable resolver lands — and only
/// the returned `file:<path>` SecretRef is recorded in `kaneo_auth`.
fn persist_kaneo_token(db: &thegn_core::db::Db, base: &str, token: &str) -> Result<()> {
    persist_kaneo_token_with(db, base, token, crate::secret::store_file)
}

/// [`persist_kaneo_token`] with the broker store injected, so a test can assert
/// the DB row holds a ref (never the raw token) with no keyring/filesystem.
fn persist_kaneo_token_with(
    db: &thegn_core::db::Db,
    base: &str,
    token: &str,
    store: impl Fn(&str, &str) -> Result<String>,
) -> Result<()> {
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
    let had = logout_with(&db, &base, crate::secret::forget)?;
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
fn logout_with(db: &thegn_core::db::Db, base: &str, forget: impl Fn(&str)) -> Result<bool> {
    let had = db.get_kaneo_token(base)?.is_some();
    db.delete_kaneo_token(base)?;
    forget(&token_account(base));
    Ok(had)
}

fn status(cfg: &Config, base_url: Option<String>) -> Result<()> {
    let base = resolve_base(cfg, base_url)?;
    outln!("Instance: {base}");
    // Configured either as a literal key, or via the `env:KANEO_API_KEY`
    // placeholder whose variable is actually set.
    let key = &cfg.issues.kaneo.api_key;
    let has_api_key =
        (!key.is_empty() && key != "env:KANEO_API_KEY") || std::env::var("KANEO_API_KEY").is_ok();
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

    use thegn_core::db::Db;
    use thegn_core::store::CacheStore;

    /// THE-66: a device-flow login must NOT write the raw bearer token into the
    /// state DB — it stores the token in the broker and records only the
    /// returned SecretRef. Injects a fake broker store so the assertion needs no
    /// keyring or filesystem.
    #[test]
    fn device_flow_token_is_stored_as_a_ref_never_raw_in_the_db() {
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

    /// Logout must remove the broker's copy of the raw token, not only the DB
    /// ref that points at it.
    #[test]
    fn logout_forgets_the_broker_token_too() {
        let db = Db::open_memory().unwrap();
        let base = "https://kaneo.example";
        db.put_kaneo_token(base, "file:/state/thegn/secrets/kaneo-x.token")
            .unwrap();
        let forgotten = std::cell::RefCell::new(Vec::new());
        let had = logout_with(&db, base, |account| {
            forgotten.borrow_mut().push(account.to_owned());
        })
        .unwrap();
        assert!(had);
        assert!(db.get_kaneo_token(base).unwrap().is_none());
        assert_eq!(*forgotten.borrow(), ["kaneo-https://kaneo.example"]);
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

    /// A broker that echoes the raw value back (a misbehaving store) is refused,
    /// so the raw token can never reach the DB via this path.
    #[test]
    fn a_store_that_echoes_the_raw_token_is_rejected() {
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
