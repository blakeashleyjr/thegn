//! The Lead's skill seed (THE-2171): the operating notes a Lead tab's agent
//! reads from its notes dir.

use std::path::Path;

use anyhow::{Context as _, Result};

/// Name of the Lead skill directory under `.claude/skills/`.
const SKILL_NAME: &str = "lead";

/// Seed the Lead skill into `notes_dir/.claude/skills/lead/SKILL.md`.
///
/// Idempotent: the file is only rewritten when its content differs.
#[allow(dead_code, reason = "called by the Lead launch path")]
pub(crate) fn seed(cfg: &thegn_core::config::Config, notes_dir: &Path) -> Result<()> {
    let body = format!("{}{}", embedded_body()?, worker_defaults(cfg));
    let path = notes_dir
        .join(".claude")
        .join("skills")
        .join(SKILL_NAME)
        .join("SKILL.md");
    if already_seeded(&path, body.as_bytes()) {
        return Ok(());
    }
    let rel = Path::new(".claude").join("skills").join(SKILL_NAME);
    let dir = thegn_core::fsperm::ensure_private_dir_beneath(notes_dir, &rel)
        .with_context(|| format!("create {}", notes_dir.join(&rel).display()))?;
    dir.write_owner_only_atomic("SKILL.md", body.as_bytes())
        .with_context(|| format!("seed the Lead skill at {}", path.display()))?;
    Ok(())
}

/// Whether `path` already holds exactly `body` as a regular file.
///
/// The notes dir is writable by the sandboxed Lead, so `SKILL.md` may be a
/// FIFO, a symlink or a huge file planted there. Open it without following a
/// final symlink and without blocking on a FIFO, require a regular file of the
/// expected length, and read at most one byte past it; anything else counts as
/// not seeded and is atomically replaced.
fn already_seeded(path: &Path, body: &[u8]) -> bool {
    use std::io::Read as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return false;
    };
    let expected = body.len() as u64;
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() == expected)
    {
        return false;
    }
    let mut existing = Vec::with_capacity(body.len());
    file.take(expected + 1).read_to_end(&mut existing).is_ok() && existing == body
}

/// The "Worker defaults" section appended to the skill: the resolved `[lead]`
/// `coder`, `reviewer` and `base` (THE-4063). The sandboxed Lead cannot read
/// the config, so this is how it learns them. Empty with no `[lead]`.
fn worker_defaults(cfg: &thegn_core::config::Config) -> String {
    let Some(lead) = &cfg.lead else {
        return String::new();
    };
    let stages = &cfg.pipeline.stages;
    // `{:?}` keeps a configured value on one line.
    let agent = |name: Option<&str>| {
        name.map_or_else(
            || "not configured; ask the human which agent to use".to_string(),
            |name| format!("{name:?}"),
        )
    };
    let base = lead.base.as_deref().map_or_else(
        || "each repository's default branch".to_string(),
        |base| format!("{base:?}"),
    );
    format!(
        "\n## Worker defaults\n\n- coder: {}\n- reviewer: {}\n- base: {base}\n",
        agent(lead.coder_agent(stages)),
        agent(lead.reviewer_agent(stages)),
    )
}

fn embedded_body() -> Result<&'static str> {
    thegn_core::skills::EMBEDDED_MANIFEST
        .iter()
        .find(|e| e.name == SKILL_NAME)
        .map(|e| e.document)
        .context("the embedded registry has no `lead` skill")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(dir: &Path) -> std::path::PathBuf {
        dir.join(".claude/skills/lead/SKILL.md")
    }

    #[test]
    fn seed_writes_once_is_idempotent_and_rewrites_on_change() {
        let _state = crate::testenv::IsolatedState::with_env(&[]);
        let dir = tempfile::tempdir().unwrap();
        let cfg = thegn_core::config::Config::default();
        let path = target(dir.path());

        seed(&cfg, dir.path()).unwrap();
        let first = std::fs::read(&path).unwrap();
        assert_eq!(first, embedded_body().unwrap().as_bytes());
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

        seed(&cfg, dir.path()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);

        std::fs::write(&path, b"stale").unwrap();
        seed(&cfg, dir.path()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), first);
    }

    #[test]
    fn seed_appends_the_resolved_worker_defaults() {
        let _state = crate::testenv::IsolatedState::with_env(&[]);
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = thegn_core::config::Config {
            lead: Some(thegn_core::config_lead::LeadConfig {
                coder: Some("codex".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.pipeline.stages = vec![thegn_core::config_pipeline::PipelineStage {
            name: "review".into(),
            agent: "claude".into(),
            ..Default::default()
        }];
        seed(&cfg, dir.path()).unwrap();
        let text = std::fs::read_to_string(target(dir.path())).unwrap();
        assert!(text.starts_with(embedded_body().unwrap()));
        assert!(
            text.ends_with(
                "- coder: \"codex\"\n- reviewer: \"claude\"\n\
                 - base: each repository's default branch\n"
            ),
            "{text}"
        );
    }

    /// The sandboxed Lead can write its notes dir: a FIFO planted at
    /// `SKILL.md` must not hang the host's next launch, and a symlink (even to
    /// a file holding the exact body) is replaced by a private regular file.
    #[cfg(unix)]
    #[test]
    fn seed_does_not_follow_or_block_on_a_planted_skill_file() {
        let _state = crate::testenv::IsolatedState::with_env(&[]);
        let dir = tempfile::tempdir().unwrap();
        let path = target(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();

        let notes = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = seed(&thegn_core::config::Config::default(), &notes);
            tx.send(result.map_err(|e| format!("{e:#}")))
                .expect("the test is still waiting");
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("seed returns instead of blocking on a FIFO")
            .unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            embedded_body().unwrap().as_bytes()
        );

        let elsewhere = dir.path().join("elsewhere.md");
        std::fs::write(&elsewhere, embedded_body().unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        seed(&thegn_core::config::Config::default(), dir.path()).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(
            meta.file_type().is_file(),
            "a symlinked SKILL.md is replaced, not trusted"
        );
    }
}
