use std::path::Path;
use std::process::{Command, Output};

fn resource_dir_command(cc: &str) -> (String, Vec<String>) {
    let cc = cc.trim();
    let (program, mut arguments) = if Path::new(cc).is_file() {
        (cc, Vec::new())
    } else {
        let program_end = cc
            .char_indices()
            .filter(|(_, character)| character.is_whitespace())
            .map(|(index, _)| index)
            .rev()
            .find(|&index| Path::new(cc[..index].trim_end()).is_file())
            .unwrap_or_else(|| {
                cc.char_indices()
                    .find(|(_, character)| character.is_whitespace())
                    .map_or(cc.len(), |(index, _)| index)
            });
        let program = cc[..program_end].trim_end();
        let arguments = cc[program_end..]
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        (program, arguments)
    };
    let program = if program.is_empty() { "clang" } else { program };
    arguments.push("--print-resource-dir".to_owned());
    (program.to_owned(), arguments)
}

pub(super) fn resource_dir_warning(error: &str) -> String {
    format!("cargo:warning=thegn-voice: {error}; not linking clang_rt.osx")
}

fn resource_dir_status(
    cc: &str,
    success: bool,
    status: impl std::fmt::Display,
) -> Result<(), String> {
    if success {
        Ok(())
    } else {
        Err(format!(
            "{cc} --print-resource-dir exited with {status}"
        ))
    }
}

pub(super) fn resource_dir_output(cc: &str) -> Result<Output, String> {
    let (program, arguments) = resource_dir_command(cc);
    let output = Command::new(program)
        .args(arguments)
        .output()
        .map_err(|error| format!("could not run {cc} --print-resource-dir: {error}"))?;
    resource_dir_status(cc, output.status.success(), output.status)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{resource_dir_command, resource_dir_output, resource_dir_warning};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

    struct ProbeFixture {
        executable: PathBuf,
        arguments: PathBuf,
    }

    impl ProbeFixture {
        fn new(exit_code: u8) -> Self {
            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let executable = std::env::temp_dir().join(format!(
                "thegn-voice-probe-{}-{id} with spaces",
                std::process::id()
            ));
            let arguments = PathBuf::from(format!("{}.args", executable.display()));
            fs::write(
                &executable,
                format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nexit {exit_code}\n"),
            )
            .expect("write probe executable");
            let mut permissions = fs::metadata(&executable)
                .expect("read probe metadata")
                .permissions();
            permissions.set_mode(0o700);
            fs::set_permissions(&executable, permissions).expect("make probe executable");
            Self {
                executable,
                arguments,
            }
        }

        fn command(&self, prefix: &str) -> String {
            format!("{} {prefix}", self.executable.display())
        }
    }

    impl ProbeFixture {
        fn cleanup(&self) {
            fs::remove_file(&self.executable).expect("remove probe executable");
            if self.arguments.exists() {
                fs::remove_file(&self.arguments).expect("remove probe output");
            }
        }
    }

    #[test]
    fn production_probe_preserves_executable_paths_with_spaces_and_passes_arguments() {
        let fixture = ProbeFixture::new(0);
        let output = resource_dir_output(&fixture.command("--configured-argument"))
            .expect("fixture probe succeeds");

        assert!(output.status.success());
        let arguments = fs::read_to_string(&fixture.arguments).expect("probe records arguments");
        assert_eq!(
            arguments.lines().collect::<Vec<_>>(),
            ["--configured-argument", "--print-resource-dir"]
        );
        assert_eq!(
            resource_dir_command("ccache clang"),
            (
                "ccache".to_owned(),
                vec!["clang".to_owned(), "--print-resource-dir".to_owned()]
            )
        );
        fixture.cleanup();
    }

    #[test]
    fn production_probe_nonzero_exit_becomes_the_cargo_warning() {
        let fixture = ProbeFixture::new(1);
        let error = resource_dir_output(&fixture.command(""))
            .expect_err("nonzero probe exit is an error");
        let warning = resource_dir_warning(&error);

        assert!(warning.starts_with("cargo:warning=thegn-voice:"));
        assert!(warning.contains("exited with exit status: 1"));
        assert!(warning.ends_with("not linking clang_rt.osx"));
        fixture.cleanup();
    }
}
