#!/usr/bin/env bash
# Verify (or refresh) the Content-Security-Policy hashes in gui/web/index.html.
#
#   test/native-client-demo/check-csp.sh            exit 1 if a hash is stale
#   test/native-client-demo/check-csp.sh update     rewrite the hashes in place
#
# The page's CSP pins its one inline <style> and one inline <script type=module>
# by SHA-256 (no 'unsafe-inline' for scripts). Editing either block without
# refreshing the hash makes the browser refuse it, so the app would not start.
# It also asserts the policy's invariants: default-src 'none', no
# 'unsafe-inline'/'unsafe-eval' in script-src, a no-referrer policy.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
page="${CSP_PAGE:-$here/../../gui/web/index.html}"
mode="${1:-check}"

exec python3 -I - "$page" "$mode" <<'PY'
import base64, hashlib, re, sys

page, mode = sys.argv[1], sys.argv[2]
html = open(page, encoding="utf-8").read()

def digest(text):
    return "sha256-" + base64.b64encode(hashlib.sha256(text.encode()).digest()).decode()

style = re.search(r"<style>(.*?)</style>", html, re.S)
script = re.search(r'<script type="module">(.*?)</script>', html, re.S)
meta = re.search(r'<meta http-equiv="Content-Security-Policy" content="([^"]*)"', html)
if not (style and script and meta):
    sys.exit("check-csp: the page lacks its <style>, module <script> or CSP <meta>")
policy = meta.group(1)

def directive(name):
    m = re.search(r"(?:^|;)\s*" + re.escape(name) + r"\s+([^;]*)", policy)
    return m.group(1).split() if m else None

want = {"script-src": digest(script.group(1)), "style-src": digest(style.group(1))}
problems = []
new_policy = policy
for name, h in want.items():
    srcs = directive(name) or []
    have = [s.strip("'") for s in srcs if s.startswith("'sha256-")]
    if have != [h]:
        problems.append(f"{name}: policy has {have or 'no hash'}, content hashes to {h}")
        old = " ".join(srcs)
        kept = [s for s in srcs if not s.startswith("'sha256-")]
        new_policy = new_policy.replace(old, " ".join(kept + [f"'{h}'"]), 1)

if directive("default-src") != ["'none'"]:
    problems.append("default-src must be 'none'")
for bad in ("'unsafe-inline'", "'unsafe-eval'", "*"):
    if bad in (directive("script-src") or []):
        problems.append(f"script-src must not contain {bad}")
if not re.search(r'<meta name="referrer" content="no-referrer">', html):
    problems.append('missing <meta name="referrer" content="no-referrer">')

if not problems:
    print("check-csp: ok")
elif mode == "update" and all(p.split(":")[0] in want for p in problems):
    open(page, "w", encoding="utf-8").write(html.replace(policy, new_policy, 1))
    print("check-csp: updated\n  " + "\n  ".join(problems))
else:
    sys.exit("check-csp: FAILED\n  " + "\n  ".join(problems))
PY
