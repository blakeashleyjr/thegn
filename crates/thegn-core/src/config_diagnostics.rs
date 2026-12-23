//! Bounded suppression of unchanged runtime configuration diagnostics.
//! Strict validation still returns every diagnostic on every invocation.
//!
//! Within one process [`Recent`] admits each diagnostic once per source
//! content. A CLI process is short-lived, so the in-process window alone
//! re-printed every warning on every invocation (THE-4024); an installed
//! [`install_ledger`] file carries the same fingerprints across processes, so
//! a warning prints once per change of the file that raised it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};

const MAX_DIAGNOSTICS: usize = 256;
thread_local! { static SOURCE: Cell<u64> = const { Cell::new(0) }; }
thread_local! { static CONTENT: Cell<u64> = const { Cell::new(0) }; }
thread_local! { static CAPTURE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) }; }
thread_local! { static SUPPLIED: RefCell<Option<Vec<String>>> = const { RefCell::new(None) }; }
thread_local! { static QUIET: Cell<bool> = const { Cell::new(false) }; }
static RECENT: OnceLock<Mutex<Recent>> = OnceLock::new();
fn recent() -> &'static Mutex<Recent> {
    RECENT.get_or_init(|| Mutex::new(Recent::default()))
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

/// A scope includes source identity and content. Nested overlays restore their
/// parent on return; parallel hydration threads never exchange source context.
pub(crate) struct SourceGuard(u64, u64);
impl Drop for SourceGuard {
    fn drop(&mut self) {
        SOURCE.set(self.0);
        CONTENT.set(self.1);
    }
}

pub(crate) fn source(identity: impl Hash, content: &str) -> SourceGuard {
    let identity = fingerprint((SOURCE.get(), identity));
    let content = fingerprint(content);
    if let Ok(mut seen) = recent().lock() {
        seen.observe_source(identity, content);
    }
    SourceGuard(SOURCE.replace(identity), CONTENT.replace(content))
}

/// Cross-process memory of diagnostics already printed, keyed by source
/// identity, source content and message. Holds only fixed-size fingerprints.
struct Ledger {
    path: std::path::PathBuf,
    keys: VecDeque<u64>,
}

impl Ledger {
    fn parse(body: &str) -> VecDeque<u64> {
        let mut keys: VecDeque<u64> = body
            .lines()
            .filter_map(|line| u64::from_str_radix(line.trim(), 16).ok())
            .collect();
        while keys.len() > MAX_DIAGNOSTICS {
            keys.pop_front();
        }
        keys
    }

    fn render(keys: &VecDeque<u64>) -> String {
        keys.iter().map(|key| format!("{key:016x}\n")).collect()
    }

    /// Whether `key` is new; a new key is remembered (oldest evicted).
    fn admit(&mut self, key: u64) -> bool {
        if self.keys.contains(&key) {
            return false;
        }
        if self.keys.len() == MAX_DIAGNOSTICS {
            self.keys.pop_front();
        }
        self.keys.push_back(key);
        true
    }

    fn persist(&self) {
        // Best-effort: a ledger that cannot be written only means the warning
        // prints again next time, which is the pre-ledger behaviour.
        let tmp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        let written = self
            .path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&tmp, Self::render(&self.keys)))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        if let Err(error) = written {
            tracing::debug!(target: "thegn::config", %error, "config warning ledger not saved");
            if tmp.exists() && std::fs::remove_file(&tmp).is_err() {
                tracing::debug!(target: "thegn::config", "config warning ledger temp file left");
            }
        }
    }
}

static LEDGER: OnceLock<Mutex<Ledger>> = OnceLock::new();

/// Remember printed configuration warnings in `path` across processes, so a
/// CLI verb prints each one once per change of the file that raised it
/// (THE-4024). Repeats are still logged at debug level (`THEGN_LOG=debug`),
/// and `thegn config validate` always lists every finding. Blocking: call
/// once at process start, never from an event loop. A second call is ignored.
pub fn install_ledger(path: std::path::PathBuf) {
    let body = std::fs::read_to_string(&path).unwrap_or_default();
    let keys = Ledger::parse(&body);
    if LEDGER.set(Mutex::new(Ledger { path, keys })).is_err() {
        tracing::debug!(target: "thegn::config", "config warning ledger already installed");
    }
}

/// Whether the installed ledger lets this diagnostic print. Diagnostics raised
/// outside any source scope have no content to tie them to, so they are never
/// suppressed across processes (a fix could not re-arm them).
fn ledger_admits(diagnostic: &str) -> bool {
    let Some(ledger) = LEDGER.get() else {
        return true;
    };
    let source = SOURCE.get();
    if source == 0 {
        return true;
    }
    let Ok(mut ledger) = ledger.lock() else {
        return true;
    };
    if ledger.admit(fingerprint((source, CONTENT.get(), diagnostic))) {
        ledger.persist();
        true
    } else {
        false
    }
}

#[derive(Default)]
struct Recent {
    diagnostics: VecDeque<(u64, u64)>,
    sources: VecDeque<(u64, u64)>,
}
impl Recent {
    fn observe_source(&mut self, identity: u64, content: u64) {
        if let Some((_, previous)) = self.sources.iter_mut().find(|(id, _)| *id == identity) {
            if *previous == content {
                return;
            }
            *previous = content;
            self.diagnostics.retain(|(source, _)| *source != identity);
        } else {
            if self.sources.len() == MAX_DIAGNOSTICS
                && let Some((expired, _)) = self.sources.pop_front()
            {
                self.diagnostics.retain(|(source, _)| *source != expired);
            }
            self.sources.push_back((identity, content));
        }
    }

    fn admit(&mut self, source: u64, diagnostic: impl Hash) -> bool {
        // Fixed-size fingerprints retain no configuration values or secrets.
        let key = (source, fingerprint(diagnostic));
        if self.diagnostics.contains(&key) {
            return false;
        }
        if self.diagnostics.len() == MAX_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(key);
        true
    }
}

#[track_caller]
pub(crate) fn warn(message: &str) {
    let message = safe_warning(message);
    CAPTURE.with_borrow_mut(|captured| {
        if let Some(captured) = captured
            && captured.len() < MAX_DIAGNOSTICS
        {
            captured.push(message.clone());
        }
    });
    let emit = !QUIET.get()
        && recent()
            .lock()
            .map(|mut seen| seen.admit(SOURCE.get(), (std::panic::Location::caller(), &message)))
            .unwrap_or(true);
    if emit && ledger_admits(&message) {
        crate::msg::warn(&format!("config: {message}"));
    } else if emit {
        tracing::debug!(target: "thegn::config", %message, "config warning already shown for this file");
    }
}

fn safe_warning(message: &str) -> String {
    // Supplied-value failures never reach here with the value: parsers report
    // them through `warn_supplied`, which builds a value-free message from the
    // typed key and kind.  Everything else only needs log redaction.
    crate::log_redact::redact_text_line(message)
}

/// Report an environment/CLI value that failed to parse: record the typed
/// supplied-value failure and warn with a message built only from the key and
/// the expected kind, so the supplied value (possibly a credential) is never
/// formatted into a diagnostic.
#[track_caller]
pub(crate) fn warn_supplied(key: &str, kind: &str) {
    supplied_error(key, kind);
    warn(&format!("{key}: invalid {kind} value (ignored)"));
}

/// Record a parser-classified supplied-value failure without encoding the
/// security decision in warning prose.  The key and kind are bounded and do
/// not retain the supplied value.
pub(crate) fn supplied_error(key: &str, kind: &str) {
    SUPPLIED.with_borrow_mut(|errors| {
        if let Some(errors) = errors
            && errors.len() < MAX_DIAGNOSTICS
        {
            let mut item = String::with_capacity(key.len() + kind.len() + 1);
            item.push_str(key);
            item.push(':');
            item.push_str(kind);
            errors.push(item);
        }
    });
}

/// Capture environment/CLI parsing without emitting a runtime warning.  The
/// typed supplied-value list is separate from redacted human diagnostics.
pub(crate) fn capture_quiet<T>(action: impl FnOnce() -> T) -> (T, Vec<String>, Vec<String>) {
    struct Restore(Option<Vec<String>>, Option<Vec<String>>, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CAPTURE.with(|captured| *captured.borrow_mut() = self.0.take());
            SUPPLIED.with(|errors| *errors.borrow_mut() = self.1.take());
            QUIET.set(self.2);
        }
    }

    let previous = QUIET.replace(true);
    let restore = Restore(
        CAPTURE.with(|captured| captured.replace(Some(Vec::new()))),
        SUPPLIED.with(|errors| errors.replace(Some(Vec::new()))),
        previous,
    );
    let result = action();
    let warnings = CAPTURE
        .with(|captured| captured.replace(None))
        .unwrap_or_default();
    let supplied = SUPPLIED
        .with(|errors| errors.replace(None))
        .unwrap_or_default();
    drop(restore);
    (result, warnings, supplied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_prints_a_warning_once_per_file_content_across_processes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config-warnings");
        let key = |content: &str, message: &str| {
            fingerprint((
                fingerprint(("/cfg/config.toml",)),
                fingerprint(content),
                message,
            ))
        };
        let stage = "pipeline stage \"b\" is not the first stage";
        // First CLI invocation prints and records it.
        let mut first = Ledger {
            path: path.clone(),
            keys: VecDeque::new(),
        };
        assert!(first.admit(key("v1", stage)));
        first.persist();
        // Every later invocation reloads the ledger and stays quiet ...
        for _ in 0..10 {
            let mut next = Ledger {
                path: path.clone(),
                keys: Ledger::parse(&std::fs::read_to_string(&path).unwrap()),
            };
            assert!(!next.admit(key("v1", stage)));
        }
        // ... until the file changes, which re-arms the same warning once.
        let mut edited = Ledger {
            path: path.clone(),
            keys: Ledger::parse(&std::fs::read_to_string(&path).unwrap()),
        };
        assert!(edited.admit(key("v2", stage)));
        assert!(!edited.admit(key("v2", stage)));
        // A different warning in the same file is its own entry.
        assert!(edited.admit(key("v2", "[observe] is no longer supported and is ignored")));
    }

    #[test]
    fn ledger_is_bounded_and_ignores_garbage_lines() {
        let mut body = String::from("not-hex\n\n");
        for key in 0..(MAX_DIAGNOSTICS as u64 + 20) {
            body.push_str(&format!("{key:016x}\n"));
        }
        let keys = Ledger::parse(&body);
        assert_eq!(keys.len(), MAX_DIAGNOSTICS);
        assert_eq!(keys.front(), Some(&20));
        assert_eq!(Ledger::parse(&Ledger::render(&keys)), keys);
    }

    #[test]
    fn warnings_outside_a_source_scope_are_never_suppressed_across_processes() {
        // No source scope on this test thread: a fix could not re-arm the
        // warning, so the ledger must not swallow it.
        assert_eq!(SOURCE.get(), 0);
        assert!(ledger_admits("unscoped"));
        assert!(ledger_admits("unscoped"));
    }

    #[test]
    fn content_and_source_determine_deduplication() {
        let mut seen = Recent::default();
        let source = fingerprint(("/one/config.toml", "legacy = true"));
        assert!(seen.admit(source, "legacy spelling"));
        assert!(!seen.admit(source, "legacy spelling"));
        assert!(seen.admit(source, "unknown key: typo"));
        assert!(seen.admit(source, "unknown key: changed_typo"));
        assert!(seen.admit(
            fingerprint(("/two/config.toml", "legacy = true")),
            "legacy spelling"
        ));
        assert!(seen.admit(
            fingerprint(("/one/config.toml", "legacy = false")),
            "legacy spelling"
        ));
    }

    #[test]
    fn fixing_then_reintroducing_a_warning_emits_again() {
        let mut seen = Recent::default();
        seen.observe_source(1, 100);
        assert!(seen.admit(1, "legacy spelling"));
        seen.observe_source(1, 100);
        assert!(!seen.admit(1, "legacy spelling"));
        seen.observe_source(1, 200); // fixed config emits no warning
        seen.observe_source(1, 100); // reintroduced legacy config
        assert!(seen.admit(1, "legacy spelling"));
        for id in 2..MAX_DIAGNOSTICS as u64 + 10 {
            seen.observe_source(id, 0);
        }
        assert_eq!(seen.sources.len(), MAX_DIAGNOSTICS);
    }

    #[test]
    fn deprecated_key_warning_is_suppressed_once_per_source() {
        let mut seen = Recent::default();
        let source = fingerprint(("config.toml", "workspaces_dir = \"/legacy\""));
        let message = "deprecated config key `workspaces_dir`; use `projects_dir`";
        let callsite = ("config.rs", 73, message);

        assert!(seen.admit(source, callsite));
        assert!(!seen.admit(source, callsite));
    }

    #[test]
    fn deprecated_key_warning_is_emitted_once_when_loading_same_legacy_file() {
        #[derive(Clone)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        struct RestoreTui(bool);
        impl Drop for RestoreTui {
            fn drop(&mut self) {
                crate::msg::set_tui_active(self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!("thegn-config-warning-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let body = "workspaces_dir = \"/legacy\"\n";
        std::fs::write(&path, body).unwrap();

        let capture = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(move || Capture(writer.clone()))
            .finish();
        let restore_tui = RestoreTui(crate::msg::tui_active());
        crate::msg::set_tui_active(true);
        let _restore_tui = restore_tui;
        tracing::subscriber::with_default(subscriber, || {
            crate::config::Config::try_load_layered(
                &crate::config::MapEnv::default(),
                &[],
                Some(path.clone()),
            )
            .unwrap();
            crate::config::Config::try_load_layered(
                &crate::config::MapEnv::default(),
                &[],
                Some(path.clone()),
            )
            .unwrap();
        });

        let log = String::from_utf8(capture.lock().unwrap().clone()).unwrap();
        let warning = format!(
            "config: deprecated config key `workspaces_dir`; use `projects_dir` (accepted for {} stable releases; removal: {})",
            crate::config_compat::LEGACY_RELEASE_WINDOW,
            crate::config_compat::LEGACY_REMOVAL_RELEASE
        );
        assert_eq!(log.matches(&warning).count(), 1, "{log}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn memory_is_bounded_and_evicted_diagnostics_can_recur() {
        let mut seen = Recent::default();
        for i in 0..MAX_DIAGNOSTICS + 10 {
            assert!(seen.admit(i as u64, "warning"));
        }
        assert_eq!(seen.diagnostics.len(), MAX_DIAGNOSTICS);
        assert!(seen.admit(0, "warning"));
        assert!(!seen.admit(0, "warning"));
    }

    #[test]
    fn source_context_is_nested_and_thread_local() {
        let original = SOURCE.get();
        let parent = source("config.toml", "base");
        let base = SOURCE.get();
        {
            let _overlay = source("profile.toml", "overlay");
            assert_ne!(SOURCE.get(), base);
        }
        assert_eq!(SOURCE.get(), base);
        assert_eq!(std::thread::spawn(|| SOURCE.get()).join().unwrap(), 0);
        drop(parent);
        assert_eq!(SOURCE.get(), original);
    }

    #[test]
    fn invalid_env_values_are_reported_without_the_supplied_value() {
        let env = crate::config::MapEnv(
            [
                ("THEGN_SKILLS_ENABLED", "zq7Xk2LmNp9QrS4tUvWx"),
                ("THEGN_PREVIEW_PORTS", "8080,zq7Xk2LmNp9QrS4tUvWx"),
                ("THEGN_PREVIEW_FETCH_TIMEOUT_MS", "zq7Xk2LmNp9QrS4tUvWx"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        );
        let (_, warnings, supplied) = capture_quiet(|| crate::config::env_overlay(&env));
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert_eq!(supplied.len(), 3, "{supplied:?}");
        for warning in &warnings {
            assert!(!warning.contains("zq7Xk2"), "{warning}");
        }
        assert!(warnings.contains(&"THEGN_SKILLS_ENABLED: invalid boolean value (ignored)".into()));
        assert!(warnings.contains(&"THEGN_PREVIEW_PORTS: invalid ports value (ignored)".into()));
    }

    #[test]
    fn invalid_cli_override_is_reported_without_the_supplied_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let token = "zq7Xk2LmNp9QrS4tUvWx";
        let override_value = format!("sandbox.enabled={token}");

        let (_, warnings, supplied) = capture_quiet(|| {
            crate::config::Config::try_load_layered(
                &crate::config::MapEnv::default(),
                &[override_value],
                Some(path),
            )
        });

        assert_eq!(supplied, vec!["sandbox.enabled:override"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            warnings[0],
            "sandbox.enabled: invalid override value (ignored)"
        );
        assert!(!warnings[0].contains(token), "{}", warnings[0]);
    }

    #[test]
    fn unrelated_warnings_mentioning_ignoring_are_not_collapsed() {
        // The collapse used to key on the word "ignoring"; a typed signal now
        // decides, so remediation text in unrelated warnings survives.
        let message =
            "ignoring metrics target 'repo-command': command collectors are global config only";
        assert_eq!(safe_warning(message), message);
        let ((), warnings, supplied) = capture_quiet(|| warn(message));
        assert_eq!(warnings, vec![message.to_string()]);
        assert!(supplied.is_empty());
    }

    #[test]
    fn prose_and_path_warnings_that_mention_ignoring_keep_their_text() {
        for message in [
            "using repo overlay /r/.thegn.toml; ignoring shadowed candidate(s): /r/.thegn.yaml",
            "ignoring automations in /r/.thegn.toml: automation rules are global/profile config only",
            "ignoring metrics target 'm': command collectors are global config only",
            "/r/.thegn.toml: parse error: expected `=`; ignoring",
            r"C:\r\.thegn.toml: parse error: expected `=`; ignoring",
            "[[agents]] \"a\": drawer metadata is only valid on [[tools]]; ignoring it",
        ] {
            assert_eq!(safe_warning(message), message);
        }
    }
}
