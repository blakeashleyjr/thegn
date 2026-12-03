//! Daily, best-effort check for a newer stable GitHub release.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const RELEASE_URL: &str = "https://api.github.com/repos/blakeashleyjr/thegn/releases/latest";
const CACHE_TTL_SECS: u64 = 24 * 60 * 60;

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
struct Cache {
    checked_at: i64,
    latest: Option<String>,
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
    fn latest(&self) -> Result<String, ()>;
}

struct GithubRelease;

impl ReleaseSource for GithubRelease {
    fn latest(&self) -> Result<String, ()> {
        fetch_latest(RELEASE_URL)
    }
}

fn fetch_latest(url: &str) -> Result<String, ()> {
    fetch_latest_with_timeout(url, Duration::from_secs(5))
}

fn fetch_latest_with_timeout(url: &str, timeout: Duration) -> Result<String, ()> {
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .user_agent(concat!("thegn/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| ())?;
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "*/*")
        .send()
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
    }
    let release: Release = response.json().map_err(|_| ())?;
    Ok(release.tag_name.trim_start_matches('v').to_owned())
}

fn spawn_check(enabled: bool, check: impl FnOnce() + Send + 'static) {
    if enabled {
        drop(thegn_core::thread_name::spawn_named("thegn-update", check));
    }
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

fn latest_version<S: ReleaseSource>(source: &S, path: &Path, now: i64) -> Option<String> {
    let cached = read_cache(path);
    if let Some(cache) = cached.as_ref().filter(|cache| cache_fresh(cache, now)) {
        return cache.latest.clone();
    }
    match source.latest() {
        Ok(latest) => {
            write_cache(
                path,
                &Cache {
                    checked_at: now,
                    latest: Some(latest.clone()),
                },
            );
            Some(latest)
        }
        Err(()) => {
            // Record failed attempts too, so an offline launch does not retry
            // on every subsequent startup. Preserve the last known release.
            let previous = cached.and_then(|cache| cache.latest);
            write_cache(
                path,
                &Cache {
                    checked_at: now,
                    latest: previous.clone(),
                },
            );
            previous
        }
    }
}

/// Compare numeric stable / alpha versions in the form used by thegn releases.
fn is_newer(latest: &str, running: &str) -> bool {
    fn parse(value: &str) -> Option<(u64, u64, u64, u64)> {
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
        let alpha = match pre {
            None => u64::MAX,
            Some(label) => label.strip_prefix("alpha.")?.parse().ok()?,
        };
        Some((major, minor, patch, alpha))
    }
    match (parse(latest), parse(running)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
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
    let latest = latest_version(source, path, now)?;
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
    let latest = cache.latest?;
    is_newer(&latest, env!("CARGO_PKG_VERSION")).then(|| Notice {
        version: latest,
        command: std::env::current_exe()
            .ok()
            .map(|path| install_command(&path))
            .unwrap_or_else(|| "download from the release page".into()),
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
        (format!("http://{address}/latest"), server)
    }

    struct Fake(AtomicUsize, Result<String, ()>);
    impl ReleaseSource for Fake {
        fn latest(&self) -> Result<String, ()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1.clone()
        }
    }

    #[test]
    fn compares_alpha_numbers_and_stable_releases() {
        assert!(is_newer("0.1.0-alpha.10", "0.1.0-alpha.9"));
        assert!(!is_newer("0.1.0-alpha.9", "0.1.0-alpha.10"));
        assert!(is_newer("0.1.0", "0.1.0-alpha.99"));
        assert!(!is_newer("0.1.0-alpha.2", "0.1.0"));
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
            },
        );
        let source = Fake(AtomicUsize::new(0), Ok("9.9.9".into()));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64 - 1).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 0);
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64).as_deref(),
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
            },
        );
        let source = Fake(AtomicUsize::new(0), Err(()));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
        assert!(cache_fresh(
            &read_cache(&path).unwrap(),
            100 + CACHE_TTL_SECS as i64 + 1
        ));
        assert_eq!(
            latest_version(&source, &path, 100 + CACHE_TTL_SECS as i64 + 1).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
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
        let (url, server) = serve_once(r#"{"tag_name":"v9.8.7"}"#);
        assert_eq!(fetch_latest(&url), Ok("9.8.7".to_string()));
        let request = server.join().unwrap();
        let request_line = request.lines().next().unwrap();
        assert_eq!(request_line, "GET /latest HTTP/1.1");
        let headers = request
            .lines()
            .skip(1)
            .filter(|line| !line.is_empty())
            .map(|line| line.to_ascii_lowercase())
            .collect::<Vec<_>>();
        let mut app_headers = headers
            .into_iter()
            .filter(|line| line.starts_with("accept:") || line.starts_with("user-agent:"))
            .collect::<Vec<_>>();
        app_headers.sort();
        let mut expected_headers = vec![
            "accept: */*".to_string(),
            format!("user-agent: thegn/{}", env!("CARGO_PKG_VERSION")),
        ];
        expected_headers.sort();
        assert_eq!(app_headers, expected_headers);
        assert_eq!(request.matches("GET /latest HTTP/1.1").count(), 1);
    }

    #[test]
    fn malformed_release_body_is_ignored() {
        let (url, server) = serve_once("not json");
        assert!(fetch_latest(&url).is_err());
        assert!(
            server
                .join()
                .unwrap()
                .starts_with("GET /latest HTTP/1.1\r\n")
        );
    }

    #[test]
    fn disabled_check_does_not_start_a_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        spawn_check(false, move || {
            drop(fetch_latest(&format!("http://{address}/latest")));
        });
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(check_now(false).is_none());
    }

    #[test]
    fn hung_release_server_does_not_block_the_calling_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(200));
            drop(stream);
        });
        let url = format!("http://{address}/latest");
        let started = std::time::Instant::now();
        spawn_check(true, move || {
            drop(fetch_latest_with_timeout(&url, Duration::from_secs(1)));
        });
        assert!(started.elapsed() < Duration::from_millis(100));
        server.join().unwrap();
    }
}
