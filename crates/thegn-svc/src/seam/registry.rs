//! The probe registry: every provider the loaded config selects, described.
//!
//! `thegn doctor` prints this as its "Providers" section. Probes are cheap by
//! contract (`which`, a config check) — never a network round-trip — so the
//! whole registry runs in milliseconds and is safe from a subcommand.
//!
//! Seams are added here as they adopt `thegn_core::seam`; today the registry
//! covers ci, forges, issues, calendar, inbox, weather, git, editor, files (the
//! drawer file manager), sandbox, media and debug. A reserved selection reports
//! [`ProbeReport::reserved`] so doctor explains *why* a seam is unavailable
//! rather than silently omitting it.

use thegn_core::config::Config;
use thegn_core::seam::{Availability, Kind, Probe, ProbeReport};
use thegn_core::tailnet::IdentityDetail;

/// `Ready` when `bin` is on `PATH`, else `Unavailable` naming it.
pub fn binary_availability(bin: &str) -> Availability {
    match thegn_core::util::which_path(bin) {
        Some(_) => Availability::Ready,
        None => Availability::Unavailable(format!("`{bin}` not found on PATH")),
    }
}

/// Collect every configured provider's probe, paste-safe by default: the
/// host-discovery row redacts the tailnet name and control URL
/// ([`IdentityDetail::Redacted`]) because doctor output gets pasted into
/// issues; `thegn doctor --full` opts in through [`probes_with_detail`].
pub fn probes(cfg: &Config) -> Vec<ProbeReport> {
    probes_with_detail(cfg, IdentityDetail::Redacted)
}

/// [`probes`] with the identity detail explicit: every seam reports the same
/// shape either way — only the tailnet row's note text carries identity, so
/// the redacted default loses nothing a triager needs.
pub fn probes_with_detail(cfg: &Config, detail: IdentityDetail) -> Vec<ProbeReport> {
    let mut out = Vec::new();
    out.extend(ci_probes(cfg));
    out.extend(forge_probes(cfg));
    out.extend(issue_probes(cfg));
    out.extend(calendar_probes(cfg));
    out.extend(crate::inbox::probes(cfg));
    out.extend(weather_probes(cfg));
    out.extend(git_probes(cfg));
    out.extend(editor_probes(cfg));
    out.extend(file_manager_probes(cfg));
    out.extend(sandbox_probes(cfg));
    out.extend(media_probes(cfg));
    out.extend(push_probes(cfg));
    out.extend(structural_probes(cfg));
    out.extend(host_discovery_probes(cfg, detail));
    out.extend(voice_probes(cfg));
    out.extend(debug_probes(cfg));
    out
}

fn debug_probes(cfg: &Config) -> Vec<ProbeReport> {
    thegn_core::debug::probes(cfg)
}

fn voice_probes(cfg: &Config) -> Vec<ProbeReport> {
    use thegn_core::config::VoiceKind;
    let v = &cfg.voice;
    if !v.enabled && v.capture_command.is_empty() && v.command.is_empty() {
        return Vec::new();
    }
    if v.kind.is_reserved() {
        return vec![ProbeReport::reserved("voice", v.kind.as_str())];
    }
    match v.kind {
        VoiceKind::Http => {
            let mut report = crate::voice_http::HttpVoiceProvider::new(v.clone(), None).probe();
            if let Err(message) = v.validate_credential_transport() {
                report.availability = Availability::Unavailable(message);
            }
            vec![report.note("credential readiness is reported without resolving secrets; capture uses the host build")]
        }
        VoiceKind::Command => {
            let mut report = crate::voice::CommandVoiceProvider::new(v.clone()).probe();
            if !v.enabled {
                report = report.note("[voice] enabled = false; explicit consent is off");
            }
            vec![report]
        }
        VoiceKind::Hex => {
            let mut report = crate::voice::CommandVoiceProvider::new(v.clone()).probe();
            if !v.enabled {
                report = report.note("[voice] enabled = false; explicit consent is off");
            }
            vec![report]
        }
        VoiceKind::Embedded => {
            let available = {
                crate::voice_models::resolve(v)
                    .and_then(|path| {
                        anyhow::ensure!(
                            path.is_file(),
                            "missing model; run thegn voice setup before recording"
                        );
                        Ok(())
                    })
                    .map_err(|e| e.to_string())
            };
            let availability = match available {
                Ok(()) => thegn_core::seam::Availability::Ready,
                Err(reason) => thegn_core::seam::Availability::Unavailable(reason),
            };
            vec![ProbeReport::new("voice", v.kind.as_str(), availability)
                .with_caps(&thegn_core::voice::VoiceCaps { transcribe: true, partials: v.live_preview, cancellation: true })
                .note("native capture requires voice-native; model presence is not inference or microphone verification")]
        }
    }
}

/// The push-to-phone channel: the outbound provider (`ntfy` / reserved kinds)
/// and the inbound command inbox's status. Both are cheap config checks (no
/// network round-trip), matching the probe contract.
fn push_probes(cfg: &Config) -> Vec<ProbeReport> {
    let p = &cfg.notifications.push;
    let mut out = Vec::new();
    // Outbound delivery channel. Keep the legacy scalar report's id and ntfy
    // notes stable, while named sinks use the sink name as their doctor id.
    if p.sinks.is_empty() {
        if p.kind.is_reserved() {
            out.push(ProbeReport::reserved("push", p.kind.as_str()));
        } else if let Some(provider) = crate::push::provider_for(p) {
            out.push(provider.probe().with_caps(&provider.caps()));
        } else {
            out.push(ProbeReport::new(
                "push",
                p.kind.as_str(),
                Availability::Unavailable(
                    "no [notifications.push] topic configured — outbound push off".into(),
                ),
            ));
        }
    } else {
        for sink in p.effective_sinks() {
            out.push(crate::push::probe_sink(&sink));
        }
    }
    // Inbound command inbox (a daemon feature).
    let inbox = &p.inbox;
    let inbox_report = if !inbox.enabled {
        ProbeReport::new("push", "inbox", Availability::Ready)
            .note("command inbox off ([notifications.push.inbox] enabled = false)")
    } else if let Some(reason) = inbox.startup_block_reason() {
        ProbeReport::new("push", "inbox", Availability::Unavailable(reason))
    } else {
        let n = inbox.allow_set().len();
        ProbeReport::new("push", "inbox", Availability::Ready)
            .note(format!(
                "command inbox on: {n} allowed capabilit{}",
                if n == 1 { "y" } else { "ies" }
            ))
            .note(format!("scope ceiling: {}", inbox.scopes.join(",")))
            .note("requires a running daemon ([daemon] enabled = true)")
    };
    out.push(inbox_report);
    out
}

/// The drawer's file-manager provider (`thegn_core::file_manager`). A directly
/// selected reserved kind is reported reserved (a config-file load remaps it to
/// the default with a warning; a programmatic selection can still hold it);
/// otherwise the selected provider's own probe (binary availability,
/// config-home mode, caps), with a note when the config is the ambiguous
/// `kind = "yazi"` beside a `command`.
fn file_manager_probes(cfg: &Config) -> Vec<ProbeReport> {
    use thegn_core::file_manager;
    if let Some(kind) = cfg.drawer.kind
        && kind.is_reserved()
    {
        return vec![ProbeReport::reserved("files", kind.as_str())];
    }
    let mut report = file_manager::file_manager_for(cfg).probe();
    if file_manager::ambiguous_yazi_command(cfg) {
        report = report.note(
            "[drawer] kind = \"yazi\" set beside a non-empty command; the command wins (custom) — pick one",
        );
    }
    vec![report]
}

/// The structural (AST) search & rewrite tier (`[search] structural`). Offline:
/// a `which` for the vendor binary. Reserved kinds report why they are
/// unavailable; `none` disables the tier.
fn structural_probes(cfg: &Config) -> Vec<ProbeReport> {
    use thegn_core::config::StructuralKind;
    let kind = cfg.search.structural;
    if kind.is_reserved() {
        return vec![ProbeReport::reserved("structural", kind.as_str())];
    }
    match kind {
        StructuralKind::None => vec![
            ProbeReport::new("structural", "none", Availability::Ready)
                .note("structural tier disabled ([search] structural = \"none\")"),
        ],
        StructuralKind::AstGrep => {
            let avail = if thegn_core::util::which_path("ast-grep").is_some()
                || thegn_core::util::which_path("sg").is_some()
            {
                Availability::Ready
            } else {
                Availability::Unavailable("`ast-grep`/`sg` not found on PATH".into())
            };
            vec![
                ProbeReport::new("structural", "ast-grep", avail)
                    .note("AST search/rewrite; rewrites apply via thegn's guarded write path"),
            ]
        }
        // Reserved kinds returned above.
        _ => Vec::new(),
    }
}

/// The inbound host-discovery seam: a reserved kind reports as such; the
/// implemented `tailnet` kind runs its (cheap, local) probe unless disabled.
/// `detail` threads the doctor identity mode into the tailnet row's notes.
fn host_discovery_probes(cfg: &Config, detail: IdentityDetail) -> Vec<ProbeReport> {
    use crate::host_discovery::HostDiscovery;
    use thegn_core::config::HostDiscoveryKind;
    let kind = cfg.host_discovery.kind;
    if kind.is_reserved() {
        return vec![ProbeReport::reserved("host_discovery", kind.as_str())];
    }
    match kind {
        HostDiscoveryKind::Tailnet => {
            let tc = &cfg.host_discovery.tailnet;
            if !tc.enabled {
                return vec![
                    ProbeReport::new("host_discovery", "tailnet", Availability::Ready)
                        .note("[host_discovery.tailnet] enabled = false"),
                ];
            }
            vec![crate::host_discovery::TailnetDiscovery::new(tc.clone()).probe_with(detail)]
        }
        // Reserved kinds returned above; exhaustive so a new kind is a compile error.
        HostDiscoveryKind::Mdns | HostDiscoveryKind::Consul => {
            vec![ProbeReport::reserved("host_discovery", kind.as_str())]
        }
    }
}

fn ci_probes(cfg: &Config) -> Vec<ProbeReport> {
    use crate::ci::{client_for_system_with_config, system_for_kind};
    use crate::ci_credential_report::{self, CredentialMode, Placement, Provider};
    use thegn_core::config::CiProviderKind;

    let gitlab_mode = || {
        ci_credential_report::gitlab_mode(
            &cfg.ci.gitlab.token,
            &crate::secret::resolve_outcome(
                &cfg.ci.gitlab.token,
                thegn_core::secretref::BareAs::Literal,
                "ci:gitlab",
            ),
        )
    };
    let with_credential_notes =
        |mut report: ProbeReport, provider: Provider, mode: CredentialMode| {
            for placement in Placement::ALL {
                report = report.note(ci_credential_report::report(provider, mode, placement).note);
            }
            report
        };
    let kind = cfg.ci.provider;
    if kind.is_reserved() {
        return vec![ProbeReport::reserved("ci", kind.as_str())];
    }
    match kind {
        CiProviderKind::None => {
            vec![ProbeReport::new("ci", "none", Availability::Ready).note("CI inspection disabled")]
        }
        CiProviderKind::Auto => vec![with_credential_notes(
            ProbeReport::new("ci", "auto", Availability::Ready)
                .note("resolved per worktree from the origin host / CI files"),
            Provider::Gitlab,
            gitlab_mode(),
        )],
        explicit => match system_for_kind(explicit)
            .and_then(|system| client_for_system_with_config(system, &cfg.ci))
        {
            Some(c) => {
                let provider = match explicit {
                    CiProviderKind::Github => Provider::Github,
                    CiProviderKind::Gitlab => Provider::Gitlab,
                    _ => return vec![c.probe()],
                };
                let mode = match provider {
                    Provider::Github => CredentialMode::GithubCliManaged,
                    Provider::Gitlab => gitlab_mode(),
                };
                vec![with_credential_notes(c.probe(), provider, mode)]
            }
            None => vec![ProbeReport::new(
                "ci",
                explicit.as_str(),
                Availability::Unavailable("no client for this kind".into()),
            )],
        },
    }
}

fn forge_probes(cfg: &Config) -> Vec<ProbeReport> {
    crate::forge::probes(cfg)
}

fn issue_probes(cfg: &Config) -> Vec<ProbeReport> {
    use crate::issue::IssueCaps;
    use thegn_core::config_issues::IssueProviderKind;
    cfg.issues
        .active_accounts()
        .into_iter()
        .map(|a| {
            let id = format!("{}:{}", a.provider.as_str(), a.name);
            if a.provider.is_reserved() {
                return ProbeReport::reserved("issues", &id);
            }
            match a.provider {
                IssueProviderKind::None => ProbeReport::new("issues", id, Availability::Ready)
                    .with_caps(&IssueCaps::default()),
                IssueProviderKind::Github => {
                    ProbeReport::new("issues", id, binary_availability("gh")).with_caps(
                        &IssueCaps {
                            patch_status: true,
                            patch_title: true,
                            ..Default::default()
                        },
                    )
                }
                IssueProviderKind::Linear | IssueProviderKind::Jira | IssueProviderKind::Kaneo => {
                    let avail =
                        if a.token.trim().is_empty() && a.provider != IssueProviderKind::Kaneo {
                            Availability::Unavailable("no token configured".into())
                        } else {
                            Availability::Ready
                        };
                    let caps = match a.provider {
                        IssueProviderKind::Kaneo => IssueCaps {
                            comments: true,
                            labels: true,
                            patch_status: true,
                            patch_title: true,
                            patch_priority: true,
                            ..Default::default()
                        },
                        IssueProviderKind::Linear => IssueCaps {
                            patch_status: true,
                            patch_title: true,
                            patch_priority: true,
                            ..Default::default()
                        },
                        IssueProviderKind::Jira => IssueCaps {
                            patch_status: true,
                            patch_title: true,
                            ..Default::default()
                        },
                        _ => IssueCaps::default(),
                    };
                    ProbeReport::new("issues", id, avail)
                        .with_caps(&caps)
                        .note("network provider; not probed offline")
                }
            }
        })
        .collect()
}

fn calendar_probes(cfg: &Config) -> Vec<ProbeReport> {
    use thegn_core::config_calendar::CalendarProviderKind;
    cfg.calendar
        .active_accounts()
        .into_iter()
        .map(|a| {
            let id = format!("{}:{}", a.provider.as_str(), a.name);
            if a.provider.is_reserved() {
                return ProbeReport::reserved("calendar", &id);
            }
            match a.provider {
                CalendarProviderKind::None => ProbeReport::new("calendar", id, Availability::Ready),
                CalendarProviderKind::Ics => ProbeReport::new(
                    "calendar",
                    id,
                    ics_availability(&a.path, &thegn_core::util::home()),
                ),
                CalendarProviderKind::IcsUrl | CalendarProviderKind::CalDav => {
                    ProbeReport::new("calendar", id, Availability::Ready)
                        .note("network provider; not probed offline")
                }
                CalendarProviderKind::Command => {
                    let bin = a.command.first().cloned().unwrap_or_default();
                    let avail = if bin.is_empty() {
                        Availability::Unavailable("no command configured".into())
                    } else if bin.contains('/') {
                        if std::path::Path::new(&bin).exists() {
                            Availability::Ready
                        } else {
                            Availability::Unavailable(format!("command not found: {bin}"))
                        }
                    } else {
                        binary_availability(&bin)
                    };
                    ProbeReport::new("calendar", id, avail)
                }
            }
        })
        .collect()
}

/// An `ics` account's path as the backend reads it: a leading `~` expands
/// against `home` (the backend's `expand_tilde`), so `path = "~/cal.ics"` is
/// not reported missing while the calendar itself loads fine.
fn ics_availability(path: &str, home: &std::path::Path) -> Availability {
    let expanded = thegn_core::util::expand_tilde_in(path, home);
    let is_file_or_dir = std::fs::symlink_metadata(&expanded).is_ok_and(|metadata| {
        let kind = metadata.file_type();
        kind.is_file() || kind.is_dir()
    });
    if !path.trim().is_empty() && is_file_or_dir {
        Availability::Ready
    } else {
        Availability::Unavailable(format!("ics file not found: {path}"))
    }
}

/// The weather seam. Nothing is reported while `[weather] enabled = false` —
/// an unconfigured optional feature is not a doctor finding, and reporting one
/// would put a row in every default `doctor` run for a feature nobody asked
/// for.
///
/// Offline by contract: the implemented backend is keyless and probing it
/// would be a network round trip, so this is a pure config read.
fn weather_probes(cfg: &Config) -> Vec<ProbeReport> {
    use crate::weather::wttr_in::PROVIDER_ID;
    use thegn_core::config_weather::WeatherProviderKind;
    let w = &cfg.weather;
    if !w.enabled {
        return Vec::new();
    }
    // A config *file* cannot currently reach this arm: a reserved `provider`
    // value warns and deserializes to `none` (design §6.3). It exists for shape
    // parity with the other seams and for a programmatically-built `Config`.
    if w.provider.is_reserved() {
        return vec![ProbeReport::reserved("weather", w.provider.as_str())];
    }
    match w.provider {
        WeatherProviderKind::None => vec![ProbeReport::new(
            "weather",
            "none",
            Availability::Unavailable("[weather] provider = \"none\" — nothing to fetch".into()),
        )],
        WeatherProviderKind::WttrIn => vec![
            // The id comes from the backend, so the vendor token is spelled in
            // exactly one file.
            ProbeReport::new("weather", PROVIDER_ID, Availability::Ready)
                .note("keyless; not probed offline")
                // The location itself is never printed — it is the one piece of
                // user data this feature handles.
                .note(if w.location.trim().is_empty() {
                    "location: inferred from request IP"
                } else {
                    "location: as configured"
                }),
        ],
        // Reserved kinds returned above; exhaustive so a new kind is a compile
        // error rather than a silently missing report.
        WeatherProviderKind::OpenMeteo | WeatherProviderKind::OpenWeatherMap => {
            vec![ProbeReport::reserved("weather", w.provider.as_str())]
        }
    }
}

fn git_probes(cfg: &Config) -> Vec<ProbeReport> {
    let selected = crate::git::backend_for(cfg.git.backend);
    let mut out = vec![
        selected
            .probe()
            .note(format!("[git] backend = {}", cfg.git.backend.as_str())),
    ];
    // The write engine is always the CLI; show it when it isn't the selection.
    if selected.probe().id != "cli" {
        out.push(crate::git::CliGit.probe().note("writes (always)"));
    }
    out
}

fn editor_probes(cfg: &Config) -> Vec<ProbeReport> {
    let selected = thegn_core::editor::editor_for(cfg);
    let selected_id = selected.id();
    let mut reports = thegn_core::editor::providers::probes(cfg.editor.open_in);
    if matches!(selected_id, "template" | "tool" | "visual" | "env" | "vi") {
        reports.push(selected.probe());
    }
    for report in &mut reports {
        if report.id == selected_id {
            report.notes.push(format!(
                "selected; [editor] provider = {}, open_in = {}",
                cfg.editor.provider.as_str(),
                cfg.editor.open_in.as_str()
            ));
        }
    }
    reports
}

/// A sandbox backend's probe, enriched with the runtime-state truth
/// (`sandbox_support::classify`): "installed but not running" reports
/// `Degraded` with the remedy instead of masquerading as ready — the same
/// honesty rule the pane labels follow (`sandbox_truth`).
///
/// The row also carries the sandbox seam's container-events cap (THE-79):
/// a static property of the backend's profile-table row, attached before the
/// state classification so it rides every path out of here — an uninstalled
/// podman still *implements* events. Caps shape: `caps.events` is `true`
/// (implemented), the reservation reason (reserved), or `false` (no stream).
fn sandbox_backend_probe(b: thegn_core::sandbox::Backend) -> ProbeReport {
    use thegn_core::sandbox_events::EventsCap;
    use thegn_core::sandbox_support::{BackendState, classify, remedy};
    let base = b.probe();
    let base = match b.profile().events {
        EventsCap::Yes => {
            let id = b.events().map(|t| t.id()).unwrap_or(b.label());
            base.note(format!("events: exec+network audit ({id})"))
                .with_caps(&serde_json::json!({ "events": true }))
        }
        EventsCap::Reserved(reason) => base
            .note(format!("events: reserved — {reason}"))
            .with_caps(&serde_json::json!({ "events": reason })),
        EventsCap::No => base.with_caps(&serde_json::json!({ "events": false })),
    };
    let state = classify(
        b,
        &thegn_core::placement::Placement::Local,
        thegn_core::sandbox_backend::host_os(),
    );
    let availability = match state {
        BackendState::Ready => Availability::Ready,
        BackendState::NotRunning => Availability::Degraded("installed but not running".into()),
        BackendState::NotInstalled => return base, // which-based reason already right
        BackendState::Unsupported => Availability::Unavailable("not supported on this OS".into()),
        BackendState::Unreachable => Availability::Unavailable("runtime unreachable".into()),
    };
    let mut report = ProbeReport {
        availability,
        ..base
    };
    if let Some(r) = remedy(b, state) {
        report = report.note(r);
    }
    report
}

fn sandbox_probes(cfg: &Config) -> Vec<ProbeReport> {
    use thegn_core::config::SandboxBackend;
    use thegn_core::sandbox::Backend;
    if !cfg.sandbox.enabled {
        return vec![
            ProbeReport::new("sandbox", "disabled", Availability::Ready)
                .note("[sandbox] enabled = false"),
        ];
    }
    let kind = cfg.sandbox.backend;
    if kind.is_reserved() {
        return vec![ProbeReport::reserved("sandbox", kind.as_str())];
    }
    match kind {
        SandboxBackend::Auto => {
            // Report every chain entry so doctor shows what `auto` can pick.
            cfg.sandbox
                .backend_chain
                .iter()
                .map(|name| {
                    // A reserved chain entry (smol, wsl, appcontainer) is never
                    // a candidate; name it reserved rather than unknown.
                    if let Some(reserved) =
                        SandboxBackend::from_str_any(name).filter(|kind| kind.is_reserved())
                    {
                        return ProbeReport::reserved("sandbox", name).note(format!(
                            "[sandbox] backend_chain entry ({})",
                            reserved.as_str()
                        ));
                    }
                    match SandboxBackend::from_str_validated(name)
                        .ok()
                        .and_then(Backend::from_config)
                    {
                        Some(b) => {
                            sandbox_backend_probe(b).note("candidate in [sandbox] backend_chain")
                        }
                        None => ProbeReport::new(
                            "sandbox",
                            name.clone(),
                            Availability::Unavailable("unknown backend_chain entry".into()),
                        ),
                    }
                })
                .collect()
        }
        explicit => match Backend::from_config(explicit) {
            Some(b) => vec![sandbox_backend_probe(b)],
            None => vec![ProbeReport::new(
                "sandbox",
                explicit.as_str(),
                Availability::Unavailable("no backend for this kind".into()),
            )],
        },
    }
}

fn media_probes(cfg: &Config) -> Vec<ProbeReport> {
    use thegn_core::config::MediaBackendKind;
    if !cfg.media.enabled {
        return vec![
            ProbeReport::new("media", "disabled", Availability::Ready)
                .note("[media] enabled = false"),
        ];
    }
    let kind = cfg.media.backend;
    if kind.is_reserved() {
        return vec![ProbeReport::reserved("media", kind.as_str())];
    }
    let (avail, note) = match kind {
        MediaBackendKind::Auto => (
            Availability::Ready,
            "resolved at runtime (mpris → playerctl → mpv/mpd)",
        ),
        MediaBackendKind::None => (Availability::Ready, "media control disabled"),
        MediaBackendKind::Mpris => (
            if cfg!(target_os = "linux") {
                Availability::Ready
            } else {
                Availability::Unavailable("MPRIS is Linux-only".into())
            },
            "native D-Bus, falls back to `playerctl`",
        ),
        MediaBackendKind::Mpv => (Availability::Ready, "JSON IPC socket; probed on connect"),
        MediaBackendKind::Mpd => (Availability::Ready, "MPD protocol; probed on connect"),
        MediaBackendKind::Smtc => (
            if cfg!(windows) {
                Availability::Ready
            } else {
                Availability::Unavailable("SMTC is Windows-only".into())
            },
            "",
        ),
        MediaBackendKind::AppleScript => (
            if cfg!(target_os = "macos") {
                binary_availability("osascript")
            } else {
                Availability::Unavailable("AppleScript is macOS-only".into())
            },
            "",
        ),
        MediaBackendKind::Spotify => return vec![ProbeReport::reserved("media", "spotify")],
        // Reserved kinds returned above; exhaustive so a new kind is a compile error.
        MediaBackendKind::Jellyfin => return vec![ProbeReport::reserved("media", "jellyfin")],
    };
    let r = ProbeReport::new("media", kind.as_str(), avail);
    vec![if note.is_empty() { r } else { r.note(note) }]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hermetic_config() -> Config {
        let mut cfg = Config::default();
        cfg.host_discovery.tailnet.enabled = false;
        cfg.managed_tools.insert(
            "bugstalker".into(),
            thegn_core::managed_tool::ToolOverride {
                path: "/fixture/bs".into(),
                args: Vec::new(),
            },
        );
        cfg
    }

    #[test]
    fn default_config_reports_every_seam_once_and_nothing_reserved() {
        let mut cfg = hermetic_config();
        // Keep the probe hermetic: don't shell out to a real `tailscale` client
        // from a unit test (the disabled path still reports the seam).
        cfg.host_discovery.tailnet.enabled = false;
        let reports = probes(&cfg);
        let seams: std::collections::BTreeSet<&str> =
            reports.iter().map(|r| r.seam.as_str()).collect();
        for s in [
            "ci",
            "forge",
            "git",
            "editor",
            "files",
            "sandbox",
            "media",
            "host_discovery",
            "debug",
        ] {
            assert!(seams.contains(s), "missing seam {s}: {reports:?}");
        }
        assert!(
            reports
                .iter()
                .all(|r| !matches!(&r.availability, Availability::Unavailable(x) if x.contains("reserved"))),
            "{reports:?}"
        );
        // JSON shape doctor prints.
        let v = serde_json::to_value(&reports).unwrap();
        assert!(v[0]["seam"].is_string() && v[0]["availability"]["state"].is_string());
    }

    #[test]
    fn http_voice_probe_refuses_credentialed_plaintext_non_loopback() {
        let cfg = Config {
            voice: thegn_core::config::VoiceConfig {
                enabled: true,
                kind: thegn_core::config::VoiceKind::Http,
                endpoint: "http://stt.example/transcribe".into(),
                credential: Some("env:VOICE_TOKEN".into()),
                ..Default::default()
            },
            ..hermetic_config()
        };
        let report = voice_probes(&cfg)
            .into_iter()
            .find(|report| report.seam == "voice")
            .unwrap();
        assert!(report.availability.is_unavailable());
        assert!(
            matches!(report.availability, Availability::Unavailable(ref text) if text.contains("use https"))
        );
    }

    #[test]
    fn sandbox_report_carries_the_events_cap() {
        use thegn_core::sandbox_events::EventsCap;
        // The sandbox row reports the seam's container-events cap (THE-79):
        // podman implements the op (note + `caps.events == true`), docker is
        // reserved (the reason is both the note and the caps value), the
        // process wrappers have no event stream (`caps.events == false`, no
        // note). The bit is a static profile-table property, so every
        // assertion holds whether or not the runtime is installed here.
        let row = |backend| {
            let mut cfg = hermetic_config();
            cfg.sandbox.enabled = true;
            cfg.sandbox.backend = backend;
            let mut r = sandbox_probes(&cfg);
            crate::conformance::assert_report_invariants(&r);
            assert_eq!(r.len(), 1, "{r:?}");
            let r = r.pop().unwrap();
            assert_eq!(r.seam, "sandbox");
            r
        };

        // podman: implemented — one note naming the transport, caps true.
        let podman = row(thegn_core::config::SandboxBackend::Podman);
        assert_eq!(podman.id, "podman-rootless");
        let events_notes = || {
            podman
                .notes
                .iter()
                .filter(|n| n.starts_with("events:"))
                .count()
        };
        assert_eq!(events_notes(), 1, "{podman:?}");
        let note = podman
            .notes
            .iter()
            .find(|n| n.starts_with("events:"))
            .unwrap();
        assert!(note.contains("exec+network audit"), "{note}");
        assert_eq!(podman.caps["events"], serde_json::json!(true));

        // docker: reserved — the reason rides the note and is the caps value.
        let docker = row(thegn_core::config::SandboxBackend::Docker);
        let note = docker
            .notes
            .iter()
            .find(|n| n.starts_with("events:"))
            .expect("docker row carries an events-reserved note");
        let reason = note
            .strip_prefix("events: reserved — ")
            .expect("reserved note shape: {note}");
        assert!(!reason.trim().is_empty(), "non-empty reason: {note}");
        assert_eq!(docker.caps["events"], serde_json::json!(reason));

        // bwrap: no container event stream — no events note, caps false.
        let bwrap = row(thegn_core::config::SandboxBackend::Bwrap);
        assert!(
            !bwrap.notes.iter().any(|n| n.starts_with("events:")),
            "{bwrap:?}"
        );
        assert_eq!(bwrap.caps["events"], serde_json::json!(false));

        // Every backend row describes its events cap — the seam rule that an
        // implementation can describe itself — whatever the runtime state,
        // including the not-installed early return (the bit is a static
        // profile-table property, not live state).
        for b in thegn_core::sandbox::Backend::ALL {
            let r = sandbox_backend_probe(b);
            match b.profile().events {
                EventsCap::Yes => {
                    assert!(
                        r.notes.iter().any(|n| n.contains("exec+network audit")),
                        "{b:?}: {r:?}"
                    );
                    assert_eq!(r.caps["events"], serde_json::json!(true), "{b:?}");
                }
                EventsCap::Reserved(reason) => {
                    let want = format!("events: reserved — {reason}");
                    assert!(r.notes.iter().any(|n| n == &want), "{b:?}: {r:?}");
                    assert_eq!(r.caps["events"], serde_json::json!(reason), "{b:?}");
                }
                EventsCap::No => {
                    assert!(
                        !r.notes.iter().any(|n| n.starts_with("events:")),
                        "{b:?}: {r:?}"
                    );
                    assert_eq!(r.caps["events"], serde_json::json!(false), "{b:?}");
                }
            }
        }
    }

    #[test]
    fn sandbox_probes_reports_reserved_chain_entry() {
        let mut cfg = hermetic_config();
        cfg.sandbox.enabled = true;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["smol".into(), "appcontainer".into(), "bogus".into()];
        let reports = sandbox_probes(&cfg);
        crate::conformance::assert_report_invariants(&reports);
        assert_eq!(reports.len(), 3, "{reports:?}");
        for (report, name) in reports.iter().zip(["smol", "appcontainer"]) {
            assert_eq!(report.id, name);
            assert!(
                matches!(&report.availability, Availability::Unavailable(text) if text.contains("is reserved")),
                "{report:?}"
            );
        }
        assert!(
            matches!(&reports[2].availability, Availability::Unavailable(text) if text.contains("unknown")),
            "{:?}",
            reports[2]
        );
    }

    #[test]
    fn host_discovery_reserved_and_disabled_paths() {
        // A reserved discovery kind reports as reserved (never silently omitted).
        let mut cfg = hermetic_config();
        cfg.host_discovery.kind = thegn_core::config::HostDiscoveryKind::Consul;
        let r = host_discovery_probes(&cfg, IdentityDetail::Redacted);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].seam, "host_discovery");
        match &r[0].availability {
            Availability::Unavailable(why) => assert!(why.contains("reserved"), "{why}"),
            other => panic!("{other:?}"),
        }
        // Disabled tailnet: reported (id `tailnet`), Ready, no subprocess.
        let mut off = hermetic_config();
        off.host_discovery.tailnet.enabled = false;
        let r = host_discovery_probes(&off, IdentityDetail::Redacted);
        assert_eq!(r[0].id, "tailnet");
        assert!(r[0].availability.is_ready());
        assert!(r[0].notes.iter().any(|n| n.contains("enabled = false")));
    }

    #[test]
    fn probes_default_is_the_redacted_detail() {
        // The registry default is the redacted view (THE-2682): `probes` is
        // byte-equal to the explicit redacted run, and the detail never
        // changes a row's shape — only the tailnet row's note text carries
        // identity, so both batches hold the cross-seam invariants. With
        // tailnet enabled but the client binary absent the row is Unavailable
        // naming the binary (no subprocess — hermetic), whatever the detail.
        let mut enabled = hermetic_config();
        enabled.host_discovery.tailnet.enabled = true;
        enabled.host_discovery.tailnet.tailscale_bin = "/nonexistent/thegn-no-tailscale-xyz".into();
        for batch in [
            probes(&enabled),
            probes_with_detail(&enabled, IdentityDetail::Redacted),
            probes_with_detail(&enabled, IdentityDetail::Full),
        ] {
            crate::conformance::assert_report_invariants(&batch);
        }
        assert_eq!(
            probes(&enabled),
            probes_with_detail(&enabled, IdentityDetail::Redacted),
            "probes() must delegate with IdentityDetail::Redacted"
        );
        let rows = probes(&enabled);
        let row = rows
            .iter()
            .find(|r| r.seam == "host_discovery")
            .expect("host_discovery row present");
        assert_eq!(row.id, "tailnet");
        assert!(
            matches!(&row.availability, Availability::Unavailable(w) if w.contains("thegn-no-tailscale-xyz")),
            "{row:?}"
        );
    }

    #[test]
    fn reserved_selections_are_reported_as_reserved() {
        let mut cfg = hermetic_config();
        cfg.ci.provider = thegn_core::config::CiProviderKind::Drone;
        cfg.media.enabled = true;
        cfg.media.backend = thegn_core::config::MediaBackendKind::Spotify;
        cfg.sandbox.enabled = true;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Wsl;
        cfg.drawer.kind = Some(thegn_core::config::DrawerKind::Lf);
        cfg.forges.push(thegn_core::config_forge::ForgeConfig {
            name: "codeberg".into(),
            kind: thegn_core::config_forge::ForgeKind::Forgejo,
            ..Default::default()
        });
        let reports = probes(&cfg);
        for (seam, id) in [
            ("ci", "drone"),
            ("media", "spotify"),
            ("sandbox", "wsl"),
            ("files", "lf"),
            ("forge", "forgejo:codeberg"),
        ] {
            let r = reports
                .iter()
                .find(|r| r.seam == seam && r.id == id)
                .unwrap_or_else(|| panic!("{seam}/{id} missing: {reports:?}"));
            match &r.availability {
                Availability::Unavailable(why) => assert!(why.contains("reserved"), "{why}"),
                other => panic!("{seam}/{id}: {other:?}"),
            }
        }
    }

    #[test]
    fn explicit_selections_probe_binaries() {
        let mut cfg = hermetic_config();
        cfg.ci.provider = thegn_core::config::CiProviderKind::Gitlab;
        cfg.sandbox.enabled = true;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Docker;
        cfg.issues
            .issue_accounts
            .push(thegn_core::config_issues::IssueAccount {
                name: "work".into(),
                provider: thegn_core::config_issues::IssueProviderKind::Linear,
                enabled: true,
                token: String::new(),
                ..Default::default()
            });
        let reports = probes(&cfg);
        let ci = reports.iter().find(|r| r.seam == "ci").unwrap();
        assert_eq!(ci.id, "gitlab");
        let sb = reports.iter().find(|r| r.seam == "sandbox").unwrap();
        assert_eq!(sb.id, "docker");
        let iss = reports.iter().find(|r| r.seam == "issues").unwrap();
        assert_eq!(iss.id, "linear:work");
        assert!(matches!(&iss.availability, Availability::Unavailable(w) if w.contains("token")));
    }

    /// `[weather]` is off by default, so a default config reports no weather
    /// row at all; enabling it adds exactly one `Ready` report, and a reserved
    /// or deactivated selection still explains itself. Every batch holds the
    /// cross-seam shape invariants.
    #[test]
    fn weather_reports_only_when_enabled() {
        use thegn_core::config_weather::WeatherProviderKind;
        let mut cfg = hermetic_config();
        cfg.host_discovery.tailnet.enabled = false; // hermetic: no real tailscale exec
        let weather_rows = |rs: &[ProbeReport]| rs.iter().filter(|r| r.seam == "weather").count();

        // Off by default ⇒ no row.
        let reports = probes(&cfg);
        crate::conformance::assert_report_invariants(&reports);
        assert_eq!(weather_rows(&reports), 0, "{reports:?}");

        // Enabled ⇒ exactly one Ready row, and no location in the notes.
        cfg.weather.enabled = true;
        cfg.weather.location = "Reykjavík".into();
        let reports = probes(&cfg);
        crate::conformance::assert_report_invariants(&reports);
        assert_eq!(weather_rows(&reports), 1, "{reports:?}");
        let r = reports.iter().find(|r| r.seam == "weather").unwrap();
        assert_eq!(r.id, crate::weather::wttr_in::PROVIDER_ID);
        assert!(r.availability.is_ready(), "{r:?}");
        assert!(r.notes.iter().any(|n| n.contains("as configured")), "{r:?}");
        assert!(
            !r.notes.iter().any(|n| n.contains("Reykjavík")),
            "the probe leaked the location: {r:?}"
        );

        // No location ⇒ the note says the service infers one.
        cfg.weather.location = String::new();
        let reports = probes(&cfg);
        let r = reports.iter().find(|r| r.seam == "weather").unwrap();
        assert!(r.notes.iter().any(|n| n.contains("request IP")), "{r:?}");

        // `none` ⇒ one row explaining why there is nothing to fetch.
        cfg.weather.provider = WeatherProviderKind::None;
        let reports = probes(&cfg);
        crate::conformance::assert_report_invariants(&reports);
        let r = reports.iter().find(|r| r.seam == "weather").unwrap();
        assert!(matches!(&r.availability, Availability::Unavailable(w) if w.contains("none")));

        // A reserved kind reports as reserved, never silently omitted.
        cfg.weather.provider = WeatherProviderKind::OpenMeteo;
        let reports = probes(&cfg);
        crate::conformance::assert_report_invariants(&reports);
        let r = reports.iter().find(|r| r.seam == "weather").unwrap();
        assert_eq!(r.id, "open_meteo");
        assert!(matches!(&r.availability, Availability::Unavailable(w) if w.contains("reserved")));
    }

    #[test]
    fn configured_ics_probe_expands_home_and_rejects_symlink_sources() {
        use thegn_core::config_calendar::{CalendarAccount, CalendarProviderKind};

        let home = thegn_core::util::home();
        let temp = tempfile::Builder::new()
            .prefix("thegn-ics-probe-")
            .tempdir_in(&home)
            .expect("temporary directory inside the configured home");
        std::fs::write(temp.path().join("cal.ics"), "BEGIN:VCALENDAR\n")
            .expect("calendar fixture");
        let target = temp.path().join("target.ics");
        std::fs::write(&target, "BEGIN:VCALENDAR\n").expect("symlink target fixture");
        let link = temp.path().join("linked.ics");
        thegn_core::fsperm::create_symlink(&target, &link, false)
            .expect("symlink fixture");
        let relative_home_path = temp
            .path()
            .strip_prefix(&home)
            .expect("fixture is under home")
            .join("cal.ics");
        let symlink_home_path = link
            .strip_prefix(&home)
            .expect("fixture is under home")
            .to_string_lossy()
            .into_owned();
        let mut cfg = hermetic_config();
        cfg.calendar.accounts = vec![
            CalendarAccount {
                name: "valid".into(),
                provider: CalendarProviderKind::Ics,
                path: format!("~/{}", relative_home_path.display()),
                ..Default::default()
            },
            CalendarAccount {
                name: "linked".into(),
                provider: CalendarProviderKind::Ics,
                path: format!("~/{symlink_home_path}"),
                ..Default::default()
            },
        ];

        let reports = calendar_probes(&cfg);
        let valid = reports.iter().find(|r| r.id == "ics:valid").unwrap();
        assert!(valid.availability.is_ready(), "{valid:?}");
        let linked = reports.iter().find(|r| r.id == "ics:linked").unwrap();
        assert!(linked.availability.is_unavailable(), "{linked:?}");
    }

    #[test]
    fn binary_availability_names_the_missing_binary() {
        match binary_availability("thegn-definitely-not-a-binary-xyz") {
            Availability::Unavailable(w) => {
                assert!(w.contains("thegn-definitely-not-a-binary-xyz"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn explicit_gitlab_ci_probe_sees_the_configured_token() {
        let mut cfg = hermetic_config();
        cfg.ci.provider = thegn_core::config::CiProviderKind::Gitlab;
        assert!(std::env::var_os("THE541_SURELY_UNSET_VAR").is_none());
        cfg.ci.gitlab.token = "env:THE541_SURELY_UNSET_VAR".into();
        let reports = ci_probes(&cfg);
        let ci = &reports[0];
        assert!(matches!(
            &ci.availability,
            Availability::Unavailable(reason) if reason.contains("[ci.gitlab] token")
        ));

        cfg.ci.provider = thegn_core::config::CiProviderKind::Auto;
        cfg.ci.gitlab.token = "fixture-secret-token".into();
        let reports = ci_probes(&cfg);
        let auto = &reports[0];
        assert_eq!(
            auto.notes
                .iter()
                .filter(|note| note.starts_with("credential placement:"))
                .count(),
            3
        );
        assert!(
            auto.notes
                .iter()
                .all(|note| !note.contains("fixture-secret-token"))
        );
        assert!(
            auto.notes
                .iter()
                .any(|note| { note.contains("configured token is never forwarded to a remote") })
        );
    }

    #[test]
    fn debug_seam_is_reported_once() {
        let reports = probes(&hermetic_config());
        let debug_reports: Vec<_> = reports
            .iter()
            .filter(|report| report.seam == "debug")
            .collect();
        assert_eq!(debug_reports.len(), 1, "{reports:?}");
        assert_eq!(debug_reports[0].id, "bugstalker");
        crate::conformance::assert_report_invariants(&reports);
    }
}
