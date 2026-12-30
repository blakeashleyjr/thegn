//! Native devcontainer [features](https://containers.dev/implementors/features/)
//! resolver.
//!
//! Features are OCI artifacts (`ghcr.io/devcontainers/features/node:1`) that
//! ship a `devcontainer-feature.json` + an `install.sh`. This module is the
//! **pure planner**: it parses feature refs, resolves the install order
//! (`overrideFeatureInstallOrder` first, then declaration order), maps each
//! feature's options to the uppercased env vars `install.sh` expects, and emits
//! a self-contained install script per feature. The scripts run in the target
//! container through the ordinary [`StepKind::Exec`](crate::envplan::StepKind)
//! provisioning machinery — so the *fetch + install* happens in-container, and
//! everything here (ref parsing, ordering, env mapping, script text) is unit
//! tested without a network or a runtime.
//!
//! Fetch strategy inside the generated script: prefer `oras` (the canonical OCI
//! artifact tool) when present, else a dependency-free `curl` pull against the
//! registry's token/manifest/blob API (works out-of-the-box for `ghcr.io` and
//! other Bearer-token registries).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value;

use crate::devcontainer::DevContainer;
use crate::envplan::{ProvisionStep, StepKind};
use crate::util::sh_quote;

/// One feature to install: its OCI ref + resolved string options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feature {
    /// The full ref as written in devcontainer.json (e.g.
    /// `ghcr.io/devcontainers/features/node:1`).
    pub id: String,
    /// Option id → value (scalars stringified).
    pub options: BTreeMap<String, String>,
}

/// A parsed OCI feature reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureRef {
    /// Registry host (e.g. `ghcr.io`).
    pub registry: String,
    /// Repository path (e.g. `devcontainers/features/node`).
    pub repository: String,
    /// Tag (defaults to `latest`).
    pub tag: String,
}

impl FeatureRef {
    /// The last path segment — the feature's short name (`node`).
    pub fn short_name(&self) -> &str {
        self.repository
            .rsplit('/')
            .next()
            .unwrap_or(&self.repository)
    }

    /// A loose identity for `overrideFeatureInstallOrder` matching: the ref
    /// without its tag. So `ghcr.io/x/node:1` and `ghcr.io/x/node:2` and
    /// `ghcr.io/x/node` all match the override entry `ghcr.io/x/node`.
    pub fn untagged(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }
}

/// Parse an OCI feature ref into (registry, repository, tag). A ref whose first
/// path segment has no `.`/`:` and is not `localhost` defaults to `ghcr.io`.
pub fn parse_ref(id: &str) -> FeatureRef {
    // Strip a `@sha256:…` digest if present (pin by digest → treat as the tag).
    let (body, digest) = match id.split_once('@') {
        Some((b, d)) => (b, Some(d.to_string())),
        None => (id, None),
    };
    let first_slash = body.find('/');
    let has_registry = first_slash
        .map(|i| {
            let head = &body[..i];
            head.contains('.') || head.contains(':') || head == "localhost"
        })
        .unwrap_or(false);
    let (registry, rest) = if has_registry {
        let i = first_slash.unwrap();
        (body[..i].to_string(), &body[i + 1..])
    } else {
        ("ghcr.io".to_string(), body)
    };
    // A `:tag` on the LAST path segment (a `:` before the last `/` would be part
    // of a registry port, already split off above).
    let (repository, tag) = match rest.rsplit_once(':') {
        Some((repo, tag)) if !repo.is_empty() => (repo.to_string(), tag.to_string()),
        _ => (rest.to_string(), "latest".to_string()),
    };
    FeatureRef {
        registry,
        repository,
        tag: digest.unwrap_or(tag),
    }
}

/// Collect installable [`Feature`]s from a devcontainer. A feature whose value
/// is `false` is disabled and skipped; an object value supplies options; a
/// string value is the `version` option; any other value means
/// "enable, no options". The native runner exports `VERSION` unconditionally,
/// leaving each feature's install script to decide whether to read it.
pub fn features_of(dc: &DevContainer) -> Vec<Feature> {
    dc.features
        .iter()
        .filter_map(|(id, v)| {
            if matches!(v, Value::Bool(false)) {
                return None;
            }
            let options = match v {
                Value::Object(m) => m
                    .iter()
                    .filter_map(|(k, val)| scalar(val).map(|s| (k.clone(), s)))
                    .collect(),
                Value::String(version) => BTreeMap::from([("version".into(), version.clone())]),
                _ => BTreeMap::new(),
            };
            Some(Feature {
                id: id.clone(),
                options,
            })
        })
        .collect()
}

/// Order features for install: those named in `override_order` first (loose,
/// tag-insensitive match), in that order, then the rest in declaration order.
pub fn install_order(features: &[Feature], override_order: &[String]) -> Vec<Feature> {
    let key = |f: &Feature| parse_ref(&f.id).untagged();
    let want: Vec<String> = override_order
        .iter()
        .map(|s| parse_ref(s).untagged())
        .collect();

    let mut ordered: Vec<Feature> = Vec::new();
    let mut used = vec![false; features.len()];
    for w in &want {
        for (i, f) in features.iter().enumerate() {
            if !used[i] && &key(f) == w {
                ordered.push(f.clone());
                used[i] = true;
            }
        }
    }
    for (i, f) in features.iter().enumerate() {
        if !used[i] {
            ordered.push(f.clone());
        }
    }
    ordered
}

/// The env-var name `install.sh` expects for an option, following the
/// reference implementation's safe-id rule: every non-alphanumeric character
/// becomes `_`, a leading run of digits/underscores collapses to one `_`, and
/// the result is uppercased. `version` → `VERSION`, `install-zsh` →
/// `INSTALL_ZSH`, `2fa` → `_FA`. The result is always a valid shell name.
pub fn option_env_name(opt: &str) -> String {
    let sanitized: String = opt
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let rest = sanitized.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
    if rest.len() == sanitized.len() && !rest.is_empty() {
        sanitized
    } else {
        format!("_{rest}")
    }
}

/// The self-contained install script for one feature (fetch → extract → run
/// `install.sh` with options + standard env). `remote_user` seeds
/// `_REMOTE_USER`/`_CONTAINER_USER` (features personalize for it).
pub fn install_script(f: &Feature, remote_user: &str) -> String {
    let r = parse_ref(&f.id);
    // A digest pin is stored in `tag` as `sha256:…`; OCI references select a
    // digest with `@`, not `:` (a tag cannot contain a colon).
    let ref_full = if r.tag.contains(':') {
        format!("{}/{}@{}", r.registry, r.repository, r.tag)
    } else {
        format!("{}/{}:{}", r.registry, r.repository, r.tag)
    };

    // Header defines the shell vars + option/standard env; the fixed body (a
    // plain string, so its literal `{}` regex braces need no escaping) reads
    // them. `oras` if present, else a dependency-free curl token/manifest/blob
    // pull (ghcr-style Bearer auth); the feature tarball is the blob layer.
    let mut s = String::new();
    s.push_str("set -e\n");
    writeln!(s, "_tg_ref={}", sh_quote(&ref_full)).expect("writing to String cannot fail");
    writeln!(s, "_tg_reg={}", sh_quote(&r.registry)).expect("writing to String cannot fail");
    writeln!(s, "_tg_repo={}", sh_quote(&r.repository)).expect("writing to String cannot fail");
    writeln!(s, "_tg_tag={}", sh_quote(&r.tag)).expect("writing to String cannot fail");
    writeln!(s, "_tg_name={}", sh_quote(r.short_name())).expect("writing to String cannot fail");
    for (k, v) in &f.options {
        writeln!(s, "export {}={}", option_env_name(k), sh_quote(v))
            .expect("writing to String cannot fail");
    }
    writeln!(s, "export _REMOTE_USER={}", sh_quote(remote_user))
        .expect("writing to String cannot fail");
    writeln!(s, "export _CONTAINER_USER={}", sh_quote(remote_user))
        .expect("writing to String cannot fail");
    s.push_str(FEATURE_INSTALL_BODY);
    s
}

/// The fixed install body (references `$_tg_ref`/`$_tg_reg`/… set by the
/// header). Kept as a plain literal so its embedded regex/glob braces are not
/// treated as format placeholders.
const FEATURE_INSTALL_BODY: &str = r#"_tg_d=$(mktemp -d)
_tg_d=$(cd "$_tg_d" && pwd)
trap 'rm -rf "$_tg_d"' EXIT
cd "$_tg_d"
if command -v oras >/dev/null 2>&1; then
  oras pull "$_tg_ref" >/dev/null
else
  _tg_tok=$(curl -sSL "https://$_tg_reg/token?scope=repository:$_tg_repo:pull" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
  _tg_auth=""
  [ -n "$_tg_tok" ] && _tg_auth="Authorization: Bearer $_tg_tok"
  _tg_man=$(curl -fsSL -H "$_tg_auth" -H "Accept: application/vnd.oci.image.manifest.v1+json" "https://$_tg_reg/v2/$_tg_repo/manifests/$_tg_tag")
  _tg_dig=$(printf '%s' "$_tg_man" | grep -o 'sha256:[a-f0-9]\{64\}' | tail -1)
  if [ -z "$_tg_dig" ]; then echo "devcontainer feature $_tg_name: no layer digest in manifest for $_tg_ref" >&2; exit 1; fi
  curl -fsSL -H "$_tg_auth" "https://$_tg_reg/v2/$_tg_repo/blobs/$_tg_dig" -o feature.tgz
fi
tar xzf ./*.tgz 2>/dev/null || tar xzf ./*.tar 2>/dev/null || { echo "devcontainer feature $_tg_name: no install.sh in $_tg_ref (no archive could be extracted)" >&2; exit 1; }
chmod +x ./install.sh 2>/dev/null || true
if [ ! -f ./install.sh ]; then echo "devcontainer feature $_tg_name: no install.sh in $_tg_ref" >&2; exit 1; fi
./install.sh
"#;

/// The ordered feature-install [`ProvisionStep`]s for a devcontainer, to be
/// appended to the plan (after the toolchain, before the lifecycle commands).
/// Empty when there are no features. `remote_user` seeds the feature env.
///
/// Step ids are `devcontainer.feature.<short-name>`. When two features share a
/// short name, colliding ids gain a positional suffix. The allocator reserves
/// every plain id first, so a feature named `node.1` cannot collide with the
/// suffixed id for `node`; labels always keep the short name.
pub fn feature_steps(dc: &DevContainer, remote_user: &str) -> Vec<ProvisionStep> {
    let ordered = install_order(&features_of(dc), &dc.override_feature_install_order);
    let names: Vec<String> = ordered
        .iter()
        .map(|f| parse_ref(&f.id).short_name().to_string())
        .collect();
    let mut allocated = std::collections::BTreeSet::new();
    let reserved: std::collections::BTreeSet<String> = names.iter().cloned().collect();
    ordered
        .iter()
        .zip(&names)
        .enumerate()
        .map(|(index, (f, name))| {
            let shared = names.iter().filter(|other| *other == name).count() > 1;
            let id = if shared {
                let mut id = format!("devcontainer.feature.{name}.{}", index + 1);
                while reserved.contains(id.strip_prefix("devcontainer.feature.").unwrap_or(&id))
                    || allocated.contains(&id)
                {
                    id.push_str(".1");
                }
                id
            } else {
                format!("devcontainer.feature.{name}")
            };
            allocated.insert(id.clone());
            ProvisionStep {
                id,
                label: format!("devcontainer feature: {name}"),
                kind: StepKind::Exec(install_script(f, remote_user)),
            }
        })
        .collect()
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devcontainer::parse;

    #[test]
    fn parse_ref_ghcr_with_tag() {
        let r = parse_ref("ghcr.io/devcontainers/features/node:1");
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "devcontainers/features/node");
        assert_eq!(r.tag, "1");
        assert_eq!(r.short_name(), "node");
        assert_eq!(r.untagged(), "ghcr.io/devcontainers/features/node");
    }

    #[test]
    fn parse_ref_defaults_registry_and_tag() {
        // No registry host (first segment has no dot/colon) → ghcr.io, latest.
        let r = parse_ref("devcontainers/features/go");
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "devcontainers/features/go");
        assert_eq!(r.tag, "latest");
    }

    #[test]
    fn parse_ref_registry_with_port() {
        let r = parse_ref("localhost:5000/team/feat:2");
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.repository, "team/feat");
        assert_eq!(r.tag, "2");
    }

    #[test]
    fn parse_ref_treats_bare_localhost_as_registry() {
        let r = parse_ref("localhost/team/feat:2");
        assert_eq!(r.registry, "localhost");
        assert_eq!(r.repository, "team/feat");
        assert_eq!(r.tag, "2");
    }

    #[test]
    fn parse_ref_digest_pin() {
        let r = parse_ref("ghcr.io/x/y@sha256:abc");
        assert_eq!(r.repository, "x/y");
        assert_eq!(r.tag, "sha256:abc");
    }

    #[test]
    fn install_script_keeps_digest_selector_for_pinned_feature() {
        let f = Feature {
            id: "ghcr.io/x/y@sha256:abc".into(),
            options: BTreeMap::new(),
        };
        let script = install_script(&f, "root");
        assert!(
            script.contains("_tg_ref=ghcr.io/x/y@sha256:abc"),
            "{script}"
        );
        assert!(
            !script.contains("_tg_ref=ghcr.io/x/y:sha256:abc"),
            "{script}"
        );
    }

    #[test]
    fn features_of_skips_disabled_and_reads_options() {
        let dc = parse(
            r#"{ "image": "x", "features": {
                "ghcr.io/devcontainers/features/node:1": { "version": "20" },
                "ghcr.io/devcontainers/features/git:1": true,
                "ghcr.io/devcontainers/features/go:1": false
            } }"#,
        )
        .unwrap();
        let feats = features_of(&dc);
        // git (enabled, no opts) + node (version=20); go is disabled.
        assert_eq!(feats.len(), 2);
        let node = feats.iter().find(|f| f.id.contains("node")).unwrap();
        assert_eq!(node.options.get("version").map(String::as_str), Some("20"));
        assert!(feats.iter().all(|f| !f.id.contains("go")));
    }

    #[test]
    fn install_order_honors_override_then_declaration() {
        let feats = vec![
            Feature {
                id: "ghcr.io/x/a:1".into(),
                options: BTreeMap::new(),
            },
            Feature {
                id: "ghcr.io/x/b:1".into(),
                options: BTreeMap::new(),
            },
            Feature {
                id: "ghcr.io/x/c:1".into(),
                options: BTreeMap::new(),
            },
        ];
        // Override puts c first (by untagged id), b explicitly; a is unlisted → last.
        let order = install_order(&feats, &["ghcr.io/x/c".into(), "ghcr.io/x/b".into()]);
        let ids: Vec<_> = order.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["ghcr.io/x/c:1", "ghcr.io/x/b:1", "ghcr.io/x/a:1"]);
    }

    #[test]
    fn install_order_empty_override_is_declaration_order() {
        let feats = vec![
            Feature {
                id: "ghcr.io/x/a:1".into(),
                options: BTreeMap::new(),
            },
            Feature {
                id: "ghcr.io/x/b:1".into(),
                options: BTreeMap::new(),
            },
        ];
        let order = install_order(&feats, &[]);
        assert_eq!(order, feats);
    }

    #[test]
    fn option_env_name_uppercases_and_sanitizes() {
        assert_eq!(option_env_name("version"), "VERSION");
        assert_eq!(option_env_name("install-zsh"), "INSTALL_ZSH");
        assert_eq!(option_env_name("a.b/c"), "A_B_C");
    }

    /// Option ids that start with a digit (or are empty) used to produce
    /// `export 2FA=…`, which is not a valid shell name: under `set -e` the
    /// whole feature install aborted.
    #[test]
    fn option_env_name_is_always_a_valid_shell_name() {
        assert_eq!(option_env_name("2fa"), "_FA");
        assert_eq!(option_env_name("__x"), "_X");
        assert_eq!(option_env_name("_x"), "_X");
        assert_eq!(option_env_name("123"), "_");
        assert_eq!(option_env_name(""), "_");
        for opt in ["2fa", "", "-", "9-lives", "é"] {
            let name = option_env_name(opt);
            let first = name.chars().next().unwrap();
            assert!(
                first == '_' || first.is_ascii_alphabetic(),
                "{opt:?} -> {name}"
            );
            assert!(name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()));
        }
        let f = Feature {
            id: "ghcr.io/x/y:1".into(),
            options: BTreeMap::from([("2fa".into(), "on".into())]),
        };
        let script = install_script(&f, "root");
        assert!(script.contains("export _FA=on"), "{script}");
    }

    /// Runs the generated script with a stub `oras` on PATH. A missing
    /// installer used to look successful, and failed runs leaked temp dirs.
    #[test]
    fn install_script_fails_without_install_sh_and_cleans_up() {
        let run = |oras_body: &str| {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            let tmp = dir.path().join("tmp");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(&tmp).unwrap();
            let oras = bin.join("oras");
            std::fs::write(&oras, format!("#!/bin/sh\n{oras_body}\n")).unwrap();
            if !crate::testenv::set_executable(&oras).unwrap() {
                return None;
            }
            let f = Feature {
                id: "ghcr.io/x/demo:1".into(),
                options: BTreeMap::new(),
            };
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(install_script(&f, "root"))
                .env("PATH", path)
                .env("TMPDIR", &tmp)
                .output()
                .expect("run sh");
            let leftovers = std::fs::read_dir(&tmp).unwrap().count();
            Some((out, leftovers))
        };

        // Fetch produced nothing: must fail, and still remove its temp dir.
        let Some((out, leftovers)) = run("exit 0") else {
            return;
        };
        assert!(!out.status.success(), "missing install.sh reported success");
        assert!(String::from_utf8_lossy(&out.stderr).contains("no install.sh"));
        assert_eq!(leftovers, 0, "temp dir leaked");

        // Fetch itself failed: must fail and clean up.
        let (out, leftovers) = run("exit 3").unwrap();
        assert!(!out.status.success());
        assert_eq!(leftovers, 0, "temp dir leaked after fetch failure");

        // A fetched install.sh runs and the step succeeds.
        let (out, leftovers) = run(
            "printf '#!/bin/sh\\necho installed-ok\\n' > install.sh; tar czf feature.tgz install.sh; rm install.sh",
        )
        .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("installed-ok"));
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn install_script_anchors_relative_tmpdir_before_chdir() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        std::fs::create_dir_all(child.join("scratch")).unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let oras = bin.join("oras");
        std::fs::write(&oras, "#!/bin/sh\nexit 0\n").unwrap();
        if !crate::testenv::set_executable(&oras).unwrap() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let feature = Feature {
            id: "ghcr.io/x/demo:1".into(),
            options: BTreeMap::new(),
        };
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(install_script(&feature, "root"))
            .current_dir(&child)
            .env("PATH", path)
            .env("TMPDIR", "scratch")
            .output()
            .expect("run sh");
        assert!(!out.status.success());
        assert_eq!(std::fs::read_dir(child.join("scratch")).unwrap().count(), 0);
    }

    #[test]
    fn install_script_rejects_partial_archive_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let tmp = dir.path().join("tmp");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&tmp).unwrap();
        let marker = dir.path().join("installed");
        let oras = bin.join("oras");
        std::fs::write(
            &oras,
            "#!/bin/sh\nprintf '%s\\n' '#!/bin/sh' 'touch \"$MARKER\"' > install.sh\n"
                .to_owned()
                + "echo later > later\ntar cf feature.tar install.sh later\n"
                + "dd if=/dev/zero of=feature.tar bs=1 seek=1024 count=1 conv=notrunc 2>/dev/null\n",
        )
        .unwrap();
        if !crate::testenv::set_executable(&oras).unwrap() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let feature = Feature {
            id: "ghcr.io/x/demo:1".into(),
            options: BTreeMap::new(),
        };
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(install_script(&feature, "root"))
            .env("PATH", path)
            .env("TMPDIR", &tmp)
            .env("MARKER", &marker)
            .output()
            .expect("run sh");
        assert!(!out.status.success(), "partial extraction reported success");
        assert!(!marker.exists(), "installer ran after partial extraction");
        assert_eq!(
            std::fs::read_dir(tmp).unwrap().count(),
            0,
            "temp dir leaked"
        );
    }

    #[test]
    fn curl_fallback_stops_on_http_errors_and_missing_digest() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        // Give the script only the commands it needs, excluding any host oras
        // or curl binary so the fallback and its stub are deterministic.
        for name in ["sh", "mktemp", "rm", "sed", "grep", "tail", "tar", "chmod"] {
            let source = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|p| p.join(name))
                .find(|p| p.is_file())
                .expect("required system command");
            if !crate::testenv::symlink_file(&source, &bin.join(name)).unwrap() {
                return;
            }
        }
        let curl = bin.join("curl");
        std::fs::write(
            &curl,
            r##"#!/bin/sh
case "$*" in
  *"/token?"*) printf '{"token":"test"}' ;;
  *"/manifests/"*)
    case "$MODE" in
      manifest-http) case "$*" in *"-fsSL"*) exit 22 ;; esac ;;
      digestless) printf '{}' ;;
      *) printf '{"digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}' ;;
    esac
    ;;
  *"/blobs/"*)
    printf 'blob\n' >> "$CALLS"
    case "$MODE" in
      blob-http)
        case " $* " in
          *"-fsSL"*) exit 22 ;;
          *) printf '%s\n' '#!/bin/sh' 'touch "$MARKER"' > install.sh; tar czf feature.tgz install.sh; rm install.sh ;;
        esac
        ;;
    esac
    ;;
esac
"##,
        )
        .unwrap();
        if !crate::testenv::set_executable(&curl).unwrap() {
            return;
        }

        for (mode, expected_blob_calls) in
            [("manifest-http", 0), ("digestless", 0), ("blob-http", 1)]
        {
            let tmp = root.path().join(format!("tmp-{mode}"));
            std::fs::create_dir(&tmp).unwrap();
            let calls = root.path().join(format!("calls-{mode}"));
            let marker = root.path().join(format!("installed-{mode}"));
            let feature = Feature {
                id: "ghcr.io/x/demo:1".into(),
                options: BTreeMap::new(),
            };
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(install_script(&feature, "root"))
                .env("PATH", &bin)
                .env("TMPDIR", &tmp)
                .env("MODE", mode)
                .env("CALLS", &calls)
                .env("MARKER", &marker)
                .output()
                .expect("run sh");
            assert!(!out.status.success(), "{mode} unexpectedly succeeded");
            let actual_blob_calls = std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .lines()
                .count();
            assert_eq!(actual_blob_calls, expected_blob_calls, "{mode}");
            assert!(!marker.exists(), "{mode} ran the installer");
            assert_eq!(
                std::fs::read_dir(&tmp).unwrap().count(),
                0,
                "{mode} leaked temp dir"
            );
        }
    }

    #[test]
    fn install_script_has_ref_options_and_install_invocation() {
        let f = Feature {
            id: "ghcr.io/devcontainers/features/node:1".into(),
            options: BTreeMap::from([("version".into(), "20".into())]),
        };
        let s = install_script(&f, "vscode");
        assert!(s.contains("ghcr.io/devcontainers/features/node:1"));
        assert!(s.contains("export VERSION=20"));
        assert!(s.contains("export _REMOTE_USER=vscode"));
        assert!(s.contains("./install.sh"));
        // Both fetch strategies present.
        assert!(s.contains("oras pull"));
        assert!(s.contains("/token?scope=repository:"));
        assert!(s.contains("/blobs/"));
    }

    #[test]
    fn feature_steps_are_ordered_and_labeled() {
        let dc = parse(
            r#"{ "image": "x",
                "features": {
                    "ghcr.io/devcontainers/features/node:1": {},
                    "ghcr.io/devcontainers/features/git:1": {}
                },
                "overrideFeatureInstallOrder": ["ghcr.io/devcontainers/features/git"] }"#,
        )
        .unwrap();
        let steps = feature_steps(&dc, "root");
        assert_eq!(steps.len(), 2);
        // git first (override), then node.
        assert_eq!(steps[0].id, "devcontainer.feature.git");
        assert_eq!(steps[1].id, "devcontainer.feature.node");
        assert!(matches!(&steps[0].kind, StepKind::Exec(s) if s.contains("features/git:1")));
    }

    #[test]
    fn feature_steps_with_shared_short_name_get_distinct_ids() {
        let dc = parse(
            r#"{ "image": "x",
                "features": {
                    "ghcr.io/a/node:1": {},
                    "ghcr.io/b/node:1": {},
                    "ghcr.io/devcontainers/features/git:1": {}
                } }"#,
        )
        .unwrap();
        let steps = feature_steps(&dc, "root");
        let ids: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        let unique: std::collections::BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "duplicate step ids: {ids:?}");
        // Unique short names keep the plain id; labels keep the short name.
        assert!(ids.contains(&"devcontainer.feature.git"), "{ids:?}");
        let node_labels = steps
            .iter()
            .filter(|s| s.label == "devcontainer feature: node")
            .count();
        assert_eq!(node_labels, 2);
    }

    #[test]
    fn feature_step_ids_reserve_plain_names_before_suffixes() {
        let dc = parse(
            r#"{ "image": "x", "features": {
                "ghcr.io/a/node:1": {},
                "ghcr.io/b/node:1": {},
                "ghcr.io/c/node.1:1": {}
            } }"#,
        )
        .unwrap();
        let steps = feature_steps(&dc, "root");
        let ids: Vec<&str> = steps.iter().map(|step| step.id.as_str()).collect();
        let unique: std::collections::BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "duplicate step ids: {ids:?}");
        assert!(ids.contains(&"devcontainer.feature.node.1.1"), "{ids:?}");
        assert!(ids.contains(&"devcontainer.feature.node.1"), "{ids:?}");
    }

    #[test]
    fn string_feature_value_is_the_version_option() {
        let dc = parse(
            r#"{ "image": "x",
                "features": { "ghcr.io/devcontainers/features/go:1": "1.21" } }"#,
        )
        .unwrap();
        let feats = features_of(&dc);
        assert_eq!(feats.len(), 1);
        assert_eq!(
            feats[0].options,
            BTreeMap::from([("version".to_string(), "1.21".to_string())])
        );
        assert!(install_script(&feats[0], "root").contains("export VERSION=1.21"));
    }

    #[test]
    fn no_features_no_steps() {
        let dc = parse(r#"{ "image": "x" }"#).unwrap();
        assert!(feature_steps(&dc, "root").is_empty());
    }

    /// The generated install script must be syntactically valid POSIX sh —
    /// `sh -n` parses without executing (no network/runtime needed), so a
    /// quoting/brace bug in the generator fails here in CI.
    #[test]
    fn install_script_is_valid_shell() {
        let f = Feature {
            id: "ghcr.io/devcontainers/features/node:1".into(),
            options: BTreeMap::from([
                ("version".into(), "20".into()),
                // A value with shell metacharacters must survive quoting.
                ("weird".into(), "a b'c\"$d".into()),
            ]),
        };
        let script = install_script(&f, "vs code");
        let status = std::process::Command::new("sh")
            .arg("-n")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run sh -n");
        assert!(
            status.success(),
            "generated install script is not valid sh:\n{script}"
        );
    }
}
