#!/usr/bin/env bash
# Hermetic checks for the Windows device runner's selection and evidence contract.
set -euo pipefail

source_repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fixture="$tmp/suite"
mkdir -p "$fixture/scripts" "$fixture/test/windows-device" "$fixture/bin" "$fixture/state"
cp "$source_repo/scripts/windows-vm.sh" "$fixture/scripts/windows-vm.sh"
touch "$fixture/state/ssh_config"

cat >"$fixture/bin/git" <<'SH'
#!/usr/bin/env bash
[ "$1" = -C ] && shift 2
[ "$1" = rev-parse ] && [ "$2" = HEAD ] && printf 'fixture-commit\n'
SH
cat >"$fixture/bin/ssh" <<'SH'
#!/usr/bin/env bash
shift 3 # -F <config> <host>
case "${1:-}" in
  powershell)
    if [[ " $* " == *" -EncodedCommand "* ]]; then
      printf '26200.9278\n'
    elif [[ " $* " == *" -File "* ]]; then
      file=${7##*/}
      printf '%s\n' "$file" >>"$EXECUTIONS"
      case "$file" in
        stdout.ps1) printf 'captured stdout\n'; printf 'captured stderr\n' >&2 ;;
        exit-code.ps1) printf 'exit script output\n'; exit 7 ;;
        upload-fail.ps1) printf 'must not execute\n' ;;
      esac
    fi
    ;;
  hostname) printf 'build-host-1\n' ;;
  *) exit 0 ;;
esac
SH
cat >"$fixture/bin/scp" <<'SH'
#!/usr/bin/env bash
source_file=${3:-}
printf '%s\n' "${source_file##*/}" >>"$UPLOADS"
case "${source_file##*/}" in upload-fail.ps1) exit 9 ;; esac
SH
chmod +x "$fixture/bin/git" "$fixture/bin/ssh" "$fixture/bin/scp"

fail() {
  echo "windows-device-runner-selftest: FAIL: $*" >&2
  exit 1
}
run_device() {
  PATH="$fixture/bin:$PATH" EXECUTIONS="$tmp/executions" UPLOADS="$tmp/uploads" \
    THEGN_WINVM_SKIP_UP=1 THEGN_WINVM_DIR="$fixture/state" \
    "$fixture/scripts/windows-vm.sh" device "$@"
}

# Exercise the production build/UBR and CPU argument helpers with table cases.
source <(sed '/^sub=${1:-}/,$d' "$source_repo/scripts/windows-vm.sh")
assert_supported_build_ubr 26100.9277 && fail 'accepted 26100 one UBR below minimum' || :
assert_supported_build_ubr 26200.9277 && fail 'accepted 26200 one UBR below minimum' || :
assert_supported_build_ubr 'old-provisioner-timestamp' && fail 'accepted legacy marker' || :
assert_supported_build_ubr 26100.9278 || fail 'rejected exact 26100 minimum'
assert_supported_build_ubr 26200.9278 || fail 'rejected exact 26200 minimum'
[ -z "$(nested_cpu_args_for GenuineIntel 0)" ] || fail 'Intel override emitted with nesting disabled'
[ -z "$(nested_cpu_args_for AuthenticAMD 0)" ] || fail 'AMD override emitted with nesting disabled'
intel=$(nested_cpu_args_for GenuineIntel 1)
amd=$(nested_cpu_args_for AuthenticAMD 1)
[[ "$intel" == *+vmx* && "$intel" == *hv_passthrough* ]] || fail 'Intel CPU override lost Windows flags or VMX'
[[ "$amd" == *+svm* && "$amd" == *hv_passthrough* && "$amd" == *+topoext* ]] || fail 'AMD CPU override lost Windows flags or SVM'
grep -Fq "Type='Software'" "$source_repo/test/windows-vm/provision.ps1" || fail 'Windows Update criteria does not quote Software'
grep -Fq 'return [bool]($LASTEXITCODE -eq 0)' "$source_repo/test/windows-vm/provision.ps1" || fail 'Winget-Install does not return a scalar Boolean'
grep -Fq "Remove-Item -Force 'C:\\thegn-provision.done'" "$source_repo/test/windows-vm/provision.ps1" || fail 'reprovisioning does not invalidate the old marker'
grep -Fq '& winget @wargs 2>&1 | Out-Host' "$source_repo/test/windows-vm/provision.ps1" || fail 'winget output is not routed through the transcript'
grep -Fq -- "-notcontains 'Ubuntu'" "$source_repo/test/windows-vm/provision.ps1" || fail 'Ubuntu membership check is not scalar-safe'
grep -Fq 'wsl --set-version Ubuntu 2' "$source_repo/test/windows-vm/provision.ps1" || fail 'WSL2 is not selected explicitly'
grep -Fq '$list = @((wsl -l -v) -replace "`0", "")' "$source_repo/scripts/windows-vm.sh" || fail 'verbose WSL listing does not remove NULs'
grep -Fq '$distros = @((wsl -l -q) -replace "`0", "")' "$source_repo/scripts/windows-vm.sh" || fail 'quiet WSL listing does not remove NULs'
grep -Fq 'if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }' "$source_repo/scripts/windows-vm.sh" || fail 'WSL command failures are not returned'

# Empty fixture is a successful evidence run, independent of the real suite.
output=$(run_device)
evidence=${output##*evidence: }
[ -d "$evidence" ] || fail 'empty suite did not create evidence directory'
grep -Fx 'guest_build_ubr=26200.9278' "$evidence/summary.txt" >/dev/null || fail 'guest build missing'
grep -Fx 'guest_hostname=build-host-1' "$evidence/summary.txt" >/dev/null || fail 'guest hostname missing'
grep -Fx 'thegn_commit=fixture-commit' "$evidence/summary.txt" >/dev/null || fail 'commit missing'
grep -Fx 'scripts=0' "$evidence/summary.txt" >/dev/null || fail 'empty suite did not report 0 scripts'

# Populated fixture covers transcript streams, exit status, failed upload, and continuation.
printf '# stdout fixture\n' >"$fixture/test/windows-device/stdout.ps1"
printf '# exit fixture\n' >"$fixture/test/windows-device/exit-code.ps1"
printf '# upload fixture\n' >"$fixture/test/windows-device/upload-fail.ps1"
: >"$tmp/executions"
: >"$tmp/uploads"
set +e
output=$(run_device)
rc=$?
set -e
[ "$rc" -ne 0 ] || fail 'failed scripts/uploads produced a passing suite'
evidence=${output##*evidence: }
grep -Fx 'captured stdout' "$evidence/stdout.transcript.txt" >/dev/null || fail 'stdout was not captured'
grep -Fx 'captured stderr' "$evidence/stdout.transcript.txt" >/dev/null || fail 'stderr was not captured'
grep -Fx 'script=exit-code exit=7 transcript=exit-code.transcript.txt' "$evidence/summary.txt" >/dev/null || fail 'script exit code was not summarized'
grep -Fx 'script=upload-fail exit=upload-failed(9) transcript=upload-fail.transcript.txt' "$evidence/summary.txt" >/dev/null || fail 'upload failure was not summarized'
grep -Fx 'scripts=3' "$evidence/summary.txt" >/dev/null || fail 'populated suite count is wrong'
grep -Fx 'stdout.ps1' "$tmp/executions" >/dev/null || fail 'first script did not execute'
grep -Fx 'exit-code.ps1' "$tmp/executions" >/dev/null || fail 'second script did not execute'
! grep -Fxq 'upload-fail.ps1' "$tmp/executions" || fail 'failed upload was executed'

# Globbing must reject unsafe names and symlinks before any upload.
rm -f "$fixture/test/windows-device/stdout.ps1" \
  "$fixture/test/windows-device/exit-code.ps1" \
  "$fixture/test/windows-device/upload-fail.ps1"
ln -s "$tmp/outside.ps1" "$fixture/test/windows-device/outside-link.ps1"
printf '# unsafe name\n' >"$fixture/test/windows-device/bad name.ps1"
: >"$tmp/uploads"
set +e
output=$(run_device)
rc=$?
set -e
[ "$rc" -ne 0 ] || fail 'unsafe discovered names/symlinks were accepted'
evidence=${output##*evidence: }
grep -F 'script=outside-link exit=invalid' "$evidence/summary.txt" >/dev/null || fail 'out-of-suite symlink was not rejected'
grep -F 'script=bad name exit=invalid' "$evidence/summary.txt" >/dev/null || fail 'unsafe discovered name was not rejected'
[ ! -s "$tmp/uploads" ] || fail 'invalid discovered entries were uploaded'

for bad in 'bad name' 'bad;name'; do
  set +e
  run_device "$bad" >/dev/null 2>&1
  rc=$?
  set -e
  [ "$rc" -eq 2 ] || fail "unsafe explicit name '$bad' was not rejected"
done

# An explicit symlink selection also must not follow outside the suite.
set +e
run_device outside-link >/dev/null 2>&1
rc=$?
set -e
[ "$rc" -ne 0 ] || fail 'explicit out-of-suite symlink was accepted'

printf 'windows-device-runner-selftest: ok\n'
