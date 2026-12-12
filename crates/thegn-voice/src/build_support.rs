use std::process::{Command, Output};

fn resource_dir_command(cc: &str) -> (String, Vec<String>) {
    let mut parts = cc.split_whitespace();
    let program = parts.next().unwrap_or("clang").to_owned();
    let mut arguments: Vec<String> = parts.map(str::to_owned).collect();
    arguments.push("--print-resource-dir".to_owned());
    (program, arguments)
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
    use super::{resource_dir_command, resource_dir_status};

    #[test]
    fn compiler_name_and_arguments_are_split() {
        assert_eq!(
            resource_dir_command("ccache clang"),
            (
                "ccache".to_owned(),
                vec!["clang".to_owned(), "--print-resource-dir".to_owned()]
            )
        );
    }

    #[test]
    fn nonzero_compiler_exit_is_an_error() {
        let error = resource_dir_status("clang", false, "exit status: 1")
            .expect_err("nonzero exit is an error");
        assert!(error.contains("exited with"));
    }
}
