//! Capability grants — a glob-scoped, least-privilege permission model.
//!
//! Borrowed from Zed's extension model: every side-effecting acquisition/launch
//! of a *user-declared* tool (an MCP server, a helper binary) is gated by a
//! capability the user declared for it. A [`Grant`] pairs a [`GrantKind`]
//! (`process:exec`, `download_file`, `npm:install`, `cargo:install`) with a glob
//! **scope** restricting what that capability may touch; [`Grants::allows`]
//! answers whether a concrete [`Action`] is permitted.
//!
//! This is a declarative guardrail at thegn's own boundary — not an OS
//! sandbox (that is the sandbox layer's job) — so it stays pure and unit-tested.
//! First-party tools (the managed pi, the debugger) are implicitly trusted and
//! do not consult grants; grants gate the tools *users* declare.

use serde::{Deserialize, Serialize};

/// The kind of side effect a grant authorizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantKind {
    /// Execute a command (scope matches the command).
    Exec,
    /// Download from a host (scope matches the host).
    Download,
    /// `npm install` a package (scope matches the package).
    NpmInstall,
    /// `cargo install` a crate (scope matches the crate).
    CargoInstall,
}

impl GrantKind {
    /// Every grant kind, in manifest order.
    pub const ALL: [GrantKind; 4] = [
        GrantKind::Exec,
        GrantKind::Download,
        GrantKind::NpmInstall,
        GrantKind::CargoInstall,
    ];

    /// Parse the manifest token (`process:exec`, `download_file`,
    /// `npm:install`, `cargo:install`).
    pub fn parse(s: &str) -> Option<GrantKind> {
        match s {
            "process:exec" => Some(GrantKind::Exec),
            "download_file" => Some(GrantKind::Download),
            "npm:install" => Some(GrantKind::NpmInstall),
            "cargo:install" => Some(GrantKind::CargoInstall),
            _ => None,
        }
    }

    /// The canonical manifest token.
    pub fn token(self) -> &'static str {
        match self {
            GrantKind::Exec => "process:exec",
            GrantKind::Download => "download_file",
            GrantKind::NpmInstall => "npm:install",
            GrantKind::CargoInstall => "cargo:install",
        }
    }
}

/// One declared capability: a kind + a glob scope. Serialized as
/// `{ kind = "npm:install", scope = "@modelcontextprotocol/*" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Grant {
    pub kind: String,
    #[serde(default = "default_scope")]
    pub scope: String,
}

fn default_scope() -> String {
    "**".to_string()
}

/// A concrete side effect to authorize against a [`Grants`] set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action<'a> {
    Exec(&'a str),
    Download(&'a str),
    Npm(&'a str),
    Cargo(&'a str),
}

impl Action<'_> {
    fn kind(&self) -> GrantKind {
        match self {
            Action::Exec(_) => GrantKind::Exec,
            Action::Download(_) => GrantKind::Download,
            Action::Npm(_) => GrantKind::NpmInstall,
            Action::Cargo(_) => GrantKind::CargoInstall,
        }
    }
    fn resource(&self) -> &str {
        match self {
            Action::Exec(r) | Action::Download(r) | Action::Npm(r) | Action::Cargo(r) => r,
        }
    }
}

/// A set of declared grants.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grants(Vec<Grant>);

impl Grants {
    pub fn new(grants: Vec<Grant>) -> Grants {
        Grants(grants)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `action` is permitted: some declared grant has the action's kind
    /// and a scope glob that matches the action's resource.
    pub fn allows(&self, action: &Action) -> bool {
        let want = action.kind();
        self.0.iter().any(|g| {
            GrantKind::parse(&g.kind) == Some(want) && glob_match(&g.scope, action.resource())
        })
    }

    /// The missing-capability message for a refused action.
    pub fn deny_reason(&self, action: &Action) -> String {
        format!(
            "no `{}` grant covers `{}` — declare one under this server's [[..grants]]",
            action.kind().token(),
            action.resource()
        )
    }
}

/// Glob match with `*` (matches any run of chars within one `/`-delimited
/// segment) and `**` (matches any run, crossing `/`). A bare `**` matches
/// everything. Operates on bytes — patterns/resources here are ASCII
/// (package names, hosts, commands), and `/` (0x2f) never appears inside a
/// UTF-8 multibyte sequence, so segment detection is safe.
///
/// Values can come from the network (MCP tool names, tailnet tags), so this
/// is a bottom-up table in O(pattern × value) time and O(value) memory — a
/// backtracking matcher goes exponential on patterns with several wildcards.
/// The literal prefix before the first `*` and the literal suffix after the
/// last `*` are compared directly, so a mismatch at either end never builds
/// the table, and only the wildcard middle reaches it.
pub fn glob_match(pattern: &str, value: &str) -> bool {
    let (p, v) = (pattern.as_bytes(), value.as_bytes());
    let Some(prefix_len) = p.iter().position(|byte| *byte == b'*') else {
        return p == v;
    };
    // `rposition` finds a `*` whenever `position` did.
    let suffix_len = p.len() - 1 - p.iter().rposition(|byte| *byte == b'*').unwrap_or(0);
    // Both ends are literal, so they consume disjoint bytes of the value.
    if v.len() < prefix_len + suffix_len
        || !v.starts_with(&p[..prefix_len])
        || !v.ends_with(&p[p.len() - suffix_len..])
    {
        return false;
    }
    let (p, v) = (
        &p[prefix_len..p.len() - suffix_len],
        &v[prefix_len..v.len() - suffix_len],
    );

    // `row(i)[j]` = whether `p[i..]` matches `v[j..]`. Row `i` reads rows
    // `i + 1` and `i + 2` (`**` consumes two pattern bytes) and itself. The
    // three rows rotate, so the table allocates three rows in total.
    let mut next2 = vec![false; v.len() + 1];
    let mut next1 = vec![false; v.len() + 1];
    let mut cur = vec![false; v.len() + 1];
    next1[v.len()] = true; // empty pattern matches only the empty value
    for i in (0..p.len()).rev() {
        for j in (0..=v.len()).rev() {
            let more = j < v.len();
            cur[j] = if p[i..].starts_with(b"**") {
                // Zero chars, or one more char (any, incl. `/`) then retry.
                next2[j] || (more && cur[j + 1])
            } else if p[i] == b'*' {
                // Zero chars, or one more char that is not `/`, then retry.
                next1[j] || (more && v[j] != b'/' && cur[j + 1])
            } else {
                more && v[j] == p[i] && next1[j + 1]
            };
        }
        // next2 <- next1 <- cur; the old next2 is fully rewritten next row.
        std::mem::swap(&mut next2, &mut next1);
        std::mem::swap(&mut next1, &mut cur);
    }
    next1[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_exact_and_wildcards() {
        assert!(glob_match("bugstalker", "bugstalker"));
        assert!(!glob_match("bugstalker", "other"));
        // `*` within a segment.
        assert!(glob_match("@scope/*", "@scope/server-foo"));
        assert!(!glob_match("@scope/*", "@scope/foo/bar")); // `*` does not cross `/`
        assert!(glob_match("server-*", "server-foo"));
        assert!(!glob_match("server-*", "client-foo"));
        // `**` crosses segments.
        assert!(glob_match("**", "anything/at/all"));
        assert!(glob_match("github.com/**", "github.com/owner/repo"));
        assert!(!glob_match("github.com/**", "gitlab.com/owner/repo"));
        assert!(glob_match("**/server-foo", "a/b/server-foo"));
        // mixed
        assert!(glob_match("@scope/**", "@scope/deep/pkg"));
    }

    #[test]
    fn glob_many_wildcards_against_a_long_hostile_value_is_fast() {
        // A server-advertised tool name is untrusted; a user pattern with a
        // handful of `*`/`**` must not turn a long near-miss into
        // exponential backtracking (the old recursive matcher never returned).
        run_with_timeout(std::time::Duration::from_secs(5), || {
            let value = "a".repeat(4096);
            assert!(!glob_match("*a*a*a*a*a*a*a*a*a*a*a*a*b", &value));
            assert!(!glob_match("**a**a**a**a**a**a**a**a**a**b", &value));
            assert!(glob_match("*a*a*a*a*a*a*a*a*a*a*a*a*", &value));
        });
    }

    #[test]
    fn glob_rejects_exact_and_literal_prefix_mismatches_quickly() {
        run_with_timeout(std::time::Duration::from_secs(5), || {
            let value = "a".repeat(16 * 1024 * 1024);
            assert!(!glob_match("b", &value));
            assert!(!glob_match("expected-prefix/**", &value));
        });
    }

    #[test]
    fn glob_rejects_literal_suffix_mismatches_quickly() {
        // The mirror of the prefix fast path: a pattern ending in a literal
        // must not walk the whole table for a long value that cannot end
        // with it (this took ~9s in the debug test profile before).
        run_with_timeout(std::time::Duration::from_secs(5), || {
            let value = "a".repeat(16 * 1024 * 1024);
            assert!(!glob_match("**/expected-suffix", &value));
            assert!(!glob_match("*expected-suffix", &value));
            assert!(!glob_match("a*a*expected-suffix", &value));
        });
    }

    #[test]
    fn glob_literal_ends_do_not_overlap() {
        // Prefix and suffix are literal, so they cannot share value bytes.
        assert!(!glob_match("ab*ba", "aba"));
        assert!(glob_match("ab*ba", "abba"));
        assert!(glob_match("a*a", "aa"));
        assert!(!glob_match("a*a", "a"));
        assert!(glob_match("a**", "a"));
        assert!(glob_match("**a", "a"));
        assert!(!glob_match("a/*/b", "a/b"));
        assert!(glob_match("a/*/b", "a//b"));
    }

    fn run_with_timeout<T: Send + 'static>(
        timeout: std::time::Duration,
        task: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(std::thread::spawn(move || {
            let result = task();
            drop(sender.send(result));
        }));
        receiver
            .recv_timeout(timeout)
            .unwrap_or_else(|_| panic!("task exceeded {timeout:?}"))
    }

    /// The original recursive definition, kept as the semantic oracle.
    fn reference(p: &[u8], v: &[u8]) -> bool {
        if p.is_empty() {
            return v.is_empty();
        }
        if p.starts_with(b"**") {
            return reference(&p[2..], v) || (!v.is_empty() && reference(p, &v[1..]));
        }
        if p[0] == b'*' {
            return reference(&p[1..], v)
                || (!v.is_empty() && v[0] != b'/' && reference(p, &v[1..]));
        }
        !v.is_empty() && v[0] == p[0] && reference(&p[1..], &v[1..])
    }

    #[test]
    fn glob_table_matches_the_recursive_definition() {
        // Every pattern and value over a small alphabet up to length 4/5.
        fn all(alphabet: &[u8], max: usize) -> Vec<Vec<u8>> {
            let mut out = vec![Vec::new()];
            let mut frontier = vec![Vec::new()];
            for _ in 0..max {
                let mut next = Vec::new();
                for s in &frontier {
                    for &c in alphabet {
                        let mut t = s.clone();
                        t.push(c);
                        next.push(t);
                    }
                }
                out.extend(next.iter().cloned());
                frontier = next;
            }
            out
        }
        let patterns = all(b"*/a", 4);
        let values = all(b"/ab", 5);
        for p in &patterns {
            for v in &values {
                let (ps, vs) = (
                    std::str::from_utf8(p).unwrap(),
                    std::str::from_utf8(v).unwrap(),
                );
                assert_eq!(glob_match(ps, vs), reference(p, v), "{ps:?} vs {vs:?}");
            }
        }
    }

    fn g(kind: &str, scope: &str) -> Grant {
        Grant {
            kind: kind.into(),
            scope: scope.into(),
        }
    }

    #[test]
    fn grant_kind_parse_round_trip() {
        for k in GrantKind::ALL {
            assert_eq!(GrantKind::parse(k.token()), Some(k));
        }
        assert_eq!(GrantKind::parse("bogus"), None);
    }

    #[test]
    fn allows_matches_kind_and_scope() {
        let grants = Grants::new(vec![
            g("npm:install", "@modelcontextprotocol/*"),
            g("cargo:install", "mcp-*"),
        ]);
        // Matching kind + scope.
        assert!(grants.allows(&Action::Npm("@modelcontextprotocol/server-git")));
        assert!(grants.allows(&Action::Cargo("mcp-foo")));
        // Right resource, wrong kind.
        assert!(!grants.allows(&Action::Cargo("@modelcontextprotocol/server-git")));
        // Right kind, scope miss.
        assert!(!grants.allows(&Action::Npm("@evil/pkg")));
        // No download grant at all.
        assert!(!grants.allows(&Action::Download("github.com")));
        // A broad `**` grant covers anything of its kind.
        let broad = Grants::new(vec![g("download_file", "**")]);
        assert!(broad.allows(&Action::Download("example.com/x/y")));
        // Empty grants deny everything; the reason names the capability.
        let none = Grants::default();
        assert!(!none.allows(&Action::Exec("bs")));
        assert!(
            none.deny_reason(&Action::Exec("bs"))
                .contains("process:exec")
        );
    }

    #[test]
    fn admission_revoked_grant_denied() {
        let action = Action::Npm("@modelcontextprotocol/server-git");
        let admitted = Grants::new(vec![g("npm:install", "@modelcontextprotocol/*")]);
        assert!(admitted.allows(&action));

        // A refreshed declaration set with the grant removed no longer admits it.
        let revoked = Grants::default();
        assert!(!revoked.allows(&action));
        assert!(revoked.deny_reason(&action).contains("npm:install"));
    }

    #[test]
    fn grant_deserializes_with_default_scope() {
        let grants: Vec<Grant> = toml::from_str::<std::collections::BTreeMap<String, Vec<Grant>>>(
            "g = [{ kind = \"npm:install\" }]",
        )
        .unwrap()
        .remove("g")
        .unwrap();
        assert_eq!(grants[0].scope, "**"); // omitted scope defaults to broad
    }
}
