//! Best-effort cleanup for interactive processes left on SSH worktree hosts.

use std::process::Command;
use thegn_core::remote::SshTarget;

/// Build an idempotent remote command that terminates matching worktree
/// processes, their dtach/mosh masters, and any associated dtach socket.
fn reap_script(remote_path: &str) -> String {
    let awk = r#"
      { pid=$1; parent=$2; $1=$2=""; sub(/^  */, ""); args[pid]=$0; ppid[pid]=parent;
        if (worktree_command($0) && $0 !~ /awk -v worktree=/ &&
            $0 !~ /ps -ww -axo pid=/ && $0 !~ /while read -r pid socket/) matched[pid]=1 }
      function worktree_command(command, position, prefix, suffix) {
        position=index(command, worktree)
        while (position) {
          prefix=(position == 1) ? "" : substr(command, position - 1, 1)
          suffix=substr(command, position + length(worktree), 1)
          if ((prefix == "" || prefix == " " || prefix == "=" ||
               prefix == sprintf("%c", 39) || prefix == "\"") &&
              (suffix == "" || suffix == " " || suffix == sprintf("%c", 39) ||
               suffix == "\"" || suffix == "/" || suffix == ";")) return 1
          command=substr(command, position + length(worktree))
          position=index(command, worktree)
        }
        return 0
      }
      function socket_for(pid, words, count, i) {
        socket=""
        count=split(args[pid], words, " ")
        for (i=1; i<count; i++) if (words[i]=="-A") socket=words[i+1]
        return socket
      }
      END {
        for (pid in matched) {
          p=pid
          for (depth=0; depth<64 && p!="" && p!="0"; depth++) {
            if (args[p] ~ /(^|[ \/])(dtach|mosh-server)( |$)/) {
              socket=""
              if (args[p] ~ /(^|[ \/])dtach( |$)/) socket=socket_for(p)
              print p " " socket
            }
            p=ppid[p]
          }
        }
      }
    "#;
    let quote = thegn_core::util::sh_quote;
    format!(
        "tmpdir=$(mktemp -d \"${{TMPDIR:-/tmp}}/thegn-reap.XXXXXX\") || exit\ntrap 'rm -rf -- \"$tmpdir\"' EXIT\nps -ww -axo pid=,ppid=,command= > \"$tmpdir/processes\" 2>/dev/null || exit\nawk -v worktree={} {} \"$tmpdir/processes\" > \"$tmpdir/matches\" || exit\nwhile read -r pid socket; do\n  kill -TERM \"$pid\" 2>/dev/null || :\n  case \"$socket\" in\n    \"$HOME\"/.cache/thegn/dtach/*) rel=\"${{socket#\"$HOME\"/.cache/thegn/dtach/}}\"; case \"$rel\" in ''|*/*|.|..) continue ;; esac; rm -f -- \"$socket\" ;;\n    \"${{XDG_RUNTIME_DIR:-/nonexistent}}\"/thegn/dtach/*) rel=\"${{socket#\"${{XDG_RUNTIME_DIR:-/nonexistent}}\"/thegn/dtach/}}\"; case \"$rel\" in ''|*/*|.|..) continue ;; esac; rm -f -- \"$socket\" ;;\nesac\ndone < \"$tmpdir/matches\"",
        quote(remote_path),
        quote(awk),
    )
}

pub(super) fn ssh_command_with_program(
    target: &SshTarget,
    remote_path: &str,
    program: &str,
) -> Command {
    let mut command = Command::new(program);
    let mut ssh_args = target.ssh_base(true);
    if !ssh_args.is_empty() {
        ssh_args.remove(0);
    }
    command.args(ssh_args);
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
            script.contains("-v worktree='/srv/work tree/feature'"),
            "{script}"
        );
        assert!(script.contains("(dtach|mosh-server)"), "{script}");
        assert!(script.contains("rm -f -- \"$socket\""), "{script}");
        assert!(
            script.contains("awk -v worktree=") && script.contains("sprintf(\"%c\", 39)"),
            "{script}"
        );
        assert!(
            script.contains("ps -ww -axo pid=,ppid=,command= >") && script.contains("|| exit"),
            "{script}"
        );
        assert!(script.contains("*/*|.|.."), "{script}");
        assert!(script.contains("kill -TERM \"$pid\""), "{script}");
    }
}
