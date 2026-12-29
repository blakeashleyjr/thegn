//! `thegn doctor bundle` — write a single redacted support archive.
//!
//! Contents: the extended `doctor --json`, the effective config with secret
//! values redacted, bounded tails of every log sink (compositor, daemon, stderr
//! capture, audit), the current-process WARN ring, and all retained crash
//! reports — plus a printed `MANIFEST`
//! of exactly what was included, so the user can see what they are about to
//! share before they share it.
//!
//! The archive is a hand-rolled ustar tar wrapped in gzip (`flate2`): no new
//! vendored crate, cross-compilable. Everything it writes is local; the verb is
//! catalog-gated (`doctor.bundle`, admin scope, CLI-only), so an agent in a pane
//! cannot exfiltrate a bundle through thegn's own API.

#![allow(clippy::disallowed_macros)] // a CLI verb: println! is the user surface

use anyhow::{Context, Result};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;

/// Default lines of each log sink to include.
const TAIL_LINES: usize = 500;

/// Most bytes read from the end of one log sink; a tail never loads the whole
/// (possibly unrotated) file.
const MAX_TAIL_READ_BYTES: u64 = 1024 * 1024;

/// Largest retained crash report the bundle will read; a bigger one is omitted
/// (never truncated, so redaction patterns are not cut).
const MAX_RETAINED_REPORT_BYTES: u64 = 1024 * 1024;

/// `thegn doctor bundle` arguments.
#[derive(clap::Args, Clone)]
pub struct BundleArgs {
    /// Write the archive here (default: `thegn-bundle-<ts>.tar.gz` in the cwd).
    #[arg(long)]
    pub out: Option<PathBuf>,
}

pub fn run(
    cfg: &Config,
    args: BundleArgs,
    config_path: PathBuf,
    repo_context: Option<PathBuf>,
) -> Result<()> {
    let ts = chrono::Local::now().format("%Y%m%dT%H%M%S");
    let out = args
        .out
        .unwrap_or_else(|| PathBuf::from(format!("thegn-bundle-{ts}.tar.gz")));

    let mut tar = TarBuilder::new();
    let mut manifest = String::from("thegn debug bundle\n===================\n");
    let add = |tar: &mut TarBuilder, manifest: &mut String, name: &str, data: Vec<u8>| {
        writeln!(manifest, "  {:<28} {} bytes", name, data.len())
            .expect("writing to String cannot fail");
        tar.append(name, &data);
    };

    // 1. doctor.json (extended, with the identification block).
    let health = crate::cmd::config_health::collect(&config_path, repo_context.as_deref());
    let doctor =
        serde_json::to_vec_pretty(&crate::cmd::doctor::doctor_json_with_health(cfg, &health))
            .unwrap_or_else(|_| b"{}".to_vec());
    add(&mut tar, &mut manifest, "doctor.json", doctor);

    // 2. config.redacted.toml — the effective config with secret values masked.
    let redacted_config = redacted_config_toml(cfg);
    add(
        &mut tar,
        &mut manifest,
        "config.redacted.toml",
        redacted_config.into_bytes(),
    );

    // 3. bounded, redacted tails of every log sink.
    for sink in crate::cmd::doctor::log_sinks(cfg) {
        if sink.size.is_none() {
            continue; // absent — skip
        }
        let tail = redacted_tail(&sink.path, TAIL_LINES);
        add(
            &mut tar,
            &mut manifest,
            &format!("logs/{}", sink.name),
            tail.into_bytes(),
        );
    }

    // 4. The WARN ring from this bundle process. This is not a live snapshot
    // of another host or daemon process.
    let ring = current_process_ring_log(&thegn_core::diagnostics::ring_snapshot());
    add(
        &mut tar,
        &mut manifest,
        "diagnostics/ring.log",
        ring.into_bytes(),
    );

    // 5. all retained crash reports. Re-redact historical files in case they
    // predate the serialization boundary or were written by another source.
    for report in thegn_core::diagnostics::list_reports() {
        append_retained_report(&mut tar, &mut manifest, &report, &add);
    }

    // 6. the manifest itself (also printed below).
    writeln!(manifest, "\nwritten: {}", out.display()).expect("writing to String cannot fail");
    tar.append("MANIFEST", manifest.as_bytes());

    // gzip the tar and write it out.
    let gz = gzip(&tar.finish()).context("gzip bundle")?;
    // Owner-only (0600): the archive holds diagnostics the user has not yet
    // reviewed, so other local users must not be able to read it.
    write_private_archive(&out, &gz).with_context(|| format!("write {}", out.display()))?;

    // Print the manifest so the user sees exactly what they are about to share.
    print!("{manifest}");
    println!("Wrote {}", out.display());
    Ok(())
}

/// The effective config serialized to TOML with secret scalar values replaced by
/// the redaction placeholder. Masks values under keys matched by the
/// log/diagnostics sensitive-key predicate, values at the canonical
/// credential-bearing paths (`thegn_core::redact::is_sensitive_path`: calendar
/// account URLs, usernames, env values and argv), every value of an `env` map,
/// and the userinfo and query/fragment of any URL in any remaining string.
fn redacted_config_toml(cfg: &Config) -> String {
    match toml::Value::try_from(cfg) {
        Ok(mut v) => {
            redact_toml(&mut v);
            toml::to_string_pretty(&v)
                .unwrap_or_else(|_| "# (config serialization failed)\n".into())
        }
        Err(e) => format!("# (config serialization failed: {e})\n"),
    }
}

/// Recursively replace secret scalar values in a `toml::Value` tree, tracking
/// the key path from the config root so path-based rules apply.
fn redact_toml(v: &mut toml::Value) {
    redact_toml_at(&mut Vec::new(), v, false);
}

/// `masked` is set below a sensitive key: a scalar there is replaced, and so is
/// every scalar element of an array there. The model-proxy key lanes are a
/// real example: `api_keys` is a `Vec<String>` of SecretRefs, and leaving array
/// elements intact would disclose those refs in the support archive even
/// though the singular `api_key` is masked. A table below a sensitive key is
/// recursed by its own keys rather than masked wholesale.
fn redact_toml_at(path: &mut Vec<String>, v: &mut toml::Value, masked: bool) {
    match v {
        toml::Value::Table(t) => {
            for (k, val) in t.iter_mut() {
                path.push(k.clone());
                let sensitive = thegn_core::log_redact::is_sensitive_key(k);
                redact_toml_at(path, val, sensitive);
                path.pop();
            }
        }
        toml::Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                path.push(i.to_string());
                redact_toml_at(path, item, masked);
                path.pop();
            }
        }
        toml::Value::String(s) => {
            if masked || thegn_core::redact::is_sensitive_path(path) || is_env_value(path) {
                *v = toml::Value::String(thegn_core::log_redact::REDACTED.to_string());
            } else {
                *s = redact_url_secrets(s);
            }
        }
        _ if masked => *v = toml::Value::String(thegn_core::log_redact::REDACTED.to_string()),
        _ => {}
    }
}

/// A value directly inside an `env` map (`...env.NAME`): environment values are
/// routinely credentials whose names match no predicate (`DATABASE_URL`), so a
/// support archive keeps only the variable names.
fn is_env_value(path: &[String]) -> bool {
    // A bundle can itself be named `env` (`bundle.env.home`), so the key name
    // alone does not identify an environment map. Real env fields are nested
    // below their owning config entry (`bundle.<name>.env.<var>`, etc.).
    path.len() >= 4 && path[path.len() - 2] == "env"
}

/// Mask the userinfo (`user:pass@`) and the query/fragment of every URL in a
/// string: private ICS/CalDAV subscription URLs and DSNs carry credentials
/// there. Scheme, host and path are kept so the archive stays diagnosable.
fn redact_url_secrets(s: &str) -> String {
    const REDACTED: &str = thegn_core::log_redact::REDACTED;
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(scheme_end) = rest.find("://") {
        let authority_start = scheme_end + 3;
        let url_end = rest[authority_start..]
            .find(|c: char| c.is_whitespace() || "\"<>".contains(c))
            .map_or(rest.len(), |end| authority_start + end);
        let url_end = authority_start + first_url_len(&rest[authority_start..url_end]);
        let url = &rest[authority_start..url_end];
        out.push_str(&rest[..authority_start]);
        let (authority, tail) = url.split_at(url.find(['/', '?', '#']).unwrap_or(url.len()));
        match authority.rfind('@') {
            Some(at) => {
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        match tail.find(['?', '#']) {
            Some(q) if q + 1 < tail.len() => {
                out.push_str(&tail[..=q]);
                out.push_str(REDACTED);
            }
            _ => out.push_str(tail),
        }
        rest = &rest[url_end..];
    }
    out.push_str(rest);
    out
}

/// Length of the first URL in `run`, the text after a `scheme://` up to the
/// next delimiter. A comma-joined list or a proxy-prefixed URL puts a second
/// `scheme://` in what would otherwise be this URL's path, and that one's
/// userinfo would be copied verbatim: end this URL where the next scheme
/// starts, so the caller's next pass redacts it. A `://` after the query or
/// fragment marker stays inside the query, which is masked whole.
fn first_url_len(run: &str) -> usize {
    let path_end = run.find(['?', '#']).unwrap_or(run.len());
    let Some(nested) = run[..path_end].find("://") else {
        return run.len();
    };
    let scheme_len = run[..nested]
        .bytes()
        .rev()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
        .count();
    nested - scheme_len
}

/// Read the last `n` lines of a log file, running each through the text redactor
/// as a belt-and-braces pass (lines are already redacted at emit time). Missing
/// file ⇒ empty. A sink that is a symlink or not a regular file ⇒ empty too:
/// the log writers never write through a symlink, so one at a sink path is not
/// a log, and following it would archive whatever it points at. Only the
/// final `MAX_TAIL_READ_BYTES` are read, and invalid
/// UTF-8 (raw stderr capture can hold any bytes) is replaced rather than
/// dropping the whole tail.
fn redacted_tail(path: &std::path::Path, n: usize) -> String {
    use std::io::{Seek as _, SeekFrom};
    let Ok(mut file) = crate::platform::open_read_nofollow(path) else {
        return String::new();
    };
    let Ok(metadata) = file.metadata() else {
        return String::new();
    };
    if !metadata.file_type().is_file() {
        return String::new();
    }
    let len = metadata.len();
    let start = len.saturating_sub(MAX_TAIL_READ_BYTES);
    let starts_at_line_boundary = if start == 0 {
        true
    } else {
        let mut previous = [0u8; 1];
        if file.seek(SeekFrom::Start(start - 1)).is_err()
            || file.read_exact(&mut previous).is_err()
            || file.seek(SeekFrom::Start(start)).is_err()
        {
            return String::new();
        }
        previous[0] == b'\n'
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_TAIL_READ_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return String::new();
    }
    let content = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = content.lines().collect();
    if start > 0 && !starts_at_line_boundary && !lines.is_empty() {
        // The first line was cut mid-way by the byte window.
        lines.remove(0);
    }
    // Redact the bounded window with its PEM context before selecting the
    // final `n` lines: a BEGIN marker just outside the line limit must still
    // redact the key body it opens. The window may itself begin inside a PEM
    // body (byte truncation): a closing marker before any opening one means it
    // did, so redact through that first closing marker conservatively. Check
    // the whole byte window before selecting lines, and use the same whitespace
    // handling as the shared redactor.
    let window = lines.join("\n");
    let starts_inside_private_key = start > 0
        && window
            .lines()
            .map(str::trim)
            .find(|line| {
                (line.starts_with("-----BEGIN ") || line.starts_with("-----END "))
                    && line.ends_with(" PRIVATE KEY-----")
            })
            .is_some_and(|marker| marker.starts_with("-----END "));
    let redacted = if starts_inside_private_key {
        let guarded = format!("-----BEGIN PRIVATE KEY-----\n{window}");
        let redacted = thegn_core::log_redact::redact_text(&guarded);
        redacted
            .split_once('\n')
            .map(|(_, remainder)| remainder.to_string())
            .unwrap_or_default()
    } else {
        thegn_core::log_redact::redact_text(&window)
    };
    let redacted_lines: Vec<&str> = redacted.lines().collect();
    let tail_start = redacted_lines.len().saturating_sub(n);
    redacted_lines[tail_start..].join("\n")
}

/// Render the WARN ring captured by this bundle process. A bundle command is a
/// separate process from a host or daemon, so this must never imply that it is
/// a live cross-process snapshot.
fn current_process_ring_log(lines: &[String]) -> String {
    let mut out = String::from(
        "thegn current-process WARN ring\n================================\nThis is the ring from the current bundle process; it does not include a separate host or daemon process.\n",
    );
    if lines.is_empty() {
        out.push_str("(none)\n");
    } else {
        for line in lines {
            out.push_str(&thegn_core::log_redact::redact_text(line));
            out.push('\n');
        }
    }
    out
}

/// Sanitize a retained crash report before copying it into a bundle. Invalid
/// UTF-8 is replaced rather than copied verbatim: crash reports are text and
/// no report bytes should bypass the final redaction boundary.
fn redacted_report_text(bytes: &[u8]) -> String {
    thegn_core::log_redact::redact_text(&String::from_utf8_lossy(bytes))
}

/// Read a retained report only while it is still a regular file. The metadata
/// check closes the symlink inclusion boundary at the bundle read site too,
/// covering a report replaced between enumeration and reading.
fn read_retained_report_capped(path: &std::path::Path, limit: u64) -> std::io::Result<Vec<u8>> {
    // Bind the read to a non-following open. A metadata check followed by
    // `read(path)` still has a replacement race when the crash directory is
    // writable by another user after permission hardening failed.
    let file = crate::platform::open_read_nofollow(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "retained report is not a regular file",
        ));
    }
    if metadata.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("retained report is larger than {limit} bytes"),
        ));
    }
    let mut body = Vec::new();
    file.take(limit + 1).read_to_end(&mut body)?;
    if body.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("retained report is larger than {limit} bytes"),
        ));
    }
    Ok(body)
}

fn read_retained_report(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    read_retained_report_capped(path, MAX_RETAINED_REPORT_BYTES)
}

fn append_retained_report(
    tar: &mut TarBuilder,
    manifest: &mut String,
    report: &std::path::Path,
    add: &impl Fn(&mut TarBuilder, &mut String, &str, Vec<u8>),
) {
    let name = report
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "report.txt".into());
    match read_retained_report(report) {
        Ok(body) => {
            let body = redacted_report_text(&body);
            add(tar, manifest, &format!("crash/{name}"), body.into_bytes());
        }
        Err(e) => writeln!(manifest, "  crash/{name:<28} omitted: {e}")
            .expect("writing to String cannot fail"),
    }
}

/// Write the archive owner-only. Its sources (logs, crash reports) are
/// owner-only, so a umask-mode archive would widen who can read them. The
/// rooted publication never exposes a wider-mode file holding content.
fn write_private_archive(out: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = out.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bundle output path has no file name",
        )
    })?;
    thegn_core::fsperm::open_rooted_dir_for_publication(parent)?
        .publish_owner_only_file(name, bytes)
}

/// gzip `data` with flate2 (pure-Rust miniz_oxide backend).
fn gzip(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data)?;
    enc.finish()
}

/// A minimal ustar tar writer — enough for regular files with short names.
struct TarBuilder {
    out: Vec<u8>,
}

impl TarBuilder {
    fn new() -> Self {
        TarBuilder { out: Vec::new() }
    }

    /// Append one regular file entry (`name`, `data`).
    fn append(&mut self, name: &str, data: &[u8]) {
        let mut header = [0u8; 512];
        let nb = name.as_bytes();
        let nlen = nb.len().min(100);
        header[..nlen].copy_from_slice(&nb[..nlen]);
        // Owner-only: `tar -xp` (and root's default) restores this mode, and
        // the entries are tails of owner-only logs and crash reports.
        octal(&mut header[100..108], 0o600); // mode
        octal(&mut header[108..116], 0); // uid
        octal(&mut header[116..124], 0); // gid
        octal(&mut header[124..136], data.len() as u64); // size
        octal(&mut header[136..148], mtime()); // mtime
        header[156] = b'0'; // typeflag: regular file
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        // Checksum: sum every header byte with the chksum field taken as spaces.
        for b in &mut header[148..156] {
            *b = b' ';
        }
        let sum: u32 = header.iter().map(|&b| b as u32).sum();
        // 6 octal digits, a NUL, then a space (the traditional ustar form).
        let cs = format!("{sum:06o}");
        header[148..154].copy_from_slice(cs.as_bytes());
        header[154] = 0;
        header[155] = b' ';

        self.out.extend_from_slice(&header);
        self.out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        self.out.extend(std::iter::repeat_n(0u8, pad));
    }

    /// Finalize: two zero blocks terminate the archive.
    fn finish(mut self) -> Vec<u8> {
        self.out.extend(std::iter::repeat_n(0u8, 1024));
        self.out
    }
}

/// Write `val` as a NUL-terminated octal string right-justified in `field`.
fn octal(field: &mut [u8], val: u64) {
    let digits = field.len() - 1;
    let s = format!("{val:0digits$o}");
    let bytes = s.as_bytes();
    // If it overflows (won't for our sizes), keep the low digits.
    let take = bytes.len().min(digits);
    field[..take].copy_from_slice(&bytes[bytes.len() - take..]);
    field[digits] = 0;
}

fn mtime() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_entry_has_valid_header_and_padding() {
        let mut t = TarBuilder::new();
        t.append("hello.txt", b"hi");
        let bytes = t.finish();
        // header(512) + data padded to 512 + 2 zero blocks(1024) = 2048.
        assert_eq!(bytes.len(), 512 + 512 + 1024);
        // Name at offset 0.
        assert!(bytes[..9] == *b"hello.txt");
        // ustar magic.
        assert_eq!(&bytes[257..262], b"ustar");
        // Checksum field parses as octal and matches a recomputation.
        let stored = std::str::from_utf8(&bytes[148..154]).unwrap();
        let stored = u32::from_str_radix(stored.trim(), 8).unwrap();
        let mut hdr = [0u8; 512];
        hdr.copy_from_slice(&bytes[..512]);
        for b in &mut hdr[148..156] {
            *b = b' ';
        }
        let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
        assert_eq!(stored, sum);
    }

    #[test]
    fn tar_entries_are_owner_only() {
        let mut t = TarBuilder::new();
        t.append("logs/thegn.log", b"tail");
        let bytes = t.finish();
        assert_eq!(&bytes[100..108], b"0000600\0");
    }

    #[test]
    fn log_tail_does_not_follow_a_symlinked_sink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside.txt");
        std::fs::write(&target, b"must not enter a bundle\n").unwrap();
        let link = dir.path().join("thegn.log");
        if crate::platform::symlink_file(&target, &link).is_ok() {
            assert_eq!(redacted_tail(&link, 500), "");
        }
        // The directory itself is not a log either.
        assert_eq!(redacted_tail(dir.path(), 500), "");
        // A regular sink beside it is still read.
        let real = dir.path().join("thegn-daemon.log");
        std::fs::write(&real, b"daemon line\n").unwrap();
        assert_eq!(redacted_tail(&real, 500), "daemon line");
    }

    #[test]
    fn url_redaction_covers_a_second_url_in_the_same_run() {
        // A comma-joined list: the second URL's userinfo was copied verbatim.
        assert_eq!(
            redact_url_secrets(
                "https://a.example.test/x,https://bob:list-sentinel@b.example.test/y"
            ),
            "https://a.example.test/x,https://***redacted***@b.example.test/y"
        );
        // A proxy-prefixed URL: the inner URL sits in the outer one's path.
        assert_eq!(
            redact_url_secrets(
                "https://proxy.example.test/https://carol:nested-sentinel@origin.example.test/p?sig=q-sentinel"
            ),
            "https://proxy.example.test/https://***redacted***@origin.example.test/p?***redacted***"
        );
        // A URL inside a query stays inside the masked query.
        assert_eq!(
            redact_url_secrets(
                "https://h.example.test/cb?next=https://dave:query-sentinel@x.example.test/"
            ),
            "https://h.example.test/cb?***redacted***"
        );
        // Userinfo before a list separator is still masked.
        assert_eq!(
            redact_url_secrets("https://erin:first-sentinel@a.example.test,https://b.example.test"),
            "https://***redacted***@a.example.test,https://b.example.test"
        );
    }

    #[test]
    fn log_tail_survives_invalid_utf8_and_reads_only_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn-stderr.log");
        let mut body = b"early line\n\xff\xfe raw stderr byte\n".to_vec();
        body.extend_from_slice(b"--token tail-secret last line\n");
        std::fs::write(&path, &body).unwrap();
        let tail = redacted_tail(&path, 2);
        assert!(tail.contains("raw stderr byte"), "{tail:?}");
        assert!(tail.contains("last line"));
        assert!(!tail.contains("early line"));
        assert!(!tail.contains("tail-secret"));

        // A file larger than the read window still yields its newest lines
        // and drops the partial first line of the window.
        let big = dir.path().join("thegn.log");
        let mut body = vec![b'x'; MAX_TAIL_READ_BYTES as usize + 10];
        body.extend_from_slice(b"\nnewest\n");
        std::fs::write(&big, &body).unwrap();
        assert_eq!(redacted_tail(&big, 500), "newest");
    }

    #[test]
    fn log_tail_keeps_a_complete_line_at_the_byte_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boundary.log");
        let mut body = vec![b'x'; MAX_TAIL_READ_BYTES as usize - 1];
        body.push(b'\n');
        body.extend_from_slice(b"boundary-line\n");
        body.resize((MAX_TAIL_READ_BYTES * 2) as usize, b'x');
        std::fs::write(&path, body).unwrap();
        let tail = redacted_tail(&path, 500);
        assert!(tail.contains("boundary-line"), "{tail:?}");
    }

    #[test]
    fn log_tail_redacts_pem_when_the_byte_window_starts_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pem.log");
        let mut body = b"-----BEGIN PRIVATE KEY-----\n".to_vec();
        body.resize(MAX_TAIL_READ_BYTES as usize + 20, b'K');
        body.extend_from_slice(
            b"\nkey-body-sentinel-7f31\n-----END PRIVATE KEY-----\nafter-block-safe\n",
        );
        std::fs::write(&path, body).unwrap();
        let tail = redacted_tail(&path, 500);
        let key_body = "K".repeat(64);
        assert!(!tail.contains(key_body.as_str()));
        assert!(!tail.contains("key-body-sentinel-7f31"));
        assert!(tail.contains("after-block-safe"), "{tail:?}");
    }

    #[test]
    fn log_tail_redacts_pem_when_the_line_limit_drops_the_begin_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pem-lines.log");
        let mut body = String::from("-----BEGIN PRIVATE KEY-----\n");
        body.push_str("line-cutoff-sentinel-4a8c\n");
        body.push_str("-----END PRIVATE KEY-----\n");
        for _ in 0..497 {
            body.push_str("ordinary line\n");
        }
        body.push_str("after-cutoff-safe\n");
        std::fs::write(&path, body).unwrap();
        let tail = redacted_tail(&path, 500);
        assert!(!tail.contains("line-cutoff-sentinel-4a8c"), "{tail:?}");
        assert!(tail.contains("after-cutoff-safe"), "{tail:?}");
    }

    #[test]
    fn log_tail_redacts_pem_from_an_indented_byte_truncated_end_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pem-indented.log");
        let mut body = b"-----BEGIN PRIVATE KEY-----\n".to_vec();
        body.resize(MAX_TAIL_READ_BYTES as usize + 20, b'K');
        body.extend_from_slice(b"\nindented-key-body-sentinel-5d92\n");
        body.extend_from_slice(b"    -----END PRIVATE KEY-----\nindented-after-safe\n");
        std::fs::write(&path, body).unwrap();
        let tail = redacted_tail(&path, 500);
        assert!(
            !tail.contains("indented-key-body-sentinel-5d92"),
            "{tail:?}"
        );
        assert!(tail.contains("indented-after-safe"), "{tail:?}");
    }

    #[test]
    fn log_tail_redacts_indented_pem_when_the_byte_window_starts_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("indented-pem.log");
        let mut body = b"  -----BEGIN PRIVATE KEY-----\n".to_vec();
        body.resize(MAX_TAIL_READ_BYTES as usize + 20, b'K');
        body.extend_from_slice(
            b"\n  key-body-sentinel-4b8e\n  -----END PRIVATE KEY-----\n  after-block-safe\n",
        );
        std::fs::write(&path, body).unwrap();
        let tail = redacted_tail(&path, 500);
        assert!(!tail.contains("key-body-sentinel-4b8e"), "{tail:?}");
        assert!(tail.contains("after-block-safe"), "{tail:?}");
    }

    #[test]
    fn log_tail_redacts_pem_when_the_line_limit_starts_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pem-lines.log");
        let mut body = String::from(
            "-----BEGIN PRIVATE KEY-----\nkey-body-sentinel-9c4d\n-----END PRIVATE KEY-----\n",
        );
        for index in 0..498 {
            body.push_str(&format!("ordinary line {index}\n"));
        }
        std::fs::write(&path, body).unwrap();
        let tail = redacted_tail(&path, 500);
        assert!(!tail.contains("key-body-sentinel-9c4d"), "{tail:?}");
        assert!(!tail.contains("PRIVATE KEY"), "{tail:?}");
        assert!(tail.contains("ordinary line 0"), "{tail:?}");
        assert!(tail.contains("ordinary line 497"), "{tail:?}");
    }

    #[test]
    fn log_tail_does_not_follow_a_symlink_sink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside.log");
        let link = dir.path().join("thegn.log");
        std::fs::write(&target, b"outside-sentinel-2e7a\n").unwrap();
        if crate::platform::symlink_file(&target, &link).is_err() {
            return;
        }
        let tail = redacted_tail(&link, 500);
        assert!(!tail.contains("outside-sentinel-2e7a"), "{tail:?}");
    }

    #[test]
    fn archive_is_written_owner_only_and_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("bundle.tar.gz");
        std::fs::write(&out, b"old").unwrap();
        #[cfg(unix)]
        thegn_core::fsperm::set_mode_for_test(&out, 0o644).unwrap();
        write_private_archive(&out, b"new").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        if let Some(mode) = thegn_core::fsperm::mode_bits(&out).unwrap() {
            assert_eq!(mode & 0o777, 0o600, "bundle must be owner-only");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn archive_supports_long_destination_basenames() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join(format!("{}.tar.gz", "b".repeat(243)));
        if std::fs::write(&out, b"old").is_err() {
            return; // This filesystem cannot represent the destination name.
        }
        write_private_archive(&out, b"new").unwrap();
        assert_eq!(std::fs::read(out).unwrap(), b"new");
    }

    #[cfg(windows)]
    #[test]
    fn staged_archive_denies_readers_during_permission_hardening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stage.tmp");
        let staged = thegn_core::fsperm::create_owner_only_exclusive_unreadable(&path).unwrap();
        assert!(std::fs::File::open(&path).is_err());
        drop(staged);
        assert!(std::fs::File::open(&path).is_ok());
    }

    #[test]
    fn gzip_roundtrips_via_magic() {
        let gz = gzip(b"payload").unwrap();
        // gzip magic bytes.
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
    }

    #[test]
    fn redact_toml_masks_secret_scalars() {
        let mut v: toml::Value =
            toml::from_str("token = \"sk-secret\"\n[nested]\napi_key = \"k\"\nname = \"ok\"\n")
                .unwrap();
        redact_toml(&mut v);
        let s = toml::to_string(&v).unwrap();
        assert!(s.contains("***redacted***"));
        assert!(!s.contains("sk-secret"));
        assert!(!s.contains("\"k\""));
        assert!(s.contains("ok")); // non-secret survives
    }

    #[test]
    fn redact_toml_masks_sensitive_array_elements() {
        let mut v: toml::Value =
            toml::from_str("api_key = \"env:ONE\"\napi_keys = [\"env:TWO\", \"file:/three\"]\n")
                .unwrap();
        redact_toml(&mut v);
        let s = toml::to_string(&v).unwrap();
        assert_eq!(s.matches("***redacted***").count(), 3);
        assert!(!s.contains("env:ONE"));
        assert!(!s.contains("env:TWO"));
        assert!(!s.contains("file:/three"));
    }

    #[test]
    fn current_process_ring_entry_is_explicit_for_empty_and_non_empty_rings() {
        let empty = current_process_ring_log(&[]);
        assert!(empty.contains("current-process WARN ring"));
        assert!(empty.contains("(none)"));

        let non_empty = current_process_ring_log(&["WARN --token ring-secret safe".into()]);
        assert!(non_empty.contains("current-process WARN ring"));
        assert!(non_empty.contains("--token ***redacted*** safe"));
        assert!(!non_empty.contains("ring-secret"));
    }

    #[test]
    fn historical_crash_report_is_redacted_before_bundle_copy() {
        let old = concat!(
            "panic: --token old-secret\n",
            "TOKEN=older-secret safe\n",
            "Authorization: Bearer bearer-sentinel-4c1\n",
            "GET https://user:url-sentinel-8d2@build-host-1.example/path\n",
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
            "bundle-ssh-sentinel-6f3\n",
            "-----END OPENSSH PRIVATE KEY-----\n",
        )
        .as_bytes();
        let sanitized = redacted_report_text(old);
        assert!(!sanitized.contains("old-secret"));
        assert!(!sanitized.contains("older-secret"));
        assert!(!sanitized.contains("bearer-sentinel-4c1"));
        assert!(!sanitized.contains("url-sentinel-8d2"));
        assert!(!sanitized.contains("bundle-ssh-sentinel-6f3"));
        assert!(sanitized.contains("safe"));
    }

    #[test]
    fn retained_report_reader_refuses_a_report_over_the_cap() {
        let dir = std::env::temp_dir().join(format!(
            "tg-bundle-report-over-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("report.txt");
        std::fs::write(&path, b"123456789").unwrap();

        let error = read_retained_report_capped(&path, 8).expect_err("oversize report is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("larger than 8 bytes"));

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn retained_report_reader_accepts_a_report_at_the_cap() {
        let dir = std::env::temp_dir().join(format!(
            "tg-bundle-report-at-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("report.txt");
        std::fs::write(&path, b"12345678").unwrap();

        assert_eq!(read_retained_report_capped(&path, 8).unwrap(), b"12345678");

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn retained_report_over_the_cap_is_omitted_from_the_archive() {
        let dir = std::env::temp_dir().join(format!(
            "tg-bundle-report-archive-over-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("crash-1.txt");
        std::fs::write(&path, vec![0; MAX_RETAINED_REPORT_BYTES as usize + 1]).unwrap();
        let mut tar = TarBuilder::new();
        let mut manifest = String::new();
        let add = |tar: &mut TarBuilder, manifest: &mut String, name: &str, data: Vec<u8>| {
            writeln!(manifest, "  {name} {} bytes", data.len())
                .expect("writing to String cannot fail");
            tar.append(name, &data);
        };

        append_retained_report(&mut tar, &mut manifest, &path, &add);

        assert!(manifest.contains("omitted: "));
        assert!(manifest.contains("larger than"));
        assert_eq!(tar.finish().len(), 1024);
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn retained_report_read_failure_is_available_to_manifest() {
        let path = std::env::temp_dir().join(format!(
            "tg-missing-report-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut tar = TarBuilder::new();
        let mut manifest = String::new();
        let add = |tar: &mut TarBuilder, manifest: &mut String, name: &str, data: Vec<u8>| {
            writeln!(manifest, "  {name} {} bytes", data.len())
                .expect("writing to String cannot fail");
            tar.append(name, &data);
        };
        append_retained_report(&mut tar, &mut manifest, &path, &add);
        assert!(manifest.contains("crash/"));
        assert!(manifest.contains("omitted: "));
        assert_eq!(
            tar.finish().len(),
            1024,
            "an omitted report is not archived"
        );
    }

    #[test]
    fn retained_report_reader_does_not_follow_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "tg-bundle-report-link-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("outside");
        let link = dir.join("report.txt");
        std::fs::write(&target, b"must not enter a bundle").unwrap();
        let linked = crate::platform::symlink_file(&target, &link).is_ok();
        if !linked {
            let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
            return;
        }

        assert!(read_retained_report(&link).is_err());

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn bundle_config_masks_share_secrets() {
        let cfg = Config {
            share: thegn_core::config::ShareConfig {
                bore: thegn_core::config::BoreConfig {
                    secret: "tg-b84-bundle-bore-canary".into(),
                    ..Default::default()
                },
                frp: thegn_core::config::FrpConfig {
                    token: "tg-b84-bundle-frp-canary".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let out = redacted_config_toml(&cfg);

        assert!(!out.starts_with("# (config serialization failed"));
        assert!(!out.contains("tg-b84-bundle-bore-canary"));
        assert!(!out.contains("tg-b84-bundle-frp-canary"));
        let v: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(
            v["share"]["bore"]["secret"].as_str(),
            Some("***redacted***")
        );
        assert_eq!(v["share"]["frp"]["token"].as_str(), Some("***redacted***"));
    }

    #[test]
    fn redact_toml_masks_env_values_and_url_secrets_under_any_key() {
        let mut v: toml::Value = toml::from_str(concat!(
            "endpoint = \"https://alice:url-pass-sentinel@example.test/p?sig=url-query-sentinel#x\"\n",
            "plain = \"https://example.test/feed.ics\"\n",
            "note = \"see https://example.test/a and more\"\n",
            "[agents.claude.env]\n",
            "DATABASE_URL = \"postgres://u:env-pass-sentinel@db.example.test/app\"\n",
            "RUST_LOG = \"env-plain-sentinel\"\n",
        ))
        .unwrap();
        redact_toml(&mut v);
        let s = toml::to_string(&v).unwrap();
        for sentinel in [
            "url-pass-sentinel",
            "url-query-sentinel",
            "env-pass-sentinel",
            "env-plain-sentinel",
        ] {
            assert!(!s.contains(sentinel), "leaked {sentinel}: {s}");
        }
        assert_eq!(
            v["endpoint"].as_str(),
            Some("https://***redacted***@example.test/p?***redacted***")
        );
        // Values without credentials survive, and env keeps its names.
        assert_eq!(v["plain"].as_str(), Some("https://example.test/feed.ics"));
        assert_eq!(
            v["note"].as_str(),
            Some("see https://example.test/a and more")
        );
        assert_eq!(
            v["agents"]["claude"]["env"]["RUST_LOG"].as_str(),
            Some("***redacted***")
        );
    }

    #[test]
    fn model_proxy_url_with_apostrophe_masks_userinfo_and_query() {
        let cfg: Config = toml::from_str(concat!(
            "[[model_proxy.providers]]\n",
            "name = 'proxy'\n",
            "base_url = \"https://alice:pass'userinfo-sentinel@example.test/api?sig=query-sentinel\"\n",
        ))
        .unwrap();

        let redacted = redacted_config_toml(&cfg);
        assert!(!redacted.contains("userinfo-sentinel"));
        assert!(!redacted.contains("query-sentinel"));
        let value: toml::Value = toml::from_str(&redacted).unwrap();
        assert_eq!(
            value["model_proxy"]["providers"][0]["base_url"].as_str(),
            Some("https://***redacted***@example.test/api?***redacted***")
        );
    }

    #[test]
    fn named_bundle_env_does_not_mask_home_but_masks_environment_values() {
        let cfg: Config = toml::from_str(concat!(
            "[bundle.env]\n",
            "home = 'managed'\n",
            "[bundle.env.env]\n",
            "DATABASE_URL = 'postgres://u:bundle-env-sentinel@db.example.test/app'\n",
        ))
        .unwrap();

        let redacted = redacted_config_toml(&cfg);
        assert!(!redacted.contains("bundle-env-sentinel"));
        let value: toml::Value = toml::from_str(&redacted).unwrap();
        assert_eq!(value["bundle"]["env"]["home"].as_str(), Some("managed"));
        assert_eq!(
            value["bundle"]["env"]["env"]["DATABASE_URL"].as_str(),
            Some("***redacted***")
        );
    }

    /// THE-3652: the support archive published a private calendar feed URL
    /// (and the account's username, env and argv) because the TOML redactor
    /// ignored `redact::is_sensitive_path`; the archive was also world-readable.
    #[test]
    fn calendar_account_sentinels_never_enter_debug_bundle() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let account: thegn_core::config_calendar::CalendarAccount = toml::from_str(concat!(
            "name = \"work\"\n",
            "url = \"https://cal.example.test/private/feed.ics?sig=cal-url-sentinel-7a1\"\n",
            "username = \"cal-user-sentinel-3c2\"\n",
            "command = [\"khal-thegn\", \"--auth\", \"cal-argv-sentinel-9d4\"]\n",
            "[env]\n",
            "KHAL_HOME = \"cal-env-sentinel-5e8\"\n",
        ))
        .unwrap();
        let mut cfg = Config::default();
        cfg.calendar.accounts.push(account);

        let config = redacted_config_toml(&cfg);
        let v: toml::Value = toml::from_str(&config).unwrap();
        let acct = &v["calendar"]["accounts"][0];
        assert_eq!(acct["name"].as_str(), Some("work"));
        assert_eq!(acct["url"].as_str(), Some("***redacted***"));
        assert_eq!(acct["command"][0].as_str(), Some("khal-thegn"));

        let archive = dir.path().join("bundle.tar.gz");
        std::fs::write(&archive, b"previous archive").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        run(
            &cfg,
            BundleArgs {
                out: Some(archive.clone()),
            },
            dir.path().join("config.toml"),
            None,
        )
        .unwrap();

        if let Some(mode) = thegn_core::fsperm::mode_bits(&archive).unwrap() {
            assert_eq!(mode, 0o600, "bundle archive must be owner-only");
        }
        let compressed = std::fs::read(archive).unwrap();
        let mut decoder = flate2::read::GzDecoder::new(compressed.as_slice());
        let mut contents = Vec::new();
        decoder.read_to_end(&mut contents).unwrap();
        let bundle = String::from_utf8_lossy(&contents);
        assert!(bundle.contains("config.redacted.toml"));
        for sentinel in [
            "cal-url-sentinel-7a1",
            "cal-user-sentinel-3c2",
            "cal-argv-sentinel-9d4",
            "cal-env-sentinel-5e8",
        ] {
            assert!(!bundle.contains(sentinel), "bundle leaked {sentinel}");
        }
    }

    #[test]
    fn usage_credential_sentinel_never_enters_debug_bundle() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let sentinel = "usage-token-bundle-sentinel";
        let log_dir = state.root().join("fixture-logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let fixture_log = concat!(
            "DEBUG thegn::usage: usage account gathered ",
            "account=fixture reason=ConsentOff\n"
        );
        std::fs::write(log_dir.join("thegn.log"), fixture_log).unwrap();
        let home = dir.path().join("claude-home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            home.join(".credentials.json"),
            format!(r#"{{"claudeAiOauth":{{"accessToken":"{sentinel}"}}}}"#),
        )
        .unwrap();
        let archive = dir.path().join("bundle.tar.gz");
        let cfg = Config {
            log: thegn_core::config::LogConfig {
                dir: log_dir.display().to_string(),
                ..Default::default()
            },
            usage: thegn_core::config::UsageConfig {
                enabled: true,
                allow_network: true,
                accounts: vec![thegn_core::usage::UsageAccount {
                    name: "fixture".into(),
                    provider: "claude".into(),
                    dir: home.display().to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        run(
            &cfg,
            BundleArgs {
                out: Some(archive.clone()),
            },
            dir.path().join("config.toml"),
            None,
        )
        .unwrap();

        let compressed = std::fs::read(archive).unwrap();
        let mut decoder = flate2::read::GzDecoder::new(compressed.as_slice());
        let mut contents = Vec::new();
        decoder.read_to_end(&mut contents).unwrap();
        let bundle = String::from_utf8_lossy(&contents);
        assert!(bundle.contains("usage account gathered account=fixture"));
        assert!(!bundle.contains(sentinel));
    }
}
