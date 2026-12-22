//! Pure policy for configured bottom-drawer occupants.
//!
//! The drawer reuses the existing `[[tools]]` catalog.  This module only
//! selects and describes eligible entries; it does not inspect the filesystem,
//! resolve environment references, probe `PATH`, or launch anything.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde::de::Deserializer;

use crate::config::{Config, NamedCommand, config_enum, config_warn};
use crate::identity::{BytePart, digest_parts, hex_bytes};

config_enum! {
    /// Where a configured drawer tool is reused: per worktree or globally for
    /// the lifetime of the current thegn process.
    pub enum DrawerScope: "drawer scope" {
        Worktree = "worktree",
        Global = "global",
    } default = Worktree;
}

/// Stable ID of the built-in file-manager drawer occupant.
pub const FILES_OCCUPANT_ID: &str = "files";
/// Stable key used for the one process-local global drawer slot.
pub const GLOBAL_SCOPE_KEY: &str = "global";

/// Deserialize an optional drawer scope without turning a malformed value into
/// a valid worktree occupant.  The regular config enum contract is still
/// lenient (warn, never block), but an invalid optional scope means "not an
/// occupant" so the rest of the tool catalog remains usable.
pub(crate) fn deserialize_scope<'de, D>(deserializer: D) -> Result<Option<DrawerScope>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(
        raw.and_then(|value| match DrawerScope::from_str_validated(&value) {
            Ok(scope) => Some(scope),
            Err(error) => {
                config_warn(&error);
                None
            }
        }),
    )
}

/// One effective drawer occupant.  The built-in files entry has `scope = None`;
/// configured entries carry their scope and the launch metadata copied from
/// `NamedCommand`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerOccupant {
    pub id: String,
    pub name: String,
    pub scope: Option<DrawerScope>,
    pub command: String,
    pub drawer_cwd: Option<String>,
    pub env: BTreeMap<String, String>,
}

impl DrawerOccupant {
    fn files() -> Self {
        Self {
            id: FILES_OCCUPANT_ID.to_string(),
            name: "files".to_string(),
            scope: None,
            command: String::new(),
            drawer_cwd: None,
            env: BTreeMap::new(),
        }
    }

    /// Whether this occupant is available in the given scope.
    pub fn available_in(&self, scope: DrawerScope) -> bool {
        self.scope.is_none() || self.scope == Some(scope)
    }
}

/// The ordered, validated view of the drawer catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerPolicy {
    occupants: Vec<DrawerOccupant>,
    warnings: Vec<String>,
}

impl DrawerPolicy {
    /// Build the policy from the existing tools list, preserving its order.
    /// Files is always the first occupant.
    pub fn from_tools(tools: &[NamedCommand]) -> Self {
        let mut policy = Self {
            occupants: vec![DrawerOccupant::files()],
            warnings: Vec::new(),
        };
        let mut ids = std::collections::BTreeSet::new();
        ids.insert(FILES_OCCUPANT_ID.to_string());

        for (index, tool) in tools.iter().enumerate() {
            let Some(scope) = tool.drawer_scope else {
                if tool.drawer_cwd.is_some() {
                    policy.warnings.push(format!(
                        "[[tools]][{index}] {:?}.drawer_cwd requires drawer_scope; ignoring drawer metadata",
                        tool.name.trim()
                    ));
                }
                continue;
            };

            let name = tool.name.trim();
            let command = tool.command.trim();
            if name.is_empty() {
                policy.warnings.push(format!(
                    "[[tools]][{index}].name is required for a drawer occupant; omitting"
                ));
                continue;
            }
            if command.is_empty() {
                policy.warnings.push(format!(
                    "[[tools]][{index}] {name:?}.command is required for a drawer occupant; omitting"
                ));
                continue;
            }
            if let Some(cwd) = &tool.drawer_cwd
                && let Err(error) = validate_drawer_cwd(scope, cwd)
            {
                policy.warnings.push(format!(
                    "[[tools]][{index}] {name:?}.drawer_cwd: {error}; omitting"
                ));
                continue;
            }

            let id = format!("tool:{name}");
            if !ids.insert(id.clone()) {
                policy.warnings.push(format!(
                    "drawer occupant ID {id:?} is duplicated; omitting later entry"
                ));
                continue;
            }
            policy.occupants.push(DrawerOccupant {
                id,
                name: name.to_string(),
                scope: Some(scope),
                command: tool.command.clone(),
                drawer_cwd: tool.drawer_cwd.clone(),
                env: tool.env.clone(),
            });
        }
        policy
    }

    /// Build the policy from a complete config.
    pub fn from_config(cfg: &Config) -> Self {
        Self::from_tools(&cfg.tools)
    }

    pub fn occupants(&self) -> &[DrawerOccupant] {
        &self.occupants
    }

    /// The effective picker/cycle registry for the active worktree.
    ///
    /// Both scope kinds are reachable from the same chrome controls.  The
    /// selected occupant's own scope determines which state slot and pane key
    /// it uses; filtering global entries here would make them impossible to
    /// select while the active scope is a worktree.
    pub fn occupants_for(&self, _scope: DrawerScope) -> Vec<&DrawerOccupant> {
        self.occupants.iter().collect()
    }

    pub fn occupant(&self, id: &str) -> Option<&DrawerOccupant> {
        self.occupants.iter().find(|occupant| occupant.id == id)
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn configured_count(&self) -> usize {
        self.occupants.len().saturating_sub(1)
    }

    pub fn configured_count_for(&self, scope: DrawerScope) -> usize {
        self.occupants
            .iter()
            .filter(|occupant| occupant.scope == Some(scope))
            .count()
    }
}

/// Build the ordered effective registry for `cfg`.
pub fn drawer_policy(cfg: &Config) -> DrawerPolicy {
    DrawerPolicy::from_config(cfg)
}

/// Runtime warnings share the bounded, source-aware config diagnostic cache.
pub(crate) fn warn_policy_issues(cfg: &Config) {
    for warning in drawer_policy(cfg).warnings() {
        config_warn(warning);
    }
}

/// Validate the drawer metadata and return strict `config validate` errors.
/// This is deliberately separate from [`DrawerPolicy::from_config`], whose
/// warn-and-omit behavior is used by normal layered loading.
pub fn validate_drawer_config(cfg: &Config) -> Vec<String> {
    let mut errors = Vec::new();
    for (index, agent) in cfg.agents.iter().enumerate() {
        if agent.drawer_scope.is_some() {
            errors.push(format!(
                "[[agents]][{index}].drawer_scope: drawer metadata is only valid on [[tools]]"
            ));
        }
        if agent.drawer_cwd.is_some() {
            errors.push(format!(
                "[[agents]][{index}].drawer_cwd: drawer metadata is only valid on [[tools]]"
            ));
        }
    }

    let mut seen = std::collections::BTreeSet::new();
    for (index, tool) in cfg.tools.iter().enumerate() {
        let Some(scope) = tool.drawer_scope else {
            if tool.drawer_cwd.is_some() {
                errors.push(format!(
                    "[[tools]][{index}].drawer_cwd: requires drawer_scope"
                ));
            }
            continue;
        };
        let name = tool.name.trim();
        if name.is_empty() {
            errors.push(format!(
                "[[tools]][{index}].name: required for drawer metadata"
            ));
        }
        if tool.command.trim().is_empty() {
            errors.push(format!(
                "[[tools]][{index}].command: required for drawer metadata"
            ));
        }
        if let Some(cwd) = &tool.drawer_cwd
            && let Err(error) = validate_drawer_cwd(scope, cwd)
        {
            errors.push(format!("[[tools]][{index}].drawer_cwd: {error}"));
        }
        let id = format!("tool:{name}");
        if !name.is_empty() && !seen.insert(id.clone()) {
            errors.push(format!(
                "[[tools]][{index}]: drawer occupant ID {id:?} is duplicated"
            ));
        }
    }
    errors
}

/// Remove drawer-only metadata from `[[agents]]` during lenient loading.  The
/// strict path reports it before this normalization; regular loading keeps the
/// agent usable as an ordinary agent.
pub(crate) fn strip_agent_metadata(agents: &mut [NamedCommand]) {
    for agent in agents {
        if agent.drawer_scope.is_some() || agent.drawer_cwd.is_some() {
            config_warn(&format!(
                "[[agents]] {:?}: drawer metadata is only valid on [[tools]]; ignoring it",
                agent.name
            ));
            agent.drawer_scope = None;
            agent.drawer_cwd = None;
        }
    }
}

/// Validate and resolve a scope-relative drawer cwd without touching the
/// filesystem. `home` is explicit so callers can expand `~` off-loop.
pub fn resolve_drawer_cwd(
    scope: DrawerScope,
    cwd: Option<&str>,
    worktree: &Path,
    home: &Path,
) -> Result<PathBuf, String> {
    let cwd = cwd.map(str::trim);
    if let Some(cwd) = cwd {
        validate_drawer_cwd(scope, cwd)?;
    }
    match scope {
        DrawerScope::Worktree => Ok(cwd
            .filter(|cwd| !cwd.is_empty())
            .map_or_else(|| worktree.to_path_buf(), |cwd| worktree.join(cwd))),
        DrawerScope::Global => {
            let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) else {
                return Ok(home.to_path_buf());
            };
            if cwd == "~" {
                Ok(home.to_path_buf())
            } else if let Some(suffix) = home_relative_suffix(cwd) {
                // Recheck the suffix before joining: `Path::join` replaces the
                // base with a rooted or drive-qualified argument.
                validate_home_relative_suffix(suffix)?;
                Ok(if suffix.is_empty() {
                    home.to_path_buf()
                } else {
                    home.join(suffix)
                })
            } else {
                Ok(PathBuf::from(cwd))
            }
        }
    }
}

fn is_drawer_path_separator(ch: char) -> bool {
    ch == '/' || (cfg!(windows) && ch == '\\')
}

/// Return the suffix after a `~` home prefix, trimming repeated separators.
/// Backslashes are ordinary filename characters outside Windows.
fn home_relative_suffix(cwd: &str) -> Option<&str> {
    if cwd == "~" {
        return Some("");
    }
    let rest = cwd.strip_prefix('~')?;
    let first = rest.chars().next()?;
    if !is_drawer_path_separator(first) {
        return None;
    }
    Some(rest[first.len_utf8()..].trim_start_matches(is_drawer_path_separator))
}

fn validate_home_relative_suffix(suffix: &str) -> Result<(), String> {
    let path = Path::new(suffix);
    // A leading root or drive/UNC prefix would make `Path::join` discard the
    // home directory, notably on Windows where both `/` and `\` separate.
    let rooted = path.is_absolute()
        || path.has_root()
        || path
            .components()
            .any(|component| matches!(component, Component::Prefix(_)));
    if rooted {
        return Err(
            "global drawer_cwd home-relative path must not be absolute or drive-qualified".into(),
        );
    }
    Ok(())
}

/// Validate a drawer cwd according to its scope. No filesystem access occurs.
pub fn validate_drawer_cwd(scope: DrawerScope, cwd: &str) -> Result<(), String> {
    let cwd = cwd.trim();
    if cwd.is_empty() {
        return Err("must not be empty when provided".into());
    }
    match scope {
        DrawerScope::Worktree => {
            let path = Path::new(cwd);
            // `is_absolute` alone misses Windows rooted (`\dir`) and
            // drive-relative (`C:dir`) paths, which `Path::join` would let
            // replace the worktree prefix.
            let rooted = path.has_root()
                || path
                    .components()
                    .any(|component| matches!(component, Component::Prefix(_)));
            if path.is_absolute() || rooted || cwd == "~" || cwd.starts_with("~/") {
                return Err("worktree drawer_cwd must be relative to the worktree".into());
            }
            if path
                .components()
                .any(|component| component == Component::ParentDir)
            {
                return Err("worktree drawer_cwd must not escape the worktree".into());
            }
        }
        DrawerScope::Global => {
            if !Path::new(cwd).is_absolute() {
                let suffix = home_relative_suffix(cwd).ok_or_else(|| {
                    "global drawer_cwd must be absolute or start with `~`".to_string()
                })?;
                validate_home_relative_suffix(suffix)?;
            }
        }
    }
    Ok(())
}

/// Return the memory/state key for a drawer scope. Worktree callers provide
/// the already-resolved absolute directory; this function does not canonicalize
/// or otherwise inspect it. The path is lexically normalised (`.`, duplicate
/// and trailing separators removed); symlinks and `..` are not resolved.
pub fn drawer_scope_key(scope: DrawerScope, worktree: &Path) -> String {
    match scope {
        DrawerScope::Worktree => {
            const PREFIX_LIMIT: usize = 40;
            const DIGEST_CHUNK_BYTES: usize = 8 * 1024;

            let normalized: PathBuf = worktree.components().collect();
            let raw_path = normalized.as_os_str().as_encoded_bytes();
            let digest = match digest_parts(b"thegn/drawer-scope", &[BytePart::new(raw_path)]) {
                Ok(digest) => digest,
                Err(_) => {
                    // Keep oversized paths exact and collision-resistant too.
                    // Chain bounded chunks because `digest_parts` intentionally
                    // rejects an identity encoding larger than its input limit.
                    let mut state = digest_parts(b"thegn/drawer-scope/chunked", &[])
                        .expect("the fixed drawer digest domain fits");
                    for chunk in raw_path.chunks(DIGEST_CHUNK_BYTES) {
                        state = digest_parts(
                            b"thegn/drawer-scope/chunk",
                            &[BytePart::new(&state), BytePart::new(chunk)],
                        )
                        .expect("bounded drawer digest chunks fit");
                    }
                    digest_parts(
                        b"thegn/drawer-scope/chunked-final",
                        &[BytePart::new(&state)],
                    )
                    .expect("the fixed drawer digest domain fits")
                }
            };
            let prefix = normalized
                .file_name()
                .map(|name| crate::util::slugify(&name.to_string_lossy()))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "worktree".to_string());
            let prefix = prefix.chars().take(PREFIX_LIMIT).collect::<String>();
            format!("{prefix}--{}", hex_bytes(&digest))
        }
        DrawerScope::Global => GLOBAL_SCOPE_KEY.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, command: &str, scope: Option<DrawerScope>) -> NamedCommand {
        NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: name.into(),
            command: command.into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: BTreeMap::new(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: scope,
            drawer_cwd: None,
        }
    }

    #[test]
    fn files_first_and_tools_keep_config_order() {
        let policy = DrawerPolicy::from_tools(&[
            tool("global", "db", Some(DrawerScope::Global)),
            tool("local", "atac", Some(DrawerScope::Worktree)),
        ]);
        assert_eq!(
            policy
                .occupants()
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["files", "tool:global", "tool:local"]
        );
        assert_eq!(policy.configured_count_for(DrawerScope::Global), 1);
        assert_eq!(policy.configured_count_for(DrawerScope::Worktree), 1);
    }

    #[test]
    fn duplicate_empty_and_blank_commands_are_omitted_with_warnings() {
        let policy = DrawerPolicy::from_tools(&[
            tool("same", "one", Some(DrawerScope::Global)),
            tool(" same ", "two", Some(DrawerScope::Worktree)),
            tool("", "three", Some(DrawerScope::Global)),
            tool("blank", "  ", Some(DrawerScope::Global)),
        ]);
        assert_eq!(policy.occupants().len(), 2);
        assert_eq!(policy.occupants()[1].id, "tool:same");
        assert_eq!(policy.warnings().len(), 3);
    }

    #[test]
    fn scope_and_cwd_policy_is_pure() {
        assert!(validate_drawer_cwd(DrawerScope::Worktree, ".atac").is_ok());
        assert!(validate_drawer_cwd(DrawerScope::Worktree, "/tmp/atac").is_err());
        assert!(validate_drawer_cwd(DrawerScope::Worktree, "../atac").is_err());
        assert!(validate_drawer_cwd(DrawerScope::Global, "~/.db").is_ok());
        assert!(validate_drawer_cwd(DrawerScope::Global, "/tmp/db").is_ok());
        assert!(validate_drawer_cwd(DrawerScope::Global, ".db").is_err());

        let cwd = resolve_drawer_cwd(
            DrawerScope::Worktree,
            Some(".atac"),
            Path::new("/worktree"),
            Path::new("/home/user"),
        )
        .unwrap();
        assert_eq!(cwd, PathBuf::from("/worktree/.atac"));
        let cwd = resolve_drawer_cwd(
            DrawerScope::Global,
            Some("~/.db"),
            Path::new("/worktree"),
            Path::new("/home/user"),
        )
        .unwrap();
        assert_eq!(cwd, PathBuf::from("/home/user/.db"));
    }

    #[test]
    fn global_home_cwd_with_repeated_separators_stays_under_home() {
        let resolve = |cwd: &str| {
            resolve_drawer_cwd(
                DrawerScope::Global,
                Some(cwd),
                Path::new("/worktree"),
                Path::new("/home/user"),
            )
            .unwrap()
        };
        assert_eq!(resolve("~//db"), PathBuf::from("/home/user/db"));
        assert_eq!(resolve("~///etc/x"), PathBuf::from("/home/user/etc/x"));
        assert_eq!(resolve("~/"), PathBuf::from("/home/user"));
        assert_eq!(resolve("~//"), PathBuf::from("/home/user"));
    }

    #[test]
    fn global_home_cwd_rejects_windows_absolute_and_drive_prefixes() {
        if !crate::testenv::require_or_skip("Windows path semantics", cfg!(windows)) {
            return;
        }
        let home = Path::new(r"C:\Users\user");
        for cwd in [
            r"~/D:/tools",
            r"~//D:/tools",
            r"~/\D:/tools",
            r"~//\D:/tools",
            r"~/C:tools",
            r"~\D:tools",
        ] {
            assert!(
                validate_drawer_cwd(DrawerScope::Global, cwd).is_err(),
                "{cwd}"
            );
            assert!(
                resolve_drawer_cwd(
                    DrawerScope::Global,
                    Some(cwd),
                    Path::new(r"C:\worktree"),
                    home,
                )
                .is_err(),
                "{cwd}"
            );
        }
        let resolve = |cwd: &str| {
            resolve_drawer_cwd(
                DrawerScope::Global,
                Some(cwd),
                Path::new(r"C:\worktree"),
                home,
            )
            .unwrap()
        };
        assert_eq!(resolve(r"~//tools"), PathBuf::from(r"C:\Users\user\tools"));
        assert_eq!(resolve(r"~/\tools"), PathBuf::from(r"C:\Users\user\tools"));
        assert_eq!(resolve(r"~//\tools\sub"), PathBuf::from(r"C:\Users\user\tools\sub"));
        assert_eq!(resolve(r"~\tools"), PathBuf::from(r"C:\Users\user\tools"));
        assert_eq!(resolve("~/"), home.to_path_buf());
        assert_eq!(resolve("~//"), home.to_path_buf());
    }

    #[test]
    fn unix_home_cwd_treats_backslashes_as_filename_characters() {
        if !crate::testenv::require_or_skip("Unix path semantics", !cfg!(windows)) {
            return;
        }
        let home = Path::new("/home/user");
        let resolve = |cwd: &str| {
            resolve_drawer_cwd(
                DrawerScope::Global,
                Some(cwd),
                Path::new("/worktree"),
                home,
            )
            .unwrap()
        };
        #[allow(clippy::join_absolute_paths)]
        assert_eq!(resolve(r"~/\tools"), home.join(r"\tools"));
        assert_eq!(resolve(r"~/a\b"), home.join(r"a\b"));
        assert_eq!(resolve(r"~//a\b"), home.join(r"a\b"));
        assert!(validate_drawer_cwd(DrawerScope::Global, r"~\tools").is_err());
    }

    #[test]
    fn worktree_cwd_rejects_windows_rooted_and_drive_relative_paths() {
        if !crate::testenv::require_or_skip("Windows path semantics", cfg!(windows)) {
            return;
        }
        for cwd in [r"\escape", r"C:escape", r"\\server\share\x"] {
            assert!(
                validate_drawer_cwd(DrawerScope::Worktree, cwd).is_err(),
                "{cwd}"
            );
            assert!(
                resolve_drawer_cwd(
                    DrawerScope::Worktree,
                    Some(cwd),
                    Path::new(r"C:\worktree"),
                    Path::new(r"C:\home"),
                )
                .is_err(),
                "{cwd}"
            );
        }
        assert!(validate_drawer_cwd(DrawerScope::Worktree, r"sub\dir").is_ok());
    }

    #[test]
    fn worktree_scope_key_ignores_trailing_and_dot_separators() {
        let key = |p: &str| drawer_scope_key(DrawerScope::Worktree, Path::new(p));
        let base = key("/r/a");
        for spelling in ["/r/a/", "/r/./a", "//r/a"] {
            assert_eq!(base, key(spelling), "{spelling}");
        }
        assert_ne!(base, key("/r/a/b/.."), "normalisation is lexical only");
        assert_ne!(base, key("/r/b"));
        assert!(base.starts_with("a--"));
        assert!(base.len() <= 40 + 2 + 64);
    }

    #[test]
    fn worktree_scope_key_for_root_and_relative_stay_valid() {
        let key = |p: &str| drawer_scope_key(DrawerScope::Worktree, Path::new(p));
        assert!(key("/").starts_with("worktree--"));
        assert_eq!(key("a/./b"), key("a/b"));
    }

    #[test]
    fn worktree_scope_keys_use_exact_path_digest_with_bounded_display_prefix() {
        let paths = [
            "/r/b-c",
            "/r/b_c",
            "/r/B-c",
            "/r/b/c",
            "/r1/repo",
            "/r2/repo",
            "/r/caf\u{e9}",
            "/r/cafe",
        ];
        let keys = paths
            .iter()
            .map(|path| drawer_scope_key(DrawerScope::Worktree, Path::new(path)))
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(keys.len(), paths.len());
        let key = drawer_scope_key(DrawerScope::Worktree, Path::new("/r/repo"));
        assert_eq!(
            key,
            drawer_scope_key(DrawerScope::Worktree, Path::new("/r/repo"))
        );
        assert!(key.len() <= 40 + 2 + 64);
        assert_ne!(key, GLOBAL_SCOPE_KEY);
        assert!(drawer_scope_key(DrawerScope::Worktree, Path::new("/")).starts_with("worktree--"));
        assert_eq!(
            drawer_scope_key(DrawerScope::Global, Path::new("/ignored")),
            GLOBAL_SCOPE_KEY
        );
    }

    #[test]
    fn oversized_worktree_scope_keys_use_chunked_exact_path_digest() {
        let a = PathBuf::from(format!("/{}a", "x".repeat(20_000)));
        let b = PathBuf::from(format!("/{}b", "x".repeat(20_000)));
        let a_key = drawer_scope_key(DrawerScope::Worktree, &a);
        let b_key = drawer_scope_key(DrawerScope::Worktree, &b);
        assert_ne!(a_key, b_key);
        assert!(a_key.contains("--"));
        assert!(a_key.len() <= 40 + 2 + 64);
    }

    #[test]
    fn metadata_defaults_and_invalid_scope_degrade() {
        let cfg: Config = toml::from_str(
            r#"
[[tools]]
name = "legacy"
command = "legacy"

[[tools]]
name = "bad"
command = "bad"
drawer_scope = "not-a-scope"
"#,
        )
        .unwrap();
        assert_eq!(cfg.tools[0].drawer_scope, None);
        assert_eq!(cfg.tools[0].drawer_cwd, None);
        assert_eq!(cfg.tools[1].drawer_scope, None);
        assert_eq!(DrawerPolicy::from_config(&cfg).configured_count(), 0);
    }

    #[test]
    fn strict_validation_reports_agent_and_tool_metadata_errors() {
        let mut cfg = Config::default();
        let mut agent = tool("agent", "agent", Some(DrawerScope::Global));
        agent.drawer_cwd = Some("relative".into());
        cfg.agents = vec![agent];
        let mut bad = tool("bad", "bad", Some(DrawerScope::Global));
        bad.drawer_cwd = Some("relative".into());
        cfg.tools = vec![bad];
        let errors = validate_drawer_config(&cfg);
        assert!(errors.iter().any(|e| e.contains("[[agents]]")));
        assert!(errors.iter().any(|e| e.contains("global drawer_cwd")));
    }

    #[test]
    fn strict_toml_validation_reports_invalid_scope_and_agent_metadata() {
        let invalid = crate::config_validate::validate_str(
            "[[tools]]\nname = 'bad'\ncommand = 'bad'\ndrawer_scope = 'nowhere'\n",
        );
        assert!(
            invalid
                .iter()
                .any(|error| error.contains("tools[0].drawer_scope")),
            "{invalid:?}"
        );

        let agent = crate::config_validate::validate_str(
            "[[agents]]\nname = 'agent'\ncommand = 'agent'\ndrawer_scope = 'global'\n",
        );
        assert!(
            agent
                .iter()
                .any(|error| error.contains("drawer metadata is only valid on [[tools]]")),
            "{agent:?}"
        );
    }
}
