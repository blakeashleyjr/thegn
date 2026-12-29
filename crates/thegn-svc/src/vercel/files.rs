//! The Vercel file API: `fs/write` takes gzipped ustar archives (built by
//! `thegn_core::vercel::ustar`) with one or more files, `fs/read` returns one file.
//!
//! Every call here resolves the session with [`Wake::Allow`]: file transfer is
//! reached only from explicit open/provision/pull paths (the generic
//! `upload_dir`/`download_dir` defaults ride `write`/`list_dir`/`read`), never
//! from chrome reads, the reaper or the fleet inventory.

use std::io::Write;

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::future::BoxFuture;
use thegn_core::vercel::ustar::{TarEntry, ustar};

use super::{VercelProvider, Wake};
use crate::provider::{FileEntry, ProviderFiles, ProviderHttpStatusError};

/// Body cap for one file read or write. Mirrors provider.rs's private
/// `FILE_TRANSFER_BODY_LIMIT` (the same bound every provider's file API uses).
pub(crate) const FILE_TRANSFER_BODY_LIMIT: usize = 256 * 1024 * 1024;

/// Regular-file mode for [`ProviderFiles::write`].
const MODE_FILE: u32 = 0o644;
/// Owner-only mode for [`ProviderFiles::write_private`].
const MODE_PRIVATE: u32 = 0o600;
/// Executable mode for [`ProviderFiles::write_exec`].
const MODE_EXEC: u32 = 0o755;

/// The fixed `list_dir` script. `$1` is the directory (passed as argv, never
/// interpolated). Prints hex-encoded `type\tsize\tname` records,
/// NUL-terminated; `type` is `d` (a real directory) or `f` (a regular file).
/// Framing sentinels make a tail-truncated stdout fail closed. Symlinks and
/// special files are skipped, so a download never follows a link out of tree.
/// A regular file whose size cannot be read fails the listing (exit 4) unless
/// it vanished in between: an unreadable file is never silently left out.
const LIST_DIR_SCRIPT: &str = r#"cd -- "$1" || exit 2
printf 'THEGN-LIST-BEGIN\n'
for f in * .[!.]* ..?*; do
  if [ -L "$f" ]; then continue; fi
  name_hex=$(printf '%s' "$f" | od -An -tx1 | tr -d ' \n') || exit 3
  if [ -d "$f" ]; then
    printf 'd\t0\t%s\0' "$name_hex"
  elif [ -f "$f" ]; then
    if ! s=$(wc -c < "$f" 2>/dev/null); then
      if [ -e "$f" ] || [ -L "$f" ]; then exit 4; fi
      continue
    fi
    printf 'f\t%s\t%s\0' "$s" "$name_hex"
  fi
done
printf 'THEGN-LIST-END\n'
"#;

const LIST_BEGIN: &str = "THEGN-LIST-BEGIN\n";
const LIST_END: &str = "THEGN-LIST-END\n";

/// Gzip `data` for the `fs/write` upload body.
pub(crate) fn gzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data)?;
    let packed = encoder.finish()?;
    Ok(packed)
}

/// The same rules as provider.rs's private `valid_remote_component`: a single
/// path component that cannot escape or alias its parent on any host.
pub(crate) fn valid_remote_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.chars().any(|ch| matches!(ch, '/' | '\\' | '\0'))
        && !name.chars().any(char::is_control)
        && !(name.len() >= 2
            && name.as_bytes()[0].is_ascii_alphabetic()
            && name.as_bytes()[1] == b':')
}

/// An absolute, NUL-free sandbox path (the precondition for every call that
/// hands `path` to the sandbox).
fn check_abs_path(path: &str) -> Result<()> {
    ensure!(
        path.starts_with('/'),
        "vercel: sandbox file path must be absolute"
    );
    ensure!(
        !path.contains('\0'),
        "vercel: sandbox file path contains NUL"
    );
    Ok(())
}

/// Split an absolute file path into `(parent dir, basename)`. The basename
/// must be a valid single component; `..` segments anywhere and a trailing
/// `/` (a directory-shaped path) are refused.
pub(crate) fn split_parent(path: &str) -> Result<(String, String)> {
    check_abs_path(path)?;
    ensure!(
        !path.ends_with('/'),
        "vercel: sandbox file path must not end in `/`"
    );
    ensure!(
        !path.split('/').any(|seg| seg == ".."),
        "vercel: sandbox file path must not contain `..`"
    );
    let (parent, base) = path
        .rsplit_once('/')
        .ok_or_else(|| anyhow!("vercel: sandbox file path has no parent"))?;
    ensure!(
        valid_remote_component(base),
        "vercel: sandbox file name is not a valid path component"
    );
    let parent = if parent.is_empty() { "/" } else { parent };
    Ok((parent.to_string(), base.to_string()))
}

/// The gzipped one-entry ustar `fs/write` takes: `base` with `mode`, to be
/// extracted with cwd = the parent dir.
pub(crate) fn single_file_targz(base: &str, data: &[u8], mode: u32) -> Result<Vec<u8>> {
    ensure!(
        data.len() <= FILE_TRANSFER_BODY_LIMIT,
        "vercel file write exceeded the {FILE_TRANSFER_BODY_LIMIT}-byte limit"
    );
    let tar = ustar(&[TarEntry {
        path: base,
        data,
        mode,
    }])
    .map_err(|e| anyhow!("vercel: build upload archive: {e}"))?;
    gzip(&tar)
}

/// Parse the ASCII, hex-encoded `LIST_DIR_SCRIPT` output. Both framing
/// sentinels are required because command stdout retains only its final bytes.
/// Invalid UTF-8, unsafe names, unknown types and malformed records fail the
/// whole listing (the provider.rs download walk contract never silently skips).
pub(crate) fn parse_list_output(out: &str) -> Result<Vec<FileEntry>> {
    let framed = out
        .strip_prefix(LIST_BEGIN)
        .and_then(|body| body.strip_suffix(LIST_END))
        .ok_or_else(|| anyhow!("vercel: incomplete directory listing"))?;
    let mut entries = Vec::new();
    for record in framed.split('\0') {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\t');
        let (Some(kind), Some(size), Some(name_hex)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("vercel: malformed directory listing record");
        };
        let name_bytes = decode_hex(name_hex)?;
        let name = String::from_utf8(name_bytes)
            .map_err(|_| anyhow!("vercel: a sandbox file name is not valid UTF-8"))?;
        ensure!(
            valid_remote_component(&name),
            "provider returned an unsafe path component"
        );
        let is_dir = match kind {
            "d" => true,
            "f" => false,
            _ => bail!("vercel: unknown directory entry type"),
        };
        let size = size
            .trim()
            .parse::<u64>()
            .map_err(|_| anyhow!("vercel: malformed directory entry size"))?;
        entries.push(FileEntry { name, is_dir, size });
    }
    Ok(entries)
}

fn decode_hex(hex: &str) -> Result<Vec<u8>> {
    ensure!(
        hex.len().is_multiple_of(2),
        "vercel: malformed directory entry name"
    );
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |byte: u8| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            };
            let high =
                digit(pair[0]).ok_or_else(|| anyhow!("vercel: malformed directory entry name"))?;
            let low =
                digit(pair[1]).ok_or_else(|| anyhow!("vercel: malformed directory entry name"))?;
            Ok((high << 4) | low)
        })
        .collect()
}

impl VercelProvider {
    /// Upload one file with `mode`, creating its parent only after a typed
    /// missing-directory response.
    async fn write_mode(&self, id: &str, path: &str, data: &[u8], mode: u32) -> Result<()> {
        let (parent, base) = split_parent(path)?;
        let targz = single_file_targz(&base, data, mode)?;
        self.upload_targz(id, &parent, targz).await
    }

    async fn upload_targz(&self, id: &str, parent: &str, targz: Vec<u8>) -> Result<()> {
        let session = self.session_for(id, Wake::Allow).await?;
        match self
            .api()
            .fs_write_targz(&session, parent, targz.clone())
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if Self::is_session_stopped(&error) => {
                self.forget_session(id);
                let session = self.session_for(id, Wake::Allow).await?;
                self.api().fs_write_targz(&session, parent, targz).await
            }
            Err(first)
                if first
                    .downcast_ref::<super::client::FsDirMissing>()
                    .is_none() =>
            {
                Err(first)
            }
            Err(first) => {
                let argv = ["mkdir", "-p", "--", parent].map(String::from);
                let (code, _) = self
                    .run_exec(id, &argv, None, &[], Wake::Allow)
                    .await
                    .context("vercel: create upload parent dir")?;
                if code != 0 {
                    return Err(first.context("vercel: upload parent dir is not creatable"));
                }
                let session = self.session_for(id, Wake::Allow).await?;
                match self
                    .api()
                    .fs_write_targz(&session, parent, targz.clone())
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(error) if Self::is_session_stopped(&error) => {
                        self.forget_session(id);
                        let session = self.session_for(id, Wake::Allow).await?;
                        self.api().fs_write_targz(&session, parent, targz).await
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// Upload a multi-file tree archive into an absolute sandbox directory.
    pub(crate) async fn write_tree(
        &self,
        id: &str,
        dir: &str,
        entries: &[TarEntry<'_>],
    ) -> Result<()> {
        check_abs_path(dir)?;
        let tar = ustar(entries).map_err(|e| anyhow!("vercel: build upload archive: {e}"))?;
        let targz = gzip(&tar)?;
        ensure!(
            targz.len() <= FILE_TRANSFER_BODY_LIMIT,
            "vercel file write exceeded the {FILE_TRANSFER_BODY_LIMIT}-byte limit"
        );
        self.upload_targz(id, dir, targz).await
    }
}

/// Whether `path` fits in a ustar archive entry.
pub(crate) fn fits_tar(path: &str) -> bool {
    ustar(&[TarEntry {
        path,
        data: b"",
        mode: 0,
    }])
    .is_ok()
}

impl VercelProvider {
    /// Read a sandbox file through the fs API, refusing it past `cap` bytes
    /// (the body streams and the read stops at the cap).
    async fn read_capped(&self, id: &str, path: &str, cap: usize) -> Result<Vec<u8>> {
        check_abs_path(path)?;
        let session = self.session_for(id, Wake::Allow).await?;
        let data = match self.api().fs_read(&session, path, cap).await {
            Ok(data) => data,
            Err(error) if Self::is_session_stopped(&error) => {
                self.forget_session(id);
                let session = self.session_for(id, Wake::Allow).await?;
                self.api().fs_read(&session, path, cap).await?
            }
            Err(error) => return Err(error),
        };
        data.ok_or_else(|| {
            ProviderHttpStatusError::new(
                "vercel: sandbox file not found".to_owned(),
                reqwest::StatusCode::NOT_FOUND,
            )
            .into()
        })
    }
}

impl ProviderFiles for VercelProvider {
    fn read<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { self.read_capped(id, path, FILE_TRANSFER_BODY_LIMIT).await })
    }

    fn read_limited<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            self.read_capped(id, path, max.min(FILE_TRANSFER_BODY_LIMIT))
                .await
        })
    }

    fn write<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.write_mode(id, path, data, MODE_FILE).await })
    }

    fn write_exec<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.write_mode(id, path, data, MODE_EXEC).await })
    }

    fn write_private<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.write_mode(id, path, data, MODE_PRIVATE).await })
    }

    fn list_dir<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<Vec<FileEntry>>> {
        Box::pin(async move {
            check_abs_path(path)?;
            let argv = ["/bin/sh", "-c", LIST_DIR_SCRIPT, "sh", path].map(String::from);
            let (code, out) = self.run_exec(id, &argv, None, &[], Wake::Allow).await?;
            ensure!(
                code == 0,
                "vercel: list sandbox directory failed (exit {code})"
            );
            parse_list_output(&out)
        })
    }

    fn delete<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            check_abs_path(path)?;
            let argv = ["rm", "-f", "--", path].map(String::from);
            let (code, _) = self.run_exec(id, &argv, None, &[], Wake::Allow).await?;
            ensure!(
                code == 0,
                "vercel: delete sandbox file failed (exit {code})"
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn gzip_round_trips() {
        let packed = super::gzip(b"hello vercel").expect("gzip");
        let mut out = String::new();
        flate2::read::GzDecoder::new(packed.as_slice())
            .read_to_string(&mut out)
            .expect("gunzip");
        assert_eq!(out, "hello vercel");
    }

    /// Parse a NUL-terminated octal ustar header field.
    fn octal(field: &[u8]) -> u64 {
        let text: String = field
            .iter()
            .take_while(|b| **b != 0 && **b != b' ')
            .map(|b| *b as char)
            .collect();
        u64::from_str_radix(text.trim(), 8).expect("octal field")
    }

    fn decode_single(targz: &[u8]) -> (String, u32, Vec<u8>) {
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(targz)
            .read_to_end(&mut tar)
            .expect("gunzip");
        assert!(
            tar.len() >= 512 && tar.len() % 512 == 0,
            "ustar is 512-blocked"
        );
        let header = &tar[..512];
        assert_eq!(&header[257..262], b"ustar", "ustar magic");
        let name: String = header[..100]
            .iter()
            .take_while(|b| **b != 0)
            .map(|b| *b as char)
            .collect();
        let mode = octal(&header[100..108]) as u32;
        let size = octal(&header[124..136]) as usize;
        assert_eq!(header[156], b'0', "regular file typeflag");
        let data = tar[512..512 + size].to_vec();
        (name, mode, data)
    }

    #[test]
    fn write_archive_has_the_basename_and_file_mode() {
        let (parent, base) = split_parent("/vercel/repo/notes.txt").expect("split");
        assert_eq!(parent, "/vercel/repo");
        assert_eq!(base, "notes.txt");
        let targz = single_file_targz(&base, b"hello", MODE_FILE).expect("targz");
        let (name, mode, data) = decode_single(&targz);
        assert_eq!(name, "notes.txt");
        assert_eq!(mode & 0o7777, 0o644);
        assert_eq!(data, b"hello");
    }

    #[test]
    fn write_exec_archive_has_the_exec_mode() {
        let targz = single_file_targz("run.sh", b"#!/bin/sh\n", MODE_EXEC).expect("targz");
        let (name, mode, data) = decode_single(&targz);
        assert_eq!(name, "run.sh");
        assert_eq!(mode & 0o7777, 0o755);
        assert_eq!(data, b"#!/bin/sh\n");
    }

    #[test]
    fn write_private_archive_has_owner_only_mode() {
        let targz =
            single_file_targz("settings.toml", b"token = 'secret'\n", MODE_PRIVATE).expect("targz");
        let (name, mode, data) = decode_single(&targz);
        assert_eq!(name, "settings.toml");
        assert_eq!(mode & 0o7777, 0o600);
        assert_eq!(data, b"token = 'secret'\n");
    }

    #[test]
    fn split_parent_refuses_relative_dotdot_nul_and_root() {
        assert_eq!(
            split_parent("/top.txt").expect("root child"),
            ("/".to_string(), "top.txt".to_string())
        );
        for bad in [
            "rel/x", "/a/../b", "/a/..", "/a/b\0c", "/", "", "/a/b/", "/a//",
        ] {
            assert!(split_parent(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn list_output_parses_files_and_dirs() {
        let out = concat!(
            "THEGN-LIST-BEGIN\n",
            "d\t0\t737263\0",
            "f\t12\t524541444d452e6d64\0",
            "f\t   7\t2e656e762e6578616d706c65\0",
            "THEGN-LIST-END\n"
        );
        let entries = parse_list_output(out).expect("parse");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "src");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].name, "README.md");
        assert_eq!(entries[1].size, 12);
        assert!(!entries[1].is_dir);
        assert_eq!(entries[2].size, 7);
        assert!(
            parse_list_output("THEGN-LIST-BEGIN\nTHEGN-LIST-END\n")
                .expect("empty")
                .is_empty()
        );
    }

    #[test]
    fn list_output_rejects_unsafe_names() {
        for out in [
            "THEGN-LIST-BEGIN\nf\t1\t2e2e2f657363617065\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\t2e2e\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nd\t0\t2e\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\t612f62\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\t615c62\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\t6261640a6e616d65\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\t433a6576696c\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nx\t1\t6f6b\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\tnope\t6f6b\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\tzz\0THEGN-LIST-END\n",
            "THEGN-LIST-BEGIN\nf\t1\t626164ff6e616d65\0THEGN-LIST-END\n",
        ] {
            assert!(parse_list_output(out).is_err(), "accepted {out:?}");
        }
    }

    #[test]
    fn list_output_preserves_literal_replacement_character() {
        let entries =
            parse_list_output("THEGN-LIST-BEGIN\nf\t1\t626164efbfbd6e616d65\0THEGN-LIST-END\n")
                .expect("literal replacement character is valid UTF-8");
        assert_eq!(entries[0].name, "bad�name");
    }

    /// Run `LIST_DIR_SCRIPT` on the host `/bin/sh` against `dir`, with
    /// `prelude` (shell function overrides) defined first.
    fn run_list_script(dir: &std::path::Path, prelude: &str) -> (Option<i32>, String) {
        let script = format!("{prelude}\n{LIST_DIR_SCRIPT}");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .arg("sh")
            .arg(dir)
            .output()
            .expect("run /bin/sh");
        (
            out.status.code(),
            String::from_utf8(out.stdout).expect("ascii"),
        )
    }

    #[test]
    fn list_script_lists_files_dirs_and_hidden_entries() {
        if !cfg!(unix) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"abc").unwrap();
        std::fs::write(dir.path().join(".hidden"), b"12345").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let (code, out) = run_list_script(dir.path(), "");
        assert_eq!(code, Some(0), "{out:?}");
        let mut entries = parse_list_output(&out).expect("parse");
        entries.sort_by(|l, r| l.name.cmp(&r.name));
        let got: Vec<(&str, bool, u64)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.is_dir, e.size))
            .collect();
        assert_eq!(
            got,
            [(".hidden", false, 5), ("a.txt", false, 3), ("sub", true, 0)]
        );
    }

    #[test]
    fn list_script_fails_on_an_unreadable_file_but_skips_a_vanished_one() {
        if !cfg!(unix) {
            return;
        }
        // A `wc` that cannot read its input, as for a file the sandbox user
        // may not open (a test running as root cannot make one with chmod).
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret"), b"abc").unwrap();
        let (code, out) = run_list_script(dir.path(), "wc() { return 1; }");
        assert_eq!(
            code,
            Some(4),
            "an unreadable file must fail the listing, not vanish from it: {out:?}"
        );
        assert!(parse_list_output(&out).is_err());

        // A file deleted between the type test and the size read is skipped.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gone"), b"abc").unwrap();
        std::fs::write(dir.path().join("kept"), b"12").unwrap();
        let (code, out) = run_list_script(
            dir.path(),
            "wc() { if [ -e gone ]; then rm -f -- gone; return 1; fi; command wc \"$@\"; }",
        );
        assert_eq!(code, Some(0), "{out:?}");
        let entries = parse_list_output(&out).expect("parse");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["kept"]);
    }

    #[test]
    fn list_output_rejects_missing_framing_after_tail_truncation() {
        let suffix = "f\t1\t6c617465722d66696c65\0THEGN-LIST-END\n";
        assert!(parse_list_output(suffix).is_err());
        assert!(parse_list_output("THEGN-LIST-BEGIN\nf\t1\t6c617465722d66696c65\0").is_err());
    }
}
