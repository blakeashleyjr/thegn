//! Batteries-included toolchain synthesis (`[toolchain]`).
//!
//! The pure half of the [`crate::envplan::Tier::SynthNix`] tier: a repo that
//! declares nothing but language manifests (package.json, pyproject.toml, …)
//! gets a **synthesized Nix devShell** covering its detected languages instead
//! of crude apt installs. This module maps detected [`Language`]s to nixpkgs
//! package sets ([`packages_for`]), renders a minimal self-contained flake
//! ([`synth_flake`]), and compiles the idempotent in-sandbox `/bin/sh` script
//! that writes + locks + warms it ([`synth_dir_script`]). Pure + unit-tested;
//! nothing here executes.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

use crate::config::{config_enum, config_warn};
use crate::envplan::Language;
use crate::toolchain_activation::ActivationPolicy;

config_enum! {
    /// `[toolchain] mode` — how a languages-only repo gets its toolchain:
    /// - `auto` — synthesize a Nix devShell for the detected languages (the
    ///   batteries-included default; requires Nix to be allowed).
    /// - `nix`  — same as `auto` (explicit spelling).
    /// - `mise` — install the language runtimes via mise instead.
    /// - `off`  — legacy behavior: best-effort native (apt) runtimes.
    pub enum ToolchainMode: "toolchain mode" {
        Auto = "auto", Nix = "nix", Mise = "mise", Off = "off",
    } default = Auto;
}

config_enum! {
    /// `[toolchain.mise] inject` — how a detected mise/asdf declaration is
    /// folded into worktree launches. Environment resolution remains
    /// trust-gated; both `auto` and `env` fall back to shims while pending.
    pub enum MiseInject: "mise injection mode" {
        Auto = "auto", Shims = "shims", Env = "env", Off = "off",
    } default = Auto;
}

/// Mise activation policy nested beneath `[toolchain]`. This is separate from
/// [`ToolchainMode`]: mode owns languages-only provisioning, while injection
/// layers detected declarations into every normal worktree launch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MiseConfig {
    pub inject: MiseInject,
}

impl MiseConfig {
    /// Resolve config + trust into provider-independent activation intent.
    pub fn activation_policy(&self, config_approved: bool) -> ActivationPolicy {
        match self.inject {
            MiseInject::Off => ActivationPolicy::Off,
            MiseInject::Shims => ActivationPolicy::Shims,
            MiseInject::Auto | MiseInject::Env if config_approved => ActivationPolicy::Environment,
            MiseInject::Auto | MiseInject::Env => ActivationPolicy::Shims,
        }
    }
}

/// `[toolchain]` — the batteries-included toolchain for languages-only repos.
/// Per-language lists override the built-in nixpkgs package defaults (empty ⇒
/// defaults); `extra` is always appended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ToolchainConfig {
    pub mode: ToolchainMode,
    /// Activation of detected mise/asdf declarations in worktree launches.
    pub mise: MiseConfig,
    /// nixpkgs packages for Python repos (empty ⇒ `["python3", "uv"]`).
    pub python: Vec<String>,
    /// nixpkgs packages for Node repos (empty ⇒ `["nodejs_22"]`).
    pub node: Vec<String>,
    /// nixpkgs packages for Deno repos (empty ⇒ `["deno"]`).
    pub deno: Vec<String>,
    /// nixpkgs packages for JVM/Scala repos (empty ⇒ `["jdk21", "sbt", "scala-cli"]`).
    pub jvm: Vec<String>,
    /// nixpkgs packages for Go repos (empty ⇒ `["go"]`).
    pub go: Vec<String>,
    /// nixpkgs packages for Ruby repos (empty ⇒ `["ruby"]`).
    pub ruby: Vec<String>,
    /// Extra nixpkgs packages appended for every language mix.
    pub extra: Vec<String>,
}

const MAX_NIX_ATTR_PATH_BYTES: usize = 128;
const MAX_NIX_ATTR_SEGMENTS: usize = 8;
const MAX_SYNTH_PACKAGES_PER_LIST: usize = 256;
const MAX_SYNTH_PACKAGES: usize = 256;
const MAX_SYNTH_INPUT_BYTES: usize = 32_768;
const MAX_SYNTH_FLAKE_BYTES: usize = 40_000;
const SYNTH_IDENTITY_SCHEMA: &[u8] = b"thegn-synth-identity-v4";
const SYNTH_POLICY: &[u8] = b"nix-attr-path-v2;stable-first-seen-package-order;max-list=256;\
    max-packages=256;max-input-bytes=32768;max-flake-bytes=40000";
const SYNTH_NIXPKGS_REFERENCE: &[u8] = b"github:NixOS/nixpkgs/nixos-unstable";
const SYNTH_SYSTEM_MATRIX: &[u8] =
    b"x86_64-linux,aarch64-linux,x86_64-darwin,aarch64-darwin";
const SYNTH_NIX_INVOCATION: &[u8] =
    b"nix;flake-lock;develop-path-command-true;flakes+nix-command";
const SYNTH_NIX_FEATURE_SCHEMA: &[u8] = b"flakes+nix-command;schema=1";

/// A validated, bounded nixpkgs attribute path that is safe to render after `pkgs.`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NixAttrPath(String);

impl NixAttrPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn into_string(self) -> String {
        self.0
    }
}

/// Parse one bounded nixpkgs attribute path without normalizing caller input.
pub fn parse_nix_attr_path(raw: &str) -> Result<NixAttrPath, String> {
    if raw.len() > MAX_NIX_ATTR_PATH_BYTES {
        return Err(format!(
            "package path exceeds {MAX_NIX_ATTR_PATH_BYTES} bytes"
        ));
    }
    if raw.is_empty() {
        return Err("empty package path".to_string());
    }
    let segments: Vec<&str> = raw.split('.').collect();
    if segments.len() > MAX_NIX_ATTR_SEGMENTS {
        return Err(format!(
            "package path has more than {MAX_NIX_ATTR_SEGMENTS} segments"
        ));
    }
    const KEYWORDS: &[&str] = &[
        "if", "then", "else", "assert", "with", "let", "in", "rec", "inherit", "or",
    ];
    for segment in segments {
        let mut chars = segment.chars();
        let Some(first) = chars.next() else {
            return Err("package path contains an empty segment".to_string());
        };
        if !(first.is_ascii_alphabetic() || first == '_')
            || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '\'' | '-'))
        {
            return Err(
                "package path contains characters outside the Nix attribute grammar".to_string(),
            );
        }
        if KEYWORDS.contains(&segment) {
            return Err("package path contains a Nix keyword".to_string());
        }
    }
    Ok(NixAttrPath(raw.to_string()))
}

fn push_package_list(
    name: &str,
    values: &[String],
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) -> Result<usize, String> {
    if values.len() > MAX_SYNTH_PACKAGES_PER_LIST {
        return Err(format!(
            "toolchain.{name}: package list exceeds {MAX_SYNTH_PACKAGES_PER_LIST} entries"
        ));
    }
    let mut input_bytes = 0usize;
    for raw in values {
        input_bytes = input_bytes
            .checked_add(raw.len())
            .ok_or_else(|| "synthesized package input size overflow".to_string())?;
        if input_bytes > MAX_SYNTH_INPUT_BYTES {
            return Err(format!(
                "toolchain.{name}: aggregate package input exceeds {MAX_SYNTH_INPUT_BYTES} bytes"
            ));
        }
        let package = parse_nix_attr_path(raw)
            .map_err(|reason| format!("toolchain.{name}: rejected package value: {reason}"))?;
        let package = package.into_string();
        if seen.insert(package.clone()) {
            if out.len() == MAX_SYNTH_PACKAGES {
                return Err(format!(
                    "toolchain.{name}: package count exceeds {MAX_SYNTH_PACKAGES}"
                ));
            }
            out.push(package);
        }
    }
    Ok(input_bytes)
}

fn language_name(language: &Language) -> &'static str {
    match language {
        Language::Python => "python",
        Language::Node => "node",
        Language::Deno => "deno",
        Language::Jvm => "jvm",
        Language::Go => "go",
        Language::Ruby => "ruby",
        Language::Rust => "rust",
    }
}

fn admit_synth_packages(packages: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(packages.len().min(MAX_SYNTH_PACKAGES));
    let mut seen = HashSet::with_capacity(packages.len().min(MAX_SYNTH_PACKAGES));
    push_package_list("request", packages, &mut out, &mut seen)?;
    Ok(out)
}

/// The nixpkgs packages to synthesize into the devShell for the detected
/// `languages` under config `tc`: built-in defaults per language (Rust is empty
/// — rustup ships in the base image), replaced wholesale by the matching
/// non-empty override list; deduped, stable order; `extra` appended last.
pub fn packages_for(languages: &[Language], tc: &ToolchainConfig) -> Result<Vec<String>, String> {
    validate_toolchain_package_config(tc)?;
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut input_bytes = 0usize;
    for lang in languages {
        let (defaults, over): (&[&str], &[String]) = match lang {
            Language::Python => (&["python3", "uv"], &tc.python),
            Language::Node => (&["nodejs_22"], &tc.node),
            Language::Deno => (&["deno"], &tc.deno),
            Language::Jvm => (&["jdk21", "sbt", "scala-cli"], &tc.jvm),
            Language::Go => (&["go"], &tc.go),
            Language::Ruby => (&["ruby"], &tc.ruby),
            // rustup ships in the base image; nothing to synthesize.
            Language::Rust => (&[], &[]),
        };
        if over.is_empty() {
            let defaults = defaults
                .iter()
                .map(|p| (*p).to_string())
                .collect::<Vec<_>>();
            input_bytes += push_package_list(language_name(lang), &defaults, &mut out, &mut seen)?;
        } else {
            input_bytes += push_package_list(language_name(lang), over, &mut out, &mut seen)?;
        }
        if input_bytes > MAX_SYNTH_INPUT_BYTES {
            return Err(format!(
                "synthesized package input exceeds {MAX_SYNTH_INPUT_BYTES} bytes"
            ));
        }
    }
    input_bytes += push_package_list("extra", &tc.extra, &mut out, &mut seen)?;
    if input_bytes > MAX_SYNTH_INPUT_BYTES {
        return Err(format!(
            "synthesized package input exceeds {MAX_SYNTH_INPUT_BYTES} bytes"
        ));
    }
    if rendered_synth_flake_len(&out)? > MAX_SYNTH_FLAKE_BYTES {
        return Err(format!(
            "rendered synthesized flake exceeds {MAX_SYNTH_FLAKE_BYTES} bytes"
        ));
    }
    Ok(out)
}

/// Recheck all configured lists at the synthesis boundary as defense in depth;
/// authoritative config admission remains tracked by THE-505.
fn validate_toolchain_package_config(tc: &ToolchainConfig) -> Result<(), String> {
    let lists = [
        ("python", &tc.python),
        ("node", &tc.node),
        ("deno", &tc.deno),
        ("jvm", &tc.jvm),
        ("go", &tc.go),
        ("ruby", &tc.ruby),
        ("extra", &tc.extra),
    ];
    let mut total_bytes = 0usize;
    for (name, values) in lists {
        if values.len() > MAX_SYNTH_PACKAGES_PER_LIST {
            return Err(format!(
                "toolchain.{name}: package list exceeds {MAX_SYNTH_PACKAGES_PER_LIST} entries"
            ));
        }
        for value in values {
            total_bytes = total_bytes
                .checked_add(value.len())
                .ok_or_else(|| "synthesized package input size overflow".to_string())?;
            if total_bytes > MAX_SYNTH_INPUT_BYTES {
                return Err(format!(
                    "synthesized package input exceeds {MAX_SYNTH_INPUT_BYTES} bytes"
                ));
            }
            parse_nix_attr_path(value)
                .map_err(|reason| format!("toolchain.{name}: rejected package value: {reason}"))?;
        }
    }
    Ok(())
}

/// Render the self-contained `flake.nix` exposing `devShells.<system>.default`
/// = a `mkShell` with `packages`. Deterministic over its input (golden-tested):
/// the same package list always renders byte-identical output, so the
/// idempotence `cmp` in [`synth_dir_script`] holds across re-provisions.
/// Invalid or over-limit requests are rejected by [`synth_flake`].
fn render_synth_flake(admitted: &[String]) -> String {
    let list = admitted
        .iter()
        .map(|p| format!("pkgs.{p}"))
        .collect::<Vec<_>>()
        .join(" ");
    let flake = format!(
        "{{\n  \
           description = \"thegn synthesized toolchain\";\n  \
           inputs.nixpkgs.url = \"github:NixOS/nixpkgs/nixos-unstable\";\n  \
           outputs = {{ self, nixpkgs }}:\n    \
             let\n      \
               systems = [ \"x86_64-linux\" \"aarch64-linux\" \"x86_64-darwin\" \"aarch64-darwin\" ];\n      \
               forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${{system}});\n    \
             in {{\n      \
               devShells = forAll (pkgs: {{\n        \
                 default = pkgs.mkShell {{ packages = [ {list} ]; }};\n      \
               }});\n    \
             }};\n\
         }}\n"
    );
    flake
}

fn rendered_synth_flake_len(packages: &[String]) -> Result<usize, String> {
    let mut length = render_synth_flake(&[]).len();
    for package in packages {
        length = length
            .checked_add(package.len())
            .ok_or_else(|| "rendered synthesized flake size overflow".to_string())?;
    }
    if !packages.is_empty() {
        length = length
            .checked_add(packages.len() - 1)
            .ok_or_else(|| "rendered synthesized flake size overflow".to_string())?;
    }
    Ok(length)
}

/// Render the generated flake after validating the complete input request.
pub fn synth_flake(packages: &[String]) -> Result<String, String> {
    let admitted = admit_synth_packages(packages)?;
    if rendered_synth_flake_len(&admitted)? > MAX_SYNTH_FLAKE_BYTES {
        return Err(format!(
            "rendered synthesized flake exceeds {MAX_SYNTH_FLAKE_BYTES} bytes"
        ));
    }
    let flake = render_synth_flake(&admitted);
    Ok(flake)
}

/// The stable synth directory for this generated flake: a versioned SHA-256
/// digest of its exact bytes and the policy/invocation inputs at
/// `$HOME/.thegn/synth/v4-<digest>`. A literal sh string — `$HOME` expands in
/// the sandbox (used verbatim by the pane-entry hook). The flake bytes include
/// the configured nixpkgs reference and system matrix.
pub fn synth_dir(packages: &[String]) -> Result<String, String> {
    let admitted = admit_synth_packages(packages)?;
    Ok(format!("$HOME/.thegn/synth/{}", synth_hash(&admitted)))
}

fn synth_hash(packages: &[String]) -> String {
    let flake = render_synth_flake(packages);
    let canonical_packages = packages.join("\0");
    let mut digest = Sha256::new();
    digest.update(SYNTH_IDENTITY_SCHEMA);
    for field in [
        SYNTH_POLICY,
        SYNTH_NIXPKGS_REFERENCE,
        SYNTH_SYSTEM_MATRIX,
        SYNTH_NIX_INVOCATION,
        SYNTH_NIX_FEATURE_SCHEMA,
        canonical_packages.as_bytes(),
        flake.as_bytes(),
    ] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field);
    }
    format!("v4-{}", crate::util::hex_lower(digest.finalize()))
}

/// The `/bin/sh` fragment that acquires the per-digest synth lease `$lk`
/// (an exclusive `mkdir`), stamps it with `host boot-id pid`, and releases it on
/// exit only while the stamp is still ours. A waiter reclaims a lease whose
/// owner is provably gone (same host with a different boot id, or a dead pid)
/// or whose directory is older than 120 minutes (the bound for owners that
/// cannot be proven gone: no stamp, another host, or a possibly reused pid;
/// well past the 900 s acquisition wait so a live warm is not stolen), so a
/// SIGKILLed / OOM-killed / stopped provisioner cannot wedge the package set
/// forever. Reclaimers take an atomic guard inside the occupied lease and
/// replace its owner stamp in place, so the lease path never opens for another
/// provisioner. Expects `fail` and `$lk` in scope.
const SYNTH_LEASE_SH: &str = concat!(
    "lease_host=$(uname -n 2>/dev/null) || lease_host=; [ -n \"$lease_host\" ] || lease_host=unknown-host; ",
    "lease_boot=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null || sysctl -n kern.bootsessionuuid 2>/dev/null) || lease_boot=; [ -n \"$lease_boot\" ] || lease_boot=unknown-boot; ",
    "lease_me=\"$lease_host $lease_boot $$\"; ",
    "thegn_lease_stale() { ",
    "seen=; ",
    "if [ -f \"$lk/owner\" ] && [ ! -L \"$lk/owner\" ]; then ",
    "seen=$(cat \"$lk/owner\" 2>/dev/null) || seen=; ",
    "set -- $seen; ",
    "if [ \"$#\" -eq 3 ] && [ \"$1\" = \"$lease_host\" ] && [ \"$1\" != unknown-host ]; then ",
    "if [ \"$2\" != \"$lease_boot\" ] && [ \"$2\" != unknown-boot ] && [ \"$lease_boot\" != unknown-boot ]; then return 0; fi; ",
    "case \"$3\" in ''|*[!0123456789]*) ;; *) if [ -d /proc/self ]; then [ -d \"/proc/$3\" ] || return 0; else kill -0 \"$3\" 2>/dev/null || return 0; fi;; esac; ",
    "fi; ",
    "fi; ",
    "[ -n \"$(find \"$lk\" -prune -mmin +120 2>/dev/null)\" ]; ",
    "}; ",
    "acquired=0; tries=0; ",
    "while [ \"$tries\" -lt 900 ]; do ",
    "if mkdir \"$lk\" 2>/dev/null; then acquired=1; break; fi; ",
    "[ ! -L \"$lk\" ] || fail 'thegn-synth: symlinked lease'; ",
    "if [ -d \"$lk\" ]; then ",
    "if [ -d \"$lk/reclaim\" ] && [ -n \"$(find \"$lk/reclaim\" -prune -mmin +120 2>/dev/null)\" ]; then rm -rf \"$lk/reclaim\"; fi; ",
    "if [ ! -e \"$lk/reclaim\" ] && thegn_lease_stale && mkdir \"$lk/reclaim\" 2>/dev/null; then ",
    "now=$(cat \"$lk/owner\" 2>/dev/null) || now=; ",
    "if [ \"$now\" = \"$seen\" ]; then ",
    "printf '%s' \"$lease_me\" > \"$lk/owner.tmp.$$\" && mv -f \"$lk/owner.tmp.$$\" \"$lk/owner\" || { rm -f \"$lk/owner.tmp.$$\"; rmdir \"$lk/reclaim\" 2>/dev/null; fail 'thegn-synth: lease reclaim failed'; }; ",
    "rmdir \"$lk/reclaim\" 2>/dev/null; ",
    "echo \"thegn-synth: reclaimed stale lease ($seen)\" >&2; acquired=1; break; ",
    "fi; rmdir \"$lk/reclaim\" 2>/dev/null; ",
    "fi; ",
    "fi; ",
    "elif [ -e \"$lk\" ]; then fail 'thegn-synth: invalid lease'; fi; ",
    "tries=$((tries + 1)); sleep 1; ",
    "done; ",
    "[ \"$acquired\" = 1 ] || fail 'thegn-synth: lease busy'; ",
    "if [ \"$(cat \"$lk/owner\" 2>/dev/null)\" != \"$lease_me\" ]; then printf '%s' \"$lease_me\" > \"$lk/owner\" || { rm -rf \"$lk\"; fail 'thegn-synth: lease stamp failed'; }; fi; ",
    "trap '[ \"$(cat \"$lk/owner\" 2>/dev/null)\" = \"$lease_me\" ] && rm -f \"$lk/owner\" && rmdir \"$lk\" 2>/dev/null || true' 0; ",
    "trap 'exit 1' HUP INT TERM; ",
);

/// The in-sandbox `/bin/sh` script that materializes + warms the synthesized
/// devShell: write the flake to [`synth_dir`] (skipped via `cmp` when an
/// identical one already exists — idempotent, and a content change invalidates
/// the stale `flake.lock`), `nix flake lock` it if needed, then warm with
/// `nix develop path:<dir> --command true`. Materialization and warm failures
/// are returned to the provisioning caller as nonzero script outcomes.
pub fn synth_dir_script(packages: &[String]) -> String {
    let admitted = match admit_synth_packages(packages) {
        Ok(admitted) => admitted,
        Err(reason) => {
            return format!(
                "echo {} >&2; exit 1",
                crate::util::sh_quote(&format!("thegn-synth: rejected: {reason}"))
            );
        }
    };
    if !matches!(
        rendered_synth_flake_len(&admitted),
        Ok(len) if len <= MAX_SYNTH_FLAKE_BYTES
    ) {
        return format!(
            "echo {} >&2; exit 1",
            crate::util::sh_quote("thegn-synth: rejected: rendered flake exceeds limit")
        );
    }
    let flake = render_synth_flake(&admitted);
    let dir = format!("$HOME/.thegn/synth/{}", synth_hash(&admitted));
    let digest = synth_hash(&admitted);
    format!(
        "{prelude}[ -r \"$HOME/.nix-profile/etc/profile.d/nix.sh\" ] && . \"$HOME/.nix-profile/etc/profile.d/nix.sh\" 2>/dev/null || true; \
         [ -r /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ] && . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh 2>/dev/null || true; \
         export PATH=\"$HOME/.nix-profile/bin:/nix/var/nix/profiles/default/bin:$PATH\"; \
         fail() {{ echo \"$1\"; echo \"$1\" >&2; exit 1; }}; \
         thegn_sha256() {{ if command -v sha256sum >/dev/null 2>&1; then hash=$(sha256sum \"$1\") || return 1; elif command -v shasum >/dev/null 2>&1; then hash=$(shasum -a 256 \"$1\") || return 1; else return 1; fi; hash=${{hash%% *}}; [ \"${{#hash}}\" -eq 64 ] || return 1; case \"$hash\" in *[!0123456789abcdefABCDEF]*) return 1;; esac; printf '%s' \"$hash\"; }}; \
         d=\"{dir}\"; digest=\"{digest}\"; \
         [ ! -L \"$HOME/.thegn\" ] && [ ! -L \"$HOME/.thegn/synth\" ] && [ ! -L \"$d\" ] || fail 'thegn-synth: symlinked cache path'; \
         mkdir -p \"$d\" || fail 'thegn-synth: mkdir failed'; \
         [ ! -L \"$HOME/.thegn\" ] && [ ! -L \"$HOME/.thegn/synth\" ] && [ ! -L \"$d\" ] || fail 'thegn-synth: cache path changed'; \
         lk=\"$HOME/.thegn/synth/.{digest}.lease\"; \
         {lease}\
         ready=\"$d/.thegn-ready\"; \
         manifest=\"$d/thegn-synth.digest\"; \
         if [ -e \"$manifest\" ] || [ -L \"$manifest\" ]; then \
           [ ! -L \"$manifest\" ] && [ -f \"$manifest\" ] && [ \"$(cat \"$manifest\")\" = \"$digest\" ] || fail 'thegn-synth: manifest mismatch'; \
         fi; \
         tmp=$(mktemp \"$d/.flake.nix.XXXXXX\") || fail 'thegn-synth: staging failed'; \
         cat > \"$tmp\" <<'THEGN_SYNTH_FLAKE' || fail 'thegn-synth: flake write failed'\n{flake}THEGN_SYNTH_FLAKE\n\
         if [ -f \"$d/flake.nix\" ] && cmp -s \"$tmp\" \"$d/flake.nix\"; then \
           rm -f \"$tmp\" || fail 'thegn-synth: staging cleanup failed'; \
         else \
           rm -f \"$ready\" || fail 'thegn-synth: ready reset failed'; \
           mv \"$tmp\" \"$d/flake.nix\" || fail 'thegn-synth: flake publish failed'; \
           rm -f \"$d/flake.lock\" || fail 'thegn-synth: stale lock removal failed'; \
         fi; \
         [ -f \"$d/flake.lock\" ] || {{ rm -f \"$ready\" || fail 'thegn-synth: ready reset failed'; nix flake lock \"$d\" 2>/dev/null || fail 'thegn-synth: lock failed'; }}; \
         manifest_tmp=$(mktemp \"$d/.thegn-synth.digest.XXXXXX\") || fail 'thegn-synth: manifest staging failed'; \
         printf '%s' \"$digest\" > \"$manifest_tmp\" || fail 'thegn-synth: manifest write failed'; \
         mv \"$manifest_tmp\" \"$manifest\" || fail 'thegn-synth: manifest publish failed'; \
         nix develop \"path:$d\" --command true 2>/dev/null || fail 'thegn-synth: warm failed'; \
         flake_hash=$(thegn_sha256 \"$d/flake.nix\") || fail 'thegn-synth: flake digest failed'; \
         lock_hash=$(thegn_sha256 \"$d/flake.lock\") || fail 'thegn-synth: lock digest failed'; \
         ready_tmp=$(mktemp \"$d/.thegn-ready.XXXXXX\") || fail 'thegn-synth: ready staging failed'; \
         printf '%s %s %s' \"$digest\" \"$flake_hash\" \"$lock_hash\" > \"$ready_tmp\" || fail 'thegn-synth: ready write failed'; \
         mv \"$ready_tmp\" \"$ready\" || fail 'thegn-synth: ready publish failed'",
        digest = digest,
        lease = SYNTH_LEASE_SH,
        prelude = crate::envplan::nix_runtime_prelude(),
    )
}

/// Shell condition used by pane entry to accept only a completed generation.
/// No marker (or a different digest) means cold.
pub fn synth_ready_test(packages: &[String]) -> String {
    let admitted = match admit_synth_packages(packages) {
        Ok(admitted) => admitted,
        Err(_) => return "false".to_string(),
    };
    let dir = format!("$HOME/.thegn/synth/{}", synth_hash(&admitted));
    let digest = synth_hash(&admitted);
    let expected_flake = render_synth_flake(&admitted);
    let expected_flake_hash = crate::util::hex_lower(Sha256::digest(expected_flake.as_bytes()));
    format!(
        "d=\"{dir}\"; \
         thegn_sha256() {{ if command -v sha256sum >/dev/null 2>&1; then hash=$(sha256sum \"$1\") || return 1; elif command -v shasum >/dev/null 2>&1; then hash=$(shasum -a 256 \"$1\") || return 1; else return 1; fi; hash=${{hash%% *}}; [ \"${{#hash}}\" -eq 64 ] || return 1; case \"$hash\" in *[!0123456789abcdefABCDEF]*) return 1;; esac; printf '%s' \"$hash\"; }}; \
         [ -f \"$d/.thegn-ready\" ] && [ ! -L \"$d/.thegn-ready\" ] && \
         [ -f \"$d/flake.nix\" ] && [ ! -L \"$d/flake.nix\" ] && \
         [ -f \"$d/flake.lock\" ] && [ ! -L \"$d/flake.lock\" ] && \
         [ \"$(thegn_sha256 \"$d/flake.nix\")\" = \"{expected_flake_hash}\" ] && \
         [ \"$(cat \"$d/.thegn-ready\")\" = \"{digest} {expected_flake_hash} $(thegn_sha256 \"$d/flake.lock\")\" ]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn mode_parses_canonically_and_defaults_to_auto() {
        assert_eq!(ToolchainMode::default(), ToolchainMode::Auto);
        assert_eq!(
            ToolchainMode::from_str_validated("mise").unwrap(),
            ToolchainMode::Mise
        );
        assert_eq!(
            ToolchainMode::from_str_validated("NIX").unwrap(),
            ToolchainMode::Nix
        );
        assert_eq!(
            ToolchainMode::from_str_validated("off").unwrap(),
            ToolchainMode::Off
        );
        assert!(ToolchainMode::from_str_validated("bogus").is_err());
        assert_eq!(ToolchainMode::Auto.as_str(), "auto");
    }

    #[test]
    fn config_default_is_all_empty_auto() {
        let tc = ToolchainConfig::default();
        assert_eq!(tc.mode, ToolchainMode::Auto);
        assert_eq!(tc.mise.inject, MiseInject::Auto);
        assert!(tc.python.is_empty() && tc.node.is_empty() && tc.deno.is_empty());
        assert!(tc.jvm.is_empty() && tc.go.is_empty() && tc.ruby.is_empty());
        assert!(tc.extra.is_empty());
    }

    #[test]
    fn config_deserializes_from_toml() {
        let tc: ToolchainConfig = toml::from_str(
            r#"
            mode = "mise"
            python = ["python312"]
            extra = ["just"]
            [mise]
            inject = "env"
            "#,
        )
        .unwrap();
        assert_eq!(tc.mode, ToolchainMode::Mise);
        assert_eq!(tc.python, v(&["python312"]));
        assert_eq!(tc.extra, v(&["just"]));
        assert_eq!(tc.mise.inject, MiseInject::Env);
        assert!(tc.node.is_empty());
    }

    #[test]
    fn mise_inject_modes_resolve_trust_without_an_ambient_override() {
        let policy = |inject, approved| MiseConfig { inject }.activation_policy(approved);
        assert_eq!(policy(MiseInject::Auto, false), ActivationPolicy::Shims);
        assert_eq!(
            policy(MiseInject::Auto, true),
            ActivationPolicy::Environment
        );
        assert_eq!(policy(MiseInject::Shims, true), ActivationPolicy::Shims);
        assert_eq!(policy(MiseInject::Env, false), ActivationPolicy::Shims);
        assert_eq!(policy(MiseInject::Env, true), ActivationPolicy::Environment);
        assert_eq!(policy(MiseInject::Off, true), ActivationPolicy::Off);
        assert_eq!(MiseInject::default(), MiseInject::Auto);
        assert!(MiseInject::from_str_validated("bogus").is_err());
    }

    #[test]
    fn packages_for_default_map_per_language() {
        let tc = ToolchainConfig::default();
        assert_eq!(
            packages_for(&[Language::Python], &tc).unwrap(),
            v(&["python3", "uv"])
        );
        assert_eq!(packages_for(&[Language::Node], &tc).unwrap(), v(&["nodejs_22"]));
        assert_eq!(packages_for(&[Language::Deno], &tc).unwrap(), v(&["deno"]));
        assert_eq!(
            packages_for(&[Language::Jvm], &tc).unwrap(),
            v(&["jdk21", "sbt", "scala-cli"])
        );
        assert_eq!(packages_for(&[Language::Go], &tc).unwrap(), v(&["go"]));
        assert_eq!(packages_for(&[Language::Ruby], &tc).unwrap(), v(&["ruby"]));
        // Rust ships rustup in the base image — nothing synthesized.
        assert!(packages_for(&[Language::Rust], &tc).unwrap().is_empty());
    }

    #[test]
    fn packages_for_stable_order_and_dedup() {
        let tc = ToolchainConfig {
            extra: v(&["uv", "just"]), // `uv` dups the python default
            ..Default::default()
        };
        let got = packages_for(&[Language::Python, Language::Node, Language::Rust], &tc).unwrap();
        assert_eq!(got, v(&["python3", "uv", "nodejs_22", "just"]));
    }

    #[test]
    fn packages_for_override_replaces_defaults() {
        let tc = ToolchainConfig {
            node: v(&["nodejs_20", "pnpm"]),
            ..Default::default()
        };
        let got = packages_for(&[Language::Node], &tc).unwrap();
        assert_eq!(got, v(&["nodejs_20", "pnpm"]));
        // Other languages keep their defaults alongside the override.
        let mix = packages_for(&[Language::Node, Language::Go], &tc).unwrap();
        assert_eq!(mix, v(&["nodejs_20", "pnpm", "go"]));
    }

    #[test]
    fn packages_for_rejects_whitespace_instead_of_trimming() {
        let tc = ToolchainConfig {
            extra: v(&["", "  ", "just"]),
            ..Default::default()
        };
        let (result, warnings, _) =
            crate::config_diagnostics::capture_quiet(|| packages_for(&[], &tc));
        assert!(result.is_err());
        assert!(warnings.is_empty());
    }

    #[test]
    fn nix_attr_path_accepts_bounded_package_identifiers_and_dotted_sets() {
        assert_eq!(
            parse_nix_attr_path("nodePackages.typescript").unwrap().as_str(),
            "nodePackages.typescript"
        );
        assert_eq!(
            parse_nix_attr_path("python3Packages.pip").unwrap().as_str(),
            "python3Packages.pip"
        );
        assert_eq!(parse_nix_attr_path("scala-cli").unwrap().as_str(), "scala-cli");
        assert_eq!(parse_nix_attr_path("foo'bar_2").unwrap().as_str(), "foo'bar_2");
        assert!(parse_nix_attr_path("").is_err());
        assert!(parse_nix_attr_path(".a").is_err());
        assert!(parse_nix_attr_path("a.").is_err());
        assert!(parse_nix_attr_path("a..b").is_err());
        assert!(parse_nix_attr_path("a.b.c.d.e.f.g.h").is_ok());
        assert!(parse_nix_attr_path("a.b.c.d.e.f.g.h.i").is_err());
        assert!(parse_nix_attr_path(&"a".repeat(MAX_NIX_ATTR_PATH_BYTES)).is_ok());
        assert!(parse_nix_attr_path(&"a".repeat(MAX_NIX_ATTR_PATH_BYTES + 1)).is_err());
        let padded = format!("{}a{}", " ".repeat(MAX_NIX_ATTR_PATH_BYTES), " ");
        assert!(parse_nix_attr_path(&padded).is_err());
        for keyword in [
            "if", "then", "else", "assert", "with", "let", "in", "rec", "inherit", "or",
        ] {
            assert!(parse_nix_attr_path(keyword).is_err(), "{keyword}");
        }
        assert!(parse_nix_attr_path("a.or").is_err());
        for invalid in [
            "a b", "a;b", "a]", "a${x}", "\"a\"", "a#c", "a/*", "1a", "a+", "é",
        ] {
            assert!(parse_nix_attr_path(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn packages_for_rejects_expression_syntax_and_keeps_valid_dotted_paths() {
        let tc = ToolchainConfig {
            extra: v(&[
                "a b",
                "a;b",
                "a]",
                "a${x}",
                "\"a\"",
                "a#c",
                "a/*",
                "a..b",
                ".a",
                "a.",
                "if",
                "a.or",
                "é",
                "nodePackages.typescript",
                "python3Packages.pip",
            ]),
            ..Default::default()
        };
        let got = packages_for(&[], &tc).unwrap_err();
        assert!(got.contains("rejected"));
        let valid = v(&["nodePackages.typescript", "python3Packages.pip"]);
        let flake = synth_flake(&valid).unwrap();
        assert!(flake.contains("pkgs.nodePackages.typescript"));
        assert!(flake.contains("pkgs.python3Packages.pip"));
        for bad in ["pkgs.a b", "pkgs.a;", "pkgs.a${x}", "pkgs.\"a\""] {
            assert!(!flake.contains(bad), "{bad}");
        }
    }

    #[test]
    fn package_and_render_limits_are_enforced_at_both_boundaries() {
        let mut items = (0..MAX_SYNTH_PACKAGES)
            .map(|i| format!("pkg_{i}"))
            .collect::<Vec<_>>();
        let config = ToolchainConfig {
            extra: items.clone(),
            ..Default::default()
        };
        assert_eq!(packages_for(&[], &config).unwrap().len(), MAX_SYNTH_PACKAGES);
        items.push("one_too_many".to_string());
        let config = ToolchainConfig {
            extra: items.clone(),
            ..Default::default()
        };
        assert!(packages_for(&[], &config).is_err());
        assert!(admit_synth_packages(&items).is_err());
        assert!(synth_flake(&items).is_err());
    }

    #[test]
    fn invalid_package_request_is_rejected_without_partial_script() {
        let items = vec!["bad;value".to_string(); MAX_SYNTH_PACKAGES_PER_LIST];
        let config = ToolchainConfig {
            extra: items.clone(),
            ..Default::default()
        };
        assert!(packages_for(&[], &config).is_err());
        let script = synth_dir_script(&items);
        assert!(script.contains("rejected"));
        assert!(!script.contains("mkdir"));
        assert!(!script.contains("nix flake lock"));
    }

    #[test]
    fn package_count_one_over_is_rejected() {
        let items = (0..=MAX_SYNTH_PACKAGES_PER_LIST)
            .map(|i| format!("scan_pkg_{i}"))
            .collect::<Vec<_>>();
        let config = ToolchainConfig {
            extra: items,
            ..Default::default()
        };
        let (admitted, warnings, _) =
            crate::config_diagnostics::capture_quiet(|| packages_for(&[], &config));
        assert!(admitted.is_err());
        assert!(warnings.is_empty());
    }

    #[test]
    fn package_bytes_accept_limit_and_reject_one_over_across_config_lists() {
        let max_value = "a".repeat(MAX_NIX_ATTR_PATH_BYTES);
        let at_limit = ToolchainConfig {
            extra: vec![max_value.clone(); MAX_SYNTH_PACKAGES_PER_LIST],
            ..Default::default()
        };
        assert_eq!(packages_for(&[], &at_limit).unwrap(), vec![max_value]);

        let below_half = "a".repeat(MAX_NIX_ATTR_PATH_BYTES);
        let one_over = ToolchainConfig {
            python: vec![below_half.clone(); MAX_SYNTH_PACKAGES_PER_LIST / 2],
            extra: vec![below_half; MAX_SYNTH_PACKAGES_PER_LIST / 2 + 1],
            ..Default::default()
        };
        assert!(packages_for(&[], &one_over).is_err());
        let script = synth_dir_script(&v(&["bad;value"]));
        assert!(!script.contains("mkdir"));
        assert!(!script.contains("nix "));
    }

    #[test]
    fn synth_directory_and_flake_reject_invalid_package_lists() {
        let raw = v(&["safe.path", "evil; injected", "safe.path"]);
        let admitted = v(&["safe.path"]);
        assert!(synth_dir(&raw).is_err());
        assert!(synth_flake(&raw).is_err());
        assert_eq!(synth_flake(&admitted).unwrap(), render_synth_flake(&admitted));
    }

    #[test]
    fn synth_flake_golden() {
        let flake = synth_flake(&v(&["python3", "uv"])).unwrap();
        assert_eq!(
            flake,
            "{\n  description = \"thegn synthesized toolchain\";\n  \
             inputs.nixpkgs.url = \"github:NixOS/nixpkgs/nixos-unstable\";\n  \
             outputs = { self, nixpkgs }:\n    let\n      \
             systems = [ \"x86_64-linux\" \"aarch64-linux\" \"x86_64-darwin\" \"aarch64-darwin\" ];\n      \
             forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});\n    \
             in {\n      devShells = forAll (pkgs: {\n        \
             default = pkgs.mkShell { packages = [ pkgs.python3 pkgs.uv ]; };\n      \
             });\n    };\n}\n"
        );
        // Deterministic: same input, identical output.
        assert_eq!(flake, synth_flake(&v(&["python3", "uv"])).unwrap());
    }

    #[test]
    fn synth_flake_empty_packages_is_still_valid_shape() {
        let flake = synth_flake(&[]).unwrap();
        assert!(flake.contains("packages = [  ];"), "{flake}");
        assert!(flake.contains("devShells"));
    }

    #[test]
    fn synth_dir_is_versioned_sha256_of_canonical_identity_fields() {
        let pkgs = v(&["python3", "uv"]);
        let dir = synth_dir(&pkgs).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(SYNTH_IDENTITY_SCHEMA);
        let canonical_packages = pkgs.join("\0");
        let rendered = synth_flake(&pkgs).unwrap();
        for field in [
            SYNTH_POLICY,
            SYNTH_NIXPKGS_REFERENCE,
            SYNTH_SYSTEM_MATRIX,
            SYNTH_NIX_INVOCATION,
            SYNTH_NIX_FEATURE_SCHEMA,
            canonical_packages.as_bytes(),
            rendered.as_bytes(),
        ] {
            hasher.update((field.len() as u64).to_be_bytes());
            hasher.update(field);
        }
        let expected = format!("v4-{}", crate::util::hex_lower(hasher.finalize()));
        assert_eq!(dir, format!("$HOME/.thegn/synth/{expected}"));
        let digest = dir.rsplit('/').next().unwrap();
        assert_eq!(digest.len(), 67);
        assert!(digest.starts_with("v4-"));
        assert!(
            digest[3..]
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        // A different set lands in a different dir.
        assert_ne!(dir, synth_dir(&v(&["go"])).unwrap());
    }

    #[test]
    fn synth_dir_script_writes_locks_and_warms_idempotently() {
        let pkgs = v(&["nodejs_22"]);
        let s = synth_dir_script(&pkgs);
        // Targets the hashed synth dir.
        assert!(s.contains(&synth_dir(&pkgs).unwrap()), "{s}");
        // Embeds the exact flake via a quoted heredoc (no shell expansion).
        assert!(s.contains("<<'THEGN_SYNTH_FLAKE'"), "{s}");
        assert!(s.contains("pkgs.nodejs_22"), "{s}");
        // Idempotent write: identical content is skipped via cmp; a change
        // replaces the flake AND drops the stale lock.
        assert!(s.contains("cmp -s"), "{s}");
        assert!(s.contains("rm -f \"$d/flake.lock\""), "{s}");
        // Lock only when needed, then warm the devShell; failures are visible.
        assert!(
            s.contains("[ -f \"$d/flake.lock\" ] || { rm -f \"$ready\""),
            "{s}"
        );
        assert!(s.contains("nix develop \"path:$d\" --command true"), "{s}");
        assert!(s.contains("mktemp \"$d/.flake.nix.XXXXXX\""), "{s}");
        assert!(s.contains("thegn-synth.digest"), "{s}");
        assert!(s.contains("echo \"$1\"; echo \"$1\" >&2"), "{s}");
        assert!(s.contains("[ ! -L \"$HOME/.thegn\" ]"), "{s}");
        assert!(s.contains("[ ! -L \"$HOME/.thegn/synth\" ]"), "{s}");
        assert!(s.contains("[ ! -L \"$d\" ]"), "{s}");
        assert!(
            s.contains("thegn-synth: mkdir failed") && s.contains("exit 1"),
            "{s}"
        );
        assert!(
            s.contains("thegn-synth: lock failed") && s.contains("exit 1"),
            "{s}"
        );
        assert!(s.contains("thegn-synth: manifest mismatch"), "{s}");
        assert!(
            s.find("nix flake lock").unwrap()
                < s.find("mv \"$manifest_tmp\" \"$manifest\"").unwrap(),
            "{s}"
        );
        assert!(
            s.contains("thegn-synth: warm failed") && s.contains("exit 1"),
            "{s}"
        );
        assert!(
            !s.contains("nix develop \"path:$d\" --command true 2>/dev/null || true"),
            "{s}"
        );
        assert!(!s.trim_end().ends_with("true"), "{s}");
        // Carries the nix runtime prelude (private-input tokens + shelter purge).
        assert!(
            s.contains("NIX_CONFIG") && s.contains("/homeless-shelter"),
            "{s}"
        );
    }

    #[test]
    fn synth_dir_script_uses_portable_exclusive_lease_and_marks_ready_last() {
        let s = synth_dir_script(&v(&["nodejs_22"]));
        let mkdir = s.find("mkdir -p \"$d\"").expect("cache mkdir");
        let lease = s.find("mkdir \"$lk\"").expect("exclusive lease");
        let flake_stage = s.find("mktemp \"$d/.flake.nix").expect("flake staging");
        let ready_reset = s.find("rm -f \"$ready\"").expect("ready reset");
        let flake_publish = s
            .find("mv \"$tmp\" \"$d/flake.nix\"")
            .expect("flake publish");
        let warm = s
            .find("nix develop \"path:$d\" --command true")
            .expect("devshell warm");
        let ready_publish = s
            .find("mv \"$ready_tmp\" \"$ready\"")
            .expect("ready publish");
        assert!(s.contains(".lease\"") && s.contains("tries=0"), "{s}");
        assert!(
            s.contains("lease busy") && s.contains("invalid lease"),
            "{s}"
        );
        assert!(s.contains(SYNTH_LEASE_SH), "{s}");
        assert!(s.contains("rmdir \"$lk\""), "{s}");
        assert!(!s.contains("flock unavailable"), "{s}");
        assert!(mkdir < lease && lease < flake_stage, "{s}");
        assert!(ready_reset < flake_publish, "{s}");
        assert!(warm < ready_publish, "{s}");
    }

    #[test]
    fn synth_ready_test_binds_the_flake_and_lock_bytes() {
        let first = v(&["nodejs_22"]);
        let second = v(&["python312"]);
        let first_test = synth_ready_test(&first);
        let second_test = synth_ready_test(&second);
        assert_ne!(first_test, second_test);
        for (packages, condition) in [(&first, &first_test), (&second, &second_test)] {
            let dir = synth_dir(packages).unwrap();
            let script = synth_dir_script(packages);
            let digest = script
                .split_once("digest=\"")
                .and_then(|(_, tail)| tail.split_once('"'))
                .map(|(digest, _)| digest)
                .expect("script digest assignment");
            assert!(condition.contains(".thegn-ready"), "{condition}");
            assert!(condition.contains(&dir), "{condition}");
            assert!(condition.contains(&format!("= \"{digest} ")), "{condition}");
            assert!(condition.contains("thegn_sha256"), "{condition}");
            assert!(condition.contains("-eq 64"), "{condition}");
            assert!(condition.contains("return 1"), "{condition}");
            assert!(condition.contains("/flake.nix"), "{condition}");
            assert!(condition.contains("/flake.lock"), "{condition}");
            assert!(condition.contains("[ ! -L"), "{condition}");
            assert!(
                condition.contains("thegn_sha256 \"$d/flake.nix\""),
                "{condition}"
            );
            assert!(
                condition.contains("thegn_sha256 \"$d/flake.lock\""),
                "{condition}"
            );
            assert!(condition.contains("cat \"$d/.thegn-ready\""), "{condition}");
        }
    }

    #[test]
    fn synth_ready_test_handles_home_with_spaces_and_rejects_forged_generation() {
        let packages = v(&["nodejs_22"]);
        let home_root = tempfile::tempdir().expect("temporary parent");
        let home = home_root.path().join("home with spaces");
        let dir = home.join(".thegn/synth").join(synth_hash(&packages));
        std::fs::create_dir_all(&dir).expect("cache directory");
        let flake = synth_flake(&packages).unwrap();
        let lock = b"{\"nodes\":{}}\n";
        std::fs::write(dir.join("flake.nix"), &flake).expect("flake");
        std::fs::write(dir.join("flake.lock"), lock).expect("lock");
        let flake_hash = crate::util::hex_lower(Sha256::digest(flake.as_bytes()));
        let lock_hash = crate::util::hex_lower(Sha256::digest(lock));
        std::fs::write(
            dir.join(".thegn-ready"),
            format!("{} {flake_hash} {lock_hash}", synth_hash(&packages)),
        )
        .expect("ready marker");

        let condition = synth_ready_test(&packages);
        let run = || {
            std::process::Command::new("sh")
                .arg("-c")
                .arg(&condition)
                .envs(crate::testenv::state_env_all(&home))
                .status()
                .expect("shell")
                .success()
        };
        assert!(run(), "valid ready generation should be accepted");

        let forged_flake = b"{ outputs = {}; }\n";
        std::fs::write(dir.join("flake.nix"), forged_flake).expect("forged flake");
        let forged_hash = crate::util::hex_lower(Sha256::digest(forged_flake));
        std::fs::write(
            dir.join(".thegn-ready"),
            format!("{} {forged_hash} {lock_hash}", synth_hash(&packages)),
        )
        .expect("forged marker");
        assert!(!run(), "matching hashes cannot authorize unexpected flake bytes");

        std::fs::write(dir.join("flake.nix"), &flake).expect("restore flake");
        std::fs::write(
            dir.join(".thegn-ready"),
            format!("{} {flake_hash} {lock_hash}", synth_hash(&packages)),
        )
        .expect("restore marker");

        std::fs::write(dir.join("flake.lock"), b"changed\n").expect("change lock");
        assert!(!run(), "changed lock should invalidate readiness");
    }

    /// Runs `SYNTH_LEASE_SH` against `lk` and reports whether it acquired the
    /// lease within `limit` (killing the shell otherwise) plus its stderr.
    fn run_lease(lk: &std::path::Path, limit: std::time::Duration) -> (bool, String) {
        use std::io::Read;
        let script = format!(
            "fail() {{ echo \"$1\" >&2; exit 1; }}; lk='{}'; {SYNTH_LEASE_SH} echo acquired",
            lk.display()
        );
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("shell");
        let start = std::time::Instant::now();
        loop {
            if child.try_wait().expect("wait").is_some() {
                break;
            }
            if start.elapsed() > limit {
                child.kill().expect("kill");
                child.wait().expect("reap");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let (mut out, mut err) = (String::new(), String::new());
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (out.contains("acquired"), err)
    }

    fn lease_identity() -> (String, String) {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg("uname -n; (cat /proc/sys/kernel/random/boot_id 2>/dev/null || sysctl -n kern.bootsessionuuid 2>/dev/null) || :")
            .output()
            .expect("identity");
        let text = String::from_utf8(out.stdout).unwrap();
        let mut lines = text.lines();
        (
            lines.next().unwrap_or("unknown-boot").to_string(),
            lines.next().unwrap().to_string(),
        )
    }

    fn shell_available() -> bool {
        std::process::Command::new("sh")
            .arg("-c")
            .arg("true")
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn synth_lease_reclaims_a_lease_whose_owner_is_gone() {
        if !shell_available() {
            return;
        }
        let limit = std::time::Duration::from_secs(20);
        let root = tempfile::tempdir().expect("temp");
        let (host, boot) = lease_identity();
        let lk = root.path().join(".v3-digest.lease");

        // Owner from an earlier boot of this host (sandbox stopped / rebooted).
        if boot != "unknown-boot" {
            std::fs::create_dir(&lk).unwrap();
            std::fs::write(lk.join("owner"), format!("{host} not-{boot} 1")).unwrap();
            let (acquired, err) = run_lease(&lk, limit);
            assert!(acquired, "earlier-boot owner must be reclaimed: {err}");
            assert!(err.contains("reclaimed stale lease"), "{err}");
            assert!(!lk.exists(), "exit releases the reclaimed lease");
        }

        // Owner on this boot whose process was SIGKILLed / OOM-killed.
        let mut dead = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        std::fs::create_dir(&lk).unwrap();
        std::fs::write(lk.join("owner"), format!("{host} {boot} {dead_pid}")).unwrap();
        let (acquired, err) = run_lease(&lk, limit);
        assert!(acquired, "dead-pid owner must be reclaimed: {err}");
        assert!(!lk.exists());

        // Unstamped lease (killed between mkdir and stamp) older than the bound.
        std::fs::create_dir(&lk).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 3600);
        let Ok(directory) = std::fs::File::open(&lk) else {
            return;
        };
        if directory.set_modified(old).is_err() {
            return;
        }
        let (acquired, err) = run_lease(&lk, limit);
        assert!(acquired, "old unstamped lease must be reclaimed: {err}");
        assert!(!lk.exists());
    }

    #[test]
    fn synth_lease_waits_for_a_live_owner() {
        if !shell_available() {
            return;
        }
        let root = tempfile::tempdir().expect("temp");
        let (host, boot) = lease_identity();
        let lk = root.path().join(".v3-digest.lease");
        std::fs::create_dir(&lk).unwrap();
        let owner = format!("{host} {boot} {}", std::process::id());
        std::fs::write(lk.join("owner"), &owner).unwrap();
        let (acquired, err) = run_lease(&lk, std::time::Duration::from_secs(3));
        assert!(!acquired, "a live owner's lease must not be stolen: {err}");
        assert_eq!(std::fs::read_to_string(lk.join("owner")).unwrap(), owner);

        // A fresh unstamped lease (owner between mkdir and stamp) is also kept.
        std::fs::remove_file(lk.join("owner")).unwrap();
        let (acquired, err) = run_lease(&lk, std::time::Duration::from_secs(2));
        assert!(
            !acquired,
            "a fresh unstamped lease must not be stolen: {err}"
        );
        assert!(lk.is_dir());
    }

    #[test]
    fn synth_lease_reclaim_serializes_contending_provisioners() {
        if !shell_available() {
            return;
        }
        let root = tempfile::tempdir().expect("temp");
        let (host, boot) = lease_identity();
        let lk = root.path().join(".v3-contention.lease");
        let mut dead = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("dead owner process");
        let dead_pid = dead.id();
        dead.wait().unwrap();
        std::fs::create_dir(&lk).unwrap();
        std::fs::write(lk.join("owner"), format!("{host} {boot} {dead_pid}")).unwrap();

        let start = crate::util::sh_quote(&root.path().join("start").to_string_lossy());
        let active = crate::util::sh_quote(&root.path().join("active").to_string_lossy());
        let overlap = crate::util::sh_quote(&root.path().join("overlap").to_string_lossy());
        let entries = crate::util::sh_quote(&root.path().join("entries").to_string_lossy());
        let lease = crate::util::sh_quote(&lk.to_string_lossy());
        let command = format!(
            "while [ ! -e {start} ]; do sleep 1; done; \
             fail() {{ echo \"$1\" >&2; exit 1; }}; lk={lease}; {SYNTH_LEASE_SH} \
             if ! mkdir {active}; then : > {overlap}; exit 20; fi; \
             echo entered >> {entries}; sleep 1; rmdir {active}"
        );
        let mut first = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .spawn()
            .expect("first provisioner");
        let mut second = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .spawn()
            .expect("second provisioner");
        std::fs::write(root.path().join("start"), "go").unwrap();
        assert!(first.wait().unwrap().success());
        assert!(second.wait().unwrap().success());
        assert!(!root.path().join("overlap").exists());
        assert_eq!(std::fs::read_to_string(root.path().join("entries")).unwrap().lines().count(), 2);
        assert!(!lk.exists(), "completed provisioners release the reusable lease");
    }
}
