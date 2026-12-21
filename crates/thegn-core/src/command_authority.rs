//! One command authority for MCP `run_command` / `start_service` and the stock
//! shell boundary (OpenSpec `add-command-authority`, THE-2336; RFC
//! `agent-execution` "Routing agents through MCP and the native shell").
//!
//! Both front doors normalise their request into the same [`CommandSpec`] and
//! call the same [`admit_command`] / [`admit_service`]; the only thing the
//! source changes is the label on the [`Receipt`]. So admission, lifetime,
//! idempotency key and refusal text are identical either way.
//!
//! Pure: no clock, no I/O, no provider calls. The host supplies the live
//! capability facts ([`Caps`]) and performs the submit; this module decides
//! what is admitted, with which lifetime, and what may happen after an unknown
//! submit result ([`after_unknown_submit`]).

use std::fmt;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Default wall-clock bound of a finite command when the caller gives none.
pub const DEFAULT_DEADLINE_SECS: u64 = 30 * 60;
/// Longest finite command deadline admitted (a bounded long build).
pub const MAX_DEADLINE_SECS: u64 = 6 * 60 * 60;
/// Default service lease when the caller gives no TTL.
pub const DEFAULT_SERVICE_TTL_SECS: u64 = 60 * 60;
/// Longest service lease admitted.
pub const MAX_SERVICE_TTL_SECS: u64 = 8 * 60 * 60;
/// Default window a service has to become ready (a short launch).
pub const DEFAULT_READY_SECS: u64 = 120;
/// Longest readiness window admitted.
pub const MAX_READY_SECS: u64 = 10 * 60;

/// Which front door the request came through. Never affects admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Mcp,
    NativeShell,
    Automation,
}

/// What to run. A shell program is one opaque unit: it is never split on
/// pipes, redirections or `&&`, so same-shell and descriptor semantics hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    Argv(Vec<String>),
    Shell(String),
}

/// A caller's route preference. A hint is a preference, never a requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteHint {
    Local,
    Remote,
}

/// A request, as either front door normalises it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub shape: Shape,
    /// Workspace-relative working directory; empty means the workspace root.
    pub cwd: String,
    pub hint: Option<RouteHint>,
    /// Declared output paths (workspace-relative).
    pub outputs: Vec<String>,
}

/// Live facts the host knows about the selected provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Caps {
    /// A remote snapshot worker is eligible for finite commands.
    pub remote_finite: bool,
    /// The provider can lease a live environment (private endpoint + expiry).
    pub live_leasing: bool,
}

/// Why a request was refused at admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    EmptyCommand,
    BadCwd(String),
    BadOutput(String),
    ZeroDeadline,
    NoPorts,
    InvalidPort(u16),
    /// Explicit unsupported capability (not a silent downgrade).
    Unsupported(&'static str),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::EmptyCommand => f.write_str("command is empty"),
            Refusal::BadCwd(p) => write!(f, "cwd `{p}` must be workspace-relative (no `..`)"),
            Refusal::BadOutput(p) => write!(
                f,
                "output `{p}` must be a workspace-relative path below the root (no `..`)"
            ),
            Refusal::ZeroDeadline => {
                f.write_str("deadline, ready window and lease must be greater than zero")
            }
            Refusal::NoPorts => f.write_str("a service must declare at least one port"),
            Refusal::InvalidPort(port) => {
                write!(f, "service port {port} must be between 1 and 65535")
            }
            Refusal::Unsupported(what) => write!(f, "unsupported capability: {what}"),
        }
    }
}

/// The lifetime a request was admitted with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lifetime {
    /// A finite command: bounded by a deadline, ends at exit.
    Finite { deadline_secs: u64 },
    /// A live service: ready within `ready_secs`, then leased for `ttl_secs`.
    Service { ready_secs: u64, ttl_secs: u64 },
}

/// Where the command will run, and why it is not where the caller hinted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteChoice {
    pub requested: Option<RouteHint>,
    pub actual: RouteHint,
    /// Set when `actual` differs from a hint.
    pub reason: Option<String>,
}

/// The stable receipt returned as soon as admission is durable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Idempotency key: identical specs in one workspace share it, whichever
    /// front door produced them.
    pub key: String,
    pub source: Source,
    pub lifetime: Lifetime,
    pub route: RouteChoice,
}

fn relative_ok(p: &str) -> bool {
    let path = Path::new(p);
    !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// True when `p` has no `Normal` component, i.e. it canonicalises to the
/// workspace root itself.
fn names_workspace_root(p: &str) -> bool {
    !Path::new(p)
        .components()
        .any(|c| matches!(c, Component::Normal(_)))
}

fn validate(spec: &CommandSpec) -> Result<(), Refusal> {
    match &spec.shape {
        Shape::Argv(a) if a.is_empty() || a[0].trim().is_empty() => {
            return Err(Refusal::EmptyCommand);
        }
        Shape::Shell(s) if s.trim().is_empty() => return Err(Refusal::EmptyCommand),
        _ => {}
    }
    if !spec.cwd.is_empty() && !relative_ok(&spec.cwd) {
        return Err(Refusal::BadCwd(spec.cwd.clone()));
    }
    // An output whose canonical form is empty (`""`, `"."`, `"./"`) names the
    // whole workspace root, which is never a declared artifact.
    if let Some(o) = spec
        .outputs
        .iter()
        .find(|o| !relative_ok(o) || names_workspace_root(o))
    {
        return Err(Refusal::BadOutput(o.clone()));
    }
    Ok(())
}

/// The canonical spelling of a workspace-relative path: `.` components, empty
/// segments and trailing `/` are dropped, so `.` is the root (`""`). A path
/// that is not workspace-relative is kept verbatim so it cannot alias an
/// admitted one.
fn normalized_path(p: &str) -> std::borrow::Cow<'_, str> {
    if !relative_ok(p) {
        return std::borrow::Cow::Borrowed(p);
    }
    let parts: Vec<String> = Path::new(p)
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let normalized = parts.join("/");
    if !relative_ok(&normalized) {
        return std::borrow::Cow::Borrowed(p);
    }
    std::borrow::Cow::Owned(normalized)
}

/// Output paths retain trailing `/`, which requires a directory and changes
/// their meaning compared with an output path that may name a regular file.
fn normalized_output_path(p: &str) -> std::borrow::Cow<'_, str> {
    let normalized = normalized_path(p);
    if !relative_ok(p) || !p.ends_with('/') || normalized.is_empty() {
        return normalized;
    }
    let mut output = normalized.into_owned();
    output.push('/');
    if relative_ok(&output) {
        std::borrow::Cow::Owned(output)
    } else {
        std::borrow::Cow::Borrowed(p)
    }
}

/// Hash one length-prefixed field, so adjacent fields can never run together.
fn field(h: &mut Sha256, s: &str) {
    h.update((s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

/// Stable idempotency key over the normalised spec (workspace-relative paths
/// in canonical form), admitted lifetime and service ports. The route hint is a preference, so it is deliberately not
/// part of the key.
#[must_use]
pub fn receipt_key(spec: &CommandSpec, lifetime: Lifetime, ports: &[u16]) -> String {
    let mut h = Sha256::new();
    match lifetime {
        Lifetime::Finite { deadline_secs } => {
            h.update(b"finite");
            h.update(deadline_secs.to_le_bytes());
        }
        Lifetime::Service {
            ready_secs,
            ttl_secs,
        } => {
            h.update(b"service");
            h.update(ready_secs.to_le_bytes());
            h.update(ttl_secs.to_le_bytes());
        }
    }
    match &spec.shape {
        Shape::Argv(a) => {
            h.update(b"argv");
            h.update((a.len() as u64).to_le_bytes());
            for s in a {
                field(&mut h, s);
            }
        }
        Shape::Shell(s) => {
            h.update(b"shell");
            field(&mut h, s);
        }
    }
    field(&mut h, &normalized_path(&spec.cwd));
    h.update((spec.outputs.len() as u64).to_le_bytes());
    for o in &spec.outputs {
        field(&mut h, &normalized_output_path(o));
    }
    let mut normalized_ports = ports.to_vec();
    normalized_ports.sort_unstable();
    normalized_ports.dedup();
    h.update((normalized_ports.len() as u64).to_le_bytes());
    for port in normalized_ports {
        h.update(port.to_le_bytes());
    }
    h.finalize()
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn choose_route(hint: Option<RouteHint>, remote_ok: bool) -> RouteChoice {
    let actual = match hint {
        Some(RouteHint::Remote) if remote_ok => RouteHint::Remote,
        _ => RouteHint::Local,
    };
    let reason = (hint == Some(RouteHint::Remote) && !remote_ok)
        .then(|| "no eligible remote worker; ran locally".to_string());
    RouteChoice {
        requested: hint,
        actual,
        reason,
    }
}

/// Admit a finite command (MCP `run_command` or a stock shell invocation).
pub fn admit_command(
    source: Source,
    spec: &CommandSpec,
    deadline_secs: Option<u64>,
    caps: Caps,
) -> Result<Receipt, Refusal> {
    validate(spec)?;
    if deadline_secs == Some(0) {
        return Err(Refusal::ZeroDeadline);
    }
    let deadline = deadline_secs
        .unwrap_or(DEFAULT_DEADLINE_SECS)
        .min(MAX_DEADLINE_SECS);
    Ok(Receipt {
        key: receipt_key(
            spec,
            Lifetime::Finite {
                deadline_secs: deadline,
            },
            &[],
        ),
        source,
        lifetime: Lifetime::Finite {
            deadline_secs: deadline,
        },
        route: choose_route(spec.hint, caps.remote_finite),
    })
}

/// Admit a live service (MCP `start_service`). Until live VM leasing ships
/// ([`Caps::live_leasing`]) this refuses with an explicit unsupported
/// capability; it never degrades to a bare local spawn.
pub fn admit_service(
    source: Source,
    spec: &CommandSpec,
    ports: &[u16],
    ready_secs: Option<u64>,
    ttl_secs: Option<u64>,
    caps: Caps,
) -> Result<Receipt, Refusal> {
    validate(spec)?;
    if ports.is_empty() {
        return Err(Refusal::NoPorts);
    }
    if let Some(port) = ports.iter().find(|port| **port == 0) {
        return Err(Refusal::InvalidPort(*port));
    }
    // A zero readiness window or lease would expire on admission; refuse it
    // like `admit_command` refuses a zero deadline rather than clamping up.
    if ready_secs == Some(0) || ttl_secs == Some(0) {
        return Err(Refusal::ZeroDeadline);
    }
    if !caps.live_leasing {
        return Err(Refusal::Unsupported(
            "start_service (live environment leasing)",
        ));
    }
    let lifetime = Lifetime::Service {
        ready_secs: ready_secs.unwrap_or(DEFAULT_READY_SECS).min(MAX_READY_SECS),
        ttl_secs: ttl_secs
            .unwrap_or(DEFAULT_SERVICE_TTL_SECS)
            .min(MAX_SERVICE_TTL_SECS),
    };
    Ok(Receipt {
        key: receipt_key(spec, lifetime, ports),
        source,
        lifetime,
        route: RouteChoice {
            requested: spec.hint,
            actual: RouteHint::Remote,
            reason: (spec.hint == Some(RouteHint::Local))
                .then(|| "a live service needs a leased environment".to_string()),
        },
    })
}

/// What a lookup of the original handle found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The provider holds the command under this key: adopt its handle.
    Found(String),
    /// The provider authoritatively has no such command.
    NotFound,
    /// The provider could not answer.
    Unavailable,
}

/// The next step after a submit whose outcome is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Adopt the existing handle; submit nothing.
    Adopt(String),
    /// Safe to try another worker, reusing the same idempotency key.
    Fallback,
    /// Ambiguous: surface for reconciliation; no fallback, no resubmit.
    Hold,
}

/// Decide after a submit returned an unknown result. The caller MUST look up
/// the original handle first ([`Lookup`]); fallback is allowed only when the
/// lookup authoritatively found nothing, so an external effect cannot run twice.
#[must_use]
pub fn after_unknown_submit(lookup: Lookup) -> Next {
    match lookup {
        Lookup::Found(h) => Next::Adopt(h),
        Lookup::NotFound => Next::Fallback,
        Lookup::Unavailable => Next::Hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(s: &str) -> CommandSpec {
        CommandSpec {
            shape: Shape::Shell(s.into()),
            cwd: "app".into(),
            hint: None,
            outputs: vec![],
        }
    }

    #[test]
    fn mcp_and_native_share_key_lifetime_and_route() {
        let spec = shell("cd app && cargo test | tee out");
        let a = admit_command(Source::Mcp, &spec, None, Caps::default()).unwrap();
        let b = admit_command(Source::NativeShell, &spec, None, Caps::default()).unwrap();
        assert_eq!(a.key, b.key);
        assert_eq!(a.lifetime, b.lifetime);
        assert_eq!(a.route, b.route);
        assert_ne!(a.source, b.source);
    }

    #[test]
    fn opaque_pipeline_stays_whole() {
        let a = shell("a | b");
        let b = CommandSpec {
            shape: Shape::Argv(vec!["a".into(), "|".into(), "b".into()]),
            ..shell("")
        };
        let lifetime = Lifetime::Finite {
            deadline_secs: DEFAULT_DEADLINE_SECS,
        };
        assert_ne!(
            receipt_key(&a, lifetime, &[]),
            receipt_key(&b, lifetime, &[])
        );
    }

    #[test]
    fn key_ignores_hint_and_fields_do_not_run_together() {
        let mut hinted = shell("ls");
        hinted.hint = Some(RouteHint::Remote);
        assert_eq!(
            receipt_key(&hinted, Lifetime::Finite { deadline_secs: 30 }, &[]),
            receipt_key(&shell("ls"), Lifetime::Finite { deadline_secs: 30 }, &[])
        );
        // Unprefixed, these two hashed to the same bytes.
        let a = CommandSpec {
            cwd: String::new(),
            ..shell("x\0cwd\0y")
        };
        let b = CommandSpec {
            cwd: "y\0cwd\0".into(),
            ..shell("x")
        };
        let lifetime = Lifetime::Finite { deadline_secs: 30 };
        assert_ne!(
            receipt_key(&a, lifetime, &[]),
            receipt_key(&b, lifetime, &[])
        );
    }

    /// Equivalent spellings of one workspace-relative path are one spec: a
    /// retry that spells the cwd or an output differently must keep the
    /// idempotency key, or the same external effect could run twice.
    #[test]
    fn key_normalises_equivalent_workspace_paths() {
        let lifetime = Lifetime::Finite { deadline_secs: 30 };
        let with = |cwd: &str, outputs: &[&str]| CommandSpec {
            cwd: cwd.into(),
            outputs: outputs.iter().map(|o| (*o).to_string()).collect(),
            ..shell("ls")
        };
        let base = receipt_key(&with("app", &["out/bin"]), lifetime, &[]);
        for (cwd, out) in [
            ("app/", "out/bin"),
            ("./app", "./out/bin"),
            ("app/.", "out//bin"),
        ] {
            assert_eq!(
                receipt_key(&with(cwd, &[out]), lifetime, &[]),
                base,
                "{cwd:?} {out:?}"
            );
        }
        assert_eq!(
            receipt_key(&with(".", &[]), lifetime, &[]),
            receipt_key(&with("", &[]), lifetime, &[])
        );
        assert_ne!(
            receipt_key(&with("app/x", &["out/bin"]), lifetime, &[]),
            base
        );
        assert_ne!(
            receipt_key(&with("app", &["artifact"]), lifetime, &[]),
            receipt_key(&with("app", &["artifact/"]), lifetime, &[])
        );
    }

    #[cfg(windows)]
    #[test]
    fn drive_relative_normalization_keeps_original_output_key_distinct() {
        let lifetime = Lifetime::Finite { deadline_secs: 30 };
        let with_output = |output: &str| CommandSpec {
            outputs: vec![output.into()],
            ..shell("build")
        };
        assert!(relative_ok("./C:artifact"));
        assert!(!relative_ok("C:artifact"));
        assert!(relative_ok("artifact"));
        assert_eq!(normalized_path("./C:artifact"), "./C:artifact");
        assert_ne!(
            receipt_key(&with_output("./C:artifact"), lifetime, &[]),
            receipt_key(&with_output("C:artifact"), lifetime, &[])
        );
        assert_ne!(
            receipt_key(&with_output("./C:artifact"), lifetime, &[]),
            receipt_key(&with_output("artifact"), lifetime, &[])
        );
    }

    #[test]
    fn long_build_is_bounded_and_service_gets_short_launch() {
        let spec = shell("cargo build");
        let r = admit_command(Source::Mcp, &spec, Some(u64::MAX), Caps::default()).unwrap();
        assert_eq!(
            r.lifetime,
            Lifetime::Finite {
                deadline_secs: MAX_DEADLINE_SECS
            }
        );
        let caps = Caps {
            live_leasing: true,
            ..Caps::default()
        };
        let s = admit_service(
            Source::Mcp,
            &shell("npm run dev"),
            &[3000],
            None,
            None,
            caps,
        )
        .unwrap();
        assert_eq!(
            s.lifetime,
            Lifetime::Service {
                ready_secs: DEFAULT_READY_SECS,
                ttl_secs: DEFAULT_SERVICE_TTL_SECS
            }
        );
        assert_ne!(
            s.key,
            receipt_key(
                &shell("npm run dev"),
                Lifetime::Finite {
                    deadline_secs: DEFAULT_DEADLINE_SECS
                },
                &[]
            )
        );
    }

    #[test]
    fn receipt_key_covers_execution_lifetime_and_service_ports() {
        let spec = shell("npm run dev");
        let service = Lifetime::Service {
            ready_secs: DEFAULT_READY_SECS,
            ttl_secs: DEFAULT_SERVICE_TTL_SECS,
        };
        assert_eq!(
            receipt_key(&spec, service, &[3000, 8080]),
            receipt_key(&spec, service, &[8080, 3000, 3000])
        );
        assert_ne!(
            receipt_key(&spec, service, &[3000]),
            receipt_key(&spec, service, &[8080])
        );
        assert_ne!(
            receipt_key(&spec, service, &[3000]),
            receipt_key(
                &spec,
                Lifetime::Service {
                    ready_secs: DEFAULT_READY_SECS,
                    ttl_secs: DEFAULT_SERVICE_TTL_SECS + 1,
                },
                &[3000]
            )
        );
        assert_ne!(
            receipt_key(
                &spec,
                Lifetime::Finite {
                    deadline_secs: DEFAULT_DEADLINE_SECS,
                },
                &[]
            ),
            receipt_key(
                &spec,
                Lifetime::Finite {
                    deadline_secs: DEFAULT_DEADLINE_SECS + 1,
                },
                &[]
            )
        );
    }

    #[test]
    fn start_service_is_unsupported_without_leasing() {
        let e = admit_service(
            Source::Mcp,
            &shell("npm run dev"),
            &[3000],
            None,
            None,
            Caps::default(),
        )
        .unwrap_err();
        assert!(matches!(e, Refusal::Unsupported(_)));
        assert!(e.to_string().starts_with("unsupported capability"));
    }

    #[test]
    fn route_hint_is_a_preference() {
        let mut spec = shell("cargo test");
        spec.hint = Some(RouteHint::Remote);
        let r = admit_command(Source::Mcp, &spec, None, Caps::default()).unwrap();
        assert_eq!(r.route.actual, RouteHint::Local);
        assert_eq!(r.route.requested, Some(RouteHint::Remote));
        assert!(r.route.reason.is_some());
        let caps = Caps {
            remote_finite: true,
            ..Caps::default()
        };
        let r = admit_command(Source::Mcp, &spec, None, caps).unwrap();
        assert_eq!(r.route.actual, RouteHint::Remote);
        assert!(r.route.reason.is_none());
    }

    #[test]
    fn invalid_requests_are_refused() {
        let caps = Caps::default();
        assert_eq!(
            admit_command(Source::Mcp, &shell("  "), None, caps),
            Err(Refusal::EmptyCommand)
        );
        let mut s = shell("ls");
        s.cwd = "../x".into();
        assert!(matches!(
            admit_command(Source::Mcp, &s, None, caps),
            Err(Refusal::BadCwd(_))
        ));
        s.cwd = "/etc".into();
        assert!(matches!(
            admit_command(Source::Mcp, &s, None, caps),
            Err(Refusal::BadCwd(_))
        ));
        let mut s = shell("ls");
        s.outputs = vec!["../o".into()];
        assert!(matches!(
            admit_command(Source::Mcp, &s, None, caps),
            Err(Refusal::BadOutput(_))
        ));
        assert_eq!(
            admit_command(Source::Mcp, &shell("ls"), Some(0), caps),
            Err(Refusal::ZeroDeadline)
        );
        let live = Caps {
            live_leasing: true,
            ..caps
        };
        assert_eq!(
            admit_service(Source::Mcp, &shell("x"), &[], None, None, live),
            Err(Refusal::NoPorts)
        );
        assert_eq!(
            admit_service(Source::Mcp, &shell("x"), &[0], None, None, live),
            Err(Refusal::InvalidPort(0))
        );
    }

    #[test]
    fn zero_service_ready_window_or_ttl_is_refused_not_clamped() {
        let live = Caps {
            live_leasing: true,
            ..Caps::default()
        };
        for (ready, ttl) in [(Some(0), None), (None, Some(0)), (Some(0), Some(0))] {
            assert_eq!(
                admit_service(Source::Mcp, &shell("x"), &[8080], ready, ttl, live),
                Err(Refusal::ZeroDeadline),
                "ready={ready:?} ttl={ttl:?}"
            );
        }
        let r = admit_service(Source::Mcp, &shell("x"), &[8080], Some(1), Some(1), live).unwrap();
        assert_eq!(
            r.lifetime,
            Lifetime::Service {
                ready_secs: 1,
                ttl_secs: 1
            }
        );
    }

    #[test]
    fn output_naming_the_workspace_root_is_refused() {
        for root in ["", ".", "./", "./."] {
            let mut s = shell("ls");
            s.outputs = vec![root.into()];
            assert_eq!(
                admit_command(Source::Mcp, &s, None, Caps::default()),
                Err(Refusal::BadOutput(root.into())),
                "{root:?}"
            );
        }
        let mut s = shell("ls");
        s.outputs = vec!["./target/out".into(), "dist".into()];
        assert!(admit_command(Source::Mcp, &s, None, Caps::default()).is_ok());
    }

    #[test]
    fn unknown_submit_looks_up_before_fallback() {
        assert_eq!(
            after_unknown_submit(Lookup::Found("h1".into())),
            Next::Adopt("h1".into())
        );
        assert_eq!(after_unknown_submit(Lookup::NotFound), Next::Fallback);
        // An unanswered lookup must never allow a second external effect.
        assert_eq!(after_unknown_submit(Lookup::Unavailable), Next::Hold);
    }
}
