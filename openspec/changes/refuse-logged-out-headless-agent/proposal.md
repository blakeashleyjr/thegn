# Refuse headless remote agent runs without model credentials

`agent run` cannot ask for consent to upload model credentials. When a Claude
or Codex run targets a Sprites env with `model_credentials` omitted, provisioning
correctly withholds the credentials but the run still starts and fails logged
out. Refuse before provisioning, explain the upload and dedicated-account
options, and return a typed JSON error for scripts.

THE-4639 extends the refusal to every provider and registered harness: the
provider's effective model grant decides, a key from an active env bundle lifts
the refusal, and an explicit `none` is still honoured.

Credential upload remains opt-in. The existing sandbox profile, env passthrough,
gitconfig mount, network, and missing-resource defaults do not change.
