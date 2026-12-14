//! Bounded proof that local bubblewrap can create the namespaces the sandbox needs.

use crate::sandbox::output_and_stderr_with_timeout;
use std::path::{Path, PathBuf};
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

fn probe_guard() -> &'static Mutex<()> {
    static PROBE_GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    PROBE_GUARD.get_or_init(|| Mutex::new(()))
}

fn cache_fresh(status: &UsernsStatus, age: Duration) -> bool {
    *status == UsernsStatus::Available || age < NEGATIVE_TTL
}

/// Run the shared probe and memoize Present indefinitely and negative answers for 30 seconds.
pub fn status() -> UsernsStatus {
    memoized_status(cache(), probe_guard(), probe_uncached)
}

fn memoized_status(
    cache: &Mutex<Option<Cached>>,
    probe_guard: &Mutex<()>,
    probe: impl FnOnce() -> (UsernsStatus, Option<PathBuf>),
) -> UsernsStatus {
    let _probe_guard = probe_guard
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    {
        let slot = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = slot.as_ref()
            && cache_fresh(&cached.status, cached.at.elapsed())
        {
            return cached.status.clone();
        }
    }
    let (result, path) = probe();
    *cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Cached {
        status: result.clone(),
        path,
        at: Instant::now(),
    });
    result
}

/// Forget the process memo after an explicit caller-requested availability recheck.
pub(crate) fn clear_status_cache() {
    let _probe_guard = probe_guard()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Return the selected bwrap path only when the same live proof succeeds.
pub fn usable_path() -> Option<PathBuf> {
    // Runs (or reuses) the live probe so the memo below is populated.
    status();
    cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .filter(|cached| cached.status == UsernsStatus::Available)
        .and_then(|cached| cached.path.clone())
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
    let Some(path) = find_bwrap() else {
        return (UsernsStatus::Unknown("bwrap is not on PATH".into()), None);
    };
    let facts = read_facts(&path);
    let argv = vec![
        path.to_string_lossy().into_owned(),
        "--unshare-user".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-uts".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--".into(),
        "true".into(),
    ];
    (
        classify(
            &facts,
            output_and_stderr_with_timeout(&argv, PROBE_TIMEOUT).map(|(ok, _, err)| (ok, err)),
        ),
        Some(path),
    )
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
        let probe_guard = Arc::new(Mutex::new(()));
        let held = cache.lock().unwrap();
        let worker_cache = Arc::clone(&cache);
        let worker_guard = Arc::clone(&probe_guard);
        let worker = std::thread::spawn(move || {
            memoized_status(&worker_cache, &worker_guard, || {
                (UsernsStatus::Available, Some(PathBuf::from("/usr/bin/bwrap")))
            })
        });
        drop(held);
        assert_eq!(worker.join().unwrap(), UsernsStatus::Available);
    }
}
