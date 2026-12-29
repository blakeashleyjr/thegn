//! Bounded proof that local bubblewrap can create the namespaces the sandbox needs.

use crate::sandbox::output_and_stderr_with_timeout;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const NEGATIVE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsernsStatus {
    Available,
    DisabledSysctl(&'static str),
    AppArmorRestricted { bwrap_profile: ProfileState },
    SetuidBwrap,
    Denied(BwrapFailure),
    Unknown(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProfileState {
    LoadedForPath(PathBuf),
    ExtraAvailableNotLoaded,
    Absent,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BwrapFailure {
    UidMapDenied,
    RtmNewaddr,
    NoPermissionNs,
    Other(String),
}

/// The procfs/AppArmor facts used by the classifier. `None` means unreadable.
#[derive(Debug, Clone, Default)]
pub struct HostFacts {
    pub max_user_namespaces: Option<String>,
    pub unprivileged_userns_clone: Option<String>,
    pub apparmor_restrict_unprivileged_userns: Option<String>,
    pub apparmor_enabled: Option<String>,
    pub bwrap_profile: ProfileState,
    pub extra_profile_available: bool,
    pub setuid_bwrap: bool,
}

/// Classify host facts and one attempted bwrap run. This has no filesystem or process effects.
pub fn classify(facts: &HostFacts, run: Option<(bool, String)>) -> UsernsStatus {
    let Some((success, stderr)) = run else {
        return UsernsStatus::Unknown("bwrap probe could not be started or timed out".into());
    };
    if success {
        return if facts.setuid_bwrap {
            UsernsStatus::SetuidBwrap
        } else {
            UsernsStatus::Available
        };
    }
    if facts
        .max_user_namespaces
        .as_deref()
        .and_then(|v| v.trim().parse::<u64>().ok())
        == Some(0)
    {
        return UsernsStatus::DisabledSysctl("user.max_user_namespaces");
    }
    if facts
        .unprivileged_userns_clone
        .as_deref()
        .is_some_and(|v| v.trim() == "0")
    {
        return UsernsStatus::DisabledSysctl("kernel.unprivileged_userns_clone");
    }
    let lower = stderr.to_ascii_lowercase();
    if facts
        .apparmor_enabled
        .as_deref()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("y"))
        && facts
            .apparmor_restrict_unprivileged_userns
            .as_deref()
            .is_some_and(|v| v.trim() == "1")
        && (lower.contains("apparmor") || lower.contains("permission denied"))
    {
        let profile = if matches!(&facts.bwrap_profile, ProfileState::LoadedForPath(_)) {
            facts.bwrap_profile.clone()
        } else if facts.extra_profile_available {
            ProfileState::ExtraAvailableNotLoaded
        } else {
            ProfileState::Absent
        };
        return UsernsStatus::AppArmorRestricted {
            bwrap_profile: profile,
        };
    }
    let failure = if lower.contains("uid_map") || lower.contains("uid map") {
        BwrapFailure::UidMapDenied
    } else if lower.contains("rtm_newaddr") {
        BwrapFailure::RtmNewaddr
    } else if lower.contains("operation not permitted") || lower.contains("permission denied") {
        BwrapFailure::NoPermissionNs
    } else {
        BwrapFailure::Other(stderr)
    };
    UsernsStatus::Denied(failure)
}

#[derive(Clone)]
struct Cached {
    status: UsernsStatus,
    path: Option<PathBuf>,
    at: Instant,
}
fn cache() -> &'static Mutex<Option<Cached>> {
    static CACHE: OnceLock<Mutex<Option<Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cache_generation() -> &'static AtomicU64 {
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    &GENERATION
}

fn probe_guard() -> &'static Mutex<()> {
    static PROBE_GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    PROBE_GUARD.get_or_init(|| Mutex::new(()))
}

/// Whether a probe outcome proves bwrap can sandbox here. A setuid bwrap that
/// ran the probe works without unprivileged user namespaces, so it is as usable
/// as the plain binary (the backend resolver treats both as `Present`).
fn proves_usable(status: &UsernsStatus) -> bool {
    matches!(status, UsernsStatus::Available | UsernsStatus::SetuidBwrap)
}

fn cache_fresh(status: &UsernsStatus, age: Duration) -> bool {
    proves_usable(status) || age < NEGATIVE_TTL
}

fn usable_cached_path(cached: Option<&Cached>) -> Option<PathBuf> {
    cached
        .filter(|cached| proves_usable(&cached.status))
        .and_then(|cached| cached.path.clone())
}

/// Run the shared probe and memoize usable answers (`Available`, `SetuidBwrap`)
/// indefinitely and negative answers for 30 seconds.
pub fn status() -> UsernsStatus {
    memoized_status(cache(), probe_guard(), cache_generation(), probe_uncached)
}

fn memoized_status(
    cache: &Mutex<Option<Cached>>,
    probe_guard: &Mutex<()>,
    generation: &AtomicU64,
    probe: impl FnOnce() -> (UsernsStatus, Option<PathBuf>),
) -> UsernsStatus {
    let _probe_guard = probe_guard
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    memoized_status_after_guard(cache, generation, probe, || {})
}

fn memoized_status_after_guard(
    cache: &Mutex<Option<Cached>>,
    generation: &AtomicU64,
    probe: impl FnOnce() -> (UsernsStatus, Option<PathBuf>),
    before_cache_read: impl FnOnce(),
) -> UsernsStatus {
    let generation_at_start = generation.load(Ordering::Acquire);
    before_cache_read();
    {
        let slot = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = slot.as_ref()
            && cache_fresh(&cached.status, cached.at.elapsed())
        {
            return cached.status.clone();
        }
    }
    let (result, path) = probe();
    let mut slot = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if generation.load(Ordering::Acquire) == generation_at_start {
        *slot = Some(Cached {
            status: result.clone(),
            path,
            at: Instant::now(),
        });
    }
    result
}

/// Forget the process memo after an explicit caller-requested availability recheck.
pub(crate) fn clear_status_cache() {
    invalidate_memo(cache(), cache_generation());
}

fn invalidate_memo(cache: &Mutex<Option<Cached>>, generation: &AtomicU64) {
    generation.fetch_add(1, Ordering::AcqRel);
    *cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Return the selected bwrap path only when the same live proof succeeds.
pub fn usable_path() -> Option<PathBuf> {
    // Runs (or reuses) the live probe so the memo below is populated.
    status();
    usable_cached_path(
        cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref(),
    )
}

/// Resolve the executable path used by the next uncached probe.
pub fn resolved_path() -> Option<PathBuf> {
    // Runs (or reuses) the live probe so the memo below is populated.
    status();
    cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(|cached| cached.path.clone())
}

fn find_bwrap() -> Option<PathBuf> {
    crate::util::which_path("bwrap").map(PathBuf::from)
}

fn probe_uncached() -> (UsernsStatus, Option<PathBuf>) {
    probe_uncached_for_network(false)
}

/// Run a fresh namespace proof with the namespaces required by the selected launch.
/// This bypasses the shared basic proof so `Network::None` also tests `--unshare-net`.
pub(crate) fn launch_status(unshare_net: bool) -> UsernsStatus {
    probe_uncached_for_network(unshare_net).0
}

fn probe_uncached_for_network(unshare_net: bool) -> (UsernsStatus, Option<PathBuf>) {
    let Some(path) = find_bwrap() else {
        return (UsernsStatus::Unknown("bwrap is not on PATH".into()), None);
    };
    let facts = read_facts(&path);
    let argv = launch_probe_argv(&path, unshare_net);
    (
        classify(
            &facts,
            output_and_stderr_with_timeout(&argv, PROBE_TIMEOUT)
                .ok()
                .map(|(ok, _, err)| (ok, err)),
        ),
        Some(path),
    )
}

fn launch_probe_argv(path: &Path, unshare_net: bool) -> Vec<String> {
    let mut argv = vec![
        path.to_string_lossy().into_owned(),
        "--unshare-user".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-uts".into(),
    ];
    // The terminal launch uses this whenever network access resolves to None.
    if unshare_net {
        argv.push("--unshare-net".into());
    }
    argv.extend([
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--".into(),
        "true".into(),
    ]);
    argv
}

fn read_facts(path: &Path) -> HostFacts {
    let read = |p: &str| -> Option<String> { std::fs::read_to_string(p).ok() };
    let loaded = PathBuf::from("/etc/apparmor.d/bwrap-userns-restrict");
    let extra = PathBuf::from("/usr/share/apparmor/extra-profiles/bwrap-userns-restrict");
    let bwrap_profile = if loaded.is_file() {
        ProfileState::LoadedForPath(path.to_path_buf())
    } else if extra.is_file() {
        ProfileState::ExtraAvailableNotLoaded
    } else {
        ProfileState::Absent
    };
    HostFacts {
        max_user_namespaces: read("/proc/sys/user/max_user_namespaces"),
        unprivileged_userns_clone: read("/proc/sys/kernel/unprivileged_userns_clone"),
        apparmor_restrict_unprivileged_userns: read(
            "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
        ),
        apparmor_enabled: read("/sys/module/apparmor/parameters/enabled"),
        bwrap_profile,
        extra_profile_available: extra.is_file(),
        setuid_bwrap: is_setuid(path),
    }
}

#[cfg(unix)]
fn is_setuid(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o4000 != 0)
}
#[cfg(not(unix))]
fn is_setuid(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[test]
    fn launch_probe_includes_network_namespace_only_when_requested() {
        let path = Path::new("/usr/bin/bwrap");
        let ordinary = launch_probe_argv(path, false);
        let isolated_network = launch_probe_argv(path, true);
        assert!(!ordinary.iter().any(|arg| arg == "--unshare-net"));
        assert!(isolated_network.iter().any(|arg| arg == "--unshare-net"));
    }

    #[test]
    fn classifies_restricted_ubuntu_apparmor() {
        let facts = HostFacts {
            apparmor_enabled: Some("Y".into()),
            apparmor_restrict_unprivileged_userns: Some("1".into()),
            extra_profile_available: true,
            ..Default::default()
        };
        assert_eq!(
            classify(
                &facts,
                Some((false, "bwrap: Permission denied (AppArmor)".into()))
            ),
            UsernsStatus::AppArmorRestricted {
                bwrap_profile: ProfileState::ExtraAvailableNotLoaded
            }
        );
    }
    #[test]
    fn classifies_disabled_namespace_sysctl() {
        let facts = HostFacts {
            unprivileged_userns_clone: Some("0".into()),
            ..Default::default()
        };
        assert_eq!(
            classify(&facts, Some((false, String::new()))),
            UsernsStatus::DisabledSysctl("kernel.unprivileged_userns_clone")
        );
    }
    #[test]
    fn classifies_seccomp_denial() {
        assert_eq!(
            classify(
                &HostFacts::default(),
                Some((false, "unshare: Operation not permitted".into()))
            ),
            UsernsStatus::Denied(BwrapFailure::NoPermissionNs)
        );
    }
    #[test]
    fn classifies_healthy_host_and_unusable_binary() {
        assert_eq!(
            classify(&HostFacts::default(), Some((true, String::new()))),
            UsernsStatus::Available
        );
        assert!(matches!(
            classify(&HostFacts::default(), Some((false, "bad flag".into()))),
            UsernsStatus::Denied(_)
        ));
    }

    #[test]
    fn successful_setuid_bwrap_probe_is_usable() {
        let facts = HostFacts {
            setuid_bwrap: true,
            ..Default::default()
        };
        assert_eq!(
            classify(&facts, Some((true, String::new()))),
            UsernsStatus::SetuidBwrap
        );
    }

    #[test]
    fn setuid_bwrap_is_memoized_and_reported_as_usable() {
        // Regression: a setuid bwrap that passed the probe was re-probed every
        // 30 seconds and `usable_path` returned `None`, so callers such as the
        // managed-tool installer refused a bwrap the backend resolver selects.
        assert!(cache_fresh(
            &UsernsStatus::SetuidBwrap,
            Duration::from_secs(86_400)
        ));
        let path = PathBuf::from("/usr/bin/bwrap");
        let cached = |status| Cached {
            status,
            path: Some(path.clone()),
            at: Instant::now(),
        };
        assert_eq!(
            usable_cached_path(Some(&cached(UsernsStatus::SetuidBwrap))),
            Some(path.clone())
        );
        assert_eq!(
            usable_cached_path(Some(&cached(UsernsStatus::Available))),
            Some(path.clone())
        );
        assert_eq!(
            usable_cached_path(Some(&cached(UsernsStatus::Denied(
                BwrapFailure::NoPermissionNs
            )))),
            None
        );
        assert_eq!(usable_cached_path(None), None);
    }

    #[test]
    fn memo_keeps_positive_and_reprobes_negative_after_thirty_seconds() {
        assert!(cache_fresh(
            &UsernsStatus::Available,
            Duration::from_secs(86_400)
        ));
        assert!(cache_fresh(
            &UsernsStatus::Denied(BwrapFailure::NoPermissionNs),
            Duration::from_secs(29)
        ));
        assert!(!cache_fresh(
            &UsernsStatus::Denied(BwrapFailure::NoPermissionNs),
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn status_waits_for_cache_lock_contention_instead_of_returning_unknown() {
        let cache = Arc::new(Mutex::new(None));
        let generation = Arc::new(AtomicU64::new(0));
        let held = cache.lock().unwrap();
        let worker_cache = Arc::clone(&cache);
        let worker_generation = Arc::clone(&generation);
        let (attempted_tx, attempted_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            memoized_status_after_guard(
                &worker_cache,
                &worker_generation,
                || {
                    (
                        UsernsStatus::Available,
                        Some(PathBuf::from("/usr/bin/bwrap")),
                    )
                },
                || attempted_tx.send(()).unwrap(),
            )
        });
        attempted_rx.recv().unwrap();
        drop(held);
        assert_eq!(worker.join().unwrap(), UsernsStatus::Available);
    }

    #[test]
    fn refresh_during_probe_does_not_repopulate_stale_cache() {
        let cache = Arc::new(Mutex::new(None));
        let generation = Arc::new(AtomicU64::new(0));
        let probe_guard = Arc::new(Mutex::new(()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_cache = Arc::clone(&cache);
        let worker_generation = Arc::clone(&generation);
        let worker_guard = Arc::clone(&probe_guard);
        let worker = std::thread::spawn(move || {
            memoized_status(&worker_cache, &worker_guard, &worker_generation, || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                (UsernsStatus::Denied(BwrapFailure::NoPermissionNs), None)
            })
        });
        started_rx.recv().unwrap();
        invalidate_memo(&cache, &generation);
        release_tx.send(()).unwrap();
        assert_eq!(
            worker.join().unwrap(),
            UsernsStatus::Denied(BwrapFailure::NoPermissionNs)
        );
        assert!(cache.lock().unwrap().is_none());
    }

    #[test]
    fn overlapping_status_requests_share_one_probe() {
        let cache = Arc::new(Mutex::new(None));
        let generation = Arc::new(AtomicU64::new(0));
        let probe_guard = Arc::new(Mutex::new(()));
        let probes = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_cache = Arc::clone(&cache);
        let first_generation = Arc::clone(&generation);
        let first_guard = Arc::clone(&probe_guard);
        let first_probes = Arc::clone(&probes);
        let first = std::thread::spawn(move || {
            memoized_status(&first_cache, &first_guard, &first_generation, || {
                first_probes.fetch_add(1, Ordering::Relaxed);
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                (
                    UsernsStatus::Available,
                    Some(PathBuf::from("/usr/bin/bwrap")),
                )
            })
        });
        started_rx.recv().unwrap();
        let second_cache = Arc::clone(&cache);
        let second_generation = Arc::clone(&generation);
        let second_guard = Arc::clone(&probe_guard);
        let second_probes = Arc::clone(&probes);
        let second = std::thread::spawn(move || {
            memoized_status(&second_cache, &second_guard, &second_generation, || {
                second_probes.fetch_add(1, Ordering::Relaxed);
                (
                    UsernsStatus::Available,
                    Some(PathBuf::from("/usr/bin/bwrap")),
                )
            })
        });
        release_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap(), UsernsStatus::Available);
        assert_eq!(second.join().unwrap(), UsernsStatus::Available);
        assert_eq!(probes.load(Ordering::Relaxed), 1);
    }
}
