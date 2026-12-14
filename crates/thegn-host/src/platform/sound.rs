//! Platform sound-player seam.
//!
//! Player names, platform conditionals, and provider-specific argv belong here.
//! The notification runtime only sees an object-safe synchronous provider and
//! an immutable capability/probe report.

use std::path::Path;

use thegn_core::seam::{Availability, ProbeReport};

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SoundCaps {
    pub(crate) formats: Vec<&'static str>,
    pub(crate) volume: bool,
}

#[derive(Debug)]
pub(crate) enum SoundError {
    Spawn(std::io::Error),
    Failed,
    Timeout,
    Cancelled,
    Reap(std::io::Error),
    DescendantsRemain,
}

impl std::fmt::Display for SoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "sound player failed to start: {e}"),
            Self::Failed => f.write_str("sound player returned a failure status"),
            Self::Timeout => write!(
                f,
                "sound player exceeded {:?}",
                super::sound_process::SOUND_HELPER_DEADLINE
            ),
            Self::Cancelled => f.write_str("sound player was cancelled during shutdown"),
            Self::Reap(e) => write!(f, "sound player could not be reaped: {e}"),
            Self::DescendantsRemain => f.write_str("sound player descendants did not settle"),
        }
    }
}

impl std::error::Error for SoundError {}

/// Synchronous by design: callers invoke it only from the notify-sound worker.
pub(crate) trait SoundPlayer: Send + Sync {
    fn id(&self) -> &'static str;
    fn caps(&self) -> SoundCaps;
    fn probe(&self) -> ProbeReport;
    fn play(
        &self,
        path: &Path,
        volume: f32,
        cancellation: &std::sync::atomic::AtomicBool,
    ) -> Result<(), SoundError>;
}

/// Environment variable carrying the sound file path to the PowerShell player.
const POWERSHELL_PATH_VAR: &str = "THEGN_SOUND_PATH";

/// The PowerShell player's whole `-Command` script. It reads the path from
/// `POWERSHELL_PATH_VAR` so no caller-controlled text is ever parsed.
const POWERSHELL_SCRIPT: &str = concat!(
    "$path = $env:THEGN_SOUND_PATH; ",
    "if ([string]::IsNullOrEmpty($path) -or ",
    "-not (Test-Path -LiteralPath $path -PathType Leaf)) ",
    "{ throw 'Sound file not found' }; ",
    "$p = New-Object Media.SoundPlayer $path; $p.PlaySync()",
);

struct Player {
    id: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    formats: &'static [&'static str],
    volume: bool,
    powershell: bool,
}

impl Player {
    fn caps(&self) -> SoundCaps {
        SoundCaps {
            formats: self.formats.to_vec(),
            volume: self.volume,
        }
    }

    /// Environment the player needs on top of `Self::argv`. PowerShell's
    /// `-Command` treats every argument after the script as more script text,
    /// so the path cannot follow as an argv item (it would be parsed as
    /// PowerShell); it travels in `THEGN_SOUND_PATH` and the script reads it
    /// as data.
    fn env(&self, path: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
        if self.powershell {
            vec![(POWERSHELL_PATH_VAR, path.as_os_str().to_owned())]
        } else {
            Vec::new()
        }
    }

    fn argv(&self, path: &Path, volume: f32) -> Vec<String> {
        if self.powershell {
            // A fixed script: the path is never part of the command text.
            return vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                POWERSHELL_SCRIPT.into(),
            ];
        }
        let mut args = self
            .args
            .iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>();
        if self.volume {
            // `pw-play` accepts a linear volume hint. Other providers leave
            // the hint untouched because they have no portable volume argv.
            args.extend(
                ["--volume", &volume.to_string()]
                    .into_iter()
                    .map(str::to_owned),
            );
        }
        args.push(path.to_string_lossy().into_owned());
        args
    }
}

impl SoundPlayer for Player {
    fn id(&self) -> &'static str {
        self.id
    }

    fn caps(&self) -> SoundCaps {
        self.caps()
    }

    fn probe(&self) -> ProbeReport {
        ProbeReport::new("sound", self.id(), Availability::Ready)
            .with_caps(&self.caps())
            .note(format!("formats: {}", self.formats.join(", ")))
            .note(format!(
                "volume: {}",
                if self.volume {
                    "supported"
                } else {
                    "unsupported"
                }
            ))
    }

    fn play(
        &self,
        path: &Path,
        volume: f32,
        cancellation: &std::sync::atomic::AtomicBool,
    ) -> Result<(), SoundError> {
        use super::sound_process::{SoundProcessOutcome as Outcome, run_with_env};
        match run_with_env(
            self.program,
            &self.argv(path, volume),
            &self.env(path),
            cancellation,
        ) {
            Outcome::Exited(status) if status.success() => Ok(()),
            Outcome::Exited(_) => Err(SoundError::Failed),
            Outcome::Spawn(error) => Err(SoundError::Spawn(error)),
            Outcome::Timeout => Err(SoundError::Timeout),
            Outcome::Cancelled => Err(SoundError::Cancelled),
            Outcome::Reap(error) => Err(SoundError::Reap(error)),
            Outcome::DescendantsRemain => Err(SoundError::DescendantsRemain),
        }
    }
}

#[cfg(not(windows))]
fn have(program: &str) -> bool {
    thegn_core::util::which_path(program).is_some()
}

fn detected() -> Option<Player> {
    #[cfg(windows)]
    {
        Some(Player {
            id: "powershell",
            program: "powershell",
            args: &[],
            formats: &["wav"],
            volume: false,
            powershell: true,
        })
    }

    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        if have("afplay") {
            return Some(Player {
                id: "afplay",
                program: "afplay",
                args: &[],
                formats: &["wav", "aiff", "caf", "m4a"],
                volume: false,
                powershell: false,
            });
        }

        #[cfg(not(any(target_os = "macos", windows)))]
        for (id, program, args, formats, volume) in [
            (
                "pw-play",
                "pw-play",
                &[][..],
                &["wav", "flac", "ogg", "mp3"][..],
                true,
            ),
            (
                "paplay",
                "paplay",
                &[][..],
                &["wav", "aiff", "flac", "ogg"][..],
                false,
            ),
            ("aplay", "aplay", &["-q"][..], &["wav"][..], false),
            (
                "ffplay",
                "ffplay",
                &["-nodisp", "-autoexit", "-loglevel", "quiet"][..],
                &["wav", "aiff", "flac", "ogg", "mp3"][..],
                false,
            ),
            (
                "play",
                "play",
                &["-q"][..],
                &["wav", "aiff", "flac", "ogg", "mp3"][..],
                false,
            ),
        ] {
            if have(program) {
                return Some(Player {
                    id,
                    program,
                    args,
                    formats,
                    volume,
                    powershell: false,
                });
            }
        }
        None
    }
}

pub(crate) fn provider() -> Option<Box<dyn SoundPlayer>> {
    detected().map(|p| Box::new(p) as Box<dyn SoundPlayer>)
}

pub(crate) fn probe() -> ProbeReport {
    provider().map_or_else(
        || {
            ProbeReport::new(
                "sound",
                "none",
                Availability::Unavailable("no supported audio player found".into()),
            )
            .note("fallback: terminal bell")
        },
        |p| p.probe(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_argv_keeps_paths_as_arguments() {
        let player = Player {
            id: "paplay",
            program: "paplay",
            args: &[],
            formats: &["wav"],
            volume: false,
            powershell: false,
        };
        assert_eq!(
            player.argv(Path::new("/tmp/a b.wav"), 1.0),
            ["/tmp/a b.wav"]
        );
    }

    fn powershell_player() -> Player {
        Player {
            id: "powershell",
            program: "powershell",
            args: &[],
            formats: &["wav"],
            volume: false,
            powershell: true,
        }
    }

    /// Regression (THE-3494): powershell.exe treats every argument after
    /// `-Command <script>` as more script text, so a path passed as a trailing
    /// argv item was parsed as PowerShell and the sound never played. The
    /// script must be the last argument and the path must arrive via env.
    #[test]
    fn powershell_provider_passes_the_path_through_env_not_argv() {
        let player = powershell_player();
        let path = Path::new(r"C:\sounds\a b; Remove-Item x.wav");
        let argv = player.argv(path, 1.0);
        assert_eq!(argv.last().map(String::as_str), Some(POWERSHELL_SCRIPT));
        assert_eq!(argv[argv.len() - 2], "-Command");
        assert!(
            argv.iter().all(|a| !a.contains("sounds") && a != "--"),
            "path or separator leaked into the command line: {argv:?}"
        );
        assert!(POWERSHELL_SCRIPT.contains(&format!("$env:{POWERSHELL_PATH_VAR}")));
        assert_eq!(
            player.env(path),
            [(POWERSHELL_PATH_VAR, path.as_os_str().to_owned())]
        );
    }

    #[test]
    fn non_powershell_providers_need_no_env() {
        let player = Player {
            powershell: false,
            ..powershell_player()
        };
        assert!(player.env(Path::new("/tmp/a.wav")).is_empty());
    }

    /// Plays a real (silent) WAV through the PowerShell player end to end.
    #[cfg(windows)]
    #[test]
    fn powershell_provider_plays_a_real_wav_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a b'; $x.wav");
        std::fs::write(&path, silent_wav()).expect("write wav");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        powershell_player()
            .play(&path, 1.0, &cancel)
            .expect("powershell plays the wav");
    }

    /// A missing file must fail before SoundPlayer can fall back to the system
    /// beep and report a successful process exit.
    #[cfg(windows)]
    #[test]
    fn powershell_provider_fails_when_the_requested_wav_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing.wav");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert!(powershell_player().play(&path, 1.0, &cancel).is_err());
    }

    /// A 10 ms mono 8 kHz 8-bit PCM WAV of silence.
    #[cfg(windows)]
    fn silent_wav() -> Vec<u8> {
        let samples = 80u32;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + samples).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&1u16.to_le_bytes()); // mono
        v.extend_from_slice(&8000u32.to_le_bytes()); // sample rate
        v.extend_from_slice(&8000u32.to_le_bytes()); // byte rate
        v.extend_from_slice(&1u16.to_le_bytes()); // block align
        v.extend_from_slice(&8u16.to_le_bytes()); // bits per sample
        v.extend_from_slice(b"data");
        v.extend_from_slice(&samples.to_le_bytes());
        v.extend(std::iter::repeat_n(0x80u8, samples as usize));
        v
    }
}
