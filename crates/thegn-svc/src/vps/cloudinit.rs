//! Cloud-init user-data for a freshly-created VPS — a **pure** `#cloud-config`
//! builder (unit-tested; no yaml dependency, the document is simple enough to
//! emit by hand). Two shapes:
//!
//! - stock image: authorize the managed key, disable password auth, and install
//!   the provisioning prerequisites (git/curl/xz for the Nix installer) plus
//!   docker (so `[env.<name>.sandbox] backend = "docker"` works inside the VPS)
//!   — everything the provision pipeline would otherwise stall on.
//! - baked snapshot (`template = "snapshot:<id>"`): keys only — the tools are
//!   already in the image, so first boot stays fast.

use std::fmt::Write as _;
/// Build the `#cloud-config` user-data. `pubkey` is the managed OpenSSH public
/// key line; `install_prereqs` is false for baked snapshot images.
pub fn user_data(pubkey: &str, install_prereqs: bool) -> String {
    // ssh_pwauth off + key-only root: the instance has a public IP, so password
    // auth must never be an option. The key is also registered via the provider
    // API (belt and braces — either path alone suffices).
    let mut doc = String::from("#cloud-config\n");
    doc.push_str("ssh_pwauth: false\n");
    doc.push_str("disable_root: false\n");
    doc.push_str("ssh_authorized_keys:\n");
    // Double-quoted: an OpenSSH comment is free text, and a plain YAML scalar
    // would turn `user: laptop` into an invalid ssh_authorized_keys entry or
    // cut ` #tag` off as a comment, so cloud-init cannot apply the managed key.
    writeln!(doc, "  - {}", yaml_quoted(pubkey.trim())).expect("writing to String cannot fail");
    if install_prereqs {
        doc.push_str("runcmd:\n");
        // Nix-installer prerequisites; `|| true` — a transient apt failure must
        // not fail cloud-init (the provision pipeline surfaces real breakage).
        doc.push_str(
            "  - [sh, -c, \"export DEBIAN_FRONTEND=noninteractive; \
             apt-get update -qq && apt-get install -y -qq git curl xz-utils ca-certificates || true\"]\n",
        );
        // Docker for the in-VPS `backend = \"docker\"` option. Idempotent.
        doc.push_str(
            "  - [sh, -c, \"command -v docker >/dev/null 2>&1 || \
             (curl -fsSL https://get.docker.com | sh) || true\"]\n",
        );
    }
    doc
}

/// A YAML double-quoted scalar: escapes backslash, `"`, control characters,
/// and the noncharacters U+FFFE and U+FFFF, which YAML cannot contain literally.
fn yaml_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ch if ch.is_control() || matches!(ch, '\u{fffe}' | '\u{ffff}') => {
                write!(out, "\\u{:04x}", u32::from(ch)).expect("writing to String cannot fail");
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_image_gets_keys_prereqs_and_docker() {
        let d = user_data("ssh-ed25519 AAAA thegn", true);
        assert!(d.starts_with("#cloud-config\n"));
        assert!(d.contains("ssh_pwauth: false"), "password auth must be off");
        assert!(d.contains("  - \"ssh-ed25519 AAAA thegn\"\n"));
        assert!(d.contains("xz-utils"), "nix installer prereqs");
        assert!(d.contains("get.docker.com"), "docker for backend=docker");
    }

    #[test]
    fn snapshot_image_is_keys_only() {
        let d = user_data("ssh-ed25519 AAAA thegn", false);
        assert!(d.contains("ssh_authorized_keys"));
        assert!(
            !d.contains("runcmd"),
            "baked image installs nothing at boot"
        );
        assert!(!d.contains("docker"));
    }

    #[test]
    fn key_comment_with_yaml_syntax_stays_one_quoted_scalar() {
        // A comment with `: ` would parse as a mapping and ` #` as a YAML
        // comment if the key were emitted as a plain scalar.
        let d = user_data("ssh-ed25519 AAAA Jane \"J\" Doe: laptop #2 C:\\keys", false);
        assert!(
            d.contains("  - \"ssh-ed25519 AAAA Jane \\\"J\\\" Doe: laptop #2 C:\\\\keys\"\n"),
            "{d}"
        );
        assert_eq!(yaml_quoted("a\u{7f}b"), "\"a\\u007fb\"");
    }

    #[test]
    fn key_comment_escapes_yaml_noncharacters() {
        let d = user_data("ssh-ed25519 AAAA comment \u{fffe} and \u{ffff}", false);
        assert!(d.contains("\\ufffe"), "{d}");
        assert!(d.contains("\\uffff"), "{d}");
    }
}
