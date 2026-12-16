//! Host-side lifecycle for the iroh call-home reach.
//!
//! Owns the process-global home [`IrohHome`] endpoint (a stable EndpointId whose
//! secret key is persisted in the OS keyring) and the per-sandbox token mint.
//! Provisioning injects `THEGN_HOME_NODE` (from `home_node_id`) +
//! `THEGN_SANDBOX_AUTH` (from `mint_token`) into a machine; the machine's
//! baked `tg-agent` dials home; and the pane path routes a connected sandbox's
//! exec through `current` (see `pane::relay_exec`).
//!
//! Opt-in via `THEGN_IROH=1` until a config field lands (config.rs is at its
//! god-file ratchet ceiling).

use std::fmt::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use std::sync::Arc;

use thegn_svc::iroh_reach::{FnVerifier, IrohHome, TokenVerifier};

/// Keyring account holding the stable home secret key (hex-encoded 32 bytes).
const SECRET_ACCOUNT: &str = "iroh-home-node";

static HOME: OnceLock<Arc<IrohHome>> = OnceLock::new();
static STARTING: AtomicBool = AtomicBool::new(false);
static WARNED_NOT_BUILT: AtomicBool = AtomicBool::new(false);

fn token_verifier_with(
    open: impl Fn() -> Option<thegn_core::db::Db> + Send + Sync + 'static,
) -> Arc<dyn TokenVerifier> {
    Arc::new(FnVerifier(move |hello: &thegn_core::iroh_wire::Hello| {
        open()?.verify_iroh_token(&hello.token).ok().flatten()
    }))
}

fn token_verifier() -> Arc<dyn TokenVerifier> {
    token_verifier_with(|| thegn_core::db::Db::open().ok())
}

/// Whether the iroh call-home reach is enabled. Opt-in (`THEGN_IROH=1`) until
/// a config field replaces the env toggle.
pub(crate) fn enabled() -> bool {
    matches!(
        std::env::var("THEGN_IROH").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(s, "{b:02x}").expect("writing to String cannot fail");
    }
    s
}

fn decode_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Load the stable home secret key from the keyring (or the owner-only file
/// fallback that `crate::secret::store` uses when the keyring is unavailable),
/// generating + persisting one on first use so the EndpointId is stable across
/// restarts. The key is resolved once per process: the id injected into a
/// sandbox (`THEGN_HOME_NODE`) and the endpoint later bound must agree even
/// when nothing could be persisted.
fn secret_key() -> [u8; 32] {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    load_or_create_secret(
        &SECRET,
        || crate::secret::resolve_stored(SECRET_ACCOUNT),
        |hex| {
            // best-effort: a persistence failure means an ephemeral id for
            // this process only.
            let _ = crate::secret::store(SECRET_ACCOUNT, hex);
        },
    )
}

fn load_or_create_secret(
    cell: &OnceLock<[u8; 32]>,
    load: impl FnOnce() -> Option<String>,
    persist: impl FnOnce(&str),
) -> [u8; 32] {
    *cell.get_or_init(|| {
        if let Some(bytes) = load().as_deref().and_then(decode_hex32) {
            return bytes;
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("csprng for iroh home key");
        persist(&encode_hex(&bytes));
        bytes
    })
}

/// The stable home EndpointId string — the value injected as `THEGN_HOME_NODE`.
/// Derived synchronously from the persisted secret so provisioning can inject it
/// before the endpoint has finished binding.
pub(crate) fn home_node_id() -> Option<String> {
    thegn_svc::iroh_reach::endpoint_id_for_secret(&secret_key()).ok()
}

/// Ensure the home endpoint is bound + accepting (idempotent, fire-and-forget).
/// Spawns the bind on the ambient tokio runtime; the DB-backed verifier resolves
/// each presented token to its authorized sandbox (rejecting unminted ones).
pub(crate) fn ensure_started() {
    if HOME.get().is_some() || STARTING.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        STARTING.store(false, Ordering::SeqCst);
        return;
    };
    // Resolve the (keyring-backed, blocking) key before entering the runtime.
    let secret = secret_key();
    handle.spawn(async move {
        let verifier = token_verifier();
        match IrohHome::bind(Some(secret), verifier).await {
            Ok((home, _registered)) => {
                let _ = HOME.set(Arc::new(home)); // best-effort: first-set-wins: the first bound home serves for the process
            }
            Err(e) => {
                thegn_core::msg::warn(&format!("iroh home endpoint failed to bind: {e}"));
                STARTING.store(false, Ordering::SeqCst);
            }
        }
    });
}

/// The live home endpoint, if it has finished binding.
pub(crate) fn current() -> Option<Arc<IrohHome>> {
    HOME.get().cloned()
}

/// Mint a fresh random per-sandbox auth token, persist it (v38 `iroh_tokens`), and
/// return it for injection as `THEGN_SANDBOX_AUTH`. `None` on a DB/CSPRNG error.
pub(crate) fn mint_token(sandbox: &str) -> Option<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).ok()?;
    let token = format!("tgi_{}", encode_hex(&bytes));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0);
    thegn_core::db::Db::open()
        .ok()?
        .mint_iroh_token(sandbox, &token, now_ms)
        .ok()?;
    Some(token)
}

/// Build the iroh injection for a sandbox being provisioned, when the reach is
/// enabled: starts the home endpoint, mints a token, and returns the three values
/// the machine's `tg-agent` needs. `None` ⇒ today's ssh/IPv4-only path.
pub(crate) fn injection_for(sandbox: &str) -> Option<thegn_svc::fly::IrohInject> {
    if !enabled() {
        return None;
    }
    if !thegn_svc::iroh_reach::BUILT {
        if !WARNED_NOT_BUILT.swap(true, Ordering::SeqCst) {
            thegn_core::msg::warn(
                "THEGN_IROH is set but this thegn was built without the `iroh` feature; using the ssh path",
            );
        }
        return None;
    }
    let home_node = home_node_id()?;
    ensure_started();
    let token = mint_token(sandbox)?;
    Some(thegn_svc::fly::IrohInject {
        home_node,
        sandbox_auth: token,
        sandbox_id: sandbox.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thegn_core::iroh_wire::Hello;

    #[test]
    fn hex_round_trips_32_bytes() {
        let mut b = [0u8; 32];
        for (i, x) in b.iter_mut().enumerate() {
            *x = i as u8;
        }
        assert_eq!(decode_hex32(&encode_hex(&b)), Some(b));
        assert_eq!(decode_hex32("short"), None);
    }

    #[test]
    fn home_secret_is_stable_within_a_process_when_nothing_persists() {
        // Keyring and file fallback both unavailable: every load misses. The
        // advertised THEGN_HOME_NODE and the bound endpoint must still share
        // one key, so a second resolution may not mint a fresh one.
        let cell = OnceLock::new();
        let mut persisted = 0;
        let first = load_or_create_secret(&cell, || None, |_| persisted += 1);
        let second = load_or_create_secret(&cell, || None, |_| persisted += 1);
        assert_eq!(first, second);
        assert_eq!(persisted, 1);
    }

    #[test]
    fn home_secret_prefers_the_stored_key() {
        let stored = [7u8; 32];
        let cell = OnceLock::new();
        let key = load_or_create_secret(
            &cell,
            || Some(encode_hex(&stored)),
            |_| panic!("a stored key must not be replaced"),
        );
        assert_eq!(key, stored);
    }

    #[test]
    fn home_secret_loads_owner_only_fallback_when_keyring_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let fallback = crate::secret::resolve_token_path_in(temp.path(), SECRET_ACCOUNT).unwrap();
        let stored = encode_hex(&[0x2a; 32]);
        std::fs::write(&fallback, &stored).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let cell = OnceLock::new();
        // The file-specific stored reader models a keyring miss and exercises
        // the managed owner-only fallback used by production resolution.
        let key = load_or_create_secret(
            &cell,
            || crate::secret::resolve_stored_from_dir(SECRET_ACCOUNT, temp.path()),
            |_| panic!("a valid fallback key must not be replaced"),
        );
        assert_eq!(key, [0x2a; 32]);
        assert_eq!(
            crate::secret::resolve_stored_from_dir(SECRET_ACCOUNT, temp.path()).as_deref(),
            Some(stored.as_str())
        );
    }

    #[test]
    fn home_secret_fallback_survives_a_fresh_process_cache() {
        let temp = tempfile::tempdir().unwrap();
        let fallback = crate::secret::resolve_token_path_in(temp.path(), SECRET_ACCOUNT).unwrap();
        let stored = encode_hex(&[0x5c; 32]);
        std::fs::write(&fallback, &stored).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let first_process = OnceLock::new();
        // Each supplied loader models the keyring miss after a process restart.
        let first = load_or_create_secret(
            &first_process,
            || crate::secret::resolve_stored_from_dir(SECRET_ACCOUNT, temp.path()),
            |_| panic!("a valid fallback key must not be replaced"),
        );
        let restarted_process = OnceLock::new();
        let after_restart = load_or_create_secret(
            &restarted_process,
            || crate::secret::resolve_stored_from_dir(SECRET_ACCOUNT, temp.path()),
            |_| panic!("a valid fallback key must not be replaced after restart"),
        );
        assert_eq!(first, [0x5c; 32]);
        assert_eq!(after_restart, first);
        assert_eq!(
            crate::secret::resolve_stored_from_dir(SECRET_ACCOUNT, temp.path()).as_deref(),
            Some(stored.as_str())
        );
    }

    #[test]
    fn injection_is_none_when_not_built() {
        if thegn_svc::iroh_reach::BUILT {
            return;
        }
        let _env = crate::testenv::EnvVarGuard::set(&[("THEGN_IROH", "1")]);
        assert!(injection_for("wt").is_none());
        assert!(WARNED_NOT_BUILT.load(Ordering::SeqCst));
    }

    #[test]
    fn verifier_reopens_after_an_initial_database_open_failure() {
        let root = tempfile::Builder::new()
            .prefix("thegn-iroh-verifier-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap();
        let path = root.path().join("state.db");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        db.mint_iroh_token("sandbox-a", "token-a", 1).unwrap();
        drop(db);

        let attempts = Arc::new(AtomicUsize::new(0));
        let open_attempts = attempts.clone();
        let verifier = token_verifier_with(move || {
            if open_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                None
            } else {
                thegn_core::db::Db::open_at(&path).ok()
            }
        });
        let hello = Hello {
            token: "token-a".into(),
            sandbox: "sandbox-a".into(),
        };

        assert_eq!(verifier.verify(&hello), None);
        assert_eq!(verifier.verify(&hello), Some("sandbox-a".into()));
    }
}
