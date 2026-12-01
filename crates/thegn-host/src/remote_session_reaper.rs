//! Best-effort cleanup for interactive processes left on SSH worktree hosts.

use std::process::Command;
use thegn_core::remote::SshTarget;

/// Build an idempotent remote command that terminates matching worktree
/// processes, their dtach/mosh masters, and any associated dtach socket.
fn reap_script(remote_path: &str) -> String {
    format!(
        r#"ps -ww -axo pid=,ppid=,command= 2>/dev/null | awk -v worktree={worktree} '
          {{ pid=$1; parent=$2; $1=$2=""; sub(/^  */, ""); args[pid]=$0; ppid[pid]=parent;
             if (worktree_command($0) && $0 !~ /awk -v worktree=/ &&
                 $0 !~ /ps -ww -axo pid=/ && $0 !~ /while read -r pid socket/) matched[pid]=1 }}
          function worktree_command(command, position, suffix) {{
            position=index(command, worktree)
            while (position) {{
              suffix=substr(command, position + length(worktree), 1)
              if (suffix == "" || suffix == " " || suffix == "'" ||
                  suffix == "\"" || suffix == "/" || suffix == ";") return 1
              command=substr(command, position + length(worktree))
              position=index(command, worktree)
            }}
            return 0
          }}
          function socket_for(pid, words, count, i) {{
            socket=""
            count=split(args[pid], words, " ")
            for (i=1; i<count; i++) if (words[i]=="-A") socket=words[i+1]
            return socket
          }}
          END {{
            for (pid in matched) {{
              socket=""
              if (args[pid] ~ /(^|[ \/])dtach( |$)/) socket=socket_for(pid)
              print pid " " socket
              p=ppid[pid]
              for (depth=0; depth<64 && p!="" && p!="0"; depth++) {{
                if (args[p] ~ /(^|[ \/])(dtach|mosh-server)( |$)/) {{
                  socket=""
                  if (args[p] ~ /(^|[ \/])dtach( |$)/) socket=socket_for(p)
                  print p " " socket
                }}
                p=ppid[p]
              }}
            }}
          }}' | while read -r pid socket; do
            kill -TERM "$pid" 2>/dev/null || :
            case "$socket" in
              "$HOME"/.cache/thegn/dtach/*) rm -f -- "$socket" ;;
              "${{XDG_RUNTIME_DIR:-/nonexistent}}"/thegn/dtach/*) rm -f -- "$socket" ;;
            esac
          done"#,
        worktree = thegn_core::util::sh_quote(remote_path),
    )
}

pub(super) fn ssh_command_with_program(
    target: &SshTarget,
    remote_path: &str,
    program: &str,
) -> Command {
    let mut command = Command::new(program);
    command.args(target.ssh_base(true));
    command.arg(&target.host);
    command.arg(reap_script(remote_path));
    command
}

#[cfg(all(test, unix))]
mod tests {
    use super::reap_script;

    #[test]
    fn reap_command_targets_dtach_sockets_and_mosh_masters_for_one_worktree() {
        let script = reap_script("/srv/work tree/feature");

        assert!(
            script.contains("worktree='/srv/work tree/feature'"),
            "{script}"
        );
        assert!(script.contains("dtach|mosh-server"), "{script}");
        assert!(script.contains("rm -f -- \"$socket\""), "{script}");
        assert!(script.contains("kill -TERM \"$pid\""), "{script}");
    }
}
