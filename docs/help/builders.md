---
id: builders
title: SSH build hosts
parent: environments
order: 7
---

# SSH build hosts

Configure an SSH host when you want thegn to connect to a machine for a
worktree. Add the machine under `[host.<name>]`, then bind an SSH environment
to it. A host needs SSH access and a container runtime such as Podman or Docker
for sandboxed work. You can install and configure the runtime yourself, or
allow thegn to install one with `install_runtime = "auto"`.

The SSH builder policy values shown below are configuration groundwork. They
do not enable SSH job execution or job admission today. The `[jobs].runner`
setting currently accepts Sprites and Vercel environments.

## macOS host

Install and start a supported container runtime on the Mac, then add its SSH
address to your thegn config. For example:

```toml
[host.mac-builder]
reach = "ssh"
install_runtime = "never"

[host.mac-builder.ssh]
host = "build@mac-builder.example"

[env.mac-builder]
placement = "ssh"
host = "mac-builder"

[env.mac-builder.builder]
min_free_ram_mib = 4096
max_load = 8.0
```

`install_runtime = "never"` leaves runtime installation to you. Set it to
`"auto"` to let thegn install a runtime when none is found. The builder limits
are optional policy values; they do not currently gate job admission.

## Linux box

For a Linux machine, ensure SSH and Podman or Docker are available to the
configured account. Its config uses the same shape:

```toml
[host.linux-builder]
reach = "ssh"
install_runtime = "never"

[host.linux-builder.ssh]
host = "build@linux-builder.example"

[env.linux-builder]
placement = "ssh"
host = "linux-builder"

[env.linux-builder.builder]
min_free_ram_mib = 8192
max_load = 16.0
```

Use an account and hostname that your SSH config can resolve. Keep private keys
in your SSH agent or SSH configuration; the thegn config stores only the
connection settings.

## Check builder status

Run `thegn host provision <name>` to provision the configured host and save
its durable state. Then run `thegn doctor` to see each configured host's SSH
reachability, saved heartbeat, headroom sample and effective image. The
`builders` array in `thegn doctor --json` contains the same facts. Doctor does
not start provisioning or refresh saved samples.

The heartbeat shown here belongs to the provisioning driver. The driver clears
it when provisioning reaches `Ready` or `Failed`, so a blank heartbeat is
normal for a provisioned host. The durable checkpoint and latest headroom
sample remain available after that heartbeat is cleared.
