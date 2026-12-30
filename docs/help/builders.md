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
allow thegn to install Podman on a Linux host with `install_runtime = "auto"`.
Thegn does not install a runtime on macOS.

An SSH environment can also run pinned build, test and lint jobs, including
`cargo-clippy` and `cargo-nextest`. Select it with
`[jobs].runner` or `thegn job run --runner <env>`. Thegn stages the pinned
commit on the builder, queues heavy jobs on the builder one at a time by
default, and runs the recipe through a closed allowlist. SSH configuration
including jump hosts stays with the host process running the command.

## macOS host

Install and start a supported container runtime on the Mac. For example, with
Homebrew and Podman:

```sh
brew install podman && podman machine init && podman machine start
```

Then add the Mac's SSH address to your thegn config:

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

`install_runtime = "never"` leaves runtime installation to you. On a Mac with
no runtime, `"auto"` and `"ask"` do not install one either: provisioning stops
and shows the commands above. On Linux, `"auto"` lets thegn install a runtime
when none is found. Builder limits are admission floors for SSH jobs. The disk
floor is on by default at 10 GiB, even without a `builder` table;
`min_free_disk_mib = 0` disables it. The RAM and load limits are off until you
set them. The runner checks enabled RAM, disk
and load limits after queue admission and refuses to start when a measurement
is unavailable, free RAM or disk is below its floor, or load reaches its
ceiling.

While a job runs on a Mac, thegn holds `caffeinate` so idle sleep does not
suspend it. `thegn doctor` warns when the Mac has system sleep enabled, since
it cannot accept a job while asleep; `sudo pmset -a sleep 0` turns idle sleep
off. Closing a laptop's lid still sleeps the Mac.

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

## Linux VM on a Mac

A Mac can host a Linux VM that builds for you. The VM usually has no address of
its own on your network: its sshd is forwarded to a port on the Mac's loopback
interface. Thegn then reaches it in two hops, first the Mac and then the VM.

```toml
[host.mac-vm]
reach = "ssh"
install_runtime = "never"

[host.mac-vm.ssh]
host = "build@127.0.0.1"
port = 60022
jump_host = "me@mac.example"
transport = "ssh"

[env.mac-vm]
placement = "ssh"
host = "mac-vm"

[env.mac-vm.builder]
min_free_ram_mib = 4096
min_free_disk_mib = 20480
max_load = 8.0
```

- **`host` and `port`** are the VM's login as seen from the Mac. `127.0.0.1` is
  the Mac's loopback, not yours. `port` is the Mac port that your VM tool
  forwards to port 22 in the VM. Set a fixed port in the VM tool, because a port
  chosen at each start breaks this config.
- **`jump_host`** is your login on the Mac (`user@host` or `user@host:port`).
  Turn on Remote Login in the Mac's Sharing settings.
- **`transport = "ssh"`** matches what a jump host can carry. The default, mosh,
  needs a direct UDP connection to the VM.
- **Keys:** both the Mac and the VM must accept your key without a prompt. Load
  it in your SSH agent or name it in your SSH configuration. `identity` applies
  to the VM only, not to the jump host.

Run this once from the machine that runs thegn, to check both logins and accept
both host keys:

```sh
ssh -J me@mac.example -p 60022 build@127.0.0.1 true
```

A recreated VM has a new host key. Remove the old one with
`ssh-keygen -R '[127.0.0.1]:60022'` and run the check again.

### Prepare the VM

- **Disk size:** choose it when you create the VM, because Rust build output
  fills a small disk quickly. Allow 100 GiB or more for a large workspace, and
  keep that much room free on the Mac.
- **`dtach`:** SSH panes need it to survive a disconnect, and thegn refuses to
  start an SSH pane without it. On Debian or Ubuntu, run
  `sudo apt install dtach`.
- **Toolchain:** jobs run what is installed in the VM. Install `git`, a C
  compiler and linker, and Rust through rustup, plus `cargo-nextest` if you run
  that recipe. Thegn looks in `~/.cargo/bin` as well as the login `PATH`.
- **Container runtime:** install Podman or Docker in the VM for sandboxed
  worktrees.
- **Architecture:** a VM on an Apple silicon Mac is normally arm64 Linux, so its
  builds are arm64 too.

`min_free_disk_mib` is the disk floor. A job is refused, not started, when the
VM has less free space than that. Thegn keeps build output in
`~/.thegn/jobs/target` in the VM. Delete directories there while no job is
running to free space.

### When the Mac sleeps

The VM pauses with the Mac and both hops stop answering. A job that loses its
connection is reported as indeterminate, so check it before you run it again.
Panes lose their connection too, but `dtach` keeps their shells in the VM for
when the Mac wakes. A Mac restart or a VM stop ends them.

Keep a build Mac awake while it is plugged in with `sudo pmset -c sleep 0`, and
set the VM to start again after a restart. Thegn does not start or stop the VM.

### When the VM does not answer

For a target with a `jump_host`, `thegn doctor` checks the jump host on its own
when the target fails, and names the hop:

- `jump host not reachable`: the Mac is asleep, off the network or refused the
  login. The VM could not be checked.
- `jump host reachable, target not reachable behind it`: the Mac is fine. Start
  the VM, then check its forwarded port and that it accepts your key.

`thegn doctor --json` has the same answer as `jump_host_reachable` in the
target's `ssh_persistence` row.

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
