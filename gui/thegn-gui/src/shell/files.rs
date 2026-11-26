//! The shell's small file I/O: where the window's session, settings and
//! geometry are written and read between runs.
//!
//! This is the shell boundary for the filesystem (a ratchet keeps `std::fs`
//! out of the rest of the client). Writes go through a sibling temp file and a
//! rename, so a crash mid-write leaves the previous document, never half of a
//! new one.

use std::io;
use std::path::Path;

/// Replace `path` with `contents`, creating its directory first.
pub(super) fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

/// `path`'s text, or empty when it cannot be read (a first run).
pub(super) fn read_or_empty(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_creates_the_directory_replaces_the_file_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("thegn-gui-files-{}", std::process::id()));
        let path = dir.join("nested").join("doc.json");
        write_atomic(&path, "one").unwrap();
        write_atomic(&path, "two").unwrap();
        assert_eq!(read_or_empty(&path), "two");
        assert!(!dir.join("nested").join("doc.json.tmp").exists());
        assert_eq!(read_or_empty(&dir.join("absent")), "");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
