//! Curated `[mcp_servers.<name>]` presets shipped as data (`thegn mcp preset`).
//!
//! THE-49 (a thegn-wide agent memory system) is answered here as a *decision*,
//! not a feature: every credible memory engine already speaks MCP, so memory is
//! a curated preset riding the proxy — thegn contributes the two things only it
//! can, per-workspace/worktree **partitioning** and **credential custody**, and
//! builds/bundles no memory engine of its own. Presets are references, printed
//! for the user to vet before `--write` appends them; thegn never hard-depends
//! on any preset's software.
//!
//! Each preset is a vetted block with a pinned package (an exact version in
//! its fetch-on-run launcher spec, so a later or squatted publish never runs
//! unreviewed), least-privilege
//! `grants`, a default `proxy` exposure, and a note on external requirements.
//! At least one memory preset MUST be fully local (no API key, offline at
//! runtime) — enforced by the `tests::a_local_memory_preset_exists` unit test.

/// One curated preset.
pub struct Preset {
    /// Preset id (also the `[mcp_servers.<id>]` key in its block).
    pub name: &'static str,
    /// Grouping (`memory`, `dev`, …).
    pub category: &'static str,
    /// One-line description.
    pub description: &'static str,
    /// External requirements at runtime — API keys, a container runtime, etc.
    /// **Empty ⇒ fully local, no API key, works offline once installed.**
    pub requires: &'static [&'static str],
    /// The `[mcp_servers.<name>]` TOML block, verbatim.
    pub toml: &'static str,
}

impl Preset {
    /// Whether this preset needs no external credential/runtime (local-first).
    pub fn is_local(&self) -> bool {
        self.requires.is_empty()
    }
}

/// The curated set. Memory presets first (THE-49), at least one fully local.
pub const PRESETS: &[Preset] = &[
    Preset {
        name: "memory-graph",
        category: "memory",
        description: "Local knowledge-graph memory (@modelcontextprotocol/server-memory), \
                      stored per workspace under the repo — no API key, offline once installed.",
        requires: &[],
        toml: r#"# Local knowledge-graph memory, partitioned per workspace.
# Fully local: the graph lives in a JSON file under the repo; no API key.
[mcp_servers.memory-graph]
command = ["npx", "-y", "@modelcontextprotocol/server-memory@2.2.4"]
env = { MEMORY_FILE_PATH = "{repo_root}/.thegn/memory/{workspace}.json" }

[mcp_servers.memory-graph.proxy]
tools = ["*"]
scope = "workspace"      # one memory per workspace ({workspace} in the path)

[[mcp_servers.memory-graph.grants]]
kind  = "npm:install"
scope = "@modelcontextprotocol/*"
"#,
    },
    Preset {
        name: "memory-mem0",
        category: "memory",
        description: "Mem0 long-term memory via the official mem0-mcp-server (Mem0 platform API). \
                      Needs a Mem0 API key — store it with `thegn mcp secret set`.",
        requires: &["MEM0_API_KEY (Mem0 platform) — store it in the keyring"],
        toml: r#"# Mem0 memory server (official `mem0-mcp-server`, pinned). Needs a Mem0
# API key — keep it in the keyring (`thegn mcp secret set mem0-api <key>`),
# NOT in this file. Memories are stored by the Mem0 platform, keyed per
# workspace by the default user id below (a directory name: rename it if two
# repos share one).
[mcp_servers.memory-mem0]
command = ["uvx", "mem0-mcp-server@0.2.1"]
env = { MEM0_API_KEY = "keyring:mem0-api", MEM0_DEFAULT_USER_ID = "thegn-{workspace}" }

[mcp_servers.memory-mem0.proxy]
tools = ["*"]
scope = "workspace"

[[mcp_servers.memory-mem0.grants]]
kind  = "process:exec"
scope = "uvx"
"#,
    },
    Preset {
        name: "filesystem",
        category: "dev",
        description: "Sandboxed filesystem access rooted at the agent's worktree \
                      (@modelcontextprotocol/server-filesystem). Local, no API key.",
        requires: &[],
        toml: r#"# Filesystem tools rooted at the agent's worktree, even when the proxy starts
# from a nested directory. Local; no API key.
# Default-deny keeps writes off unless you list them — start read-only.
[mcp_servers.filesystem]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem@2.5.0", "{worktree_root}"]

[mcp_servers.filesystem.proxy]
tools = ["read_file", "read_multiple_files", "list_directory", "search_files", "directory_tree"]
scope = "worktree"

[[mcp_servers.filesystem.grants]]
kind  = "npm:install"
scope = "@modelcontextprotocol/*"
"#,
    },
];

/// Look a preset up by name.
pub fn find(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::config::McpServerConfig;
    use std::collections::BTreeMap;

    #[derive(serde::Deserialize)]
    struct Doc {
        mcp_servers: BTreeMap<String, McpServerConfig>,
    }

    fn parse(p: &Preset) -> BTreeMap<String, McpServerConfig> {
        toml::from_str::<Doc>(p.toml)
            .unwrap_or_else(|e| panic!("preset `{}` toml invalid: {e}", p.name))
            .mcp_servers
    }

    #[test]
    fn every_preset_parses_with_grants_and_proxy() {
        assert!(!PRESETS.is_empty());
        for p in PRESETS {
            let servers = parse(p);
            // The block declares exactly the server named after the preset.
            let srv = servers.get(p.name).unwrap_or_else(|| {
                panic!(
                    "preset `{}` block must define [mcp_servers.{}]",
                    p.name, p.name
                )
            });
            assert!(
                !srv.grants.is_empty(),
                "preset `{}` must ship least-privilege grants",
                p.name
            );
            // Every preset opts into the proxy (else it is inert data).
            assert!(
                srv.is_proxy_exposed(),
                "preset `{}` must declare a proxy exposure",
                p.name
            );
        }
    }

    #[test]
    fn no_preset_hardcodes_a_secret_value() {
        // Secrets in presets must be refs (keyring:/env:/file:), never literals.
        for p in PRESETS {
            for (name, srv) in parse(p) {
                for (k, v) in &srv.env {
                    if k.to_ascii_uppercase().contains("KEY")
                        || k.to_ascii_uppercase().contains("TOKEN")
                        || k.to_ascii_uppercase().contains("SECRET")
                    {
                        assert!(
                            v.starts_with("keyring:")
                                || v.starts_with("env:")
                                || v.starts_with("file:"),
                            "preset `{}` server `{name}` env `{k}` looks like a literal secret",
                            p.name
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_local_memory_preset_exists() {
        // THE-49 mandate: at least one memory preset is fully local (no API key).
        let local_memory = PRESETS
            .iter()
            .filter(|p| p.category == "memory")
            .any(Preset::is_local);
        assert!(
            local_memory,
            "at least one memory preset must be fully local (no API key)"
        );
    }

    #[test]
    fn filesystem_preset_roots_at_the_worktree_absolute_path() {
        // THE-3403: `{worktree}` is a bare name (relative to the proxy's cwd),
        // which is wrong once the daemon owns upstreams; the root must be the
        // connecting worktree's absolute toplevel.
        use crate::mcp::proxy::partition::{WorktreeContext, expand_spec};
        let servers = parse(find("filesystem").unwrap());
        let ctx = WorktreeContext {
            worktree: Some("feature-x".into()),
            worktree_root: Some("/repos/acme-wt/feature-x".into()),
            ..Default::default()
        };
        let spec = expand_spec("filesystem", &servers["filesystem"], &ctx).unwrap();
        assert_eq!(spec.argv.last().unwrap(), "/repos/acme-wt/feature-x");
    }

    #[test]
    fn no_preset_uses_a_bare_name_placeholder_as_a_path() {
        // `{workspace}` / `{worktree}` expand to directory *names* (basenames),
        // not paths: a launch argument that is nothing but one of them is a
        // relative path resolved against the proxy's cwd, which points nowhere.
        use crate::mcp::proxy::partition::{WorktreeContext, expand_spec};
        let ctx = WorktreeContext {
            workspace: Some("acme".into()),
            worktree: Some("feature-x".into()),
            repo_root: Some("/repos/acme".into()),
            worktree_root: Some("/repos/acme/.worktrees/feature-x".into()),
            branch: Some("tg/feature-x".into()),
            repo_common_dir: Some("/repos/acme/.git".into()),
        };
        for p in PRESETS {
            for (name, srv) in parse(p) {
                let spec = expand_spec(&name, &srv, &ctx)
                    .unwrap_or_else(|w| panic!("preset `{}` withheld: {w}", p.name));
                for arg in &spec.argv {
                    assert!(
                        arg != "acme" && arg != "feature-x",
                        "preset `{}` passes a bare name placeholder as a path argument: {:?}",
                        p.name,
                        spec.argv
                    );
                }
                if p.name == "filesystem" {
                    assert_eq!(
                        spec.argv.last().map(String::as_str),
                        Some("/repos/acme/.worktrees/feature-x"),
                        "filesystem root must be the worktree root, not the shim's nested cwd"
                    );
                }
            }
        }
    }

    /// The package spec a fetch-on-run launcher (`npx`/`uvx`/…) executes: the
    /// first argument after the launcher that is not a flag.
    fn launcher_package(argv: &[String]) -> Option<&str> {
        let bin = argv.first()?.rsplit('/').next()?;
        if !matches!(bin, "npx" | "uvx" | "bunx" | "pnpx") {
            return None;
        }
        argv[1..]
            .iter()
            .map(String::as_str)
            .find(|a| !a.starts_with('-'))
    }

    #[test]
    fn every_fetch_on_run_preset_pins_an_exact_package_version() {
        // A preset is a *vetted* reference: an unpinned `npx -y pkg` / `uvx pkg`
        // runs whatever is published next (or whoever claims the name), with
        // the preset's secrets in its environment.
        for p in PRESETS {
            for (name, srv) in parse(p) {
                let Some(pkg) = launcher_package(&srv.command) else {
                    continue;
                };
                // `@scope/name@1.2.3` / `name@1.2.3`: the version follows the
                // last `@` that is not the scope's leading one.
                let version = pkg
                    .get(1..)
                    .and_then(|rest| rest.rsplit_once('@'))
                    .map(|(_, v)| v);
                assert!(
                    version.is_some_and(|v| !v.is_empty()
                        && v.split('.').all(
                            |part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
                        )),
                    "preset `{}` server `{name}` launches unpinned package `{pkg}`",
                    p.name
                );
            }
        }
    }

    #[test]
    fn mem0_preset_launches_the_registered_official_package() {
        // `uvx mem0-mcp` named a package that does not exist on PyPI: anyone
        // registering that name would run with the preset's API key. The
        // official server is `mem0-mcp-server` (github.com/mem0-ai).
        let servers = parse(find("memory-mem0").unwrap());
        let pkg = launcher_package(&servers["memory-mem0"].command).unwrap();
        let (name, _) = pkg.rsplit_once('@').unwrap();
        assert_eq!(name, "mem0-mcp-server");
    }

    #[test]
    fn find_resolves_and_misses() {
        assert!(find("memory-graph").is_some());
        assert!(find("nope").is_none());
    }
}
