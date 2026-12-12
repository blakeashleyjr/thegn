//! The embedded help content: every authored page under `docs/help/`,
//! compiled into the binary, plus the two runtime-generated pages
//! (keybindings, config reference). `build_registry` is the one place a
//! help registry comes from — the overlay, the panel tab, and the ratchet
//! test all see the same page set.

use thegn_core::help::{HelpRegistry, ValidationError};

/// Every authored page. Adding a file here (and under `docs/help/`) is how
/// a feature gets documentation; the ratchet test enforces coverage.
pub const SOURCES: &[&str] = &[
    include_str!("../../../../docs/help/index.md"),
    include_str!("../../../../docs/help/getting-started.md"),
    include_str!("../../../../docs/help/onboarding.md"),
    include_str!("../../../../docs/help/workspaces-and-worktrees.md"),
    include_str!("../../../../docs/help/sidebar.md"),
    include_str!("../../../../docs/help/terminal-and-panes.md"),
    include_str!("../../../../docs/help/copy-and-select.md"),
    include_str!("../../../../docs/help/panel.md"),
    include_str!("../../../../docs/help/drawer-and-corner.md"),
    include_str!("../../../../docs/help/bars.md"),
    include_str!("../../../../docs/help/system-monitor.md"),
    include_str!("../../../../docs/help/ai-usage.md"),
    include_str!("../../../../docs/help/calendar.md"),
    include_str!("../../../../docs/help/command-palette.md"),
    include_str!("../../../../docs/help/quick-reference.md"),
    include_str!("../../../../docs/help/search.md"),
    include_str!("../../../../docs/help/search-replace.md"),
    include_str!("../../../../docs/help/git-and-diffs.md"),
    include_str!("../../../../docs/help/share-and-forward.md"),
    include_str!("../../../../docs/help/media.md"),
    include_str!("../../../../docs/help/voice.md"),
    include_str!("../../../../docs/help/daemon-and-sessions.md"),
    include_str!("../../../../docs/help/privacy.md"),
    include_str!("../../../../docs/help/mobile-access.md"),
    include_str!("../../../../docs/help/release-channels.md"),
    include_str!("../../../../docs/help/two-instances.md"),
    include_str!("../../../../docs/help/debugging.md"),
    include_str!("../../../../docs/help/upgrading-and-uninstalling.md"),
    include_str!("../../../../docs/help/wsl2.md"),
    include_str!("../../../../docs/help/cli.md"),
    include_str!("../../../../docs/help/theming.md"),
    include_str!("../../../../docs/help/workflows.md"),
    include_str!("../../../../docs/help/lead.md"),
    include_str!("../../../../docs/help/inbox.md"),
    include_str!("../../../../docs/help/troubleshooting.md"),
    include_str!("../../../../docs/help/review-a-pr.md"),
    include_str!("../../../../docs/help/merge-queue.md"),
    include_str!("../../../../docs/help/pipeline-board.md"),
    include_str!("../../../../docs/help/pr-queue.md"),
    include_str!("../../../../docs/help/projects.md"),
    include_str!("../../../../docs/help/comparison.md"),
    include_str!("../../../../docs/help/sandboxing.md"),
    include_str!("../../../../docs/help/sandbox-backends.md"),
    include_str!("../../../../docs/help/sandbox-devcontainers.md"),
    include_str!("../../../../docs/help/sandbox-resources.md"),
    include_str!("../../../../docs/help/sandbox-network.md"),
    include_str!("../../../../docs/help/environments.md"),
    include_str!("../../../../docs/help/sprites.md"),
    include_str!("../../../../docs/help/remote-offload.md"),
    include_str!("../../../../docs/help/sandbox-profiles.md"),
    include_str!("../../../../docs/help/sandbox-security-model.md"),
    include_str!("../../../../docs/help/vercel-sandbox.md"),
    include_str!("../../../../docs/help/plugins.md"),
    include_str!("../../../../docs/help/plugin-sandboxing.md"),
    include_str!("../../../../docs/help/configuration.md"),
    include_str!("../../../../docs/help/skills.md"),
    include_str!("../../../../docs/help/agent-integrations.md"),
    include_str!("../../../../docs/help/notifications.md"),
    include_str!("../../../../docs/help/known-limitations.md"),
    include_str!("../../../../docs/help/automations.md"),
    include_str!("../../../../docs/help/terminal-compatibility.md"),
    include_str!("../../../../docs/help/best-practices.md"),
    include_str!("../../../../docs/help/acknowledgments.md"),
    include_str!("../../../../docs/help/help.md"),
];

/// The example config the config-reference page is generated from (the same
/// bytes `thegn config example` prints).
const EXAMPLE_CONFIG: &str = include_str!("../../../../config/config.toml.example");

/// Build the full registry for `cfg`: authored pages + the generated
/// keybindings and config-reference pages. Total — validation errors are
/// returned, not thrown; in CI the ratchet test asserts the list is empty.
pub fn build_registry(cfg: &thegn_core::config::Config) -> (HelpRegistry, Vec<ValidationError>) {
    let mut sources: Vec<String> = SOURCES
        .iter()
        .map(|s| super::gen_pages::expand_keys_directives(s))
        .collect();
    sources.push(super::gen_pages::keybindings_page(cfg));
    let config_example = if crate::channel_state::current() == thegn_core::channel::Channel::Stable {
        stable_config_example()
    } else {
        EXAMPLE_CONFIG.to_string()
    };
    sources.push(thegn_core::help::config_ref::page(&config_example));
    let refs: Vec<&str> = sources.iter().map(String::as_str).collect();
    let vocab = super::context::vocabulary();
    let vocab_refs: Vec<&str> = vocab.iter().map(String::as_str).collect();
    HelpRegistry::build(&refs, &vocab_refs)
}

/// Remove Observe-only instructions from the stable generated config reference.
/// The shipped example remains complete so dev users retain the full reference.
fn stable_config_example() -> String {
    let mut out = String::new();
    let mut skipping_observe_section = false;
    // While skipping, the contiguous comment block seen since the last blank
    // or key line: it may be the preamble of the table that ends the skip.
    let mut pending_comments: Vec<&str> = Vec::new();
    for line in EXAMPLE_CONFIG.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let is_observe_table = trimmed == "[observe]" || trimmed.starts_with("[observe.");
            if skipping_observe_section && !is_observe_table {
                skipping_observe_section = false;
                // The comments directly above this header are its prose, not
                // Observe's: give them back to the section they document.
                for comment in pending_comments.drain(..) {
                    out.push_str(comment);
                    out.push('\n');
                }
            }
        }
        // The config-reference generator treats the comments directly above a
        // table header as that section's prose. Drop the Observe preamble as
        // well as its table bodies, including nested tables.
        if trimmed.starts_with("# Dev-channel only: the embedded \"Observe\"") {
            skipping_observe_section = true;
        }
        if skipping_observe_section {
            if trimmed.starts_with('#') {
                pending_comments.push(line);
            } else {
                pending_comments.clear();
            }
            continue;
        }
        if trimmed.starts_with("default_tab = \"work\"") {
            out.push_str(
                "default_tab = \"work\" # initial tab (THEGN_APPS_DEFAULT_TAB): \"work\" or \"plugin:<plugin>:<contribution>\"\n",
            );
            continue;
        }
        if trimmed == "tab_order = [\"work\", \"observe\"]" {
            out.push_str("tab_order = [\"work\"]\n");
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `build_registry` with errors logged (debug builds of pages are caught in
/// tests; at runtime a broken page should degrade, never crash).
pub fn registry_logged(cfg: &thegn_core::config::Config) -> HelpRegistry {
    let (reg, errors) = build_registry(cfg);
    for e in &errors {
        tracing::warn!(target: "thegn::help", "help page validation: {e}");
    }
    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_builds_cleanly_from_the_shipped_pages() {
        // The full validation gate lives in help::ratchet_tests; this early
        // copy keeps `pages.rs` edits honest even when the ratchet module is
        // filtered out of a test run.
        let (reg, errors) = build_registry(&thegn_core::config::Config::default());
        assert!(
            errors.is_empty(),
            "shipped help pages must validate: {errors:?}"
        );
        assert!(reg.page("index").is_some());
        assert!(
            reg.page("keybindings").is_some(),
            "generated page registered"
        );
        assert!(
            reg.page("config-reference").is_some(),
            "generated page registered"
        );
    }

    #[test]
    fn the_schema_refusal_help_page_exists() {
        let (reg, errors) = build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "{errors:?}");
        let msg = thegn_core::db::schema_refusal(62, 57, false).expect("refusal");
        assert!(msg.contains("upgrading-and-uninstalling"), "{msg}");
        assert!(
            reg.page("upgrading-and-uninstalling").is_some(),
            "the refusal message names a help page that is not registered"
        );
    }

    #[test]
    fn the_wsl2_install_page_is_registered_and_linked_from_index() {
        let (reg, errors) = build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            reg.page("wsl2").is_some(),
            "the WSL2 install page must be registered"
        );
        let index = SOURCES
            .iter()
            .find(|page| page.contains("\nid: index\n"))
            .expect("index page");
        assert!(
            index.contains("[[wsl2]]"),
            "index must point Windows users at the WSL2 page"
        );
    }

    #[test]
    fn the_sprites_help_page_is_registered_and_cross_linked() {
        let (reg, errors) = build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            reg.page("sprites").is_some(),
            "Sprites help page must be registered"
        );

        let backlinks = reg.backlinks("sprites");
        assert!(
            backlinks.iter().any(|page| page.as_str() == "index"),
            "index must link to Sprites help"
        );
        assert!(
            backlinks.iter().any(|page| page.as_str() == "environments"),
            "environments must link to Sprites help"
        );
    }

    #[test]
    fn plugin_sandboxing_page_is_registered_linked_and_uses_security_model_terms() {
        let (reg, errors) = build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            reg.page("plugin-sandboxing").is_some(),
            "the plugin sandboxing page must be registered"
        );
        let security = SOURCES
            .iter()
            .find(|page| page.contains("\nid: sandbox-security-model\n"))
            .expect("sandbox security model page");
        let plugin_security = SOURCES
            .iter()
            .find(|page| page.contains("\nid: plugin-sandboxing\n"))
            .expect("plugin sandboxing page");
        assert!(
            reg.backlinks("plugin-sandboxing")
                .iter()
                .any(|id| id.as_str() == "plugins")
        );
        assert!(
            reg.backlinks("plugin-sandboxing")
                .iter()
                .any(|id| id.as_str() == "sandbox-security-model")
        );
        assert!(
            reg.backlinks("sandbox-security-model")
                .iter()
                .any(|id| id.as_str() == "plugin-sandboxing")
        );
        for term in ["bwrap", "sandbox-exec", "trusted_native", "containment"] {
            assert!(
                security.contains(term) && plugin_security.contains(term),
                "plugin and shared security pages should use the same {term} terminology"
            );
        }
    }

    #[test]
    fn remote_offload_page_is_registered_and_linked_from_related_help() {
        let (reg, errors) = build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            reg.page("remote-offload").is_some(),
            "the stable remote-offload page must be registered"
        );
        let backlinks = reg.backlinks("remote-offload");
        for id in ["index", "environments", "vercel-sandbox", "troubleshooting"] {
            assert!(
                backlinks.iter().any(|backlink| backlink.as_str() == id),
                "{id} must resolve to a backlink from the remote-offload page"
            );
        }
    }
    /// treefmt runs prettier over `docs/help/`, which pads pipe tables into
    /// aligned columns (`| ---- | ------ |`). That form must still parse as a
    /// table — otherwise a formatting pass would silently turn every table on
    /// every page into paragraph soup.
    /// `docs/help/*.md` and `SOURCES` are the same set: a page dropped into
    /// the directory but never `include_str!`'d here is silently dead (it can't
    /// satisfy a ratchet either, but the failure would be indirect), and a
    /// stale include is a build error anyway. Generated pages (keybindings,
    /// config-reference) are appended at build time and are not on disk.
    #[test]
    fn every_help_page_is_registered() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/help");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".md"))
            .collect();
        on_disk.sort();
        // The include list is the source text of this file: parse the paths.
        let me = include_str!("pages.rs");
        let mut included: Vec<String> = me
            .lines()
            .filter_map(|l| {
                let l = l.trim();
                l.strip_prefix("include_str!(\"../../../../docs/help/")
                    .and_then(|r| r.strip_suffix("\"),"))
                    .map(str::to_string)
            })
            .collect();
        included.sort();
        assert_eq!(
            included.len(),
            SOURCES.len(),
            "include parse drifted from SOURCES"
        );
        assert_eq!(
            on_disk, included,
            "docs/help/ and help::pages::SOURCES disagree — add the include_str! (or delete the file)"
        );
    }

    #[test]
    fn authored_tables_survive_the_formatter() {
        use thegn_core::help::markdown::Block;
        let (reg, _) = build_registry(&thegn_core::config::Config::default());
        let mut with_tables = 0;
        for page in reg.pages() {
            let tables = page
                .blocks
                .iter()
                .filter(|b| matches!(b, Block::Table { .. }))
                .count();
            if tables > 0 {
                with_tables += 1;
            }
            // A page whose body has an aligned delimiter row but no Table
            // block means the parser stopped recognising the formatted shape.
            let looks_tabular = page
                .body
                .lines()
                .any(|l| l.trim_start().starts_with("| --") || l.trim_start().starts_with("| ---"));
            assert_eq!(
                looks_tabular,
                tables > 0,
                "page `{}` has a delimiter row but parsed no table",
                page.meta.id
            );
        }
        assert!(with_tables >= 3, "several pages use tables");
    }

    /// The config-reference page is *generated* from `config.toml.example`, so a
    /// malformed comment block above a `[table]` can silently drop that whole
    /// section from the docs while every other gate stays green. Spot-check the
    /// feature tables that carry a comment-block preamble.
    #[test]
    fn the_generated_config_reference_covers_the_feature_tables() {
        let (reg, _) = build_registry(&thegn_core::config::Config::default());
        let page = reg.page("config-reference").expect("generated page");
        let body = format!("{page:?}");
        for table in ["merge_queue", "pr_queue", "sandbox", "theme"] {
            assert!(
                body.contains(table),
                "config reference lost the [{table}] section"
            );
        }
    }

    #[test]
    fn stable_config_reference_hides_observe_but_dev_reference_keeps_it() {
        let stable = stable_config_example();
        let stable_page = thegn_core::help::config_ref::page(&stable);
        assert!(!stable_page.to_lowercase().contains("observe"));

        let dev_page = thegn_core::help::config_ref::page(EXAMPLE_CONFIG);
        assert!(dev_page.contains("[observe]"));
        assert!(dev_page.contains("Alt+2"));
    }

    /// Skipping `[observe.*]` must stop at the comment block that documents
    /// the next table, not at that table's header: the comments directly above
    /// a header are its prose, so swallowing them strips the following
    /// section's description from the stable config reference.
    #[test]
    fn stable_config_reference_keeps_the_prose_of_the_table_after_observe() {
        // Whatever table follows `[observe.*]` in the example, its preamble
        // must survive in the stable copy exactly as it does in the dev copy.
        let mut in_observe = false;
        let mut preamble: Vec<&str> = Vec::new();
        let mut next_header = None;
        for line in EXAMPLE_CONFIG.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                let observe = t == "[observe]" || t.starts_with("[observe.");
                if in_observe && !observe {
                    next_header = Some(t);
                    break;
                }
                in_observe |= observe;
                preamble.clear();
            } else if t.starts_with('#') {
                preamble.push(line);
            } else {
                preamble.clear();
            }
        }
        let next_header = next_header.expect("a table follows [observe.*] in the example");
        assert!(!preamble.is_empty(), "{next_header} has a comment preamble");
        let stable = stable_config_example();
        let mut expected = preamble.join("\n");
        expected.push('\n');
        expected.push_str(next_header);
        assert!(
            stable.contains(&expected),
            "stable example lost the prose above {next_header}"
        );
        assert!(!stable.to_lowercase().contains("observe"));
        let stable_page = thegn_core::help::config_ref::page(&stable);
        let dev_page = thegn_core::help::config_ref::page(EXAMPLE_CONFIG);
        let prose = preamble[0].trim_start_matches('#').trim();
        assert!(dev_page.contains(prose), "dev page carries {prose:?}");
        assert!(stable_page.contains(prose), "stable page lost {prose:?}");
    }

    #[test]
    fn context_pages_resolve() {
        let (reg, _) = build_registry(&thegn_core::config::Config::default());
        assert_eq!(reg.page_for_context("zone:sidebar"), Some("sidebar"));
        assert_eq!(reg.page_for_context("panel:merge"), Some("merge-queue"));
        // Sections with no dedicated page fall back to the panel overview.
        assert_eq!(reg.page_for_context("panel:telemetry"), Some("panel"));
        // A context nobody claims lands on index, never nowhere. Every
        // vocabulary key is now claimed by a page (the context ratchet
        // enforces that), so the probe is a key *outside* the vocabulary —
        // frontmatter validation makes those permanently unclaimable, which
        // keeps this assertion from rotting as pages grow.
        assert_eq!(reg.page_for_context("panel:not-a-section"), Some("index"));
    }

    #[test]
    fn registry_contains_expanded_panel_key_directives() {
        let (reg, errors) = build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "registry validation: {errors:?}");
        let panel = reg.page("panel").expect("panel page");
        assert!(
            panel.body.contains("Keys: ") && panel.body.contains("`w` export"),
            "logs keys expanded"
        );
        assert!(
            !panel.body.contains("{{keys:"),
            "directives are expanded before registry construction"
        );
    }
}
