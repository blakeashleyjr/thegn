//! Text golden assertions for rendered terminal surfaces.

use std::fs;
use std::path::Path;

use termwiz::surface::Surface;

/// Compare a rendered surface with a file under `testdata/frames/`.
///
/// Set `THEGN_BLESS=1` to create or update the golden file.
pub fn assert_frame(surface: &Surface, name: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/frames")
        .join(name);
    let bless = std::env::var("THEGN_BLESS").is_ok_and(|value| value == "1");
    if let Err(error) = check_frame(&path, &surface.screen_chars_to_string(), bless) {
        panic!("{error}");
    }
}

fn check_frame(path: &Path, rendered: &str, bless: bool) -> Result<(), String> {
    let rendered = normalize(rendered);
    if bless {
        let parent = path
            .parent()
            .ok_or_else(|| format!("frame path has no parent: {}", path.display()))?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("create frame directory {}: {error}", parent.display()))?;
        return fs::write(path, format!("{rendered}\n"))
            .map_err(|error| format!("write frame golden {}: {error}", path.display()));
    }

    let expected = fs::read_to_string(path).map_err(|error| {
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

fn normalize(text: &str) -> String {
    text.lines()
        .map(|line| line.trim_end_matches(' '))
        .collect::<Vec<_>>()
        .join("\n")
}

fn line_diff(expected: &str, rendered: &str) -> String {
    let expected: Vec<_> = expected.lines().collect();
    let rendered: Vec<_> = rendered.lines().collect();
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

    use super::{check_frame, Surface};

    fn blank_surface() -> Surface {
        Surface::new(4, 1)
    }

    #[test]
    fn frame_helper_passes_on_match() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path: PathBuf = dir.path().join("frame.txt");
        fs::write(&path, "\n").expect("write matching golden");

        assert!(check_frame(&path, &blank_surface().screen_chars_to_string(), false).is_ok());
    }

    #[test]
    fn frame_helper_reports_line_diff_on_mismatch() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("frame.txt");
        fs::write(&path, "expected line\n").expect("write mismatching golden");

        let error = check_frame(&path, "rendered line", false).expect_err("must mismatch");
        assert!(error.contains("-   1 | expected line"), "{error}");
        assert!(error.contains("+   1 | rendered line"), "{error}");
    }

    #[test]
    fn frame_helper_missing_golden_fails_with_bless_hint() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("missing.txt");

        let error = check_frame(&path, "rendered", false).expect_err("missing golden must fail");
        assert!(error.contains("THEGN_BLESS=1"), "{error}");
    }

    #[test]
    fn frame_helper_bless_writes_normalized_golden() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("nested/frame.txt");

        check_frame(&path, "rendered   ", true).expect("bless frame golden");

        assert_eq!(fs::read_to_string(path).expect("read blessed golden"), "rendered\n");
    }

    #[test]
    fn frame_helper_normalizes_trailing_spaces() {
        let dir = tempfile::tempdir().expect("temporary golden directory");
        let path = dir.path().join("frame.txt");
        fs::write(&path, "    \n").expect("write padded golden");

        assert!(check_frame(&path, &blank_surface().screen_chars_to_string(), false).is_ok());
    }
}
