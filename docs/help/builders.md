---
id: builders
title: SSH build hosts
parent: environments
order: 7
---

# SSH build hosts

An SSH build host is a machine thegn can reach to run remote work and jobs. Add
the machine under `[host.<name>]`, then bind an SSH environment to it. A host
needs SSH access and a container runtime such as Podman or Docker for sandboxed
work. You can install and configure the runtime yourself, or allow thegn to
install one with `install_runtime = "auto"`.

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
are optional capacity gates for job admission; omit them to leave those limits
disabled.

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

Run `thegn doctor` to see each configured host's SSH reachability, last saved
heartbeat and headroom sample, and durable image state. The `builders` array in
`thegn doctor --json` contains the same facts. A missing sample or heartbeat
means the host has not recorded one yet; doctor does not start provisioning or
refresh the saved sample.
