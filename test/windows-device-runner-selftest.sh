#!/usr/bin/env bash
# Hermetic check that an empty Windows device suite writes a valid evidence run.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin" "$tmp/state"
touch "$tmp/state/ssh_config"
cat >"$tmp/bin/ssh" <<'EOF'
#!/usr/bin/env bash
shift 3 # -F <config> <host>
case "${1:-}" in
  powershell) printf '26200.9278\n' ;;
  hostname) printf 'build-host-1\n' ;;
  *) exit 0 ;;
esac
EOF
cat >"$tmp/bin/scp" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$tmp/bin/ssh" "$tmp/bin/scp"

output=$(PATH="$tmp/bin:$PATH" THEGN_WINVM_SKIP_UP=1 THEGN_WINVM_DIR="$tmp/state" \
  "$repo/scripts/windows-vm.sh" device)
evidence=${output##*evidence: }
[ -d "$evidence" ]
grep -Fx 'guest_build_ubr=26200.9278' "$evidence/summary.txt"
grep -Fx 'guest_hostname=build-host-1' "$evidence/summary.txt"
grep -Fx 'thegn_commit='"$(git -C "$repo" rev-parse HEAD)" "$evidence/summary.txt"
[ "$(wc -l <"$evidence/summary.txt")" -eq 3 ]
rm -rf "$evidence"
