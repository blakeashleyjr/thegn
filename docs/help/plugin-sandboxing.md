---
id: plugin-sandboxing
title: Plugin sandboxing
order: 33
parent: plugins
---

# Plugin sandboxing

Plugins are programs you install and choose to run. Their manifest capabilities
and `scopes` limit requests made through the plugin protocol; the operating
system sandbox contains the plugin process. These are separate controls:
protocol grants do not contain executable code. For the broader launch-class
comparison, see [[sandbox-security-model]].

## Admission and trust

There is no interactive permission prompt when a plugin starts. Thegn reads
the plugin declaration and either admits it with the available sandbox,
refuses it, or runs it with your full user authority when you explicitly set
`trusted_native = true` in its `[[plugins]]` entry in the user's config.
`trusted_native` defaults to `false`. A directory plugin cannot grant itself
native trust: `trusted_native = true` in its `plugin.toml` is ignored and
reported as `trusted_native in plugin.toml ignored`. An explicit
`trusted_native = false` produces no such diagnostic.

On Linux, an untrusted plugin runs under `bwrap` when bubblewrap can create the
required namespaces. On macOS, it runs under a generated Seatbelt profile via
`sandbox-exec`. If the backend is unavailable, or the sandbox cannot enforce a
declared capability, the plugin is refused with a reason. It does not silently
fall back to an unsandboxed launch. The refusal identifies the missing
requirement and explains that setting `trusted_native = true` runs the plugin
unsandboxed with your full user authority.

The host protocol checks `surface:`, `control:`, `host:`, and `background:`
capabilities; they do not represent OS sandbox grants. The OS sandbox can
enforce `fs:` and `network:any` capabilities. It cannot enforce destination-specific
`network:<host>` grants, `process:` grants, or unknown capability kinds, so an
untrusted plugin declaring one of those is refused. `network:any` gives the
plugin network access; the sandbox cannot restrict it to selected hosts.

## What the grants mean

- **Contributions:** A `surface:` capability permits a declared, supported
  plugin contribution. It does not grant host calls, filesystem paths,
  networking, or process authority. Unsupported contribution types are refused
  before activation.
- **Background sync:** `background:sync` takes effect for a resident plugin
  when `background = true` is configured and the capability is declared.
- **Host calls:** A `host.call` needs the exact declared
  `control:<catalog-id>` capability, the capability must be exposed to plugins,
  and the configured `scopes` must satisfy its required scope. Scopes use the
  control API lattice: `read`, `write`, `git`, `merge_add`, `exec`, and
  `admin`. `write`, `git`, and `exec` each satisfy `read`; `git` also satisfies
  `merge_add`; `admin` satisfies every scope check.
- **Which capabilities plugins reach:** Exposure follows the catalog, not a
  per-capability opt-in. Every capability with a control API route is exposed
  to plugins (`views.get`, `actions.list`, `actions.invoke`, `hello`,
  `ci.runs` and `git.diff` among them), and your `scopes` decide each call.
  Excluded, each for a stated reason: admin-scoped capabilities; streaming
  capabilities other than the event feed (delivered as `on_event`); rows with
  no control route; and a short list that includes `merge.add`, which is
  refused because the daemon cannot bind it to a canonical worktree and branch,
  `daemon.shutdown`, `pairings.*`, `auth.ws_ticket`, `info.get` and
  `sessions.layout*` (the daemon would answer with the local owner's authority,
  not yours). `thegn api coverage --json` lists every excluded capability and
  its reason under `restricted`, and `x-thegn-host-call-capabilities` in
  `docs/api/plugin-api-0.6.json` lists what plugins can call.
- **Calls that check what they ask for:** `host.call` reaches the daemon as the
  local owner, so the host checks your grant itself first. `actions.invoke`
  needs `write` plus the scope of the capability the action maps to
  (`git-fetch` needs `git`) and is refused for an action whose capability is
  excluded above; `views.get` reads only non-user-level topics (not `shares`,
  `config`, `usage` and the like); `hello` reports your own `scopes`. A refusal
  is audited as a denied call.
- **Filesystem:** The plugin's own program and directory are read-only by
  default, and `THEGN_PLUGIN_STATE_DIR` is writable. A permitted writable
  `fs:` grant can cover the program or plugin directory. `fs:/absolute/path`
  grants a read-only path; `fs:rw:/absolute/path` grants a writable path.
  Ordinary subpaths of your home may be granted. The sandbox refuses a grant
  covering all of home or an ancestor of home, and rejects overlap in either
  direction with protected thegn and control directories or masked host
  sockets. A plugin's own paths cannot overlap a masked host socket either. On
  Linux, the host root is read-only by default, so readable host paths do not
  all need an explicit grant.
- **Network:** Network is denied by default. `network:any` enables it; there
  are no destination allowlists for plugin sandboxes.
- **Processes:** Child processes remain inside the plugin sandbox. There is no
  supported `process:` grant that gives a plugin authority over host processes.

Untrusted plugins also start with a restricted environment. They receive a
small set of ordinary process variables and their configured `env` entries;
they do not inherit tokens, agent sockets, XDG paths, or the rest of the
ambient environment. Configured values are applied inside the OS sandbox, not
to the launcher process. Sandboxed plugin manifests cannot set `LD_*` or
`DYLD_*` dynamic-loader variables. See [[plugins]] for the complete environment
and filesystem details.

## Inspect a decision

Use `thegn plugin list --json` or `thegn plugin check` to inspect per-plugin
`containment` (`bwrap`, `sandbox-exec`, or `none`). The human-readable plugin
list prints trust, validation status, source, and `gated by`, followed by a
generic containment note. `thegn plugin check` prints admission or refusal
reasons, negotiated API versions, host-call scopes, granted and missing
capabilities, and accepted or rejected contributions. Its granted and missing
lists come from manifest negotiation: configured filesystem or network
capabilities can appear under `missing` even when the sandbox can honor them,
and a refused plugin can still show negotiated grants. Invalid and disabled
entries may omit negotiation details. The check runs before launch-time path
validation and environment resolution, so success does not guarantee that the
plugin will start or that its grants are active.

The human-readable `Plugins` section in `thegn doctor` summarizes enabled
plugin trust and `gated_by` capabilities. Use `thegn doctor --json` for
per-plugin containment and detailed admission status. A `gated by` list reports
non-surface capabilities and configured scopes. It is an inspection detail,
not a separate runtime prompt or a claim that the OS sandbox grants those
capabilities.

`trusted-native` means the plugin is not sandboxed. Treat it like any program
you choose to run as your user. For sandboxed plugins, `containment` describes
the platform boundary; protocol capabilities and scopes continue to limit
requests made through the host.
