use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};

pub struct Recorder {
    file: Box<dyn Write>,
    start: Instant,
    path: PathBuf,
}

#[allow(dead_code)]
impl Recorder {
    pub fn new(cols: usize, rows: usize) -> Result<Self> {
        let dir = std::env::var("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".to_string()))
                    .join(".local/state")
            })
            .join("thegn/recordings");

        Self::create_in(&dir, cols, rows)
    }

    fn create_in(dir: &std::path::Path, cols: usize, rows: usize) -> Result<Self> {
        std::fs::create_dir_all(dir).context("create recordings directory")?;
        let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let (path, file) = (0u32..)
            .find_map(|suffix| {
                let path = dir.join(format!("thegn_{timestamp}_{suffix}.cast"));
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(file) => Some(Ok((path, file))),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .context("recording filename space exhausted")??;

        let mut file = file;

        // Asciinema v2 header
        let header = serde_json::json!({
            "version": 2,
            "width": cols,
            "height": rows,
            "timestamp": chrono::Utc::now().timestamp(),
            "env": {
                "TERM": "thegn",
                "SHELL": std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
            }
        });

        writeln!(file, "{}", header)?;

        Ok(Self {
            file: Box::new(file),
            start: Instant::now(),
            path,
        })
    }

    pub fn write_frame(&mut self, data: &str) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }

        let elapsed = self.start.elapsed().as_secs_f64();
        let frame = serde_json::json!([elapsed, "o", data]);

        writeln!(self.file, "{}", frame)?;
        Ok(())
    }

    /// Flush the final event and return the completed cast path.
    pub fn finish(mut self) -> Result<PathBuf> {
        self.file.flush().context("flush cast file")?;
        Ok(self.path)
    }

    /// Close and remove a cast whose last event may have been only partly
    /// written. Such a file cannot be advertised as a playable recording.
    pub fn abort(self) -> Result<()> {
        let Self { file, path, .. } = self;
        drop(file);
        std::fs::remove_file(path).context("remove incomplete cast file")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Flush the final frame and return the playable cast path.
    pub fn finish(mut self) -> Result<PathBuf> {
        self.file.flush().context("flush cast file")?;
        Ok(self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::Recorder;
    use std::io::{self, Write};

    #[test]
    fn repeated_recordings_finalize_as_playable_casts() {
        let dir = tempfile::tempdir().expect("temporary recordings directory");
        let mut paths = Vec::new();
        for payload in ["first frame", "second frame"] {
            let mut recorder = Recorder::create_in(dir.path(), 80, 24).expect("start recorder");
            recorder.write_frame(payload).expect("write frame");
            paths.push(recorder.finish().expect("finalize recorder"));
        }

        assert_ne!(paths[0], paths[1], "each start creates a fresh cast");
        for (path, expected) in paths.iter().zip(["first frame", "second frame"]) {
            let contents = std::fs::read_to_string(path).expect("read finalized cast");
            let mut lines = contents.lines();
            let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            assert_eq!(header["version"], 2);
            assert_eq!(header["width"], 80);
            let frame: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            assert_eq!(frame[1], "o");
            assert_eq!(frame[2], expected);
            assert!(lines.next().is_none());
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("injected disk failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("injected flush failure"))
        }
    }

    #[test]
    fn frame_write_failure_is_returned_to_the_event_loop() {
        let mut recorder = Recorder {
            file: Box::new(FailingWriter),
            start: std::time::Instant::now(),
            path: "failed.cast".into(),
        };
        assert!(
            recorder
                .write_frame("frame")
                .unwrap_err()
                .to_string()
                .contains("injected disk failure")
        );
    }

    #[test]
    fn finalization_failure_is_returned_to_the_action() {
        let recorder = Recorder {
            file: Box::new(FailingWriter),
            start: std::time::Instant::now(),
            path: "failed.cast".into(),
        };
        assert!(
            recorder
                .finish()
                .unwrap_err()
                .to_string()
                .contains("flush cast file")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::Recorder;

    #[test]
    fn finalized_cast_is_playable_and_repeated_lifecycles_get_distinct_files() {
        let dir = tempfile::tempdir().expect("recordings dir");

        let mut first = Recorder::create_in(dir.path(), 80, 24).expect("first start");
        first
            .write_frame("\u{1b}[2Jhello\r\n")
            .expect("write first frame");
        let first_path = first.finish().expect("first finalize");

        let first_text = std::fs::read_to_string(&first_path).expect("read first cast");
        let mut lines = first_text.lines();
        let header: serde_json::Value =
            serde_json::from_str(lines.next().expect("cast header")).expect("valid header");
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 80);
        assert_eq!(header["height"], 24);
        let event: serde_json::Value =
            serde_json::from_str(lines.next().expect("output event")).expect("valid event");
        assert_eq!(event[1], "o");
        assert_eq!(event[2], "\u{1b}[2Jhello\r\n");
        assert!(lines.next().is_none(), "the cast contains no partial tail");

        let mut second = Recorder::create_in(dir.path(), 80, 24).expect("second start");
        second
            .write_frame("second\r\n")
            .expect("write second frame");
        let second_path = second.finish().expect("second finalize");

        assert_ne!(
            first_path, second_path,
            "a repeated start cannot truncate the first cast"
        );
        let second_text = std::fs::read_to_string(second_path).expect("read second cast");
        assert!(second_text.contains("second\\r\\n"));
        assert!(!second_text.contains("hello"));
    }

    #[test]
    fn start_failure_is_returned_to_the_action() {
        let dir = tempfile::tempdir().expect("parent dir");
        let not_a_directory = dir.path().join("file");
        std::fs::write(&not_a_directory, "occupied").expect("make a file");

        let error = match Recorder::create_in(&not_a_directory, 80, 24) {
            Ok(_) => panic!("start must fail"),
            Err(error) => error,
        };
        // The recordings directory is made first, so an occupied path fails
        // there, before any cast file is created.
        assert_eq!(error.to_string(), "create recordings directory");
    }
}
