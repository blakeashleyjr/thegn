//! Daily, best-effort check for a newer GitHub release.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const RELEASE_URL: &str = "https://api.github.com/repos/blakeashleyjr/thegn/releases?per_page=10";
const CACHE_TTL_SECS: u64 = 24 * 60 * 60;

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
struct Cache {
    checked_at: i64,
    latest: Option<String>,
    #[serde(default)]
    stable_latest: Option<String>,
    #[serde(default)]
    prerelease_latest: Option<String>,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    include_prereleases: bool,
    #[serde(default)]
    last_check: Option<CheckResult>,
    #[serde(default)]
    stable_check: Option<CheckResult>,
    #[serde(default)]
    prerelease_check: Option<CheckResult>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckResult {
    ReleaseFound,
    NoReleaseFound,
    RequestError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub version: String,
    pub command: String,
}

#[derive(Default)]
struct NoticeState {
    notice: Option<Notice>,
    dismissed: bool,
}

fn state() -> &'static Mutex<NoticeState> {
    static STATE: OnceLock<Mutex<NoticeState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(NoticeState::default()))
}

trait ReleaseSource {
    fn latest(&self, etag: Option<&str>, include_prereleases: bool) -> Result<ReleaseResult, ()>;
}

struct ReleaseResult {
    latest: Option<String>,
    stable_latest: Option<String>,
    prerelease_latest: Option<String>,
    etag: Option<String>,
    check: CheckResult,
    stable_check: CheckResult,
    prerelease_check: CheckResult,
    not_modified: bool,
}

struct GithubRelease;

impl ReleaseSource for GithubRelease {
    fn latest(&self, etag: Option<&str>, include_prereleases: bool) -> Result<ReleaseResult, ()> {
        fetch_latest_with_etag(
            RELEASE_URL,
            Duration::from_secs(5),
            etag,
            include_prereleases,
        )
    }
}

#[cfg(test)]
fn fetch_latest(url: &str) -> Result<String, ()> {
    fetch_latest_with_timeout(url, Duration::from_secs(5))
}

#[cfg(test)]
fn fetch_latest_with_timeout(url: &str, timeout: Duration) -> Result<String, ()> {
    let result = fetch_latest_with_etag(url, timeout, None, true)?;
    result.latest.ok_or(())
}

fn fetch_latest_with_etag(
    url: &str,
    timeout: Duration,
    etag: Option<&str>,
    include_prereleases: bool,
) -> Result<ReleaseResult, ()> {
    let client = thegn_svc::blocking_reqwest_client_builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .user_agent(concat!("thegn/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| ())?;
    let mut request = client
        .get(url)
        .timeout(timeout)
        .header(reqwest::header::ACCEPT, "*/*");
    if let Some(etag) = etag {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let response = request.send().map_err(|_| ())?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(ReleaseResult {
            latest: None,
            stable_latest: None,
            prerelease_latest: None,
            etag: response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .or_else(|| etag.map(str::to_owned)),
            check: CheckResult::ReleaseFound,
            stable_check: CheckResult::ReleaseFound,
            prerelease_check: CheckResult::ReleaseFound,
            not_modified: true,
        });
    }
    if !response.status().is_success() {
        return Err(());
    }
    let response_etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        draft: bool,
        prerelease: bool,
    }
    let releases: Vec<Release> = response.json().map_err(|_| ())?;
    let mut malformed_stable_tag = false;
    let mut malformed_prerelease_tag = false;
    let versions = releases
        .into_iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            let tag = release.tag_name.trim_start_matches('v').to_owned();
            if let Some(version) = parse_version(&tag) {
                Some((version, tag, release.prerelease))
            } else {
                malformed_stable_tag |= !release.prerelease;
                malformed_prerelease_tag = true;
                None
            }
        })
        .collect::<Vec<_>>();
    let select = |stable_only: bool| {
        versions
            .iter()
            .filter(|(version, _, marked_pre)| {
                !stable_only || (version.3 == u64::MAX && !*marked_pre)
            })
            .max_by_key(|(version, _, _)| *version)
            .map(|(_, tag, _)| tag.clone())
    };
    let stable_latest = select(true);
    let prerelease_latest = select(false);
    let latest = if include_prereleases {
        prerelease_latest.clone()
    } else {
        stable_latest.clone()
    };
    let channel_check = |selected: &Option<String>, malformed: bool| {
        if selected.is_some() {
            CheckResult::ReleaseFound
        } else if malformed {
            CheckResult::RequestError
        } else {
            CheckResult::NoReleaseFound
        }
    };
    let stable_check = channel_check(&stable_latest, malformed_stable_tag);
    let prerelease_check = channel_check(&prerelease_latest, malformed_prerelease_tag);
    let check = if include_prereleases {
        prerelease_check
    } else {
        stable_check
    };
    Ok(ReleaseResult {
        latest,
        stable_latest,
        prerelease_latest,
        etag: response_etag,
        check,
        stable_check,
        prerelease_check,
        not_modified: false,
    })
}

fn spawn_check(enabled: bool, check: impl FnOnce() + Send + 'static) {
    if enabled {
        drop(thegn_core::thread_name::spawn_named("thegn-update", check));
    }
}

#[cfg(test)]
fn latest_at(url: &str) -> Result<String, ()> {
    fetch_latest(url)
}

fn cache_path() -> PathBuf {
    thegn_core::util::xdg_state_home()
        .join("thegn")
        .join("update-check.json")
}

fn read_cache(path: &Path) -> Option<Cache> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_cache(path: &Path, cache: &Cache) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(cache) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        // The release cache is advisory: a failed rename keeps the old copy.
        if let Err(error) = std::fs::rename(tmp, path) {
            tracing::debug!(target: "thegn::update", %error, "release cache rename failed");
        }
    }
}

fn cache_fresh(cache: &Cache, now: i64) -> bool {
    now >= cache.checked_at && now.saturating_sub(cache.checked_at) < CACHE_TTL_SECS as i64
}

fn latest_version<S: ReleaseSource>(
    source: &S,
    path: &Path,
    now: i64,
    include_prereleases: bool,
) -> Option<String> {
    let _lock = cache_lock(path)?;
    let cached = read_cache(path);
    if let Some(cache) = cached
        .as_ref()
        .filter(|cache| cache_fresh(cache, now) && cache.last_check.is_some())
    {
        return selection(cache, include_prereleases);
    }
    let cached_etag = cached
        .as_ref()
        .filter(|c| c.stable_latest.is_some() || c.prerelease_latest.is_some())
        .and_then(|cache| cache.etag.clone());
    match source.latest(cached_etag.as_deref(), include_prereleases) {
        Ok(result) if result.latest.is_none() => {
            let previous = if result.check != CheckResult::NoReleaseFound {
                cached
                    .as_ref()
                    .and_then(|cache| selection(cache, include_prereleases))
            } else {
                None
            };
            write_cache(
                path,
                &Cache {
                    checked_at: now,
                    latest: previous.clone(),
                    // The release list is shared by both channels: a fetch
                    // that found nothing for this channel still carries the
                    // other channel's answer, which must survive the TTL.
                    stable_latest: if result.not_modified {
                        cached.as_ref().and_then(|c| c.stable_latest.clone())
                    } else if result.check == CheckResult::NoReleaseFound {
                        result.stable_latest
                    } else {
                        result
                            .stable_latest
                            .or_else(|| cached.as_ref().and_then(|c| c.stable_latest.clone()))
                    },
                    prerelease_latest: if result.not_modified {
                        cached.as_ref().and_then(|c| c.prerelease_latest.clone())
                    } else if result.check == CheckResult::NoReleaseFound {
                        result.prerelease_latest
                    } else {
                        result
                            .prerelease_latest
                            .or_else(|| cached.as_ref().and_then(|c| c.prerelease_latest.clone()))
                    },
                    etag: result.etag,
                    include_prereleases,
                    last_check: if result.not_modified {
                        cached
                            .as_ref()
                            .map(|c| check_outcome(c, include_prereleases))
                    } else {
                        Some(result.check)
                    },
                    stable_check: if result.not_modified {
                        cached
                            .as_ref()
                            .and_then(|c| check_outcome(c, false))
                            .or(Some(result.stable_check))
                    } else {
                        Some(result.stable_check)
                    },
                    prerelease_check: if result.not_modified {
                        cached
                            .as_ref()
                            .and_then(|c| check_outcome(c, true))
                            .or(Some(result.prerelease_check))
                    } else {
                        Some(result.prerelease_check)
                    },
                },
            );
            previous
        }
        Ok(result)
            if result
                .latest
                .as_deref()
                .is_some_and(|latest| parse_version(latest.trim_start_matches('v')).is_some()) =>
        {
            let latest = result
                .latest
                .clone()
                .unwrap_or_default()
                .trim_start_matches('v')
                .to_owned();
            write_cache(
                path,
                &Cache {
                    checked_at: now,
                    latest: Some(latest.clone()),
                    stable_latest: result.stable_latest,
                    prerelease_latest: result.prerelease_latest,
                    etag: result.etag,
                    include_prereleases,
                    last_check: Some(result.check),
                    stable_check: Some(result.stable_check),
                    prerelease_check: Some(result.prerelease_check),
                },
            );
            Some(latest)
        }
        Ok(result) => {
            let previous = cached
                .as_ref()
                .and_then(|cache| selection(cache, include_prereleases));
            write_cache(
                path,
                &Cache {
                    checked_at: now,
                    latest: previous.clone(),
                    stable_latest: cached.as_ref().and_then(|c| c.stable_latest.clone()),
                    prerelease_latest: cached.as_ref().and_then(|c| c.prerelease_latest.clone()),
                    etag: cached_etag.clone(),
                    include_prereleases,
                    last_check: Some(result.check),
                    stable_check: cached.as_ref().and_then(|c| c.stable_check),
                    prerelease_check: cached.as_ref().and_then(|c| c.prerelease_check),
                },
            );
            previous
        }
        Err(()) => {
            // Record failed attempts too, so an offline launch does not retry
            // on every subsequent startup. Preserve the last known release.
            let previous = cached
                .as_ref()
                .and_then(|cache| selection(cache, include_prereleases));
            write_cache(
                path,
                &Cache {
                    checked_at: now,
                    latest: previous.clone(),
                    stable_latest: cached.as_ref().and_then(|c| c.stable_latest.clone()),
                    prerelease_latest: cached.as_ref().and_then(|c| c.prerelease_latest.clone()),
                    etag: cached_etag,
                    include_prereleases,
                    last_check: Some(CheckResult::RequestError),
                    stable_check: if include_prereleases {
                        cached.as_ref().and_then(|c| c.stable_check)
                    } else {
                        Some(CheckResult::RequestError)
                    },
                    prerelease_check: if include_prereleases {
                        Some(CheckResult::RequestError)
                    } else {
                        cached.as_ref().and_then(|c| c.prerelease_check)
                    },
                },
            );
            previous
        }
    }
}

fn cache_lock(path: &Path) -> Option<std::fs::File> {
    let parent = path.parent()?;
    if std::fs::create_dir_all(parent).is_err() {
        return None;
    }
    let lock_path = path.with_extension("lock");
    let file = match crate::platform::open_lock_file(&lock_path) {
        Ok(file) => file,
        Err(_) => return None,
    };
    if file.lock().is_err() {
        return None;
    }
    Some(file)
}

/// Compare numeric stable / alpha / beta / release-candidate versions.
fn is_newer(latest: &str, running: &str) -> bool {
    match (parse_version(latest), parse_version(running)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn parse_version(value: &str) -> Option<(u64, u64, u64, u64, u64)> {
    let (base, pre) = value
        .split_once('-')
        .map_or((value, None), |(a, b)| (a, Some(b)));
    let mut parts = base.split('.').map(str::parse::<u64>);
    let major = parts.next()?.ok()?;
    let minor = parts.next()?.ok()?;
    let patch = parts.next()?.ok()?;
    if parts.next().is_some() {
        return None;
    }
    // A stable release outranks every prerelease of the same version.
    let (rank, number) = match pre {
        None => (u64::MAX, 0),
        Some(label) => {
            let (rank, number) = label
                .strip_prefix("alpha.")
                .map(|n| (0, n))
                .or_else(|| label.strip_prefix("beta.").map(|n| (1, n)))
                .or_else(|| label.strip_prefix("rc.").map(|n| (2, n)))?;
            (rank, number.parse().ok()?)
        }
    };
    Some((major, minor, patch, rank, number))
}

fn selection(cache: &Cache, include_prereleases: bool) -> Option<String> {
    if include_prereleases {
        cache
            .prerelease_latest
            .clone()
            .or_else(|| cache.latest.clone())
    } else {
        // `latest` is unclassified in legacy caches from prerelease builds.
        // The explicit channel slots take precedence, and a legacy latest may
        // only be trusted when a stable build wrote it.
        cache.stable_latest.clone().or_else(|| {
            (cache.prerelease_latest.is_none() && !cache.include_prereleases)
                .then(|| cache.latest.clone())
                .flatten()
                .filter(|latest| parse_version(latest).is_some_and(|v| v.3 == u64::MAX))
        })
    }
}

pub(crate) fn install_command(executable: &Path) -> String {
    let path = executable.to_string_lossy();
    if path.starts_with("/nix/store/") {
        "nix profile upgrade thegn".into()
    } else if path.starts_with("/opt/homebrew/")
        || path.starts_with("/home/linuxbrew/.linuxbrew/")
        || path.starts_with("/usr/local/Cellar/")
        || path.starts_with("/usr/local/opt/")
        || path.starts_with("/usr/local/bin/")
    {
        "brew upgrade thegn".into()
    } else {
        "just update stable (or download from https://github.com/blakeashleyjr/thegn/releases)"
            .into()
    }
}

fn update_from<S: ReleaseSource>(
    source: &S,
    path: &Path,
    running: &str,
    now: i64,
) -> Option<Notice> {
    let latest = latest_version(source, path, now, running.contains('-'))?;
    is_newer(&latest, running).then(|| Notice {
        version: latest,
        command: std::env::current_exe()
            .ok()
            .map(|path| install_command(&path))
            .unwrap_or_else(|| "download from the release page".into()),
    })
}

pub(crate) fn current() -> Option<Notice> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    (!guard.dismissed).then(|| guard.notice.clone()).flatten()
}

pub(crate) fn dismiss() {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.dismissed = true;
}

pub(crate) fn cached_notice(enabled: bool) -> Option<Notice> {
    if !enabled {
        return None;
    }
    let cache = read_cache(&cache_path())?;
    let latest = selection(&cache, env!("CARGO_PKG_VERSION").contains('-'))?;
    is_newer(&latest, env!("CARGO_PKG_VERSION")).then(|| Notice {
        version: latest,
        command: std::env::current_exe()
            .ok()
            .map(|path| install_command(&path))
            .unwrap_or_else(|| "download from the release page".into()),
    })
}

pub(crate) fn cached_check_result(enabled: bool) -> Option<&'static str> {
    if !enabled {
        return None;
    }
    let cache = read_cache(&cache_path())?;
    let pre = env!("CARGO_PKG_VERSION").contains('-');
    Some(check_result(&cache, pre))
}

fn check_result(cache: &Cache, include_prereleases: bool) -> &'static str {
    match check_outcome(cache, include_prereleases) {
        CheckResult::ReleaseFound => "release found",
        CheckResult::NoReleaseFound => "no release found",
        CheckResult::RequestError => "request error",
    }
}

fn check_outcome(cache: &Cache, include_prereleases: bool) -> CheckResult {
    let channel_result = if include_prereleases {
        cache.prerelease_check
    } else {
        cache.stable_check
    };
    channel_result.unwrap_or_else(|| {
        if cache.include_prereleases == include_prereleases {
            cache.last_check.unwrap_or(CheckResult::NoReleaseFound)
        } else if selection(cache, include_prereleases).is_some() {
            CheckResult::ReleaseFound
        } else {
            CheckResult::NoReleaseFound
        }
    })
}

pub(crate) fn check_now(enabled: bool) -> Option<Notice> {
    if !enabled {
        return None;
    }
    update_from(
        &GithubRelease,
        &cache_path(),
        env!("CARGO_PKG_VERSION"),
        thegn_core::util::now(),
    )
}

/// Run on a detached OS thread: client construction, disk access, and HTTP are
/// all outside startup and the render loop. The five-second timeout bounds it.
pub(crate) fn spawn(
    enabled: bool,
    tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: termwiz::terminal::TerminalWaker,
) {
    spawn_check(enabled, move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let notice = update_from(
            &GithubRelease,
            &cache_path(),
            env!("CARGO_PKG_VERSION"),
            thegn_core::util::now(),
        );
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        guard.notice = notice;
        drop(guard);
        if tx.send(crate::hydrate::RefreshKind::UpdateNotice).is_ok() {
            // A gone terminal needs no wake.
            if let Err(error) = waker.wake() {
                tracing::debug!(target: "thegn::update", ?error, "update notice wake failed");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn serve_once(body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    break;
                }
                request.push(byte[0]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        (format!("http://{address}/releases?per_page=10"), server)
    }

    struct Fake(AtomicUsize, Result<String, ()>);
    impl ReleaseSource for Fake {
        fn latest(
            &self,
            _etag: Option<&str>,
            _include_prereleases: bool,
        ) -> Result<ReleaseResult, ()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1.clone().map(|latest| ReleaseResult {
                latest: Some(latest.clone()),
                stable_latest: Some(latest.clone()),
                prerelease_latest: Some(latest),
                etag: None,
                check: CheckResult::ReleaseFound,
                stable_check: CheckResult::ReleaseFound,
                prerelease_check: CheckResult::ReleaseFound,
                not_modified: false,
            })
        }
    }

    struct Fixed(AtomicUsize, ReleaseResult);
    impl ReleaseSource for Fixed {
        fn latest(
            &self,
            _etag: Option<&str>,
            _include_prereleases: bool,
        ) -> Result<ReleaseResult, ()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ReleaseResult {
                latest: self.1.latest.clone(),
                stable_latest: self.1.stable_latest.clone(),
                prerelease_latest: self.1.prerelease_latest.clone(),
                etag: self.1.etag.clone(),
                check: self.1.check,
                stable_check: self.1.stable_check,
                prerelease_check: self.1.prerelease_check,
                not_modified: self.1.not_modified,
            })
        }
    }

    #[test]
    fn stable_build_never_selects_a_prerelease_cached_by_a_prerelease_build() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        write_cache(
            &path,
            &Cache {
                checked_at: 100,
                latest: Some("0.3.0-rc.1".into()),
                stable_latest: None,
                prerelease_latest: Some("0.3.0-rc.1".into()),
                etag: None,
                include_prereleases: true,
                last_check: Some(CheckResult::ReleaseFound),
                stable_check: None,
                prerelease_check: None,
            },
        );
        let source = Fake(AtomicUsize::new(0), Ok("9.9.9".into()));
        assert_eq!(latest_version(&source, &path, 101, false), None);
        assert_eq!(source.0.load(Ordering::SeqCst), 0);
        assert_eq!(
            latest_version(&source, &path, 101, true).as_deref(),
            Some("0.3.0-rc.1")
        );
        assert_eq!(
            check_result(&read_cache(&path).unwrap(), false),
            "no release found"
        );
    }

    #[test]
    fn stable_cache_does_not_accept_stable_looking_github_prerelease() {
        struct Local(String);
        impl ReleaseSource for Local {
            fn latest(
                &self,
                etag: Option<&str>,
                include_prereleases: bool,
            ) -> Result<ReleaseResult, ()> {
                fetch_latest_with_etag(&self.0, Duration::from_secs(5), etag, include_prereleases)
            }
        }

        let (url, server) =
            serve_once(r#"[{"tag_name":"v0.3.0","draft":false,"prerelease":true}]"#);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        assert_eq!(
            latest_version(&Local(url), &path, 100, true).as_deref(),
            Some("0.3.0")
        );
        assert_eq!(
            latest_version(
                &Fake(AtomicUsize::new(0), Ok("9.9.9".into())),
                &path,
                101,
                false
            ),
            None
        );
        assert_eq!(selection(&read_cache(&path).unwrap(), false), None);
        server.join().unwrap();
    }

    #[test]
    fn retained_release_does_not_mask_the_latest_channel_request_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        write_cache(
            &path,
            &Cache {
                checked_at: 100,
                latest: Some("1.2.3".into()),
                stable_latest: Some("1.2.3".into()),
                prerelease_latest: Some("1.2.3".into()),
                etag: None,
                include_prereleases: false,
                last_check: None,
                stable_check: None,
                prerelease_check: None,
            },
        );
        let source = Fake(AtomicUsize::new(0), Err(()));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64, false).as_deref(),
            Some("1.2.3")
        );
        let cache = read_cache(&path).unwrap();
        assert_eq!(selection(&cache, false).as_deref(), Some("1.2.3"));
        assert_eq!(check_result(&cache, false), "request error");
    }

    #[test]
    fn not_modified_keeps_malformed_stable_check_outcome_after_ttl_expiry() {
        struct Local(String);
        impl ReleaseSource for Local {
            fn latest(
                &self,
                etag: Option<&str>,
                include_prereleases: bool,
            ) -> Result<ReleaseResult, ()> {
                fetch_latest_with_etag(&self.0, Duration::from_secs(5), etag, include_prereleases)
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                first.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let body = r#"[
                {"tag_name":"not-a-version","draft":false,"prerelease":false},
                {"tag_name":"v0.3.0-rc.1","draft":false,"prerelease":true}
            ]"#;
            write!(first, "HTTP/1.1 200 OK\r\nETag: \"unchanged\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            first.write_all(body.as_bytes()).unwrap();

            let (mut second, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                second.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap();
            second
                .write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n")
                .unwrap();
            request
        });

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        let source = Local(format!("http://{address}/releases?per_page=10"));
        assert_eq!(latest_version(&source, &path, 100, false), None);
        let cache = read_cache(&path).unwrap();
        assert_eq!(cache.stable_check, Some(CheckResult::RequestError));
        assert_eq!(cache.prerelease_latest.as_deref(), Some("0.3.0-rc.1"));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64, false),
            None
        );
        assert!(
            server
                .join()
                .unwrap()
                .to_ascii_lowercase()
                .contains("if-none-match: \"unchanged\"")
        );
        assert_eq!(
            check_result(&read_cache(&path).unwrap(), false),
            "request error"
        );
    }

    #[test]
    fn stable_no_release_result_keeps_the_prerelease_selection_for_the_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        let source = Fixed(
            AtomicUsize::new(0),
            ReleaseResult {
                latest: None,
                stable_latest: None,
                prerelease_latest: Some("0.3.0-rc.1".into()),
                etag: None,
                check: CheckResult::NoReleaseFound,
                stable_check: CheckResult::NoReleaseFound,
                prerelease_check: CheckResult::ReleaseFound,
                not_modified: false,
            },
        );
        assert_eq!(latest_version(&source, &path, 100, false), None);
        assert_eq!(
            latest_version(&source, &path, 101, true).as_deref(),
            Some("0.3.0-rc.1")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn compares_alpha_numbers_and_stable_releases() {
        assert!(is_newer("0.1.0-alpha.10", "0.1.0-alpha.9"));
        assert!(!is_newer("0.1.0-alpha.9", "0.1.0-alpha.10"));
        assert!(is_newer("0.1.0", "0.1.0-alpha.99"));
        assert!(!is_newer("0.1.0-alpha.2", "0.1.0"));
        assert!(is_newer("0.1.0-beta.2", "0.1.0-beta.1"));
        assert!(is_newer("0.1.0-rc.1", "0.1.0-beta.99"));
    }

    #[test]
    fn release_list_uses_semver_order_across_out_of_order_prereleases() {
        let (url, server) = serve_once(
            r#"[
                {"tag_name":"v0.3.0-rc.2","draft":false,"prerelease":true},
                {"tag_name":"v0.3.0-beta.10","draft":false,"prerelease":true},
                {"tag_name":"v0.3.0-beta.9","draft":false,"prerelease":true}
            ]"#,
        );
        let result = fetch_latest_with_etag(&url, Duration::from_secs(5), None, true).unwrap();
        assert_eq!(result.latest.as_deref(), Some("0.3.0-rc.2"));
        server.join().unwrap();
    }

    #[test]
    fn stable_prerelease_stable_reuses_one_ttl_and_both_selections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        let source = Fake(AtomicUsize::new(0), Ok("9.9.9".into()));
        assert_eq!(
            latest_version(&source, &path, 100, false).as_deref(),
            Some("9.9.9")
        );
        assert_eq!(
            latest_version(&source, &path, 101, true).as_deref(),
            Some("9.9.9")
        );
        assert_eq!(
            latest_version(&source, &path, 102, false).as_deref(),
            Some("9.9.9")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cache_ttl_skips_fetch_until_a_day_has_passed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        write_cache(
            &path,
            &Cache {
                checked_at: 100,
                latest: Some("1.2.3".into()),
                stable_latest: Some("1.2.3".into()),
                prerelease_latest: Some("1.2.3".into()),
                etag: None,
                include_prereleases: false,
                last_check: Some(CheckResult::ReleaseFound),
                stable_check: None,
                prerelease_check: None,
            },
        );
        let source = Fake(AtomicUsize::new(0), Ok("9.9.9".into()));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64 - 1, false).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 0);
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64, false).as_deref(),
            Some("9.9.9")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_attempt_is_cached_for_a_day_and_keeps_last_known_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        write_cache(
            &path,
            &Cache {
                checked_at: 100,
                latest: Some("1.2.3".into()),
                stable_latest: Some("1.2.3".into()),
                prerelease_latest: Some("1.2.3".into()),
                etag: None,
                include_prereleases: false,
                last_check: None,
                stable_check: None,
                prerelease_check: None,
            },
        );
        let source = Fake(AtomicUsize::new(0), Err(()));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64, false).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            read_cache(&path).unwrap().last_check,
            Some(CheckResult::RequestError)
        );
        assert!(cache_fresh(
            &read_cache(&path).unwrap(),
            100 + CACHE_TTL_SECS as i64 + 1
        ));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64 + 1, false).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn release_lookup_does_not_follow_redirect_to_another_origin() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_url = format!("http://{}/leak", target.local_addr().unwrap());

        let source = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_addr = source.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = source.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 512];
            while request.len() < 8192 && !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut chunk).unwrap();
                assert!(
                    read > 0,
                    "redirect fixture received the HTTP request headers"
                );
                request.extend_from_slice(&chunk[..read]);
            }
            assert!(
                request.windows(4).any(|window| window == b"\r\n\r\n"),
                "redirect fixture request headers stay bounded"
            );
            write!(
                socket,
                "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });

        assert!(latest_at(&format!("http://{source_addr}/release")).is_err());
        server.join().unwrap();
        assert!(matches!(
            target.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[test]
    fn detects_brew_nix_and_manual_installs() {
        assert_eq!(
            install_command(Path::new("/opt/homebrew/bin/thegn")),
            "brew upgrade thegn"
        );
        assert_eq!(
            install_command(Path::new("/home/linuxbrew/.linuxbrew/bin/thegn")),
            "brew upgrade thegn"
        );
        assert_eq!(
            install_command(Path::new("/nix/store/abc-thegn/bin/thegn")),
            "nix profile upgrade thegn"
        );
        assert!(
            install_command(Path::new("/home/user/bin/thegn")).starts_with("just update stable")
        );
    }

    #[test]
    fn release_request_sends_one_get_with_the_pinned_headers() {
        let (url, server) =
            serve_once(r#"[{"tag_name":"v9.8.7","draft":false,"prerelease":false}]"#);
        assert_eq!(fetch_latest(&url), Ok("9.8.7".to_string()));
        let request = server.join().unwrap();
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(body.is_empty());
        let mut normalized = headers
            .lines()
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>();
        normalized.sort();
        let host = url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        let mut expected = vec![
            "get /releases?per_page=10 http/1.1".to_string(),
            format!("host: {host}"),
            "accept: */*".to_string(),
            format!("user-agent: thegn/{}", env!("CARGO_PKG_VERSION")),
        ];
        expected.sort();
        assert_eq!(normalized, expected);
    }

    #[test]
    fn prerelease_build_gets_notice_from_prerelease_only_release_list() {
        struct Local(String);
        impl ReleaseSource for Local {
            fn latest(
                &self,
                etag: Option<&str>,
                include_prereleases: bool,
            ) -> Result<ReleaseResult, ()> {
                fetch_latest_with_etag(&self.0, Duration::from_secs(5), etag, include_prereleases)
            }
        }

        let (url, server) = serve_once(
            r#"[
                {"tag_name":"v0.2.0-alpha.3","draft":false,"prerelease":true}
            ]"#,
        );
        let dir = tempfile::tempdir().unwrap();
        let notice = update_from(
            &Local(url),
            &dir.path().join("update.json"),
            "0.2.0-alpha.2",
            100,
        );
        assert_eq!(
            notice.map(|notice| notice.version),
            Some("0.2.0-alpha.3".into())
        );
        assert!(
            server
                .join()
                .unwrap()
                .starts_with("GET /releases?per_page=10 HTTP/1.1\r\n")
        );
    }

    #[test]
    fn draft_release_is_ignored_when_selecting_the_latest_release() {
        let (url, server) = serve_once(
            r#"[
                {"tag_name":"v9.9.9","draft":true,"prerelease":false},
                {"tag_name":"v1.2.3","draft":false,"prerelease":false}
            ]"#,
        );
        let result = fetch_latest_with_etag(&url, Duration::from_secs(5), None, false).unwrap();
        assert_eq!(result.latest.as_deref(), Some("1.2.3"));
        server.join().unwrap();
    }

    #[test]
    fn stable_build_ignores_prereleases() {
        let (url, server) = serve_once(
            r#"[
                {"tag_name":"v9.9.9-alpha.1","draft":false,"prerelease":true}
            ]"#,
        );
        let result = fetch_latest_with_etag(&url, Duration::from_secs(5), None, false).unwrap();
        assert_eq!(result.latest, None);
        assert_eq!(result.check, CheckResult::NoReleaseFound);
        server.join().unwrap();
    }

    #[test]
    fn release_not_modified_reuses_cached_version_and_validator() {
        struct Local(String);
        impl ReleaseSource for Local {
            fn latest(
                &self,
                etag: Option<&str>,
                include_prereleases: bool,
            ) -> Result<ReleaseResult, ()> {
                fetch_latest_with_etag(&self.0, Duration::from_secs(5), etag, include_prereleases)
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            stream
                .write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n")
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        write_cache(
            &path,
            &Cache {
                checked_at: 100,
                latest: Some("1.2.3".into()),
                stable_latest: Some("1.2.3".into()),
                prerelease_latest: Some("1.2.3".into()),
                etag: Some("\"release-123\"".into()),
                include_prereleases: false,
                last_check: None,
                stable_check: None,
                prerelease_check: None,
            },
        );

        assert_eq!(
            latest_version(
                &Local(format!("http://{address}/latest")),
                &path,
                100 + CACHE_TTL_SECS as i64,
                false,
            )
            .as_deref(),
            Some("1.2.3")
        );
        let request = server.join().unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("if-none-match: \"release-123\"")
        );
        let cache = read_cache(&path).unwrap();
        assert_eq!(cache.latest.as_deref(), Some("1.2.3"));
        assert_eq!(cache.etag.as_deref(), Some("\"release-123\""));
        assert_eq!(cache.checked_at, 100 + CACHE_TTL_SECS as i64);
    }

    #[test]
    fn redirect_is_not_followed_or_retried() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                request.push(byte[0]);
            }
            stream
                .write_all(
                    format!("HTTP/1.1 302 Found\r\nLocation: http://{address}/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                )
                .unwrap();
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_millis(250);
            let mut count = 1;
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok(_) => count += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            (String::from_utf8(request).unwrap(), count)
        });
        assert!(fetch_latest(&format!("http://{address}/latest")).is_err());
        let (request, connections) = server.join().unwrap();
        assert!(request.starts_with("GET /latest HTTP/1.1\r\n"));
        assert_eq!(connections, 1);
    }

    #[test]
    fn request_deadline_covers_headers_and_body_together() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                request.push(byte[0]);
            }
            std::thread::sleep(Duration::from_millis(160));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n")
                .unwrap();
            std::thread::sleep(Duration::from_millis(160));
            if let Err(error) = stream.write_all(b"{}") {
                assert!(matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ));
            }
        });
        let started = std::time::Instant::now();
        assert!(
            fetch_latest_with_timeout(
                &format!("http://{address}/latest"),
                Duration::from_millis(250)
            )
            .is_err()
        );
        assert!(started.elapsed() < Duration::from_millis(310));
        server.join().unwrap();
    }

    #[test]
    fn malformed_release_body_is_ignored() {
        let (url, server) = serve_once("not json");
        assert!(fetch_latest(&url).is_err());
        assert!(
            server
                .join()
                .unwrap()
                .starts_with("GET /releases?per_page=10 HTTP/1.1\r\n")
        );
    }

    #[test]
    fn invalid_tag_preserves_stale_valid_release_in_cache() {
        struct Local(String);
        impl ReleaseSource for Local {
            fn latest(
                &self,
                etag: Option<&str>,
                include_prereleases: bool,
            ) -> Result<ReleaseResult, ()> {
                fetch_latest_with_etag(&self.0, Duration::from_secs(5), etag, include_prereleases)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        let (url, server) = serve_once(
            r#"[
                {"tag_name":"garbage","draft":false,"prerelease":false}
            ]"#,
        );
        write_cache(
            &path,
            &Cache {
                checked_at: 100,
                latest: Some("1.2.3".into()),
                stable_latest: Some("1.2.3".into()),
                prerelease_latest: Some("1.2.3".into()),
                etag: None,
                include_prereleases: false,
                last_check: None,
                stable_check: None,
                prerelease_check: None,
            },
        );
        let source = Local(url);
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64, false).as_deref(),
            Some("1.2.3")
        );
        assert!(
            server
                .join()
                .unwrap()
                .starts_with("GET /releases?per_page=10 HTTP/1.1\r\n")
        );
        assert_eq!(read_cache(&path).unwrap().latest.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn overlapping_stale_cache_checks_fetch_once() {
        struct Slow(AtomicUsize, std::sync::Barrier);
        impl ReleaseSource for Slow {
            fn latest(
                &self,
                _etag: Option<&str>,
                _include_prereleases: bool,
            ) -> Result<ReleaseResult, ()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(100));
                Ok(ReleaseResult {
                    latest: Some("9.8.7".into()),
                    stable_latest: Some("9.8.7".into()),
                    prerelease_latest: Some("9.8.7".into()),
                    etag: None,
                    check: CheckResult::ReleaseFound,
                    stable_check: CheckResult::ReleaseFound,
                    prerelease_check: CheckResult::ReleaseFound,
                    not_modified: false,
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update.json");
        let source = std::sync::Arc::new(Slow(AtomicUsize::new(0), std::sync::Barrier::new(3)));
        let mut joins = Vec::new();
        for _ in 0..2 {
            let source = source.clone();
            let path = path.clone();
            joins.push(std::thread::spawn(move || {
                source.1.wait();
                latest_version(source.as_ref(), &path, 100, false)
            }));
        }
        source.1.wait();
        for join in joins {
            assert_eq!(join.join().unwrap().as_deref(), Some("9.8.7"));
        }
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn disabled_check_does_not_start_a_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let probe_listener = listener.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            panic!("enabled control did not reach the loopback listener");
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("loopback accept failed: {error}"),
                }
            };
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                request.push(byte[0]);
            }
            let body = b"[{\"tag_name\":\"9.8.7\",\"draft\":false,\"prerelease\":false}]";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
            String::from_utf8(request).unwrap()
        });
        spawn_check(false, move || {
            drop(fetch_latest(&format!("http://{address}/latest")));
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            probe_listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(check_now(false).is_none());
        assert_eq!(
            fetch_latest(&format!("http://{address}/latest")),
            Ok("9.8.7".into())
        );
        assert!(
            server
                .join()
                .unwrap()
                .starts_with("GET /latest HTTP/1.1\r\n")
        );
    }

    #[test]
    fn hung_release_server_does_not_block_the_calling_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (frame_ready_tx, frame_ready_rx) = std::sync::mpsc::channel();
        let (connected_tx, connected_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break Some(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            break None;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break None,
                }
            };
            let Some(stream) = stream else {
                return false;
            };
            connected_tx.send(()).unwrap();
            let frame_ready = frame_ready_rx
                .recv_timeout(Duration::from_millis(500))
                .is_ok();
            std::thread::sleep(Duration::from_millis(200));
            drop(stream);
            frame_ready
        });
        let url = format!("http://{address}/latest");
        let started = std::time::Instant::now();
        spawn_check(true, move || {
            drop(fetch_latest_with_timeout(&url, Duration::from_secs(1)));
        });
        assert!(started.elapsed() < Duration::from_millis(100));
        frame_ready_tx.send(()).unwrap();
        assert!(
            connected_rx
                .recv_timeout(Duration::from_millis(500))
                .is_ok()
        );
        assert!(server.join().unwrap());
    }
}
