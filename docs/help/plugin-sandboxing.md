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
native trust: a `trusted_native` value in its `plugin.toml` is ignored and
reported as `trusted_native in plugin.toml ignored`.

On Linux, an untrusted plugin runs under `bwrap` when bubblewrap can create the
required namespaces. On macOS, it runs under a generated Seatbelt profile via
`sandbox-exec`. If the backend is unavailable, or the sandbox cannot enforce a
declared capability, the plugin is refused with a reason. It does not silently
fall back to an unsandboxed launch. The refusal identifies the missing
requirement and explains that setting `trusted_native = true` runs the plugin
unsandboxed with your full user authority.

The sandbox can enforce `surface:`, `control:`, `host:`, `background:`, `fs:`
and `network:any` capabilities. It cannot enforce destination-specific
`network:<host>` grants, `process:` grants, or unknown capability kinds, so an
untrusted plugin declaring one of those is refused. `network:any` gives the
plugin network access; the sandbox cannot restrict it to selected hosts.

## What the grants mean

- **Contributions:** A `surface:` capability permits a declared, supported
  plugin contribution. It does not grant host calls, filesystem paths,
  networking, or process authority. Unsupported contribution types are refused
  before activation.
- **Host calls:** The exact declared `control:<verb>` capability and the
  matching `scopes` entry are both required for a `host.call`. Scopes use the
  control API lattice: `read`, `write`, `git`, `merge_add`, `exec`, and
  `admin`; `admin` implies all of them. `write`, `git`, `merge_add`, and `exec`
  are independent. Plugin `merge.add` calls are refused because the daemon
  cannot bind them to a canonical worktree and branch at queue mutation time.
- **Filesystem:** The plugin's own program and directory are read-only, and
  `THEGN_PLUGIN_STATE_DIR` is writable. `fs:/absolute/path` grants a read-only
  path; `fs:rw:/absolute/path` grants a writable path. The sandbox refuses
  grants that overlap protected paths such as your home or thegn's private and
  control directories.
- **Network:** Network is denied by default. `network:any` enables it; there
  are no destination allowlists for plugin sandboxes.
- **Processes:** Child processes remain inside the plugin sandbox. There is no
  supported `process:` grant that gives a plugin authority over host processes.

Untrusted plugins also start with a restricted environment. They receive a
small set of ordinary process variables and their configured `env` entries;
they do not inherit tokens, agent sockets, XDG paths, or the rest of the
ambient environment. See [[plugins]] for the complete environment and
filesystem details.

## Inspect a decision

Use `thegn plugin list` to see each discovered plugin's trust label,
containment (`bwrap`, `sandbox-exec`, or `none`), validation status, source,
and `gated by` values. `thegn plugin check` prints the admission or refusal
reason, negotiated API versions, host-call scopes, granted and missing
capabilities, and accepted or rejected contributions. Both commands inspect
the declarations without starting plugin processes.

The `Plugins` section in `thegn doctor` summarizes enabled plugin trust,
containment, admission status, and `gated_by` capabilities; `thegn doctor
--json` includes those rows as JSON. A `gated by` list reports non-surface
capabilities and configured scopes. It is an inspection detail, not a separate
runtime prompt or a claim that the OS sandbox grants those capabilities.

`trusted-native` means the plugin is not sandboxed. Treat it like any program
you choose to run as your user. For sandboxed plugins, `containment` describes
the platform boundary; protocol capabilities and scopes continue to limit
requests made through the host.
