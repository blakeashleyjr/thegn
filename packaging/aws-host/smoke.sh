#!/usr/bin/env bash
# Smoke-check a thegn server deployed with this recipe, over SSM (no inbound
# network path is needed or used).
#
#   smoke.sh --instance-id i-... --region REGION
#
# Requires the AWS CLI with ssm:SendCommand and ssm:GetCommandInvocation on
# the instance. Exits non-zero, printing the failing check, if any check fails.
set -euo pipefail

instance_id="" region=""
while [ $# -gt 0 ]; do
  case "$1" in
  --instance-id)
    instance_id="${2:-}"; shift 2
    ;;
  --region)
    region="${2:-}"; shift 2
    ;;
  *)
    sed -n '2,8p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2; exit 2
    ;;
  esac
done
[[ $instance_id =~ ^i-[0-9a-f]{8,17}$ ]] || {
  echo "smoke: --instance-id is required" >&2; exit 2
}
[[ $region =~ ^[a-z]{2}(-[a-z]+)+-[0-9]+$ ]] || {
  echo "smoke: --region is required" >&2; exit 2
}

# Runs on the instance as root. Each check names itself before it runs so the
# first failure is the last line printed.
remote_checks=$(cat <<'REMOTE'
set -eu
check() { echo "check: $1"; }
check "unit active"
systemctl is-active --quiet thegn-server
check "/data is a mounted volume owned by uid 1000, mode 0700"
mountpoint -q /data
[ "$(stat -c %u:%a /data)" = "1000:700" ]
check "server printed its endpoint"
logs="$(journalctl -u thegn-server -b --no-pager -o cat)"
printf '%s\n' "$logs" | grep -q 'thegn control backend listening on'
check "no pairing credential in the logs"
if printf '%s\n' "$logs" | grep -Eqi 'thegn://|pairing (url|credential)|pair-url'; then exit 1; fi
check "control backend is bound to loopback only"
ss -ltnH | awk '{print $4}' | grep -qx '127.0.0.1:5380'
if ss -ltnH | awk '{print $4}' | grep -E ':5380$' | grep -vqx '127.0.0.1:5380'; then exit 1; fi
check "server runs as uid 1000"
pgrep -u 1000 -f 'thegn serve --no-pair-url' >/dev/null
check "KMS ciphertext fixture exists when using the KMS source"
if grep -q 'key_source = "aws-kms:' /data/.config/thegn/config.toml; then
  [ -s /data/seal.key.kms ]
fi
echo "smoke: all checks passed"
REMOTE
)

params="$(python3 -c 'import json, sys; print(json.dumps({"commands": [sys.stdin.read()]}))' <<<"$remote_checks")"
command_id="$(aws ssm send-command --region "$region" --instance-ids "$instance_id" \
  --document-name AWS-RunShellScript --comment "thegn aws-host smoke" \
  --parameters "$params" --query Command.CommandId --output text)"

status=Pending
for _ in $(seq 1 60); do
  sleep 3
  status="$(aws ssm get-command-invocation --region "$region" --command-id "$command_id" \
    --instance-id "$instance_id" --query Status --output text 2>/dev/null || echo Pending)"
  case "$status" in Pending | InProgress | Delayed) continue ;; *) break ;; esac
done

aws ssm get-command-invocation --region "$region" --command-id "$command_id" \
  --instance-id "$instance_id" --query StandardOutputContent --output text
if [ "$status" != Success ]; then
  aws ssm get-command-invocation --region "$region" --command-id "$command_id" \
    --instance-id "$instance_id" --query StandardErrorContent --output text >&2 || true
  echo "smoke: failed ($status)" >&2
  exit 1
fi
