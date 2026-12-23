//! Partitioning (THE-49): scope-key derivation + placeholder expansion.
//!
//! A `scope = "global" | "workspace" | "worktree"` upstream runs one instance
//! per scope key, and `{workspace}`/`{worktree}`/`{repo_root}`/
//! `{worktree_root}`/`{branch}` placeholders in its env/args expand from the connecting shim's worktree
//! context. This is what turns a generic memory MCP server into a per-project
//! memory namespace with no vendor knowledge in thegn.
//!
//! **Partition leakage is a correctness bug, not a degradation**: a connection
//! whose context cannot satisfy a scope (no workspace for a workspace-scoped
//! upstream) or cannot resolve a placeholder has that upstream *withheld* with
//! an inspectable reason — never served a shared instance or launched with a
//! literal `{...}` / an empty expansion.

use super::reconcile::InstanceSpec;
use crate::mcp::config::{McpServerConfig, ProxyScope};
use crate::secretref::{BareAs, SecretRef};
use std::collections::BTreeMap;

/// The connecting shim's worktree identity, resolved from its cwd by the host.
/// Any field may be absent (a shim started outside a registered worktree).
///
/// `workspace` and `worktree` are display *names* (directory basenames) used
/// only for placeholder expansion: two repos at `/a/acme` and `/b/acme`, or
/// worktrees named `main` in two repos, share a name. Partition keys are
/// therefore derived from the absolute identities `repo_common_dir` and
/// `worktree_root`, never from the names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeContext {
    /// Repo display name (`{workspace}`).
    pub workspace: Option<String>,
    /// Worktree display name (`{worktree}`).
    pub worktree: Option<String>,
    /// The primary checkout (`{repo_root}`).
    pub repo_root: Option<String>,
    /// The current branch (`{branch}`).
    pub branch: Option<String>,
    /// Absolute git common dir: the workspace's partition identity.
    pub repo_common_dir: Option<String>,
    /// Absolute toplevel of the connecting worktree (`{worktree_root}`): the
    /// worktree's partition identity.
    pub worktree_root: Option<String>,
}

impl WorktreeContext {
    /// The value for a placeholder token (`workspace`, `worktree`, …), or `None`
    /// if this context cannot supply it (⇒ the upstream is withheld).
    fn value(&self, token: &str) -> Option<&str> {
        match token {
            "workspace" => self.workspace.as_deref(),
            "worktree" => self.worktree.as_deref(),
            "repo_root" => self.repo_root.as_deref(),
            "worktree_root" => self.worktree_root.as_deref(),
            "branch" => self.branch.as_deref(),
            _ => None,
        }
    }
}

/// Why an upstream is withheld from a connection — surfaced verbatim in
/// `mcp_proxy.status` and as the reason its tools are absent from `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Withheld {
    pub reason: String,
}

impl Withheld {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for Withheld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Derive the partition key for an upstream at `scope` given a connection
/// context. `global` is always `"global"`; the scoped kinds key on the
/// absolute identity (`repo_common_dir` / `worktree_root`) — never the
/// basename, which collides across repos — or the upstream is withheld.
pub fn partition_key(scope: ProxyScope, ctx: &WorktreeContext) -> Result<String, Withheld> {
    match scope {
        ProxyScope::Global => Ok("global".to_string()),
        ProxyScope::Workspace => match &ctx.repo_common_dir {
            Some(w) => Ok(format!("workspace:{w}")),
            None => Err(Withheld::new(
                "workspace-scoped upstream withheld: this connection is outside any \
                 registered workspace (no {workspace} context)",
            )),
        },
        ProxyScope::Worktree => match &ctx.worktree_root {
            Some(w) => Ok(format!("worktree:{w}")),
            None => Err(Withheld::new(
                "worktree-scoped upstream withheld: this connection is outside any \
                 registered worktree (no absolute {worktree_root} context; \
                 {worktree} is only a display name)",
            )),
        },
    }
}

/// Expand `{workspace}`/`{worktree}`/`{repo_root}`/`{worktree_root}`/`{branch}`
/// in `template`.
///
/// - A recognised placeholder the context can supply is substituted.
/// - A recognised placeholder the context cannot supply ⇒ `Withheld` (never an
///   empty expansion).
/// - An unrecognised `{token}` ⇒ `Withheld` (never a literal brace reaching the
///   upstream — a config typo must not silently launch a mis-templated server).
/// - A literal `{{`/`}}` escapes to a single brace.
pub fn expand_placeholders(template: &str, ctx: &WorktreeContext) -> Result<String, Withheld> {
    expand(template, ctx).map_err(|e| {
        Withheld::new(match e {
            ExpandError::Unterminated => format!("unterminated placeholder in {template:?}"),
            ExpandError::Unbalanced => {
                format!("unbalanced }} in {template:?} (use }}}} for a literal brace)")
            }
            ExpandError::NoValue(token) => format!(
                "placeholder {{{token}}} has no value in this connection's \
                 context — upstream withheld rather than launched empty"
            ),
            ExpandError::Unknown(token) => format!(
                "unknown placeholder {{{token}}} (known: {{workspace}}, \
                 {{worktree}}, {{repo_root}}, {{worktree_root}}, {{branch}})"
            ),
        })
    })
}

/// Why a template failed to expand. Carries the offending token so
/// `expand_placeholders` can name it, while `expand_spec` reports only the
/// content-free category (its diagnostics must not disclose contents).
enum ExpandError<'a> {
    Unterminated,
    Unbalanced,
    NoValue(&'a str),
    Unknown(&'a str),
}

impl ExpandError<'_> {
    /// A content-free description of the failure kind.
    fn category(&self) -> &'static str {
        match self {
            ExpandError::Unterminated | ExpandError::Unbalanced => "unbalanced braces",
            ExpandError::NoValue(_) => "a placeholder with no value in this connection's context",
            ExpandError::Unknown(_) => "an unknown placeholder",
        }
    }
}

fn expand<'a>(template: &'a str, ctx: &WorktreeContext) -> Result<String, ExpandError<'a>> {
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' if bytes.get(i + 1) == Some(&b'{') => {
                out.push('{');
                i += 2;
            }
            b'}' if bytes.get(i + 1) == Some(&b'}') => {
                out.push('}');
                i += 2;
            }
            b'{' => {
                let Some(end) = template[i + 1..].find('}') else {
                    return Err(ExpandError::Unterminated);
                };
                let token = &template[i + 1..i + 1 + end];
                match ctx.value(token) {
                    Some(v) => out.push_str(v),
                    None if is_known_placeholder(token) => {
                        return Err(ExpandError::NoValue(token));
                    }
                    None => return Err(ExpandError::Unknown(token)),
                }
                i += 1 + end + 1;
            }
            b'}' => return Err(ExpandError::Unbalanced),
            _ => {
                // Copy one UTF-8 char (bytes[i] is a char boundary here).
                let ch_len = utf8_len(bytes[i]);
                out.push_str(&template[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    Ok(out)
}

/// Whether the host would resolve `value` as an `env:`/`file:`/`keyring:` ref.
fn is_secret_ref(value: &str) -> bool {
    !matches!(
        SecretRef::parse(value, BareAs::Literal),
        SecretRef::Literal(_)
    )
}

fn is_known_placeholder(token: &str) -> bool {
    matches!(
        token,
        "workspace" | "worktree" | "repo_root" | "worktree_root" | "branch"
    )
}

/// UTF-8 lead-byte length (1..=4).
fn utf8_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

/// Resolve a declared server into the concrete [`InstanceSpec`] for one
/// connection: derive the partition key, and expand placeholders in every
/// `args` entry and every `env` **value** (env keys are literal). Returns the
/// [`Withheld`] reason on the first unsatisfiable scope/placeholder.
///
/// Note the env values carried here are still secret *refs* (`env:`/`file:`/
/// `keyring:`), not resolved secrets — placeholder expansion operates on the
/// ref text; the host resolves the ref to a value only at spawn.
pub fn expand_spec(
    name: &str,
    srv: &McpServerConfig,
    ctx: &WorktreeContext,
) -> Result<InstanceSpec, Withheld> {
    let exposure = srv.exposure();
    let key = partition_key(exposure.scope, ctx)?;

    // `args` are appended to `command`, never promoted to the program (same
    // rule as `launch_argv`), so an args-only declaration has nothing to run.
    if srv.command.is_empty() {
        return Err(Withheld::new(format!(
            "upstream `{name}` has no launch command"
        )));
    }

    let mut argv = Vec::with_capacity(srv.command.len() + srv.args.len());
    for a in srv.command.iter().chain(srv.args.iter()) {
        argv.push(expand(a, ctx).map_err(|e| {
            Withheld::new(format!(
                "command argument of upstream `{name}` has a placeholder expansion error: {}",
                e.category()
            ))
        })?);
    }

    let mut env = BTreeMap::new();
    for (k, v) in &srv.env {
        let expanded = expand(v, ctx).map_err(|e| {
            Withheld::new(format!(
                "env `{k}` of upstream `{name}` has a placeholder expansion error: {}",
                e.category()
            ))
        })?;
        // A placeholder value (a directory or branch name) must never turn a
        // literal env value into a secret ref the host would then resolve: a
        // repo cloned into a dir named `keyring:foo` must not hand that secret
        // to an upstream that templated `{workspace}`.
        if !is_secret_ref(v) && is_secret_ref(&expanded) {
            return Err(Withheld::new(format!(
                "env `{k}` of upstream `{name}` expands to a secret reference \
                 from this connection's context — upstream withheld"
            )));
        }
        env.insert(k.clone(), expanded);
    }

    Ok(InstanceSpec {
        upstream: name.to_string(),
        partition_key: key,
        argv,
        env,
        exposure: exposure.tools,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::config::McpProxyExposure;

    fn ctx() -> WorktreeContext {
        WorktreeContext {
            workspace: Some("acme".into()),
            worktree: Some("feature-x".into()),
            repo_root: Some("/repos/acme".into()),
            branch: Some("tg/feature-x".into()),
            repo_common_dir: Some("/repos/acme/.git".into()),
            worktree_root: Some("/repos/acme-wt/feature-x".into()),
        }
    }

    // -- partition_key -------------------------------------------------------

    #[test]
    fn global_scope_shares_one_key() {
        assert_eq!(
            partition_key(ProxyScope::Global, &WorktreeContext::default()).unwrap(),
            "global"
        );
        assert_eq!(partition_key(ProxyScope::Global, &ctx()).unwrap(), "global");
    }

    #[test]
    fn workspace_scope_keys_by_repo_common_dir() {
        assert_eq!(
            partition_key(ProxyScope::Workspace, &ctx()).unwrap(),
            "workspace:/repos/acme/.git"
        );
    }

    #[test]
    fn worktree_scope_keys_by_worktree_root() {
        assert_eq!(
            partition_key(ProxyScope::Worktree, &ctx()).unwrap(),
            "worktree:/repos/acme-wt/feature-x"
        );
    }

    // THE-3403: same-named repos (/a/acme, /b/acme) and same-named worktrees
    // (`main` in two repos) must not share a partition key — a shared key
    // would hand two workspaces one memory instance.
    #[test]
    fn same_named_repos_and_worktrees_get_distinct_keys() {
        let a = WorktreeContext {
            workspace: Some("acme".into()),
            worktree: Some("main".into()),
            repo_root: Some("/a/acme".into()),
            repo_common_dir: Some("/a/acme/.git".into()),
            worktree_root: Some("/a/acme".into()),
            branch: Some("main".into()),
        };
        let b = WorktreeContext {
            workspace: Some("acme".into()),
            worktree: Some("main".into()),
            repo_root: Some("/b/acme".into()),
            repo_common_dir: Some("/b/acme/.git".into()),
            worktree_root: Some("/b/acme".into()),
            branch: Some("main".into()),
        };
        for scope in [ProxyScope::Workspace, ProxyScope::Worktree] {
            assert_ne!(
                partition_key(scope, &a).unwrap(),
                partition_key(scope, &b).unwrap(),
                "{scope:?} key collided across repos with the same names"
            );
        }
    }

    #[test]
    fn scoped_without_absolute_identity_is_withheld() {
        // A bare name is not an identity: without the absolute path the
        // upstream is withheld rather than keyed on a colliding basename.
        let c = WorktreeContext {
            repo_common_dir: None,
            worktree_root: None,
            ..ctx()
        };
        assert!(partition_key(ProxyScope::Workspace, &c).is_err());
        assert!(partition_key(ProxyScope::Worktree, &c).is_err());
    }

    #[test]
    fn scoped_without_context_is_withheld() {
        let empty = WorktreeContext::default();
        let w = partition_key(ProxyScope::Workspace, &empty).unwrap_err();
        assert!(w.reason.contains("workspace-scoped"), "{}", w.reason);
        let w = partition_key(ProxyScope::Worktree, &empty).unwrap_err();
        assert!(w.reason.contains("worktree-scoped"), "{}", w.reason);
    }

    // -- expand_placeholders -------------------------------------------------

    #[test]
    fn expands_each_placeholder() {
        let c = ctx();
        assert_eq!(
            expand_placeholders("mem-{workspace}", &c).unwrap(),
            "mem-acme"
        );
        assert_eq!(
            expand_placeholders("{repo_root}/.mem/{branch}.db", &c).unwrap(),
            "/repos/acme/.mem/tg/feature-x.db"
        );
        assert_eq!(
            expand_placeholders("wt={worktree}", &c).unwrap(),
            "wt=feature-x"
        );
        assert_eq!(
            expand_placeholders("{worktree_root}/src", &c).unwrap(),
            "/repos/acme-wt/feature-x/src"
        );
    }

    #[test]
    fn missing_worktree_root_is_withheld() {
        let c = WorktreeContext {
            worktree_root: None,
            ..ctx()
        };
        let w = expand_placeholders("{worktree_root}", &c).unwrap_err();
        assert!(w.reason.contains("{worktree_root}"), "{}", w.reason);
        assert!(w.reason.contains("withheld"), "{}", w.reason);
    }

    #[test]
    fn no_placeholders_is_identity() {
        assert_eq!(
            expand_placeholders("plain-value", &ctx()).unwrap(),
            "plain-value"
        );
    }

    #[test]
    fn worktree_root_placeholder_expands_to_absolute_root() {
        assert_eq!(
            expand_placeholders("{worktree_root}", &ctx()).unwrap(),
            "/repos/acme-wt/feature-x"
        );
    }

    #[test]
    fn missing_context_value_is_withheld_never_empty() {
        let c = WorktreeContext {
            workspace: None,
            ..ctx()
        };
        let w = expand_placeholders("mem-{workspace}", &c).unwrap_err();
        assert!(w.reason.contains("{workspace}"), "{}", w.reason);
        assert!(w.reason.contains("withheld"), "{}", w.reason);
    }

    #[test]
    fn unknown_placeholder_is_withheld_never_literal() {
        let w = expand_placeholders("x-{bogus}", &ctx()).unwrap_err();
        assert!(w.reason.contains("unknown placeholder"), "{}", w.reason);
        assert!(w.reason.contains("{bogus}"), "{}", w.reason);
    }

    #[test]
    fn escaped_braces_are_literal() {
        assert_eq!(
            expand_placeholders("literal {{workspace}} kept", &ctx()).unwrap(),
            "literal {workspace} kept"
        );
        assert_eq!(expand_placeholders("{{}}", &ctx()).unwrap(), "{}");
    }

    #[test]
    fn unterminated_and_unbalanced_braces_are_withheld() {
        assert!(expand_placeholders("open {workspace", &ctx()).is_err());
        assert!(expand_placeholders("stray } here", &ctx()).is_err());
    }

    #[test]
    fn utf8_is_preserved_around_placeholders() {
        let c = ctx();
        assert_eq!(
            expand_placeholders("café-{workspace}-☕", &c).unwrap(),
            "café-acme-☕"
        );
    }

    // -- expand_spec ---------------------------------------------------------

    fn server(scope: ProxyScope) -> McpServerConfig {
        McpServerConfig {
            command: vec!["memory-server".into()],
            args: vec!["--db".into(), "{repo_root}/.mem.db".into()],
            env: {
                let mut m = BTreeMap::new();
                m.insert("NAMESPACE".into(), "{workspace}".into());
                m.insert("KEY".into(), "keyring:mem-token".into());
                m
            },
            proxy: Some(McpProxyExposure {
                tools: vec!["*".into()],
                scope,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn expand_spec_builds_instance_with_expanded_argv_and_env() {
        let spec = expand_spec("mem", &server(ProxyScope::Workspace), &ctx()).unwrap();
        assert_eq!(spec.upstream, "mem");
        assert_eq!(spec.partition_key, "workspace:/repos/acme/.git");
        assert_eq!(spec.argv, ["memory-server", "--db", "/repos/acme/.mem.db"]);
        assert_eq!(spec.env["NAMESPACE"], "acme");
        // Secret refs pass through placeholder expansion untouched (still a ref).
        assert_eq!(spec.env["KEY"], "keyring:mem-token");
        assert_eq!(spec.exposure, ["*"]);
    }

    /// Regression: with an empty `command`, the first `args` entry was
    /// spawned as the upstream program.
    #[test]
    fn expand_spec_withholds_an_args_only_server() {
        let mut srv = server(ProxyScope::Global);
        srv.command.clear();
        let err = expand_spec("mem", &srv, &ctx()).unwrap_err();
        assert!(err.reason.contains("no launch command"), "{}", err.reason);
    }

    #[test]
    fn expand_spec_withholds_on_unsatisfiable_scope() {
        let empty = WorktreeContext::default();
        let err = expand_spec("mem", &server(ProxyScope::Workspace), &empty).unwrap_err();
        assert!(err.reason.contains("workspace-scoped"), "{}", err.reason);
    }

    #[test]
    fn expand_spec_withholds_on_unresolvable_placeholder() {
        let c = WorktreeContext {
            repo_root: None,
            ..ctx()
        };
        // Global scope resolves, but the {repo_root} arg cannot expand.
        let err = expand_spec("mem", &server(ProxyScope::Global), &c).unwrap_err();
        assert!(
            err.reason.contains("placeholder expansion error"),
            "{}",
            err.reason
        );
        assert!(!err.reason.contains("{repo_root}"), "{}", err.reason);
    }

    #[test]
    fn expand_spec_withheld_reason_names_the_failure_category() {
        // A connection outside any repo (normal) must not read the same as a
        // config typo or a stray brace — the category is reported, contents not.
        let no_repo = WorktreeContext {
            repo_root: None,
            ..ctx()
        };
        let err = expand_spec("mem", &server(ProxyScope::Global), &no_repo).unwrap_err();
        assert!(err.reason.contains("command argument"), "{}", err.reason);
        assert!(err.reason.contains("no value"), "{}", err.reason);
        assert!(!err.reason.contains("repo_root"), "{}", err.reason);

        let mut typo = server(ProxyScope::Global);
        typo.args = vec!["{repo_rot}".into()];
        let err = expand_spec("mem", &typo, &ctx()).unwrap_err();
        assert!(err.reason.contains("unknown placeholder"), "{}", err.reason);
        assert!(!err.reason.contains("repo_rot"), "{}", err.reason);

        let mut stray = server(ProxyScope::Global);
        stray.env.insert("NAMESPACE".into(), "ns}".into());
        let err = expand_spec("mem", &stray, &ctx()).unwrap_err();
        assert!(err.reason.contains("env `NAMESPACE`"), "{}", err.reason);
        assert!(err.reason.contains("unbalanced braces"), "{}", err.reason);
    }

    #[test]
    fn expand_spec_withholds_when_context_forges_a_secret_ref() {
        // A repo checked out into a directory named like a secret ref must not
        // turn the literal `NAMESPACE = "{workspace}"` into a keyring lookup.
        for forged in ["keyring:mem-token", "env:AWS_SECRET_ACCESS_KEY", " file:x"] {
            let c = WorktreeContext {
                workspace: Some(forged.into()),
                ..ctx()
            };
            let err = expand_spec("mem", &server(ProxyScope::Workspace), &c).unwrap_err();
            assert!(err.reason.contains("NAMESPACE"), "{}", err.reason);
            assert!(err.reason.contains("secret reference"), "{}", err.reason);
        }
    }

    #[test]
    fn withheld_env_expansion_errors_do_not_disclose_template_or_token() {
        for value in [
            "credential-SYNTHETIC_SECRET{",
            "credential-{SYNTHETIC_SECRET}",
        ] {
            let mut srv = server(ProxyScope::Workspace);
            srv.env.insert("API_TOKEN".into(), value.into());
            let err = expand_spec("mem", &srv, &ctx()).unwrap_err();
            assert!(err.reason.contains("upstream `mem`"), "{}", err.reason);
            assert!(err.reason.contains("env `API_TOKEN`"), "{}", err.reason);
            assert!(
                err.reason.contains("placeholder expansion error"),
                "{}",
                err.reason
            );
            assert!(!err.reason.contains("SYNTHETIC_SECRET"), "{}", err.reason);
            assert!(!err.reason.contains("credential"), "{}", err.reason);
        }
    }

    #[test]
    fn expand_spec_keeps_templated_secret_refs() {
        // A ref the config itself wrote may still template its operand.
        let mut srv = server(ProxyScope::Workspace);
        srv.env
            .insert("TOKEN".into(), "keyring:mem-{workspace}".into());
        let spec = expand_spec("mem", &srv, &ctx()).unwrap();
        assert_eq!(spec.env["TOKEN"], "keyring:mem-acme");
    }

    #[test]
    fn withheld_display_is_the_reason() {
        let w = Withheld::new("nope");
        assert_eq!(w.to_string(), "nope");
    }
}
