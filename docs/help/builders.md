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

An SSH environment can also run pinned build, test and lint jobs, including
`cargo-clippy` and `cargo-nextest`. Select it with
`[jobs].runner` or `thegn job run --runner <env>`. Thegn stages the pinned
commit on the builder, queues heavy jobs on the builder one at a time by
default, and runs the recipe through a closed allowlist. SSH configuration
including jump hosts stays with the host process running the command.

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
min_free_disk_mib = 10240
max_load = 8.0
```

`install_runtime = "never"` leaves runtime installation to you. Set it to
`"auto"` to let thegn install a runtime when none is found. Builder limits are
admission floors for SSH jobs. The disk floor is on by default at 10 GiB, even
without a `builder` table; `min_free_disk_mib = 0` disables it. The RAM and
load limits are off until you set them. The runner checks enabled RAM, disk
and load limits after queue admission and refuses to start when a measurement
is unavailable, free RAM or disk is below its floor, or load reaches its
ceiling.

When a job is refused for low disk, free space on the builder or lower the
floor. Thegn keeps build output in `~/.thegn/jobs/target` on the builder. You
can delete a directory there while no job is running; the next build then
starts cold.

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
min_free_disk_mib = 10240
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

On a remote host, provisioning also looks for tools such as `podman` in the
usual Homebrew, Podman installer and Nix directories, even when the host's
non-interactive login shell does not put them on `PATH`.

The heartbeat shown here belongs to the provisioning driver. The driver clears
it when provisioning reaches `Ready` or `Failed`, so a blank heartbeat is
normal for a provisioned host. The durable checkpoint and latest headroom
sample remain available after that heartbeat is cleared.
