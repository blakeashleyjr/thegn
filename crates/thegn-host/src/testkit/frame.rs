//! Text golden assertions for rendered terminal surfaces.

use std::fs;
use std::path::{Component, Path, PathBuf};

use termwiz::surface::Surface;

/// Compare a rendered surface with a file under `testdata/frames/`.
///
/// Set `THEGN_BLESS=1` to create or update the golden file.
pub fn assert_frame(surface: &Surface, name: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/frames");
    let bless = std::env::var("THEGN_BLESS").is_ok_and(|value| value == "1");
    if let Err(error) = check_frame(&root, name, &surface.screen_chars_to_string(), bless) {
        panic!("{error}");
    }
}

fn check_frame(root: &Path, name: &str, rendered: &str, bless: bool) -> Result<(), String> {
    let path = frame_path(root, name)?;
    let rendered = normalize(rendered);
    if bless {
        let parent = path
            .parent()
            .ok_or_else(|| format!("frame path has no parent: {}", path.display()))?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("create frame directory {}: {error}", parent.display()))?;
        let serialized = if rendered.is_empty() {
            String::new()
        } else {
            format!("{}\n", rendered.join("\n"))
        };
        return fs::write(&path, serialized)
            .map_err(|error| format!("write frame golden {}: {error}", path.display()));
    }

    let expected = fs::read_to_string(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!(
                "missing frame golden {}\nRun with THEGN_BLESS=1 to create it.",
                path.display()
            )
        } else {
            format!("read frame golden {}: {error}", path.display())
        }
    })?;
    let expected = normalize(&expected);
    if expected == rendered {
        Ok(())
    } else {
        Err(format!(
            "frame golden mismatch: {}\n{}",
            path.display(),
            line_diff(&expected, &rendered)
        ))
    }
}

fn frame_path(root: &Path, name: &str) -> Result<PathBuf, String> {
    let name = Path::new(name);
    if name.as_os_str().is_empty()
        || name
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("invalid frame golden name: {}", name.display()));
    }
    Ok(root.join(name))
}

fn normalize(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim_end_matches(' '))
        .map(str::to_owned)
        .collect()
}

fn line_diff(expected: &[String], rendered: &[String]) -> String {
    let mut diff = Vec::new();
    for index in 0..expected.len().max(rendered.len()) {
        match (expected.get(index), rendered.get(index)) {
            (Some(old), Some(new)) if old == new => {}
            (old, new) => {
                if let Some(old) = old {
                    diff.push(format!("-{:>4} | {old}", index + 1));
                }
                if let Some(new) = new {
                    diff.push(format!("+{:>4} | {new}", index + 1));
                }
            }
        }
    }
    diff.join("\n")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{Surface, check_frame};

    fn blank_surface() -> Surface {
        Surface::new(4, 1)
    }

    #[test]
    fn frame_helper_passes_on_match() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path: PathBuf = dir.path().join("frame.txt");
        fs::write(&path, "\n").expect("write matching golden");

        assert!(
            check_frame(
                dir.path(),
                "frame.txt",
                &blank_surface().screen_chars_to_string(),
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn frame_helper_reports_line_diff_on_mismatch() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("frame.txt");
        fs::write(&path, "expected line\n").expect("write mismatching golden");

        let error = check_frame(dir.path(), "frame.txt", "rendered line", false)
            .expect_err("must mismatch");
        assert!(error.contains("-   1 | expected line"), "{error}");
        assert!(error.contains("+   1 | rendered line"), "{error}");
    }

    #[test]
    fn frame_helper_missing_golden_fails_with_bless_hint() {
        let dir = tempfile::tempdir().expect("temporary golden directory");

        let error = check_frame(dir.path(), "missing.txt", "rendered", false)
            .expect_err("missing golden must fail");
        assert!(error.contains("THEGN_BLESS=1"), "{error}");
    }

    #[test]
    fn frame_helper_bless_writes_normalized_golden() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("nested/frame.txt");

        check_frame(dir.path(), "nested/frame.txt", "rendered   ", true)
            .expect("bless frame golden");

        assert_eq!(
            fs::read_to_string(path).expect("read blessed golden"),
            "rendered\n"
        );
    }

    #[test]
    fn frame_helper_bless_round_trips_zero_rows() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("empty.txt");

        check_frame(dir.path(), "empty.txt", "", true).expect("bless zero-row frame");

        assert_eq!(fs::read_to_string(&path).expect("read blessed golden"), "");
        assert!(check_frame(dir.path(), "empty.txt", "", false).is_ok());
    }

    #[test]
    fn frame_helper_normalizes_trailing_spaces() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("frame.txt");
        fs::write(&path, "top   \nbottom \n").expect("write padded golden");

        assert!(check_frame(dir.path(), "frame.txt", "top \nbottom     \n", false).is_ok());
    }

    #[test]
    fn frame_helper_reports_missing_blank_bottom_row() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("frame.txt");
        fs::write(&path, "top\n\n").expect("write golden with blank bottom row");

        let error = check_frame(dir.path(), "frame.txt", "top\n", false)
            .expect_err("missing blank row must mismatch");
        assert!(error.contains("-   2 | "), "{error}");
    }

    #[test]
    fn frame_helper_rejects_escaping_names() {
        let dir = tempfile::tempdir().expect("temporary golden directory");

        for name in ["", "../outside.txt", "/tmp/outside.txt"] {
            let error = check_frame(dir.path(), name, "rendered", true)
                .expect_err("invalid frame name must be rejected");
            assert!(error.contains("invalid frame golden name"), "{error}");
        }
    }
}
