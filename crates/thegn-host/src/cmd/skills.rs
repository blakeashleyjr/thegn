//! `thegn skills` — inspect and seed the embedded/configured skill registry.

use anyhow::Result;
use clap::Subcommand;
use serde::Serialize;
use thegn_core::config::Config;
use thegn_core::pipeline_report::display_cell;
use thegn_core::skills::{SeedPhase, SkillSource, validate_name};

#[derive(Subcommand, Clone)]
pub enum Action {
    /// List skill metadata in deterministic name order.
    List {
        /// Emit one JSON object with `skills` and `diagnostics`.
        #[arg(long)]
        json: bool,
    },
    /// Print one canonical skill document without writing anything.
    Show {
        /// Skill package name.
        name: String,
        /// Emit metadata and document as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Seed all configured harnesses into one worktree.
    Seed {
        /// Target worktree (default: current worktree resolution).
        #[arg(long)]
        worktree: Option<String>,
        /// Emit one JSON report.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct ShowOutput {
    skill: thegn_svc::control::SkillInfo,
    document: String,
    diagnostics: Vec<String>,
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::List { json } => list(cfg, json),
        Action::Show { name, json } => show(cfg, &name, json),
        Action::Seed { worktree, json } => seed(cfg, worktree, json),
    }
}

fn list(cfg: &Config, json: bool) -> Result<()> {
    let loaded = crate::skill_seed::load_registry(cfg);
    let output = thegn_svc::control::SkillsList {
        skills: loaded
            .registry
            .iter()
            .map(|(_, skill)| crate::skill_seed::metadata(skill))
            .collect(),
        diagnostics: loaded.diagnostics,
    };
    if json {
        return super::emit_json(&output);
    }
    thegn_core::outln!(
        "{:<18} {:<12} {:<20} {:<24} {:<9} DESCRIPTION",
        "NAME",
        "GATE",
        "HARNESSES",
        "WHEN",
        "SOURCE"
    );
    for skill in &output.skills {
        thegn_core::outln!("{}", list_line(skill));
    }
    print_diagnostics(&output.diagnostics);
    Ok(())
}

fn list_line(skill: &thegn_svc::control::SkillInfo) -> String {
    let source = match skill.source {
        SkillSource::Embedded { .. } => "embedded",
        SkillSource::User { .. } => "user",
    };
    format!(
        "{:<18} {:<12} {:<20} {:<24} {:<9} {}",
        display_cell(&skill.name),
        display_cell(&skill.gate),
        display_cell(&skill.harnesses.join(",")),
        display_cell(&skill.when.join(",")),
        source,
        display_cell(&skill.description)
    )
}

fn stdout_is_terminal() -> bool {
    std::io::IsTerminal::is_terminal(&std::io::stdout())
}

/// Sanitize a skill document only for an interactive terminal. Redirected
/// output (for example `thegn skills show demo > SKILL.md`) stays byte-identical
/// to the canonical document that `document_hash` hashes.
fn document_text(document: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    if terminal {
        thegn_core::terminal_text::log_text(document)
    } else {
        std::borrow::Cow::Borrowed(document)
    }
}

fn show(cfg: &Config, name: &str, json: bool) -> Result<()> {
    validate_name(name).map_err(|error| anyhow::anyhow!(error))?;
    let loaded = crate::skill_seed::load_registry(cfg);
    let skill = loaded
        .registry
        .get(name)
        .ok_or_else(|| anyhow::Error::new(super::NotFound(format!("skill not found: {name}"))))?;
    let output = ShowOutput {
        skill: crate::skill_seed::metadata(skill),
        document: crate::skill_seed::shown_document(skill),
        diagnostics: loaded.diagnostics,
    };
    if json {
        return super::emit_json(&output);
    }
    let shown = document_text(&output.document, stdout_is_terminal());
    thegn_core::out!("{}", shown);
    print_diagnostics(&output.diagnostics);
    Ok(())
}

fn seed(cfg: &Config, worktree: Option<String>, json: bool) -> Result<()> {
    let worktree = super::resolve_worktree(worktree);
    let report = crate::skill_seed::seed(cfg, &worktree, SeedPhase::Explicit)?;
    if json {
        return super::emit_json(&report);
    }
    for row in &report.files {
        thegn_core::outln!("{:<8} {:<22} {}", row.status, row.harness, row.path);
    }
    if report.files.is_empty() {
        thegn_core::outln!("no skill files changed");
    }
    print_diagnostics(&report.diagnostics);
    Ok(())
}

fn print_diagnostics(diagnostics: &[String]) {
    for diagnostic in diagnostics {
        thegn_core::msg::warn(&format!("skills: {diagnostic}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn action_grammar_is_stable() {
        use clap::CommandFactory as _;
        let mut command = crate::Cli::command();
        command.build();
        let skills = command.find_subcommand("skills").unwrap();
        assert!(skills.find_subcommand("list").is_some());
        assert!(skills.find_subcommand("show").is_some());
        assert!(skills.find_subcommand("seed").is_some());
        assert!(crate::Cli::try_parse_from(["thegn", "skills", "show", "mq"]).is_ok());
        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "skills",
                "seed",
                "--worktree",
                "/tmp/w",
                "--json"
            ])
            .is_ok()
        );
    }

    #[test]
    fn embedded_list_metadata_is_deterministic() {
        let loaded = crate::skill_seed::load_registry(&Config::default());
        let names: Vec<&str> = loaded.registry.iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["lead", "mq", "pipeline", "supervise", "thegn"]);
        assert!(loaded.diagnostics.is_empty());
    }

    #[test]
    fn list_output_neutralizes_terminal_controls() {
        let skill = thegn_svc::control::SkillInfo {
            name: "demo".into(),
            description: "safe\u{202e}\x1b[2J".into(),
            harnesses: vec!["claude".into()],
            gate: "always".into(),
            when: vec!["explicit".into()],
            source: SkillSource::user("/tmp/demo/SKILL.md"),
        };
        let row = list_line(&skill);
        assert!(!row.contains('\x1b'), "{row:?}");
        assert!(!row.contains('\u{202e}'), "{row:?}");
        assert!(row.contains('\u{fffd}'), "{row:?}");
    }

    #[test]
    fn show_preserves_canonical_bytes_when_redirected_and_sanitizes_a_terminal() {
        let user = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(user.path().join("demo")).unwrap();
        let body = "body\u{200b}\x1b]52;c;ZXZpbA==\x07\u{202e}\n";
        std::fs::write(
            user.path().join("demo/SKILL.md"),
            format!(
                "---\nname: demo\ndescription: demo skill\nharnesses: codex\ngate: always\nwhen: explicit\n---\n{body}"
            ),
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.skills.user_dirs = vec![user.path().display().to_string()];
        let loaded = crate::skill_seed::load_registry(&cfg);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        let skill = loaded.registry.get("demo").unwrap();
        let canonical = crate::skill_seed::shown_document(skill);
        assert_eq!(canonical, thegn_core::skills::render_document(skill));
        assert!(canonical.contains('\u{200b}'), "{canonical:?}");
        assert!(canonical.contains('\x1b'), "{canonical:?}");

        let redirected = document_text(&canonical, false);
        assert_eq!(&*redirected, canonical.as_str());
        assert!(redirected.contains('\u{200b}'), "{redirected:?}");
        assert!(redirected.contains('\x1b'), "{redirected:?}");

        let terminal = document_text(&canonical, true);
        assert!(!terminal.contains('\x1b'), "{terminal:?}");
        assert!(!terminal.contains('\x07'), "{terminal:?}");
        assert!(!terminal.contains('\u{202e}'), "{terminal:?}");
        assert!(!terminal.contains('\u{200b}'), "{terminal:?}");
        assert!(terminal.contains("body"), "{terminal:?}");
    }
}
