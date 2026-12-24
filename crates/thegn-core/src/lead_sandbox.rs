//! The Lead sandbox policy (THE-2171, THE-2187): Linux runs the Lead agent
//! under bwrap and macOS under Seatbelt, with the whole host read-only, notes
//! dir and harness state as the only writable paths, and daemon socket and run
//! dirs masked so it cannot reach the implicit-admin unix socket. No supported
//! sandbox means no Lead (fail closed):
//! the host launcher never falls back to a host shell.
//!
//! b155 (THE-2221): thegn's own state, data and cache dirs and every agent
//! harness home are masked too ([`state_masks`]); only the notes dir and the
//! Lead's private harness home are re-exposed beneath them (writable), plus
//! the MCP plan's files (read-only). The Lead reads thegn state through its
//! tools, never from disk. The isolated network's socket directory is bound
//! read-only at `/run/thegn-lead` on Linux.
//!
//! The mount plan and Seatbelt renderer are pure and platform-neutral; the
//! host side (`thegn-host` `lead::launch`) resolves paths and probes the
//! platform sandbox.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use crate::migrate_brand::{LEGACY_DIR_NAME, LEGACY_HOME_DIR_NAME};
use crate::seatbelt_sbpl::{Action, Filter, IpHost, Op, Profile, Rule, SbplError, render};

/// Concrete loopback ports and private temporary directory for one Seatbelt
/// Lead launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadSeatbeltNet {
    /// The host proxy's loopback TCP port.
    pub proxy_port: u16,
    /// The daemon's Lead control listener port.
    pub control_port: u16,
    /// Private per-Lead temp directory exported as `TMPDIR`.
    pub temp_dir: PathBuf,
    /// Host-generated private runtime directory that contains `temp_dir`.
    pub runtime_dir: PathBuf,
}

/// Lexical and host-resolved spellings prepared by the launcher for Seatbelt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeadSeatbeltAliases {
    /// `(configured path, canonical path)` pairs. Both are emitted where
    /// Seatbelt can resolve either spelling to the same host object.
    pub paths: Vec<(PathBuf, PathBuf)>,
}

/// Render the macOS Lead policy. Rule order is significant: later path grants
/// re-expose approved files and writable directories after the masks.
pub fn seatbelt_profile(
    plan: &LeadMountPlan,
    net: &LeadSeatbeltNet,
    aliases: &LeadSeatbeltAliases,
    home: Option<&Path>,
    guarded_roots: &[PathBuf],
    deny_login_keychain: bool,
) -> Result<String, SbplError> {
    if net.control_port == 0 {
        return Err(SbplError::BadLiteral("localhost:0".to_owned()));
    }
    if !lexically_clean(&net.temp_dir)
        || net.temp_dir == Path::new("/")
        || !lexically_clean(&net.runtime_dir)
        || net.runtime_dir == Path::new("/")
        || net.temp_dir != net.runtime_dir.join("tmp")
    {
        return Err(SbplError::PathOverlap(format!(
            "{} is not the clean per-launch temp path beneath {}",
            net.temp_dir.display(),
            net.runtime_dir.display()
        )));
    }
    let canonical_paths = |paths: &[PathBuf]| {
        paths
            .iter()
            .flat_map(|path| {
                let resolved = aliases
                    .paths
                    .iter()
                    .find(|(lexical, _)| lexical == path)
                    .map(|(_, canonical)| canonical.clone());
                [Some(path.clone()), resolved]
            })
            .flatten()
            .collect::<Vec<_>>()
    };
    // THE-3390: the temp dir is granted read+write after every mask rule, so
    // it gets the overlap checks `validate_in` applies to writable paths. It
    // may sit strictly beneath a state mask (the host passes
    // `<state>/thegn/lead-net/<id>/tmp`), but must not equal or contain one
    // (`$HOME` contains the `~/.claude` state mask), and must stay disjoint
    // from every control mask and masked file. Lexical and canonical spellings
    // are both checked, since both are emitted.
    let temp_dirs = canonical_paths(std::slice::from_ref(&net.temp_dir));
    if temp_dirs
        .iter()
        .any(|temp| !lexically_clean(temp) || temp == Path::new("/"))
    {
        return Err(SbplError::PathOverlap(
            "the temp directory has an unsafe emitted spelling".to_owned(),
        ));
    }
    if let Some(home) = home {
        let home_paths = canonical_paths(&[home.to_path_buf()]);
        if home_paths.iter().any(|path| !lexically_clean(path))
            || temp_dirs
                .iter()
                .any(|temp| home_paths.iter().any(|path| within(path, temp)))
        {
            return Err(SbplError::PathOverlap(format!(
                "temp directory {} is $HOME or contains it",
                net.temp_dir.display()
            )));
        }
    }
    let guarded_paths = canonical_paths(guarded_roots);
    for root in &guarded_paths {
        if !lexically_clean(root)
            || temp_dirs
                .iter()
                .any(|temp| within(temp, root) || within(root, temp))
        {
            return Err(SbplError::PathOverlap(format!(
                "temp directory {} overlaps guarded path {}",
                net.temp_dir.display(),
                root.display()
            )));
        }
    }
    let control: Vec<PathBuf> = plan
        .masked
        .iter()
        .chain(&plan.masked_files)
        .cloned()
        .collect();
    let trusted_temp_dirs = canonical_paths(std::slice::from_ref(&net.runtime_dir));
    for temp in &temp_dirs {
        if canonical_paths(&control)
            .iter()
            .any(|m| within(temp, m) || within(m, temp))
        {
            return Err(SbplError::PathOverlap(format!(
                "temp directory {} overlaps a control mask",
                temp.display()
            )));
        }
        for state in canonical_paths(&plan.state_masked) {
            if within(temp, &state) || within(&state, temp) {
                let trusted = trusted_temp_dirs.iter().any(|runtime| {
                    is_private_lead_runtime(runtime, &state) && temp == &runtime.join("tmp")
                });
                if !trusted {
                    return Err(SbplError::PathOverlap(format!(
                        "temp directory {} overlaps masked state {} outside its private \
                         runtime directory",
                        temp.display(),
                        state.display()
                    )));
                }
            }
        }
    }
    let literals = |paths: &[PathBuf]| -> Result<Vec<Filter>, SbplError> {
        canonical_paths(paths)
            .iter()
            .map(|path| {
                path.to_str()
                    .map(|path| Filter::Literal(path.to_owned()))
                    .ok_or_else(|| SbplError::NotUtf8(path.display().to_string()))
            })
            .collect()
    };
    let subpaths = |paths: &[PathBuf]| -> Result<Vec<Filter>, SbplError> {
        canonical_paths(paths)
            .iter()
            .map(|path| {
                path.to_str()
                    .map(|path| Filter::Subpath(path.to_owned()))
                    .ok_or_else(|| SbplError::NotUtf8(path.display().to_string()))
            })
            .collect()
    };
    let mut profile = Profile {
        deny_default: false,
        tag: None,
        params: Vec::new(),
        rules: Vec::new(),
    };
    let mut push = |action, ops, filters| {
        profile.rules.push(Rule {
            action,
            ops,
            filters,
            tagged: false,
        });
    };
    push(Action::Allow, vec![Op::Default], Vec::new());
    push(Action::Deny, vec![Op::FileWriteAll], Vec::new());
    let is_keychain = |path: &&PathBuf| path.ends_with("Library/Keychains");
    let keychain_masks = if deny_login_keychain {
        plan.masked
            .iter()
            .filter(is_keychain)
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let masks: Vec<PathBuf> = plan
        .masked
        .iter()
        .filter(|path| !deny_login_keychain || !path.ends_with("Library/Keychains"))
        .chain(&plan.state_masked)
        .cloned()
        .collect();
    let mask_filters = subpaths(&masks)?;
    if !mask_filters.is_empty() {
        push(
            Action::Deny,
            vec![Op::FileReadAll, Op::FileWriteAll],
            mask_filters,
        );
    }
    let masked_file_filters = literals(&plan.masked_files)?;
    if !masked_file_filters.is_empty() {
        push(
            Action::Deny,
            vec![Op::FileReadAll, Op::FileWriteAll],
            masked_file_filters,
        );
    }
    let mut readable = plan.readable.clone();
    readable.extend(
        plan.file_binds
            .iter()
            .map(|(_, destination)| destination.clone()),
    );
    let denied_files = canonical_paths(&plan.masked_files);
    let readable = readable
        .into_iter()
        .filter(|path| {
            !denied_files.iter().any(|denied| {
                path == denied
                    || aliases.paths.iter().any(|(lexical, canonical)| {
                        (lexical == path && canonical == denied)
                            || (canonical == path && lexical == denied)
                    })
            })
        })
        .collect::<Vec<_>>();
    // Readable directories (registered repositories) need a subpath grant so
    // files below the root are accessible. Individual readable files retain
    // literal grants. Reapply any more specific mask inside an approved
    // directory after its grant so the exception cannot punch through it.
    let readable_dirs = readable
        .iter()
        .filter(|path| path.is_dir())
        .cloned()
        .collect::<Vec<_>>();
    let readable_files = readable
        .iter()
        .filter(|path| !path.is_dir())
        .cloned()
        .collect::<Vec<_>>();
    // Directory grants first, then file literals: one rule either way, but a
    // stable order keeps the rendered profile reviewable.
    let mut readable_filters = subpaths(&readable_dirs)?;
    readable_filters.extend(literals(&readable_files)?);
    if !readable_filters.is_empty() {
        push(Action::Allow, vec![Op::FileReadAll], readable_filters);
    }
    let masks_inside_readable = masks
        .iter()
        .filter(|mask| {
            readable_dirs
                .iter()
                .any(|root| mask.starts_with(root) && *mask != root)
        })
        .cloned()
        .collect::<Vec<_>>();
    let masked_files_inside_readable = plan
        .masked_files
        .iter()
        .filter(|file| {
            readable_dirs
                .iter()
                .any(|root| file.starts_with(root) && *file != root)
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut nested_denials = subpaths(&masks_inside_readable)?;
    nested_denials.extend(literals(&masked_files_inside_readable)?);
    if !nested_denials.is_empty() {
        push(
            Action::Deny,
            vec![Op::FileReadAll, Op::FileWriteAll],
            nested_denials,
        );
    }
    let writable_filters = subpaths(&plan.writable)?;
    if !writable_filters.is_empty() {
        push(
            Action::Allow,
            vec![Op::FileReadAll, Op::FileWriteAll],
            writable_filters,
        );
    }
    let fixed_writable = ["/dev/null", "/dev/zero", "/dev/tty", "/dev/fd"]
        .into_iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    push(
        Action::Allow,
        vec![Op::FileWriteAll],
        subpaths(&fixed_writable)?,
    );
    push(
        Action::Allow,
        vec![Op::FileReadAll, Op::FileWriteAll],
        subpaths(std::slice::from_ref(&net.temp_dir))?,
    );
    push(Action::Deny, vec![Op::NetworkAll], Vec::new());
    for port in [net.proxy_port, net.control_port] {
        push(
            Action::Allow,
            vec![Op::NetworkOutbound],
            vec![Filter::RemoteIp(IpHost::Localhost(port))],
        );
    }
    if !keychain_masks.is_empty() {
        push(
            Action::Deny,
            vec![Op::FileReadAll, Op::FileWriteAll],
            subpaths(&keychain_masks)?,
        );
    }
    push(
        Action::Deny,
        vec![Op::MachLookup],
        vec![Filter::GlobalName("com.apple.dnssd.service".to_owned())],
    );
    if deny_login_keychain {
        for service in ["com.apple.SecurityServer", "com.apple.securityd"] {
            push(
                Action::Deny,
                vec![Op::MachLookup],
                vec![Filter::GlobalName(service.to_owned())],
            );
        }
    }
    push(
        Action::Deny,
        vec![Op::NetworkOutbound],
        literals(&[PathBuf::from("/private/var/run/mDNSResponder")])?,
    );
    render(&profile)
}

fn is_private_lead_runtime(runtime: &Path, state_mask: &Path) -> bool {
    let Ok(relative) = runtime.strip_prefix(state_mask) else {
        return false;
    };
    let mut components = relative.components();
    matches!(components.next(), Some(Component::Normal(name)) if name.to_str() == Some("lead-net"))
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

/// The bind layout for one Lead tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeadMountPlan {
    /// Host paths bound read-write at the same path (notes dir, harness state).
    pub writable: Vec<PathBuf>,
    /// Directories hidden behind an empty tmpfs (daemon socket dir, run dir,
    /// `$XDG_RUNTIME_DIR`). Nothing is ever re-exposed beneath these except
    /// `readable` regular files.
    pub masked: Vec<PathBuf>,
    /// State dirs hidden behind an empty tmpfs ([`state_masks`]: `thegn`
    /// under each XDG root, the harness homes). Unlike `masked`, the notes
    /// dir (`chdir`) and `lead-harness/<id>` may be re-exposed writable
    /// beneath them; [`validate_in`] refuses any other writable path there.
    pub state_masked: Vec<PathBuf>,
    /// Non-directory entries (sockets) hidden behind a read-only `/dev/null`
    /// bind, since a tmpfs cannot cover a non-directory.
    pub masked_files: Vec<PathBuf>,
    /// Regular files under a masked directory that the Lead must still read
    /// (the MCP plan's token file); re-bound read-only after the masks.
    pub readable: Vec<PathBuf>,
    /// `(host path, target)` pairs bound read-only after the masks (including
    /// the isolated network runtime directory).
    pub file_binds: Vec<(PathBuf, PathBuf)>,
    /// The working directory inside the sandbox (the notes dir).
    pub chdir: PathBuf,
    /// Keep bwrap's `--die-with-parent`. The interactive terminal path drops
    /// it for daemon-owned panes (the guard is keyed to the transient forking
    /// thread and would reap the session); the Lead follows the same rule.
    pub die_with_parent: bool,
    /// `(uid, gid)` the Lead runs as inside bwrap (`--uid`/`--gid`). `None`
    /// keeps the caller's ids.
    pub sandbox_ids: Option<(u32, u32)>,
    /// Extra env vars unset after [`UNSET_ENV`] (the push and inbox secrets'
    /// `env:` references).
    pub unset_env: Vec<String>,
    /// Environment values explicitly set inside the sandbox.
    pub set_env: Vec<(String, String)>,
    /// Drop `--share-net`, so `--unshare-all` leaves the sandbox a private
    /// network namespace with only its own loopback. The Lead sets this and
    /// reaches approved external destinations through its host proxy.
    pub isolate_net: bool,
    /// Add `--new-session`, so the sandbox cannot reach the caller's
    /// controlling terminal (TIOCSTI). The Lead keeps `false` (a TUI needs its
    /// tty); plugins, which never own a terminal, set it.
    pub new_session: bool,
}

/// Host sockets outside `$XDG_RUNTIME_DIR` that grant host command authority
/// (a rootful docker/podman socket is root on the host for a member of its
/// group). Masked with `/dev/null` when present.
pub const HOST_SOCKETS: &[&str] = &[
    "/run/docker.sock",
    "/var/run/docker.sock",
    "/run/podman/podman.sock",
    // The system bus: a unix path socket is not scoped to a network
    // namespace, and polkit `allow_active` actions (udisks mount, logind
    // power, NetworkManager) are reachable through it.
    "/run/dbus/system_bus_socket",
    "/var/run/dbus/system_bus_socket",
];

/// Environment variables the sandbox unsets after entry: the control socket
/// the daemon injects (its dir is masked; the Lead talks through its scoped
/// loopback token instead), the session bus (host command authority), the
/// ssh agent (the Lead never pushes), and the display (X11 and Wayland: an
/// input-injecting client is host command authority; in the isolated network
/// the X11 abstract socket is unreachable anyway, and `/tmp` is private).
/// `bwrap_argv` also unsets every forge token name in
/// `config_sandbox::GIT_TOKEN_ENV`: the Lead's forge writes go through
/// `approvals_request`, never a token, even if `host_env_allow` re-admits one.
pub const UNSET_ENV: &[&str] = &[
    "THEGN_CONTROL_SOCKET",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
];

/// The directory under thegn's state dir holding each harness's private
/// home for the Lead (`<state>/thegn/lead-harness/<id>`).
pub const HARNESS_HOME_DIR: &str = "lead-harness";

/// The state the Lead must not read from disk (THE-2221): `thegn` under the
/// XDG state, data and cache roots (the DB, logs, scrollback, gate target
/// dirs, other workers' transcripts) and every agent harness home (`~/.claude`,
/// `~/.codex`, `~/.pi`: shared credentials, hooks and settings). Directories
/// only: `~/.claude.json` is a file and goes to `masked_files`. Also
/// thegn's own home (`thegn_dir`: provider ssh keys, other workers' sandbox
/// homes), the separate dev instance state/home (`~/.thegn-devel/state/thegn`
/// and `~/.thegn-devel/home`), and the legacy pre-rename locations
/// (`crate::migrate_brand::LEGACY_DIR_NAME`). The host masks
/// `$XDG_CONFIG_HOME/thegn` separately and re-exposes only `config.toml`.
pub fn state_masks(
    state: &Path,
    data: &Path,
    cache: &Path,
    home: &Path,
    thegn_dir: &Path,
) -> Vec<PathBuf> {
    let mut out = vec![state.join("thegn"), data.join("thegn"), cache.join("thegn")];
    out.extend([".claude", ".codex", ".pi"].map(|d| home.join(d)));
    out.extend([
        thegn_dir.to_path_buf(),
        home.join(".thegn-devel/state/thegn"),
        home.join(".thegn-devel/home"),
        home.join(LEGACY_HOME_DIR_NAME),
        state.join(LEGACY_DIR_NAME),
        data.join(LEGACY_DIR_NAME),
        cache.join(LEGACY_DIR_NAME),
    ]);
    out.dedup();
    out
}

/// The harness-state files to hide with `/dev/null` (see [`state_masks`]).
pub fn state_masked_files(home: &Path) -> Vec<PathBuf> {
    vec![home.join(".claude.json")]
}

/// The harness state the agent CLI must be able to write (session logs,
/// credentials refresh, settings). `env` is the effective launch env (host env
/// overlaid with the agent entry's and the account's env). Unknown harnesses
/// get nothing: the notes dir is their only writable path.
pub fn harness_state_paths(
    harness: &str,
    home: &Path,
    env: &BTreeMap<String, String>,
) -> Vec<PathBuf> {
    let var = |k: &str| {
        env.get(k)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(crate::util::expand_tilde_in(v, home)))
    };
    match harness.trim() {
        "claude" => match var("CLAUDE_CONFIG_DIR") {
            // With CLAUDE_CONFIG_DIR set, claude keeps `.claude.json` inside it.
            Some(dir) => vec![dir],
            None => vec![home.join(".claude"), home.join(".claude.json")],
        },
        "codex" => vec![var("CODEX_HOME").unwrap_or_else(|| home.join(".codex"))],
        "pi" => vec![var("PI_CODING_AGENT_DIR").unwrap_or_else(|| home.join(".pi"))],
        _ => Vec::new(),
    }
}

/// The env var that relocates a harness's state dir when the harness has no
/// credential [`crate::harness::HomeSpec`] of its own (`Harness::home()` is
/// `None`). The Lead points it at a private dir so the harness never writes
/// its shared host state from inside the sandbox (and its sessions, skills
/// and settings stay apart from the worker sessions' copy).
///
/// - `pi` → `PI_CODING_AGENT_DIR`.
/// - `aider` keeps no login and writes its history and cache files into its
///   cwd, which for the Lead is the notes dir (already writable): it needs no
///   relocation.
/// - Every other harness without a home spec: `None` (the notes dir is its
///   only writable path).
pub fn private_home_env(harness_id: &str) -> Option<&'static str> {
    match harness_id.trim() {
        "pi" => Some("PI_CODING_AGENT_DIR"),
        _ => None,
    }
}

/// `a` equals `b` or lies beneath it, component-wise.
fn within(a: &Path, b: &Path) -> bool {
    a.starts_with(b)
}

fn lexically_clean(p: &Path) -> bool {
    p.is_absolute()
        && !p
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

/// Refuse a plan that would make any repo writable, re-expose a masked dir, or
/// hand the Lead `/` or `$HOME`. See [`validate_in`].
pub fn validate(plan: &LeadMountPlan, repo_roots: &[PathBuf]) -> Result<(), String> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    validate_in(plan, repo_roots, home.as_deref())
}

/// [`validate`] with `$HOME` injected. A writable path is refused when it:
/// - is not absolute or carries `.`/`..` components;
/// - is `/`, `$HOME`, or an ancestor of `$HOME`;
/// - is inside, equal to, or an ancestor of any repo root;
/// - is inside, equal to, or an ancestor of any `masked` dir or masked file
///   (a bind of an ancestor would shadow the mask; a bind inside would punch
///   through it);
/// - is equal to or an ancestor of a `state_masked` dir, or lies beneath one
///   without being an allowed re-exposure: the notes dir (`chdir`) or
///   `<mask>/lead-harness/<id>`.
///
/// Masked paths must be absolute and never `/`; the chdir, `readable` paths
/// and both sides of every `file_binds` pair must be absolute.
pub fn validate_in(
    plan: &LeadMountPlan,
    repo_roots: &[PathBuf],
    home: Option<&Path>,
) -> Result<(), String> {
    if !lexically_clean(&plan.chdir) {
        return Err(format!(
            "the Lead's working dir {} must be an absolute path",
            plan.chdir.display()
        ));
    }
    let masks = plan.masked.iter().chain(&plan.masked_files);
    for m in masks.clone().chain(&plan.state_masked) {
        if !lexically_clean(m) || m == Path::new("/") {
            return Err(format!(
                "the Lead sandbox cannot mask {}: masks must be absolute and never `/`",
                m.display()
            ));
        }
    }
    for r in &plan.readable {
        if !lexically_clean(r) {
            return Err(format!(
                "the Lead sandbox cannot re-expose {}: not an absolute path",
                r.display()
            ));
        }
    }
    for (src, dst) in &plan.file_binds {
        if !lexically_clean(src) || !lexically_clean(dst) || dst == Path::new("/") {
            return Err(format!(
                "the Lead sandbox cannot bind {} over {}: both paths must be absolute",
                src.display(),
                dst.display()
            ));
        }
    }
    for w in &plan.writable {
        let shown = w.display();
        if !lexically_clean(w) {
            return Err(format!(
                "the Lead cannot write {shown}: writable paths must be absolute without `.`/`..`"
            ));
        }
        if w == Path::new("/") {
            return Err("the Lead cannot have `/` writable".into());
        }
        if let Some(home) = home
            && within(home, w)
        {
            return Err(format!(
                "the Lead cannot write {shown}: it is $HOME or contains it"
            ));
        }
        for root in repo_roots {
            if within(w, root) || within(root, w) {
                return Err(format!(
                    "the Lead cannot write {shown}: it overlaps the repo {} (the Lead is read-only \
                     over every repo; point [lead] notes_dir outside your repos)",
                    root.display()
                ));
            }
        }
        for m in masks.clone() {
            if within(w, m) || within(m, w) {
                return Err(format!(
                    "the Lead cannot write {shown}: it overlaps the masked control path {}",
                    m.display()
                ));
            }
        }
        for m in &plan.state_masked {
            if within(m, w) {
                return Err(format!(
                    "the Lead cannot write {shown}: it is or contains the masked state dir {}",
                    m.display()
                ));
            }
            if within(w, m) && !allowed_reexposure(w, m, &plan.chdir) {
                return Err(format!(
                    "the Lead cannot write {shown}: it is inside the masked state dir {} and is \
                     neither the notes dir nor a private harness home",
                    m.display()
                ));
            }
        }
    }
    Ok(())
}

/// A writable path `w` strictly beneath state mask `m` that may punch
/// through it: the notes dir itself, or `<m>/lead-harness/<id>`.
fn allowed_reexposure(w: &Path, m: &Path, notes: &Path) -> bool {
    if w == notes {
        return true;
    }
    let Ok(rel) = w.strip_prefix(m) else {
        return false;
    };
    let parts: Vec<Component<'_>> = rel.components().collect();
    matches!(
        parts.as_slice(),
        [Component::Normal(dir), Component::Normal(_)] if *dir == HARNESS_HOME_DIR
    )
}

/// Deduplicate masks and drop any covered by another mask, parents-first.
fn collapse_masks(masked: &[PathBuf]) -> Vec<PathBuf> {
    let mut sorted: Vec<PathBuf> = masked.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out: Vec<PathBuf> = Vec::new();
    for m in sorted {
        if out.iter().any(|kept| m.starts_with(kept)) {
            continue;
        }
        out.push(m);
    }
    out
}

/// Drop masks covered by another mask (or by the private `/tmp`) and order
/// the rest parents-first, so every tmpfs lands on a mount point that exists.
pub fn normalize_masks(masked: &[PathBuf]) -> Vec<PathBuf> {
    let outside_tmp: Vec<PathBuf> = masked
        .iter()
        .filter(|m| !m.starts_with("/tmp"))
        .cloned()
        .collect();
    collapse_masks(&outside_tmp)
}

/// The full bwrap argv. Order matters and is fixed:
/// 1. session flags (`--die-with-parent` only when the plan keeps it;
///    `--unshare-all --share-net`, without `--share-net` when `isolate_net`;
///    `--new-session` only when the plan asks, since a TUI needs its
///    controlling tty, matching the interactive terminal path;
///    `--cap-drop ALL`, then `--uid`/`--gid` when `sandbox_ids` is set);
/// 2. `--ro-bind / /`, fresh `/dev`, `/proc` and a private `/tmp`;
/// 3. dir masks (`--tmpfs` per `masked` and `state_masked` dir, parents
///    first);
/// 4. read-only re-binds of `readable` files;
/// 5. read-only `file_binds` (host path over its target), then `--tmpfs`
///    again for every dir mask strictly inside a re-bound directory, so the
///    re-bind cannot punch through it (as the Seatbelt profile re-denies it);
///    these post-bind masks include `/tmp` ones, since a re-bind of a path
///    beneath `/tmp` is no longer covered by the initial private `/tmp`;
/// 5. (continued) `/dev/null` over each masked file, after the re-binds, so a
///    masked file inside a re-exposed path stays hidden;
/// 6. writable binds (after the masks; `validate` keeps them disjoint from
///    every control mask and allows only the re-exposures beneath a state
///    mask; bwrap creates their mount points inside the tmpfs);
/// 7. env unsets and sets, `--chdir`, `--`, then `inner`.
///
/// bwrap binds each source from the original root, so a source beneath a
/// mask (the notes dir, the harness home, the token file) still binds.
///
/// Refuses a plan with a non-UTF-8 path (THE-3390): a lossy conversion would
/// hand bwrap a path with U+FFFD replacements, so a mask could silently miss
/// its target. Matches [`seatbelt_profile`]'s `SbplError::NotUtf8`.
pub fn bwrap_argv(plan: &LeadMountPlan, inner: &[String]) -> Result<Vec<String>, String> {
    let paths = plan
        .masked
        .iter()
        .chain(&plan.state_masked)
        .chain(&plan.masked_files)
        .chain(&plan.readable)
        .chain(plan.file_binds.iter().flat_map(|(src, dst)| [src, dst]))
        .chain(&plan.writable)
        .chain(std::iter::once(&plan.chdir));
    for p in paths {
        if p.to_str().is_none() {
            return Err(format!(
                "the sandbox cannot use {}: the path is not valid UTF-8",
                p.display()
            ));
        }
    }
    // Every path was checked above, so this never takes the lossy branch.
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut v: Vec<String> = vec!["bwrap".into()];
    if plan.die_with_parent {
        v.push("--die-with-parent".into());
    }
    if plan.new_session {
        v.push("--new-session".into());
    }
    v.push("--unshare-all".into());
    if !plan.isolate_net {
        v.push("--share-net".into());
    } else {
        v.push("--unshare-net".into());
    }
    // Drop every capability so the sandbox cannot undo its mount masks.
    v.extend(["--cap-drop".into(), "ALL".into()]);
    if let Some((uid, gid)) = plan.sandbox_ids {
        v.extend([
            "--uid".into(),
            uid.to_string(),
            "--gid".into(),
            gid.to_string(),
        ]);
    }
    v.extend(
        [
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
        ]
        .map(String::from),
    );
    let all_masks: Vec<PathBuf> = plan
        .masked
        .iter()
        .chain(&plan.state_masked)
        .cloned()
        .collect();
    for m in normalize_masks(&all_masks) {
        v.extend(["--tmpfs".into(), s(&m)]);
    }
    for r in &plan.readable {
        v.extend(["--ro-bind".into(), s(r), s(r)]);
    }
    for (src, dst) in &plan.file_binds {
        v.extend(["--ro-bind".into(), s(src), s(dst)]);
    }
    // A dir mask strictly inside a re-bound directory (a registered repo
    // re-exposed beneath a state mask) is applied again after the re-binds,
    // as `seatbelt_profile` re-denies it: the re-bind must not punch through.
    // `normalize_masks` above dropped it as covered by the outer mask. These
    // post-bind masks keep `/tmp` entries: a re-bind beneath `/tmp` is not
    // covered by the initial private `/tmp` mount.
    let rebound: Vec<&PathBuf> = plan
        .readable
        .iter()
        .chain(plan.file_binds.iter().map(|(_, dst)| dst))
        .collect();
    let nested: Vec<PathBuf> = all_masks
        .iter()
        .filter(|m| rebound.iter().any(|r| m.starts_with(r) && m != r))
        .cloned()
        .collect();
    for m in collapse_masks(&nested) {
        v.extend(["--tmpfs".into(), s(&m)]);
    }
    // After the re-binds: a masked file inside a re-exposed repo (a `file:`
    // secret under a registered repo beneath a masked dir) stays hidden.
    for f in &plan.masked_files {
        v.extend(["--ro-bind".into(), "/dev/null".into(), s(f)]);
    }
    for w in &plan.writable {
        v.extend(["--bind".into(), s(w), s(w)]);
    }
    // Forge tokens are unset too, even if `host_env_allow` re-admits one.
    for k in UNSET_ENV.iter().chain(crate::config_sandbox::GIT_TOKEN_ENV) {
        v.extend(["--unsetenv".into(), (*k).to_string()]);
    }
    for k in &plan.unset_env {
        v.extend(["--unsetenv".into(), k.clone()]);
    }
    for (key, value) in &plan.set_env {
        v.extend(["--setenv".into(), key.clone(), value.clone()]);
    }
    v.extend(["--chdir".into(), s(&plan.chdir), "--".into()]);
    v.extend(inner.iter().cloned());
    Ok(v)
}

/// Whether bwrap can run here: Linux, and the same memoized local backend
/// probe the sandbox resolver uses (`sandbox_backend::available`). The one
/// impure function in this module; the host injects it into its launch so
/// tests can force the unavailable branch.
pub fn bwrap_available() -> bool {
    cfg!(target_os = "linux")
        && crate::sandbox_backend::available(
            &crate::placement::Placement::Local,
            crate::sandbox::Backend::Bwrap,
        ) == crate::placement::RuntimeProbe::Present
}

/// Resolve injected platform sandbox probe results to a user-facing status.
pub fn sandbox_available_for(os: &str, bwrap: bool, seatbelt: bool) -> Result<(), String> {
    match os {
        "linux" => bwrap
            .then_some(())
            .ok_or_else(|| "the Lead needs bwrap (Linux); not available here".to_owned()),
        "macos" => seatbelt.then_some(()).ok_or_else(|| {
            "the Lead needs /usr/bin/sandbox-exec (macOS); not available here".to_owned()
        }),
        platform => Err(format!("the Lead sandbox is unavailable on {platform}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn platform_probe_selects_bwrap_or_fixed_seatbelt_path() {
        assert!(sandbox_available_for("linux", true, false).is_ok());
        assert!(
            sandbox_available_for("linux", false, true)
                .unwrap_err()
                .contains("bwrap")
        );
        assert!(sandbox_available_for("macos", false, true).is_ok());
        let missing = sandbox_available_for("macos", true, false).unwrap_err();
        assert!(missing.contains("sandbox-exec"));
        assert!(!missing.contains("bwrap") && !missing.contains("pasta"));
        assert!(
            sandbox_available_for("freebsd", true, true)
                .unwrap_err()
                .contains("freebsd")
        );
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn plan() -> LeadMountPlan {
        LeadMountPlan {
            writable: vec![p("/home/u/.local/state/thegn/lead"), p("/home/u/.claude")],
            masked: vec![p("/run/user/1000"), p("/home/u/.local/state/thegn/run")],
            masked_files: vec![p("/run/docker.sock")],
            state_masked: vec![],
            readable: vec![],
            file_binds: vec![],
            chdir: p("/home/u/.local/state/thegn/lead"),
            die_with_parent: false,
            sandbox_ids: None,
            unset_env: vec![],
            set_env: vec![],
            isolate_net: false,
            new_session: false,
        }
    }

    /// The b155 shape: thegn's state masked, the notes dir and the claude
    /// harness home re-exposed beneath it.
    fn state_plan() -> LeadMountPlan {
        LeadMountPlan {
            writable: vec![
                p("/home/u/.local/state/thegn/lead"),
                p("/home/u/.local/state/thegn/lead-harness/claude"),
            ],
            masked: vec![p("/run/user/1000"), p("/home/u/.local/state/thegn/run")],
            state_masked: state_masks(
                &p("/home/u/.local/state"),
                &p("/home/u/.local/share"),
                &p("/home/u/.cache"),
                &p(HOME),
                &p("/home/u/.thegn"),
            ),
            masked_files: vec![p("/home/u/.claude.json")],
            readable: vec![p("/home/u/.local/state/thegn/lead-control/mcp-lead.json")],
            file_binds: vec![(
                p("/home/u/.local/state/thegn/lead-net/run-1"),
                p("/run/thegn-lead"),
            )],
            chdir: p("/home/u/.local/state/thegn/lead"),
            die_with_parent: false,
            sandbox_ids: None,
            unset_env: vec![],
            set_env: vec![],
            isolate_net: false,
            new_session: false,
        }
    }

    const HOME: &str = "/home/u";

    fn check(plan: &LeadMountPlan, roots: &[&str]) -> Result<(), String> {
        let roots: Vec<PathBuf> = roots.iter().map(|r| p(r)).collect();
        validate_in(plan, &roots, Some(Path::new(HOME)))
    }

    #[test]
    fn harness_state_paths_defaults_per_harness() {
        let home = p(HOME);
        let none = BTreeMap::new();
        assert_eq!(
            harness_state_paths("claude", &home, &none),
            vec![p("/home/u/.claude"), p("/home/u/.claude.json")]
        );
        assert_eq!(
            harness_state_paths("codex", &home, &none),
            vec![p("/home/u/.codex")]
        );
        assert_eq!(
            harness_state_paths("pi", &home, &none),
            vec![p("/home/u/.pi")]
        );
        assert!(harness_state_paths("aider", &home, &none).is_empty());
        assert!(harness_state_paths("", &home, &none).is_empty());
    }

    #[test]
    fn harness_state_paths_honours_env_overrides() {
        let home = p(HOME);
        let e = env(&[
            ("CLAUDE_CONFIG_DIR", "/acct/claude-work"),
            ("CODEX_HOME", "~/codex-work"),
            ("PI_CODING_AGENT_DIR", "/acct/pi"),
        ]);
        assert_eq!(
            harness_state_paths("claude", &home, &e),
            vec![p("/acct/claude-work")],
            "a config dir override holds .claude.json itself"
        );
        assert_eq!(
            harness_state_paths("codex", &home, &e),
            vec![p("/home/u/codex-work")]
        );
        assert_eq!(harness_state_paths("pi", &home, &e), vec![p("/acct/pi")]);
        // A blank override falls back to the default.
        let blank = env(&[("CODEX_HOME", "  ")]);
        assert_eq!(
            harness_state_paths("codex", &home, &blank),
            vec![p("/home/u/.codex")]
        );
    }

    #[test]
    fn private_home_env_covers_pi_only() {
        assert_eq!(private_home_env("pi"), Some("PI_CODING_AGENT_DIR"));
        assert_eq!(private_home_env(" pi "), Some("PI_CODING_AGENT_DIR"));
        assert_eq!(private_home_env("aider"), None, "aider writes into its cwd");
        // A harness with a credential home spec uses that, never this table.
        assert_eq!(private_home_env("claude"), None);
        assert_eq!(private_home_env("codex"), None);
        assert_eq!(private_home_env(""), None);
        // The table agrees with the state paths the sandbox already knows.
        let home = p(HOME);
        let e = env(&[("PI_CODING_AGENT_DIR", "/private/pi")]);
        assert_eq!(harness_state_paths("pi", &home, &e), vec![p("/private/pi")]);
    }

    #[test]
    fn validate_accepts_a_disjoint_plan() {
        assert_eq!(check(&plan(), &["/home/u/code/thegn", "/srv/repo"]), Ok(()));
    }

    #[test]
    fn validate_refuses_writable_inside_a_repo() {
        let mut pl = plan();
        pl.writable = vec![p("/home/u/code/thegn/notes")];
        let err = check(&pl, &["/home/u/code/thegn"]).unwrap_err();
        assert!(err.contains("/home/u/code/thegn"), "{err}");
    }

    #[test]
    fn validate_refuses_writable_equal_to_a_repo() {
        let mut pl = plan();
        pl.writable = vec![p("/srv/repo")];
        assert!(check(&pl, &["/srv/repo"]).is_err());
    }

    #[test]
    fn validate_refuses_writable_ancestor_of_a_repo() {
        let mut pl = plan();
        pl.writable = vec![p("/srv")];
        assert!(check(&pl, &["/srv/repo"]).is_err());
    }

    #[test]
    fn validate_is_component_wise_not_string_prefix() {
        let mut pl = plan();
        pl.writable = vec![p("/srv/repo-notes")];
        assert_eq!(check(&pl, &["/srv/repo"]), Ok(()));
    }

    #[test]
    fn validate_refuses_root_and_home() {
        let mut pl = plan();
        pl.writable = vec![p("/")];
        assert!(check(&pl, &[]).is_err());
        pl.writable = vec![p(HOME)];
        assert!(check(&pl, &[]).unwrap_err().contains("$HOME"));
        pl.writable = vec![p("/home")];
        assert!(check(&pl, &[]).is_err(), "an ancestor of $HOME is $HOME");
    }

    #[test]
    fn validate_refuses_relative_and_dotdot_paths() {
        let mut pl = plan();
        pl.writable = vec![p("notes")];
        assert!(check(&pl, &[]).is_err());
        pl.writable = vec![p("/home/u/.local/../code/thegn")];
        assert!(check(&pl, &["/home/u/code/thegn"]).is_err());
        let mut pl = plan();
        pl.chdir = p("rel");
        assert!(check(&pl, &[]).is_err());
    }

    #[test]
    fn validate_refuses_writable_overlapping_a_mask() {
        let mut pl = plan();
        pl.writable = vec![p("/run/user/1000/thegn")];
        assert!(check(&pl, &[]).is_err(), "inside a mask punches through it");
        pl.writable = vec![p("/home/u/.local/state")];
        assert!(
            check(&pl, &[]).is_err(),
            "an ancestor bind shadows the mask"
        );
        pl.writable = vec![p("/run/docker.sock")];
        assert!(check(&pl, &[]).is_err());
    }

    #[test]
    fn validate_refuses_masking_root_or_relative() {
        let mut pl = plan();
        pl.masked = vec![p("/")];
        assert!(check(&pl, &[]).is_err());
        pl.masked = vec![p("run")];
        assert!(check(&pl, &[]).is_err());
        let mut pl = plan();
        pl.readable = vec![p("tok")];
        assert!(check(&pl, &[]).is_err());
    }

    #[test]
    fn normalize_masks_drops_covered_and_tmp() {
        let got = normalize_masks(&[
            p("/run/user/1000/thegn/k"),
            p("/run/user/1000"),
            p("/tmp/thegn-1000-k"),
            p("/home/u/.local/state/thegn/run"),
            p("/run/user/1000"),
        ]);
        assert_eq!(
            got,
            vec![p("/home/u/.local/state/thegn/run"), p("/run/user/1000")]
        );
    }

    fn pos(v: &[String], needle: &[&str]) -> usize {
        v.windows(needle.len())
            .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
            .unwrap_or_else(|| panic!("{needle:?} not in {v:?}"))
    }

    #[test]
    fn bwrap_argv_orders_root_masks_binds_then_inner() {
        let mut pl = plan();
        pl.readable = vec![p("/run/user/1000/thegn/lead.token")];
        let inner = vec![
            "sh".to_string(),
            "-lc".to_string(),
            "exec claude".to_string(),
        ];
        let v = bwrap_argv(&pl, &inner).unwrap();
        assert_eq!(v[0], "bwrap");
        let unshare = pos(&v, &["--unshare-all", "--share-net"]);
        let root = pos(&v, &["--ro-bind", "/", "/"]);
        let tmp = pos(&v, &["--tmpfs", "/tmp"]);
        let mask_rt = pos(&v, &["--tmpfs", "/run/user/1000"]);
        let mask_run = pos(&v, &["--tmpfs", "/home/u/.local/state/thegn/run"]);
        let mask_file = pos(&v, &["--ro-bind", "/dev/null", "/run/docker.sock"]);
        let readable = pos(
            &v,
            &[
                "--ro-bind",
                "/run/user/1000/thegn/lead.token",
                "/run/user/1000/thegn/lead.token",
            ],
        );
        let notes = pos(
            &v,
            &[
                "--bind",
                "/home/u/.local/state/thegn/lead",
                "/home/u/.local/state/thegn/lead",
            ],
        );
        let claude = pos(&v, &["--bind", "/home/u/.claude", "/home/u/.claude"]);
        let unset = pos(&v, &["--unsetenv", "THEGN_CONTROL_SOCKET"]);
        let chdir = pos(&v, &["--chdir", "/home/u/.local/state/thegn/lead"]);
        let sep = pos(&v, &["--"]);
        assert!(unshare < root, "session flags first");
        assert!(root < tmp && tmp < mask_run && mask_run < mask_rt);
        assert!(mask_rt < readable && readable < mask_file);
        assert!(mask_file < notes && notes < claude, "writables after masks");
        assert!(claude < unset && unset < chdir && chdir < sep);
        assert_eq!(&v[sep + 1..], &inner[..], "`--` immediately precedes inner");
        assert!(
            !v.iter().any(|a| a == "--new-session"),
            "a TUI keeps its tty"
        );
        assert!(!v.iter().any(|a| a == "--die-with-parent"));
    }

    #[test]
    fn bwrap_argv_keeps_die_with_parent_when_asked() {
        let mut pl = plan();
        pl.die_with_parent = true;
        let v = bwrap_argv(&pl, &[]).unwrap();
        assert_eq!(v[1], "--die-with-parent");
        assert_eq!(v.last().map(String::as_str), Some("--"));
    }

    #[test]
    fn bwrap_argv_shares_the_net_and_session_unless_the_plan_isolates_them() {
        let v = bwrap_argv(&plan(), &[]).unwrap();
        pos(&v, &["--unshare-all", "--share-net"]);
        assert!(!v.iter().any(|a| a == "--new-session"));

        let mut pl = plan();
        pl.isolate_net = true;
        pl.new_session = true;
        let v = bwrap_argv(&pl, &["inner".into()]).unwrap();
        assert!(!v.iter().any(|a| a == "--share-net"));
        assert!(v.iter().any(|a| a == "--unshare-all"));
        let session = v.iter().position(|a| a == "--new-session").unwrap();
        let sep = v.iter().position(|a| a == "--").unwrap();
        assert!(session < sep);
        assert_eq!(v.last().map(String::as_str), Some("inner"));
    }

    #[test]
    fn validate_reads_home_from_the_env_and_still_refuses_root() {
        let mut pl = plan();
        pl.writable = vec![p("/")];
        assert!(validate(&pl, &[]).is_err());
    }

    #[test]
    fn bwrap_available_is_false_off_linux() {
        let available = bwrap_available();
        if !cfg!(target_os = "linux") {
            assert!(!available);
        }
    }

    #[test]
    fn bwrap_argv_unsets_every_listed_var() {
        let v = bwrap_argv(&LeadMountPlan::default(), &[]).unwrap();
        for k in UNSET_ENV {
            pos(&v, &["--unsetenv", k]);
        }
    }

    #[test]
    fn bwrap_argv_unsets_every_forge_token() {
        let v = bwrap_argv(&LeadMountPlan::default(), &[]).unwrap();
        for k in crate::config_sandbox::GIT_TOKEN_ENV {
            pos(&v, &["--unsetenv", k]);
        }
    }

    #[test]
    fn state_masks_cover_thegn_under_each_xdg_root_and_harness_homes() {
        let got = state_masks(
            &p("/x/state"),
            &p("/x/data"),
            &p("/x/cache"),
            &p(HOME),
            &p("/x/thegn-home"),
        );
        assert_eq!(
            got,
            vec![
                p("/x/state/thegn"),
                p("/x/data/thegn"),
                p("/x/cache/thegn"),
                p("/home/u/.claude"),
                p("/home/u/.codex"),
                p("/home/u/.pi"),
                p("/x/thegn-home"),
                p("/home/u/.thegn-devel/state/thegn"),
                p("/home/u/.thegn-devel/home"),
                p(HOME).join(LEGACY_HOME_DIR_NAME),
                p("/x/state").join(LEGACY_DIR_NAME),
                p("/x/data").join(LEGACY_DIR_NAME),
                p("/x/cache").join(LEGACY_DIR_NAME),
            ]
        );
        assert!(
            !got.iter().any(|m| m.ends_with(".claude.json")),
            "a file cannot take a tmpfs"
        );
        assert_eq!(
            state_masked_files(&p(HOME)),
            vec![p("/home/u/.claude.json")]
        );
        assert!(
            !got.iter().any(|m| m.starts_with("/home/u/.config")),
            "the config dir stays readable"
        );
    }

    #[test]
    fn validate_allows_the_notes_dir_and_harness_home_under_a_state_mask() {
        assert_eq!(check(&state_plan(), &["/home/u/code/thegn"]), Ok(()));
    }

    #[test]
    fn validate_refuses_other_writables_under_a_state_mask() {
        for bad in [
            "/home/u/.local/state/thegn/logs",
            "/home/u/.local/state/thegn/lead-harness",
            "/home/u/.local/state/thegn/lead-harness/claude/sub",
            "/home/u/.local/state/thegn/lead-control",
            "/home/u/.local/share/thegn/lead-harness",
            "/home/u/.claude/projects",
            "/home/u/.codex",
            "/home/u/.local/share/thegn",
            "/home/u/.local/share",
        ] {
            let mut pl = state_plan();
            pl.writable.push(p(bad));
            assert!(check(&pl, &[]).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn validate_never_lets_the_notes_dir_punch_a_control_mask() {
        // The notes dir is an allowed re-exposure under a state mask, never
        // under a control mask nested inside it.
        let mut pl = state_plan();
        pl.chdir = p("/home/u/.local/state/thegn/run/notes");
        pl.writable = vec![pl.chdir.clone()];
        assert!(check(&pl, &[]).unwrap_err().contains("control path"));
        // Nor may it equal a state mask (that would re-expose all of it).
        let mut pl = state_plan();
        pl.chdir = p("/home/u/.local/state/thegn");
        pl.writable = vec![pl.chdir.clone()];
        assert!(check(&pl, &[]).is_err());
    }

    #[test]
    fn validate_refuses_relative_resource_binds() {
        let mut pl = state_plan();
        pl.file_binds = vec![(p("run"), p("/run/thegn-lead"))];
        assert!(check(&pl, &[]).is_err());
        pl.file_binds = vec![(p("/x/run"), p("/"))];
        assert!(check(&pl, &[]).is_err());
    }

    #[test]
    fn bwrap_argv_binds_resources_and_reexposures_after_the_state_masks() {
        let v = bwrap_argv(&state_plan(), &["claude".to_string()]).unwrap();
        let mask_state = pos(&v, &["--tmpfs", "/home/u/.local/state/thegn"]);
        let mask_claude = pos(&v, &["--tmpfs", "/home/u/.claude"]);
        assert!(
            !v.windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == "/home/u/.local/state/thegn/run"),
            "the run dir is covered by the state mask"
        );
        let mask_file = pos(&v, &["--ro-bind", "/dev/null", "/home/u/.claude.json"]);
        let token = pos(
            &v,
            &[
                "--ro-bind",
                "/home/u/.local/state/thegn/lead-control/mcp-lead.json",
                "/home/u/.local/state/thegn/lead-control/mcp-lead.json",
            ],
        );
        let runtime = pos(
            &v,
            &[
                "--ro-bind",
                "/home/u/.local/state/thegn/lead-net/run-1",
                "/run/thegn-lead",
            ],
        );
        let notes = pos(
            &v,
            &[
                "--bind",
                "/home/u/.local/state/thegn/lead",
                "/home/u/.local/state/thegn/lead",
            ],
        );
        let harness = pos(
            &v,
            &[
                "--bind",
                "/home/u/.local/state/thegn/lead-harness/claude",
                "/home/u/.local/state/thegn/lead-harness/claude",
            ],
        );
        let sep = pos(&v, &["--"]);
        let cap_drop = pos(&v, &["--cap-drop", "ALL"]);
        let first_tmpfs = v.iter().position(|a| a == "--tmpfs").unwrap();
        assert!(cap_drop < first_tmpfs, "caps are dropped before any mask");
        assert!(mask_state < token && mask_claude < token);
        assert!(token < runtime, "runtime binds after the dir masks");
        assert!(runtime < mask_file, "masked files after every re-bind");
        assert!(mask_file < notes && notes < harness && harness < sep);
    }

    #[test]
    fn bwrap_argv_masks_a_secret_file_inside_a_reexposed_repo() {
        let mut pl = plan();
        pl.masked = vec![p("/home/u/.thegn")];
        pl.readable = vec![p("/home/u/.thegn/repos/r")];
        pl.masked_files = vec![p("/home/u/.thegn/repos/r/secret.key")];
        let v = bwrap_argv(&pl, &["claude".to_string()]).unwrap();
        let rebind = pos(
            &v,
            &[
                "--ro-bind",
                "/home/u/.thegn/repos/r",
                "/home/u/.thegn/repos/r",
            ],
        );
        let hide = pos(
            &v,
            &[
                "--ro-bind",
                "/dev/null",
                "/home/u/.thegn/repos/r/secret.key",
            ],
        );
        assert!(
            rebind < hide,
            "the secret mask must win over the repo re-bind"
        );
    }

    /// The dir counterpart of the secret-file case, and the bwrap twin of the
    /// Seatbelt `seatbelt_repo_exception_covers_children_but_keeps_nested_denials`:
    /// a dir mask nested inside a re-exposed repo was dropped by
    /// `normalize_masks` (covered by the outer mask) and never re-applied, so
    /// the repo's `--ro-bind` exposed it.
    #[test]
    fn bwrap_argv_keeps_a_dir_mask_inside_a_reexposed_repo() {
        let mut pl = plan();
        pl.masked = vec![p("/home/u/.thegn/repos/r/private")];
        pl.state_masked = vec![p("/home/u/.thegn")];
        pl.readable = vec![p("/home/u/.thegn/repos/r")];
        let v = bwrap_argv(&pl, &["claude".to_string()]).unwrap();
        let rebind = pos(
            &v,
            &[
                "--ro-bind",
                "/home/u/.thegn/repos/r",
                "/home/u/.thegn/repos/r",
            ],
        );
        let remask = v
            .windows(2)
            .rposition(|w| w[0] == "--tmpfs" && w[1] == "/home/u/.thegn/repos/r/private")
            .expect("the nested dir mask is applied");
        assert!(
            rebind < remask,
            "the nested dir mask must win over the repo re-bind"
        );
        // A plan without a nested mask gets no extra tmpfs.
        let v = bwrap_argv(&plan(), &["claude".to_string()]).unwrap();
        assert_eq!(v.iter().filter(|a| *a == "--tmpfs").count(), 3);
    }

    /// The `/tmp` twin of the case above: the initial private `/tmp` covers
    /// the outer mask, but the repo's `--ro-bind` beneath `/tmp` exposes the
    /// nested mask again, so the post-bind pass must not drop it as `/tmp`.
    #[test]
    fn bwrap_argv_keeps_a_tmp_dir_mask_inside_a_reexposed_repo() {
        let mut pl = plan();
        pl.masked = vec![p("/tmp/thegn/repos/r/private")];
        pl.state_masked = vec![p("/tmp/thegn")];
        pl.readable = vec![p("/tmp/thegn/repos/r")];
        let v = bwrap_argv(&pl, &["claude".to_string()]).unwrap();
        let rebind = pos(
            &v,
            &["--ro-bind", "/tmp/thegn/repos/r", "/tmp/thegn/repos/r"],
        );
        let remask = v
            .windows(2)
            .rposition(|w| w[0] == "--tmpfs" && w[1] == "/tmp/thegn/repos/r/private")
            .expect("the nested /tmp dir mask is applied after the re-bind");
        assert!(
            rebind < remask,
            "the nested /tmp dir mask must win over the repo re-bind"
        );
    }

    #[test]
    fn bwrap_argv_sets_uid_and_gid_after_the_cap_drop() {
        let mut pl = plan();
        pl.sandbox_ids = Some((1000, 100));
        let v = bwrap_argv(&pl, &[]).unwrap();
        let cap_drop = pos(&v, &["--cap-drop", "ALL"]);
        let ids = pos(&v, &["--uid", "1000", "--gid", "100"]);
        assert_eq!(ids, cap_drop + 2, "--uid/--gid follow --cap-drop");
        assert!(ids < pos(&v, &["--ro-bind", "/", "/"]));
        // Without ids (host network) the argv carries no --uid.
        let v = bwrap_argv(&plan(), &[]).unwrap();
        assert!(!v.iter().any(|a| a == "--uid" || a == "--gid"));
    }

    #[test]
    fn bwrap_argv_unsets_the_plan_env_after_the_fixed_list() {
        let mut pl = plan();
        pl.unset_env = vec!["THEGN_INBOX_SECRET".into(), "NTFY_TOKEN".into()];
        let v = bwrap_argv(&pl, &[]).unwrap();
        let last_fixed = pos(&v, &["--unsetenv", UNSET_ENV[UNSET_ENV.len() - 1]]);
        let inbox = pos(&v, &["--unsetenv", "THEGN_INBOX_SECRET"]);
        let ntfy = pos(&v, &["--unsetenv", "NTFY_TOKEN"]);
        assert!(last_fixed < inbox && inbox < ntfy && ntfy < pos(&v, &["--chdir"]));
    }

    #[test]
    fn bwrap_argv_sets_the_plan_env_inside_the_sandbox() {
        let mut pl = plan();
        pl.set_env = vec![("HTTPS_PROXY".into(), "http://127.0.0.1:3128".into())];
        let argv = bwrap_argv(&pl, &[]).unwrap();
        assert!(argv.windows(3).any(|args| {
            args.iter()
                .map(String::as_str)
                .eq(["--setenv", "HTTPS_PROXY", "http://127.0.0.1:3128"])
        }));
    }

    #[test]
    fn unset_env_drops_the_display() {
        for k in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "SSH_AUTH_SOCK"] {
            assert!(UNSET_ENV.contains(&k), "{k}");
        }
    }
}
