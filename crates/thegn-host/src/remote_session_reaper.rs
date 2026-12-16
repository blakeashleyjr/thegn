//! Best-effort cleanup for interactive processes left on SSH worktree hosts.

use std::process::Command;
use thegn_core::remote::{SshTarget, ssh_remote_command};

/// Build an idempotent remote command that terminates matching worktree
/// processes, their dtach/mosh masters, and any associated dtach socket.
fn reap_script(remote_path: &str) -> String {
    let quote = thegn_core::util::sh_quote;
    format!(
        "tmpdir=$(mktemp -d \"${{TMPDIR:-/tmp}}/thegn-reap.XXXXXX\") || exit\ntrap 'rm -rf -- \"$tmpdir\"' EXIT\nif [ -r /proc/self/cmdline ]; then\n  ps -ww -axo pid=,ppid= > \"$tmpdir/pids\" 2>/dev/null || exit\n  while read -r pid parent; do\n    if [ -r \"/proc/$pid/cmdline\" ]; then printf '%s %s ' \"$pid\" \"$parent\"; tr '\\000' ' ' < \"/proc/$pid/cmdline\"; printf '\\n'; fi\n  done < \"$tmpdir/pids\" > \"$tmpdir/processes\"\nelse\n  ps -ww -axo pid=,ppid=,command= > \"$tmpdir/processes\" 2>/dev/null || exit\nfi\n{REAP_WORKTREE_VAR}={} awk {} \"$tmpdir/processes\" > \"$tmpdir/matches\" || exit\nwhile read -r pid socket; do\n  kill -TERM \"$pid\" 2>/dev/null || :\n  case \"$socket\" in\n    \"$HOME\"/.cache/thegn/dtach/*) rel=\"${{socket#\"$HOME\"/.cache/thegn/dtach/}}\"; case \"$rel\" in ''|*/*|.|..) continue ;; esac; rm -f -- \"$socket\" ;;\n    \"${{XDG_RUNTIME_DIR:-/nonexistent}}\"/thegn/dtach/*) rel=\"${{socket#\"${{XDG_RUNTIME_DIR:-/nonexistent}}\"/thegn/dtach/}}\"; case \"$rel\" in ''|*/*|.|..) continue ;; esac; rm -f -- \"$socket\" ;;\nesac\ndone < \"$tmpdir/matches\"",
        quote(remote_path),
        quote(REAP_AWK),
    )
}

/// The environment variable that carries the worktree path into the awk
/// program. `awk -v` would process escape sequences, so a path containing `\`
/// would never match; `ENVIRON` passes it through verbatim.
const REAP_WORKTREE_VAR: &str = "THEGN_REAP_WORKTREE";

/// Reads process ids from `ps` and, where procfs exists, literal argument bytes
/// from `/proc/<pid>/cmdline`; other Unix hosts use `ps` command text. It prints
/// `pid socket` for each dtach/mosh-server ancestor of a process whose command
/// line names the worktree. The command text is cut from the original line,
/// never rebuilt from fields, and a master is selected by argv[0]'s basename.
const REAP_AWK: &str = r#"
      BEGIN { worktree=ENVIRON["THEGN_REAP_WORKTREE"] }
      { pid=$1; parent=$2; line=$0
        sub(/^[ \t]*[^ \t]+[ \t]+[^ \t]+[ \t]/, "", line)
        args[pid]=line; ppid[pid]=parent
        if (worktree != "" && worktree_command(line) && line !~ /THEGN_REAP_WORKTREE=/ &&
            line !~ /ps -ww -axo pid=/ && line !~ /while read -r pid socket/) matched[pid]=1 }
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
      function program(pid, name) {
        name=args[pid]
        sub(/[ \t].*/, "", name)
        sub(/.*\//, "", name)
        return name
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
            name=program(p)
            if (name == "dtach" || name == "mosh-server") {
              socket=""
              if (name == "dtach") socket=socket_for(p)
              print p " " socket
            }
            p=ppid[p]
          }
        }
      }
    "#;

pub(super) fn ssh_command_with_program(
    target: &SshTarget,
    remote_path: &str,
    program: &str,
) -> Command {
    let mut command = Command::new(program);
    let ssh_args = target.ssh_base(true);
    command.args(&ssh_args[1..]);
    command.arg(&target.host);
    command.arg(ssh_remote_command(&reap_script(remote_path), false));
    command
}

#[cfg(all(test, unix))]
mod tests {
    use super::{REAP_AWK, REAP_WORKTREE_VAR, reap_script};

    #[test]
    fn reap_command_targets_dtach_sockets_and_mosh_masters_for_one_worktree() {
        let script = reap_script("/srv/work tree/feature");

        assert!(
            script.contains("THEGN_REAP_WORKTREE='/srv/work tree/feature' awk "),
            "{script}"
        );
        assert!(
            script.contains("ENVIRON[\"THEGN_REAP_WORKTREE\"]"),
            "{script}"
        );
        assert!(!script.contains("awk -v"), "{script}");
        assert!(script.contains("name == \"mosh-server\""), "{script}");
        assert!(script.contains("rm -f -- \"$socket\""), "{script}");
        assert!(script.contains("sprintf(\"%c\", 39)"), "{script}");
        assert!(
            script.contains("ps -ww -axo pid=,ppid=,command= >")
                && script.contains("/proc/$pid/cmdline")
                && script.contains("tr '\\000' ' '")
                && script.contains("|| exit"),
            "{script}"
        );
        assert!(script.contains("*/*|.|.."), "{script}");
        assert!(script.contains("kill -TERM \"$pid\""), "{script}");
    }

    /// Run the reaper's awk program over a `ps -ww -axo pid=,ppid=,command=`
    /// fixture and return the distinct `pid socket` lines it would kill.
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only awk run over a fixture file, never on the event loop"
    )]
    fn matches(worktree: &str, processes: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("processes");
        std::fs::write(&file, processes).unwrap();
        let out = std::process::Command::new("awk")
            .env(REAP_WORKTREE_VAR, worktree)
            .arg(REAP_AWK)
            .arg(&file)
            .output()
            .expect("run awk");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut lines: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        // Two matched descendants of one master print it twice; the kill
        // loop tolerates that, so compare the distinct set.
        lines.sort();
        lines.dedup();
        lines
    }

    #[test]
    fn reaper_matches_worktree_paths_with_backslashes_and_whitespace_runs() {
        let worktree = "/srv/a\\b  c\td";
        let processes = format!(
            "  100     1 dtach -A /home/u/.cache/thegn/dtach/s1 -r winch bash\n  \
               101   100 bash -c cd '{worktree}' && make\n  \
               200     1 dtach -A /home/u/.cache/thegn/dtach/s2 -r winch bash\n  \
               201   200 vim /srv/a\\b c d/file\n"
        );
        assert_eq!(
            matches(worktree, &processes),
            vec!["100 /home/u/.cache/thegn/dtach/s1".to_string()]
        );
    }

    #[test]
    fn reaper_only_treats_a_dtach_or_mosh_program_as_a_session_master() {
        let processes = "  300     1 /usr/bin/mosh-server new -s\n  \
             301   300 bash -c echo see dtach docs; cd /srv/wt && make\n  \
             302   301 make -C /srv/wt\n";
        assert_eq!(
            matches("/srv/wt", processes),
            vec!["300 ".to_string()],
            "bash mentioning dtach in its arguments is not a session master"
        );
    }
}
