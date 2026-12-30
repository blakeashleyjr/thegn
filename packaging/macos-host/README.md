# Mac host recipe (launchd)

Run `thegn serve` on a Mac as a per-user launchd agent. The recipe sits on top of the host-neutral
server: it adds nothing to the serve contract and passes the same options the server image does
(`serve --no-pair-url --bind HOST:PORT`).

| File                     | What it is                                                                   |
| ------------------------ | ---------------------------------------------------------------------------- |
| `thegn-serve.plist.tmpl` | LaunchAgent template: `RunAtLoad`, `KeepAlive`, state dir, log paths         |
| `render.py`              | Renders the plist and a starter `config.toml`, and refuses off-tailnet binds |
| `install.sh`             | Install, upgrade and uninstall                                               |
| `smoke.sh`               | Checks the running agent on the Mac                                          |

## What it sets up

- **Agent:** `~/Library/LaunchAgents/com.github.blakeashleyjr.thegn-serve.plist`, loaded into the
  user's `gui/<uid>` domain. `RunAtLoad` starts it at login. `KeepAlive` restarts it after any exit,
  with `ThrottleInterval` (10 s) between restarts. `Umask` 077 keeps new files owner-only.
  `ProcessType` is `Standard`, because launchd limits the resources of `Background` jobs and the
  server hosts interactive panes, agents and builds.
- **Instance paths:** `~/.thegn-serve/state` (`XDG_STATE_HOME`), `~/.thegn-serve/config`
  (`THEGN_CONFIG_DIR`), `~/.thegn-serve/home` (`THEGN_DIR`) and `~/.thegn-serve/runtime`
  (`XDG_RUNTIME_DIR`), all mode 0700. These are kept apart from an interactive thegn on the same
  account. The short paths also keep Unix socket paths under the macOS length limit. Pairing
  commands use these same environment values.
- **Logs:** `~/Library/Logs/thegn-serve/serve.out.log` and `serve.err.log`.
- **Health bind:** `127.0.0.1:5380` by default. `render.py` accepts only loopback, or a tailnet
  address (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`) when `--allow-tailnet-plaintext` is given. LAN
  and wildcard binds are refused.
- **Seal key:** a random 256-bit key in the **login Keychain**, with service `thegn-seal` and the
  account set to your user name. The starter config selects it with
  `[secrets].key_source = "keychain:<account>"`.

### Why a LaunchAgent and not a LaunchDaemon

The login Keychain is unlocked only inside the user's login session. A system LaunchDaemon starts
before anyone logs in, so it cannot read the seal key. The agent therefore runs in `gui/<uid>`.

To come back after a reboot without anyone at the keyboard, the Mac must log that user in on its
own:

- Turn on **System Settings > Users & Groups > Automatically log in as** for the serving user.
  macOS disables automatic login while FileVault is on. With FileVault, someone has to unlock the
  disk at boot, and the agent starts after that login.
- Optionally run `sudo pmset -a autorestart 1` so the Mac powers back on after a power failure.

### Keeping the Mac awake

A Mac that goes to sleep stops serving and suspends any build running on it. Turn idle system sleep
off on a Mac that hosts the agent or runs SSH jobs:

```sh
sudo pmset -a sleep 0      # never sleep when idle, on any power source; the display may still sleep
pmset -g                   # check: the "sleep" line reads 0
```

While an SSH job runs, thegn also holds `caffeinate -i` for that job, so idle sleep does not
interrupt it. `pmset -g assertions` lists it. That covers the job only: once it ends, a Mac with
sleep enabled can sleep again, and the next job or client cannot reach it until it wakes. `smoke.sh`
and `thegn doctor` warn when system sleep is enabled.

Closing a laptop's lid still sleeps the Mac, even with `sleep 0` or a running job. Keep the lid
open.

### Why the key is read through `/usr/bin/security`

The `keychain:` key source runs `/usr/bin/security find-generic-password -s thegn-seal -a <account>
-w ~/Library/Keychains/login.keychain-db` once at startup, with a 10 s limit. `install.sh` creates
the item with `-T /usr/bin/security`, so the item trusts the Apple-signed tool and not a particular
`thegn` binary. An upgrade that moves the binary (a new Homebrew or Nix store path) still reads the
key headlessly, without a Keychain prompt. The key reaches `security` on stdin (`security -i`) and
never appears on a command line.

If the key cannot be read, the store reports the key source as unavailable. The message says
whether the item is missing or the Keychain is locked or refused access. A key that differs from the
one the store was sealed with reports denied when a sealed entry is opened.

## Install

```sh
brew install thegn            # or any thegn on PATH; pass --binary to pick one
bash packaging/macos-host/install.sh
bash packaging/macos-host/smoke.sh
```

`install.sh` first checks that the user has a GUI login session and that the login Keychain is
unlocked, and stops without changing anything if not. It then creates the directories, stores a new
seal key if the login Keychain has none, writes `~/.thegn-serve/config/config.toml` if it does not
exist, renders and lints the plist, then bootstraps, enables and starts the agent. Options:

- `--binary PATH`: the thegn to run. The default is `command -v thegn`. Prefer a stable path such
  as `/opt/homebrew/bin/thegn` over a versioned Cellar or Nix store path.
- `--bind HOST:PORT`: a loopback address, or a tailnet address with `--allow-tailnet-plaintext`.
- `--keychain-account NAME`: the Keychain account. The default is `$USER`.

Pair a client from the Mac with `thegn pair new`, using the same `THEGN_CONFIG_DIR`,
`XDG_STATE_HOME` and `THEGN_DIR` as the agent.

### Installing over SSH

The agent loads into `gui/<uid>`, which exists only while the serving user is logged in to the
desktop. An SSH login does not create it, and the login Keychain is usually locked for an SSH
session. On a headless Mac:

1. Log in as the serving user at the screen or by Screen Sharing, and stay logged in. Locking the
   screen is fine; logging out stops the agent.
2. In the SSH session, check the login session, unlock the Keychain and install:

   ```sh
   launchctl print "gui/$(id -u)" >/dev/null && echo "GUI session present"
   security unlock-keychain ~/Library/Keychains/login.keychain-db
   bash packaging/macos-host/install.sh
   bash packaging/macos-host/smoke.sh
   ```

`security unlock-keychain` prompts for the Keychain password, normally the user's login password.
Do not pass it with `-p`, which puts it on a command line. `--upgrade` needs the GUI session too, but
does not write to the Keychain, so it does not check that the Keychain is unlocked. For reboots, see
the automatic login steps under
[Why a LaunchAgent and not a LaunchDaemon](#why-a-launchagent-and-not-a-launchdaemon).

### Reaching it from the tailnet

The preferred setup keeps the backend on loopback and lets Tailscale terminate TLS:
`tailscale serve --bg --https=443 http://127.0.0.1:5380`. Then set `[serve] topology = "tunnel"`
and `advertise_host = "<mac>.<tailnet>.ts.net"` in the agent's config. The alternative binds the
verified local Tailscale address directly (`--bind 100.x.y.z:5380 --allow-tailnet-plaintext`). The
renderer checks `ifconfig` for local interface membership. That relies on the
tailnet's WireGuard encryption, and the recipe passes `--unsafe-allow-plaintext-non-loopback` to
`thegn serve` for it.

## Upgrade

```sh
brew upgrade thegn
bash packaging/macos-host/install.sh --upgrade      # add --binary PATH if it moved
bash packaging/macos-host/smoke.sh
```

`--upgrade` keeps the Keychain item, the config and the current bind. It re-renders the plist and
re-bootstraps the agent: `launchctl bootout` sends SIGTERM and waits up to `ExitTimeOut` (30 s), then
the new binary starts. If only the binary behind a stable path changed,
`launchctl kickstart -k gui/$(id -u)/com.github.blakeashleyjr.thegn-serve` restarts it in place.
When changing the bind, pass `--allow-tailnet-plaintext` again to retain direct tailnet mode.
Until RT-48 is complete, schedule upgrades and the restart check only when no thegn agents are
running. The restart check terminates the launchd server briefly.

## Verify

`smoke.sh` checks that:

1. the plist lints and has `RunAtLoad` and `KeepAlive`;
2. the agent is loaded and not disabled in `gui/<uid>`;
3. the readiness probe on the bind answers 200;
4. every TCP listener of the server is on loopback or the tailnet;
5. `thegn secret seal`, run with the agent's environment, unlocks the sealed store with the key from
   the login Keychain.

It also warns, without failing, when system sleep is enabled (see
[Keeping the Mac awake](#keeping-the-mac-awake)).

`smoke.sh --restart-check` also sends SIGTERM to the server and waits for launchd to restart it and
for it to be ready again. Run `smoke.sh` again after a reboot and automatic login to confirm the
agent came back on its own.

The probe path defaults to `/ready`, which the host-neutral server core serves. Against a thegn
without it the smoke fails with a hint. `THEGN_SMOKE_READY_PATH=/health` checks liveness only.

## Uninstall

```sh
bash packaging/macos-host/install.sh --uninstall
```

This boots out the agent and removes the plist. State, logs and the Keychain item stay, and the
script prints the `security delete-generic-password` command that removes the key. Deleting the key
makes any sealed entries unreadable.

## Moving an existing store to the Keychain key

The Keychain key is new, so entries sealed under an `env:` or `file:` key do not open with it. Start
with an unsealed store: remove the old key source, re-store the secrets with `thegn secret set`, then
switch to `keychain:` and run `thegn secret seal`.
