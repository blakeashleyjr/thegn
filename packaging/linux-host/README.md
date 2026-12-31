# Linux host recipe (systemd)

Run `thegn serve` directly on a Linux server as a systemd service. The recipe follows the
[server operating contract](../../docs/nix-packages.md#server-operating-contract) and adds no server
behaviour. For the container image on EC2, see [the AWS recipe](../aws-host/README.md).

`thegn-serve.service` runs the server as the user `thegn`:

| Setting                             | Effect                                                                           |
| ----------------------------------- | -------------------------------------------------------------------------------- |
| `StateDirectory=thegn`, mode 0700   | Creates `/var/lib/thegn`, used as `HOME` and `XDG_STATE_HOME`.                   |
| `RuntimeDirectory=thegn`, mode 0700 | Creates `/run/thegn`, used as `XDG_RUNTIME_DIR`. Removed when the service stops. |
| `UMask=0077`                        | New files are private to `thegn`.                                                |
| `Restart=always`, `RestartSec=5`    | Restarts after any exit, without reaching systemd's start limit.                 |
| `LimitNOFILE=65536:524288`          | Soft and hard open file limits, inherited by panes and agents.                   |
| `MemoryHigh=80%`                    | Slows the server, panes and agents down past 80% of RAM. Not a hard limit.       |
| `OOMPolicy=continue`                | An agent killed for lack of memory does not stop the server.                     |
| `serve --no-pair-url`               | No pairing credential in the journal.                                            |

The database is `/var/lib/thegn/thegn/thegn.db` and the config is `/var/lib/thegn/.config/thegn/config.toml`.
`MemoryHigh=` needs cgroup v2 (the unified hierarchy).

## Install

Run from a thegn checkout, with the `thegn` binary at `/usr/local/bin/thegn`:

```sh
sudo useradd --system --user-group --no-create-home --home-dir /var/lib/thegn --shell /bin/sh thegn
sudo install -m 0644 packaging/linux-host/thegn-serve.service /etc/systemd/system/thegn-serve.service
sudo systemctl daemon-reload
sudo systemctl enable --now thegn-serve
```

The deb, rpm and AUR packages install `/usr/bin/thegn`. In that case add a drop-in with
`sudo systemctl edit thegn-serve` before you start the service. The empty line clears the original command:

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/thegn serve --no-pair-url
```

Change other settings, such as `MemoryHigh=`, in the same drop-in. Logs: `journalctl -u thegn-serve`.

## Run admin commands

Admin commands must run as `thegn` with the service's environment. Otherwise they use another database and do not
find the server. Define this function in your shell; it needs the service to be running:

```sh
as_thegn() {
  sudo systemd-run --quiet --collect --wait --pipe --pty \
    --uid=thegn --gid=thegn --working-directory=/var/lib/thegn \
    --setenv=HOME=/var/lib/thegn \
    --setenv=XDG_STATE_HOME=/var/lib/thegn \
    --setenv=XDG_RUNTIME_DIR=/run/thegn \
    --property=UMask=0077 \
    --property=LoadCredentialEncrypted=thegn-seal \
    "$@"
}
```

```sh
as_thegn thegn config set daemon.idle_exit_secs 0
as_thegn thegn config validate
as_thegn thegn doctor
as_thegn thegn session list
```

Use it for everything that writes under `/var/lib/thegn`, for example `as_thegn gh auth login` or
`as_thegn git clone <url> /var/lib/thegn/repos/<name>`. The credential line gives commands the seal key from the next
section. systemd ignores it while no such key exists. Do not add `RuntimeDirectory=thegn` to the function: systemd
would remove `/run/thegn` when the command ends, while the server is using it.

Restart the service after a config change: `sudo systemctl restart thegn-serve`. A restart ends running panes and
agents, so see [Upgrading the server](../../docs/nix-packages.md#upgrading-the-server) first.

## Add the encrypted seal key

The seal key encrypts thegn's managed secret store. systemd keeps the key encrypted on disk and decrypts it for the
service only. This needs systemd 250 or later.

1. Create the key, encrypted with the machine's TPM2 chip, its host key, or both:

   ```sh
   sudo install -d -m 0700 /etc/credstore.encrypted
   openssl rand -base64 32 | sudo systemd-creds encrypt --name=thegn-seal - /etc/credstore.encrypted/thegn-seal
   ```

   Do this once. Replacing the key makes entries sealed with the old one unreadable. The file cannot be decrypted on
   another machine, so a backup of it does not help after the machine is lost.

2. Load it into the service with `sudo systemctl edit thegn-serve`:

   ```ini
   [Service]
   LoadCredentialEncrypted=thegn-seal:/etc/credstore.encrypted/thegn-seal
   ```

   With this line, the service does not start if the file is missing or cannot be decrypted.

3. Select the key, restart, and seal the entries that already exist:

   ```sh
   as_thegn thegn config set secrets.key_source systemd-creds:thegn-seal
   sudo systemctl restart thegn-serve
   as_thegn thegn secret seal
   ```

systemd puts the decrypted key in `$CREDENTIALS_DIRECTORY`, which only root and `thegn` can read. Panes on the server
also run as `thegn`, so run untrusted agents in a sandbox.

## Connect a client

The server listens on `127.0.0.1:5380` only. Forward the port over SSH from the client machine, then mint a pairing
URL on the server:

```sh
ssh -N -L 5380:127.0.0.1:5380 <server>
```

```sh
as_thegn thegn pair new --scope read,write
```

## Check the unit

```sh
systemd-analyze verify /etc/systemd/system/thegn-serve.service
systemctl show thegn-serve -p User,UMask,Restart,LimitNOFILE,LimitNOFILESoft,MemoryHigh
```
