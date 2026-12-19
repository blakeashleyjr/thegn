//! Desktop-local asciicast recording for the composed GUI state.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
#[cfg(test)]
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::app::App;
use crate::view::View;
use thegn_gfx::Scene;

const MAX_WIDTH: usize = 1000;
const MAX_HEIGHT: usize = 500;

pub(crate) struct Recorder {
    file: BufWriter<File>,
    started: Instant,
    path: PathBuf,
    width: usize,
    height: usize,
    frames: usize,
}

impl Recorder {
    pub(crate) fn start(app: &App) -> Result<(Self, PathBuf), String> {
        let dir = recording_dir()?;
        let (rows, cols) = app.fit(app.layout().window);
        let recorder = Self::new_in(&dir, cols as usize, rows as usize)?;
        let path = recorder.path.clone();
        Ok((recorder, path))
    }

    fn new_in(dir: &Path, width: usize, height: usize) -> Result<Self, String> {
        let width = width.clamp(1, MAX_WIDTH);
        let height = height.clamp(1, MAX_HEIGHT);
        create_private_dir_all(dir).map_err(|e| {
            format!(
                "could not create recordings directory {}: {e}",
                dir.display()
            )
        })?;
        let (file, path) = create_cast(dir)?;
        let mut recorder = Self {
            file: BufWriter::new(file),
            started: Instant::now(),
            path,
            width,
            height,
            frames: 0,
        };
        let header = serde_json::json!({
            "version": 2,
            "width": width,
            "height": height,
            "timestamp": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            "env": { "TERM": "thegn-gui" }
        });
        if let Err(error) = writeln!(recorder.file, "{header}").and_then(|()| recorder.file.flush())
        {
            let path = recorder.path.clone();
            drop(recorder);
            let cleanup = fs::remove_file(&path);
            let suffix = cleanup
                .err()
                .map(|e| format!("; partial cast remains at {}: {e}", path.display()))
                .unwrap_or_default();
            return Err(format!(
                "could not write GUI recording header: {error}{suffix}"
            ));
        }
        Ok(recorder)
    }

    pub(crate) fn write_frame(
        &mut self,
        app: &App,
        view: &View,
        scene: &Scene,
    ) -> std::io::Result<()> {
        let (rows, cols) = app.fit(app.layout().window);
        let (width, height) = (
            (cols as usize).clamp(1, MAX_WIDTH),
            (rows as usize).clamp(1, MAX_HEIGHT),
        );
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.write_resize(width, height)?;
        }
        let screen = view.recording_frame(app, scene, self.width, self.height);
        self.frames += 1;
        self.write_event(&screen)
    }

    fn write_event(&mut self, screen: &str) -> std::io::Result<()> {
        let event = serde_json::json!([
            self.started.elapsed().as_secs_f64(),
            "o",
            format!("\u{1b}[2J\u{1b}[H{screen}")
        ]);
        writeln!(self.file, "{event}")
    }

    fn write_resize(&mut self, width: usize, height: usize) -> std::io::Result<()> {
        let event = serde_json::json!([
            self.started.elapsed().as_secs_f64(),
            "r",
            format!("{width}x{height}")
        ]);
        writeln!(self.file, "{event}")
    }

    pub(crate) fn finish(mut self) -> Result<PathBuf, (PathBuf, std::io::Error)> {
        self.file.flush().map_err(|e| (self.path.clone(), e))?;
        Ok(self.path)
    }

    pub(crate) fn abort(self) -> Result<(), (PathBuf, std::io::Error)> {
        let path = self.path.clone();
        drop(self);
        fs::remove_file(&path).map_err(|e| (path, e))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn has_frames(&self) -> bool {
        self.frames > 0
    }
}

/// The newest GUI recording in `dir`: its file name and its text. Only the
/// tests read recordings back now; the app exports the selected pane history.
/// The recorder names files `gui_<nanoseconds>_<n>.cast`, so the greatest name is the
/// newest. Nothing here follows a symlink or reads more than
/// [`MAX_CAST_BYTES`](crate::surfaces::replay::MAX_CAST_BYTES).
#[cfg(test)]
fn read_latest_in(dir: &Path) -> Result<(String, String), String> {
    let nothing = || crate::surfaces::replay::NOTHING_RECORDED.to_string();
    let entries = fs::read_dir(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => nothing(),
        _ => format!(
            "Replay: could not read the recordings directory {}: {e}",
            dir.display()
        ),
    })?;
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("gui_") && name.ends_with(".cast"))
        .collect();
    names.sort();
    let name = names.pop().ok_or_else(nothing)?;
    let path = dir.join(&name);
    // Open once and judge and read that handle, so nothing can be swapped in
    // between the check and the read: the path must name the very file that
    // was opened (a symlink at the path does not), it must be a regular file,
    // and no more than the cap is read from it.
    let mut file = File::open(&path).map_err(|e| format!("Replay: could not read {name}: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Replay: could not read {name}: {e}"))?;
    let at_path =
        fs::symlink_metadata(&path).map_err(|e| format!("Replay: could not read {name}: {e}"))?;
    if !meta.is_file() || !at_path.is_file() || !same_file(&meta, &at_path) {
        return Err(format!("Replay: {name} is not a regular file"));
    }
    if meta.len() > crate::surfaces::replay::MAX_CAST_BYTES as u64 {
        return Err(format!("Replay: {name} is too large to replay"));
    }
    let mut text = String::new();
    (&mut file)
        .take(crate::surfaces::replay::MAX_CAST_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("Replay: could not read {name}: {e}"))?;
    if text.len() > crate::surfaces::replay::MAX_CAST_BYTES {
        return Err(format!("Replay: {name} is too large to replay"));
    }
    Ok((name, text))
}

/// Whether two metadata describe the same file (device and inode on unix).
#[cfg(test)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}

/// Write an exported cast beside the recordings, owner-only and atomically
/// (the sanctioned writer in `shell::files`), under a name that cannot clash
/// with a recording (`export_<nanoseconds>.cast`). The path written.
pub(crate) fn write_export(text: &str) -> Result<PathBuf, String> {
    let dir = recording_dir()?;
    write_export_in(&dir, text)
}

pub(super) fn write_export_in(dir: &Path, text: &str) -> Result<PathBuf, String> {
    create_private_dir_all(dir)
        .map_err(|e| format!("Export failed: could not create {}: {e}", dir.display()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = dir.join(format!("export_{nanos}.cast"));
    super::files::write_private_atomic(&path, text).map_err(|e| format!("Export failed: {e}"))?;
    Ok(path)
}

fn recording_dir() -> Result<PathBuf, String> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .ok_or_else(|| "could not find a state directory for GUI recordings".to_string())?;
    Ok(state.join("thegn/recordings"))
}

fn create_cast(dir: &Path) -> Result<(File, PathBuf), String> {
    for attempt in 0..32u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = dir.join(format!("gui_{nanos}_{attempt}.cast"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "could not create GUI cast in {}: {e}",
                    dir.display()
                ));
            }
        }
    }
    Err(format!(
        "could not create a unique GUI cast in {}",
        dir.display()
    ))
}

fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::Recorder;

    fn temp_dir() -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("thegn-gui-recorder-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn recorder_writes_playable_casts_without_truncating_prior_starts() {
        let dir = temp_dir();
        let mut first = Recorder::new_in(&dir, 4, 3).expect("first cast");
        first
            .write_event("first composition\r\n")
            .expect("first frame");
        let first_path = first.finish().expect("first finalize");
        let first_bytes = std::fs::read(&first_path).expect("read first cast");

        let mut second = Recorder::new_in(&dir, 4, 3).expect("second cast");
        second
            .write_event("second composition\r\n")
            .expect("second frame");
        let second_path = second.finish().expect("second finalize");

        assert_ne!(first_path, second_path);
        assert_eq!(
            std::fs::read(&first_path).expect("first cast remains"),
            first_bytes
        );
        let text = String::from_utf8(first_bytes).expect("cast is utf8");
        let mut lines = text.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 4);
        assert_eq!(header["height"], 3);
        let frame: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(frame[1], "o");
        assert_eq!(frame[2], "\u{1b}[2J\u{1b}[Hfirst composition\r\n");
        assert!(lines.next().is_none());

        std::fs::remove_dir_all(dir).expect("remove fixture");
    }

    #[test]
    fn frame_is_bounded_to_its_presented_rows_and_preserves_graphemes() {
        let mut canvas = vec![vec![" ".to_string(); 8]; 2];
        for (row, value) in [(0, "top"), (1, "bottom")] {
            for (col, ch) in value.chars().enumerate() {
                canvas[row][col] = ch.to_string();
            }
        }
        canvas[0][4] = "e\u{301}".to_string();
        let screen = canvas
            .into_iter()
            .map(|row| row.into_iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\r\n");
        let dir = temp_dir();
        let mut recorder = Recorder::new_in(&dir, 8, 2).expect("create cast");
        recorder.write_event(&screen).expect("frame");
        let path = recorder.finish().expect("finalize");
        let text = std::fs::read_to_string(&path).expect("read cast");
        let lines = text.lines().collect::<Vec<_>>();
        let frame: serde_json::Value = serde_json::from_str(lines[1]).expect("frame json");
        let playback = frame[2].as_str().expect("output");
        assert!(playback.contains("top e\u{301}   "));
        assert!(playback.contains("bottom  "));
        assert!(playback.contains("e\u{301}"));
        assert_eq!(playback.matches("\r\n").count(), 1);
        std::fs::remove_file(path).expect("remove cast");
        std::fs::remove_dir(dir).expect("remove fixture");
    }

    #[test]
    fn recorder_start_reports_a_directory_creation_failure() {
        let path = temp_dir();
        std::fs::write(&path, "not a directory").expect("blocker file");
        let error = match Recorder::new_in(&path, 120, 48) {
            Ok(_) => panic!("file cannot be a directory"),
            Err(error) => error,
        };
        assert!(error.contains("could not create recordings directory"));
        std::fs::remove_file(path).expect("remove blocker");
    }

    #[test]
    fn resize_event_uses_the_playable_asciicast_v2_shape() {
        let dir = temp_dir();
        let mut recorder = Recorder::new_in(&dir, 8, 4).expect("create cast");
        recorder.write_resize(100, 40).expect("resize event");
        recorder.write_event("resized frame\r\n").expect("frame");
        let path = recorder.finish().expect("finalize");
        let lines = std::fs::read_to_string(&path)
            .expect("read cast")
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let resize: serde_json::Value = serde_json::from_str(&lines[1]).expect("resize json");
        assert_eq!(resize.as_array().unwrap().len(), 3);
        assert_eq!(resize[1], "r");
        assert_eq!(resize[2], "100x40");
        let output: serde_json::Value = serde_json::from_str(&lines[2]).expect("output json");
        assert_eq!(output[1], "o");
        assert!(output[2].as_str().unwrap().contains("resized frame"));
        std::fs::remove_file(path).expect("remove cast");
        std::fs::remove_dir(dir).expect("remove fixture");
    }

    #[test]
    fn replay_reads_the_newest_recording_and_says_when_there_is_none() {
        let dir = temp_dir();
        assert_eq!(
            super::read_latest_in(&dir).unwrap_err(),
            crate::surfaces::replay::NOTHING_RECORDED,
            "a directory that does not exist yet is just no recording"
        );
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            super::read_latest_in(&dir).unwrap_err(),
            crate::surfaces::replay::NOTHING_RECORDED
        );
        std::fs::write(dir.join("gui_100_0.cast"), "older").unwrap();
        std::fs::write(dir.join("gui_200_0.cast"), "newer").unwrap();
        std::fs::write(dir.join("export_300.cast"), "an export is not a recording").unwrap();
        std::fs::write(dir.join("notes.txt"), "not a cast").unwrap();
        let (name, text) = super::read_latest_in(&dir).unwrap();
        assert_eq!((name.as_str(), text.as_str()), ("gui_200_0.cast", "newer"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replay_never_follows_a_symlink_named_like_a_recording() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("secret.txt");
        std::fs::write(&victim, "private").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("gui_900_0.cast")).unwrap();
        let error = super::read_latest_in(&dir).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
