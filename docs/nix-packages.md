# Nix package topology

The flake exposes stable packages for ordinary use and a dev-channel package
for experimental provider and remote features. The bridge posture below is the
one currently built by each attribute.

| Attribute              | What it is                                                                            | Provider bridge                                                                |
| ---------------------- | ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| `.#default`            | Stable host package and default profile install.                                      | On x86_64-linux, an adjacent `thegn-musl`; elsewhere none.                     |
| `.#thegn`              | Alias of the default stable package.                                                  | On x86_64-linux, an adjacent `thegn-musl`; elsewhere none.                     |
| `.#thegn-nobridge`     | Stable host package without the adjacent bridge; used by the routine Nix build check. | no bridge                                                                      |
| `.#batteries`          | Stable host with the pinned terminal and font setup.                                  | no bridge                                                                      |
| `.#dev`                | Experimental dev-channel host, installed as `thegn-dev`.                              | On x86_64-linux, `THEGN_BRIDGE_BINARY`; elsewhere none.                        |
| `.#thegn-dev`          | Alias of the dev-channel host package.                                                | On x86_64-linux, `THEGN_BRIDGE_BINARY`; elsewhere none.                        |
| `.#thegn-musl`         | Static musl bridge binary for provider microVMs.                                      | the bridge itself                                                              |
| `.#thegn-server-image` | Versioned Linux OCI archive; on Apple silicon macOS it uses a remote Linux builder.   | Bundles `thegn-musl` as `/bin/thegn-musl`; mosh-server, terminfo, UTF-8 locale |

## Server image release artifact

The release workflow builds `server-image-<tag>` from the commit admitted for
that tag and runs `test/server-image-smoke.sh` before it retains the artifact,
so an image that fails the smoke is never uploaded. Download the artifact from
the tagged release workflow run, then load and publish it through the
host-selected registry repository:

```sh
gh run download <run-id> -n server-image-v0.1.0-alpha.1 -D ./server-image
just server-image-publish registry.example.com/team/thegn v0.1.0-alpha.1 ./server-image --dry-run
```

Omit `--dry-run` to push. The publisher verifies the archive digest and release
identity from the artifact manifest before it tags the image. On macOS, the
configured Linux builder produces the same transferable archive, which native
Podman can load.

To run the published image on AWS (EC2, an EBS volume at `/data`, no public
ingress, the seal key from KMS or Secrets Manager), follow
[packaging/aws-host/README.md](../packaging/aws-host/README.md).

To run `thegn serve` without a container on a plain Linux server, use the systemd
unit in [packaging/linux-host/README.md](../packaging/linux-host/README.md). It
keeps state in `/var/lib/thegn` instead of `/data`.

## Server operating contract

The server image and its per-host recipes share one contract:

- State lives on the volume mounted at `/data`. `HOME` and `XDG_STATE_HOME` are
  `/data`, so the state database is `/data/thegn/thegn.db`, the user config is
  `/data/.config/thegn/config.toml`, and clones and worktrees stay under
  `/data` (set `projects_dir`, for example `/data/repos`). The entrypoint chowns
  `/data` itself (not its contents) to `1000:1000` with mode 0700 when its uid
  is not 1000, such as on a fresh root-owned volume. A volume already owned by
  uid 1000 keeps its existing group and mode.
- The runtime dir is fixed at `/run/user/1000` (mode 0700, owned by uid 1000).
  Before starting `thegn serve`, the entrypoint removes leftover control sockets
  from that directory. The server runs as uid 1000, and the entrypoint init
  (`tini`) forwards SIGTERM/SIGINT to `thegn serve` and preserves its exit
  status, so a failed server exits non-zero.
- Secrets never stay in an environment that uid 1000 can read. Linux keeps the
  environment a process started with visible in `/proc/<pid>/environ` to every
  process of the same uid, and panes share the server's uid. While still root,
  the entrypoint therefore moves every credential-shaped variable into an
  inherited pipe, which `thegn` reads once at startup and closes. A name counts
  when it contains `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`,
  `PRIVATE_KEY` or `ACCESS_KEY`, or ends in `_KEY`, `_APIKEY`, `_AUTH`,
  `AUTHKEY`, `_PASS` or `_PASSPHRASE`. Give any other secret variable, such as a
  custom `key_source = "env:NAME"`, a name of that shape. `env:NAME` references
  keep working unchanged.
- The server keeps the handed-over values in its own memory and does not put
  them in its environment, so its children do not inherit them. Three children
  get some on purpose. `gh` takes a token only from its environment, so
  `GH_TOKEN`, `GITHUB_TOKEN` and their `ENTERPRISE` forms are visible to uid 1000
  while a `gh` command runs; keep the `gh` login on `/data` instead to avoid
  that. `thegn`'s own provider commands get the values through a private
  descriptor. A pane or sandbox gets a variable that your configuration passes
  through by name. Any other helper, such as a custom provider command or a Git
  credential helper, no longer sees them: give it a credential file.
- This covers environments only. A same-uid process that may trace the server
  can still read its memory and descriptors, so run untrusted agents in a
  sandbox.
- Run admin verbs from `fly ssh console`, `podman exec` or a mosh shell through
  `thegn-admin` (also in `$THEGN_ADMIN_WRAPPER`), for example
  `thegn-admin session list` or `thegn-admin doctor`. It runs `thegn` as uid
  1000 with the server's `HOME`, `XDG_STATE_HOME` and `XDG_RUNTIME_DIR`, so it
  reaches the serve daemon rather than starting a second one as root. A root
  shell can use the wrapper through `su-exec`; when already running as uid
  1000, the wrapper runs `thegn` directly.
- Credentials for an admin command must enter as root. A plain `podman exec` or
  `fly ssh console` starts `thegn-admin` as root with the container's secrets,
  and the wrapper hands them over the same way as the entrypoint. Started as uid
  1000 with a secret in its environment, `thegn-admin` refuses to run, because
  every pane can already read it. Start such a session with each secret blanked,
  for example with `podman exec --user 1000:1000 --env THEGN_SEAL_KEY=`. Running
  `thegn` itself gives no such protection.
- Run everything else that writes under `/data` (`git`, `gh`, config edits)
  through `thegn-admin-shell`. It opens a shell as the same user with the same
  environment, and passes its arguments to that shell, so
  `thegn-admin-shell -c '<command>'` runs one command. Bare commands in a root
  shell leave root-owned files that the server cannot write, and a restart does
  not repair them. Repair any that exist from a root shell with
  `chown -R 1000:1000 <path>`.
- The image is a control plane: it contains no agent CLI and no sandbox backend
  (bubblewrap, podman or docker), and it sets `THEGN_SANDBOX_ON_MISSING=fail`.
  Agents, shells and terminal tabs placed on the server itself are refused
  instead of running as uid 1000, which owns the state database, config and
  credentials. Run agents in a provider environment such as Sprites (step 4 of
  [First boot](#first-boot)); the setting does not affect those. Use
  `thegn-admin-shell` for a shell on the server. The `local agents` row of
  `thegn-admin doctor` says whether agents can run on the server and why.
  The variable overrides `[sandbox] on_missing` in `config.toml`. It does not
  override a deliberate host choice (`[sandbox] enabled = false`,
  `backend = "none"`, or "run on host" in the launch prompt), so do not make one
  on a server.
- Server configuration sets `[daemon] idle_exit_secs = 0`. `thegn serve` never
  idle-exits even at the default, and pinning zero keeps that intent explicit
  for any daemon on a server host.
- Run the server under a restart-always supervisor: Fly `[[restart]] policy =
"always"`, systemd `Restart=always`
  ([Linux host recipe](../packaging/linux-host/README.md)), or the host's
  equivalent. The supervisor must forward SIGTERM and treat a non-zero server
  exit as a failed unit or machine.
- `[serve] health_bind` is optional. When set, it is a second, unauthenticated
  listener serving only `GET /health` and `GET /ready`; readiness reflects the
  state database, daemon admission, and configured Iroh relay. Bind it only on
  a private network (Fly 6PN uses `[::]:8080`), never on a public service. Keep
  the main `[serve] bind` on loopback behind a declared tunnel or TLS
  terminator unless the unsafe plaintext escape hatch is deliberately set.
- A host may set `THEGN_CONFIG_SEED` to TOML text. The entrypoint writes it, as
  uid 1000 with mode 0600, to `/data/.config/thegn/config.toml` only when that
  file does not exist. It never overwrites or merges an existing file, so a later
  change to the seed has no effect on a seeded volume. The seed is plain host
  configuration: keep secrets out of it.

## Fly provisioning

`packaging/fly-server/fly.toml` declares no `[[services]]` or `[http_service]`,
so the app needs no public services or IP allocations; its top-level health
checks probe `/health` and `/ready` over 6PN. Clients connect through an Iroh
relay that the server dials out to, so no inbound port or tunnel is needed.
Provision the app, volume, secrets, and image with:

```sh
fly apps create thegn-server
fly volumes create thegn_data --region iad --size 40 --snapshot-retention 14 \
  --app thegn-server
fly secrets set SPRITES_TOKEN=... THEGN_SEAL_KEY=... --app thegn-server
fly deploy --config packaging/fly-server/fly.toml \
  --image registry.fly.io/thegn-server:<release-tag> --app thegn-server
```

Do not allocate public IPs (`fly ips allocate-*`); confirm `fly ips list` stays
empty. Validate the recipe with
`fly config validate --config packaging/fly-server/fly.toml` (CI runs the same
command).

The recipe sets `THEGN_CHANNEL = "dev"` because relay mode is dev-channel only:
on the stable channel, `listen = "relay"` stops `thegn serve` from starting. The
dev channel also enables the other experimental features, and new worktree
branches default to the `tgd/` prefix unless `branch_prefix` is set.

The seed selects n0's public relays (`relay = "n0"`). They are third-party
servers that see connection metadata (IP addresses, timing, volume) but not
content. To use [your own relay](../packaging/iroh-relay/README.md), set
`relay = "custom"` and `relay_urls` in the seed before the first boot.

A relay outage does not stop the server. If no relay is reachable at startup, it
warns and keeps running: `/health` answers 200 and `/ready` answers 503 until a
relay connects. It prints the peer ID, relay URL and invitation command only once
that happens.

A volume seeded by an earlier recipe keeps its config. After you deploy this
recipe, turn the listener on from a root shell in the server, then restart it:

```sh
thegn-admin config set serve.iroh.relay n0
thegn-admin config set serve.iroh.listen relay
```

## First boot

Run these from a root shell in the container (`fly ssh console` or
`podman exec`). Use `thegn-admin` for server commands and
`thegn-admin-shell -c '<command>'` for other commands that write under `/data`.
This keeps files owned by the server user.

The Fly recipe needs no hand-written config. `packaging/fly-server/fly.toml`
sets both `THEGN_SERVER_SEED_CONFIG` and `THEGN_CONFIG_SEED`. On an empty
`/data` volume, the image copies `packaging/fly-server/config.toml` to
`/data/.config/thegn/config.toml` first; the inline seed is a matching fallback
for hosts that configure the image directly. Both seeds set `idle_exit_secs = 0`,
the `THEGN_SEAL_KEY` key source, the health bind, `projects_dir = "/data/repos"`,
and one remote listener, `[serve.iroh] listen = "relay"`. The recipe selects the
dev channel because relay mode is dev-channel only. Existing config is never
overwritten; to move an older volume to relay mode, add those settings yourself.
Operators may add `[serve] bind` or `worktrees_dir = "/data/worktrees"` as needed.
The image must be built from a release that ships the seed.

1. Start the image with an empty `/data` volume. For other hosts without a seed,
   write the config with `thegn-admin config set`, or run `thegn-admin setup`
   while attached to the TUI. For example:

The seed uses n0's public relays (`relay = "n0"`).
They are third-party servers that see connection metadata (IP addresses, timing,
volume) but not content, which stays end-to-end encrypted.
Set `relay = "custom"` with `relay_urls` to use your own relay.

For hosts without the Fly seed, set the required values with `thegn-admin config set`,
or run `thegn-admin setup` while attached to the TUI. For example:

```sh
thegn-admin config set daemon.idle_exit_secs 0
thegn-admin config set serve.bind 127.0.0.1:5380
thegn-admin config set serve.health_bind '[::]:8080'   # on Fly
```

To edit the file by hand, open `thegn-admin-shell` first; the image has no text
editor, so write it with `cat` and a here-document. On Fly, add any extra
settings to the seeded file, such as `[serve] bind`, then restart.

1. After deploy (or after updating config on another host), validate with
   `thegn-admin config validate` and `thegn-admin doctor`. On this image the
   `local agents` row says `no`: that is expected, and the Sprites environment
   below is where agents run.
2. Sign in to GitHub if you need private repositories, clone onto the volume,
   and point thegn at the clones (`worktrees_dir` is optional):

   ```sh
   thegn-admin-shell -c 'gh auth login'
   thegn-admin-shell -c 'mkdir -p /data/repos && git clone <url> /data/repos/<name>'
   thegn-admin config set projects_dir /data/repos
   thegn-admin config set worktrees_dir /data/worktrees
   ```

   The Fly seed already sets `projects_dir = "/data/repos"`.

3. Create the Sprites environment from the host secret source:

   ```sh
   thegn-admin env create sprites --provider sprites --token-env SPRITES_TOKEN
   thegn-admin env test sprites
   ```

4. Set the spend caps before unattended work: `max_instances` under
   `[env.sprites.provider]`, `warn_hourly` and `max_hourly` under
   `[placement.fleet_budget.sprites]`, and a Fly org spend alert. The instance
   cap is not a dollar budget.
5. Restart the container so the server reads its `[serve]` settings, then wait
   until `thegn-admin session list --json` succeeds; it fails while no server is
   running. If you set `serve.health_bind`, also wait for `/health` and `/ready`
   on that address; without it neither endpoint exists.
6. Pair a client. On Fly, follow
   [Pair a client with the Fly server](#pair-a-client-with-the-fly-server). On a
   host that you reach through a declared tunnel or TLS terminator, mint a
   pairing URL with `thegn-admin pair new --scope read,write`.

On another host, write `/data/.config/thegn/config.toml` as that host's recipe
says, then follow the same validation and pairing steps.

### Pair a client with the Fly server

The client needs a `thegn` build with Iroh support (the release and Nix packages
have it), plus `flyctl` to transfer the invitation. It can run the stable
channel and be on any network with outbound HTTPS. If the app has more than one
Machine, add `--machine <machine-id>` to every `fly logs`, `fly ssh console` and
`fly ssh sftp get` command, cleanup included, and use the same ID each time. The
peer ID and invitation belong to that Machine.

1. On your machine, find the invitation command the server printed when it last
   connected to its relay. It carries the server's peer ID and relay URL:

   ```sh
   fly logs --app thegn-server --no-tail | grep 'create a protected direct invitation'
   ```

   If the line is missing, check readiness with
   `fly checks list --app thegn-server` before restarting. A healthy server whose
   `/ready` check is failing may still be waiting for its relay and prints the
   line when it connects. If `/ready` passes and the line has left the log
   buffer, restart the Machine and run the command again.

2. In a root shell on the server (`fly ssh console --app thegn-server`), run the
   `pair direct new` command from that line, with `--scope` changed to `read`:

   ```sh
   thegn-admin pair direct new --endpoint-id <peer-id> --relay-url <relay-url> \
     --scope read --label desktop --ttl-mins 10 \
     --out /data/tmp/desktop.invite
   ```

   `read` is enough to check the connection and view terminal contents. Add
   `write`, `git` or `exec` only when needed. The printed command may include
   machine addresses; those can be omitted. The file must not exist yet, so
   remove one left by an earlier attempt. The code is single-use and expires
   after ten minutes.

3. On your machine, fetch the invitation over Fly's private channel, keep it
   owner-only (redeem refuses a world-readable file), and redeem it:

   ```sh
   (umask 077 && fly ssh sftp get /data/tmp/desktop.invite desktop.invite --app thegn-server)
   chmod 600 desktop.invite
   thegn pair direct redeem fly --invitation-file desktop.invite
   thegn pair direct me fly
   ```

   On a headless Linux client without an OS keyring, store a profile key first
   with `thegn secret set iroh-client-fly`. `me` prints the peer, pairing ID,
   granted scopes and path in use. Open sessions with `thegn --connect peer:fly`.
   To change scopes, pair again under the same name, then revoke the old pairing
   on the server with `thegn-admin pair revoke <pairing-id>`.

4. Delete both copies of the invitation:

   ```sh
   rm desktop.invite
   fly ssh console --app thegn-server --command 'rm /data/tmp/desktop.invite'
   ```

The saved profile dials the relay URL from its invitation. If the server later
prints a different relay URL and the profile stops connecting, pair again.

The secrets checklist is:

- The sealed store's key-encryption key comes from a pluggable key source chosen
  per host through `[secrets].key_source`. On Fly it is the Fly secret
  `THEGN_SEAL_KEY` with `key_source = "env:THEGN_SEAL_KEY"` (the first host
  source). Other hosts select a login Keychain source (Mac host), KMS or
  Secrets Manager (AWS), or systemd-creds or an owner-only 0600 file
  (`file:PATH`) on plain Linux. Keep the source available across restarts or
  sealed entries cannot be read.
- Fly secrets carry `SPRITES_TOKEN` and `THEGN_SEAL_KEY`. GitHub and agent
  credentials live as files on `/data` or in the managed secret store.
- Never put tokens in `fly.toml`, repository config, or shell history. Use
  `fly secrets set` or `thegn-admin secret set`; `thegn-admin secret seal`
  seals existing managed file entries.
- The server image already passes `--no-pair-url`; mint and revoke client
  tokens deliberately (`thegn-admin pair list`, `thegn-admin pair revoke`) and
  prefer read or write scope over admin.

## Upgrading the server

Until RT-48 persists and reattaches sprite panes across a daemon restart, a
server upgrade kills running agents and remote exec sessions. Upgrade only when
no agents or sprite panes are running, and upgrade the server before any
client:

1. Wait for every running agent to finish and confirm no sprite panes or
   sessions are active.
2. Take a recovery point with [Back up the running server](#back-up-the-running-server)
   and keep the previous image tag. Do not copy `/data/thegn/thegn.db` with `cp`
   while the server runs: recent commits can still be in `thegn.db-wal`, and a
   copy of the main file alone loses them.
3. Replace the server image and restart it under supervision (on Fly, deploy
   the new versioned image tag). The always-restart supervisor brings the new
   server back with the existing `/data` state.
4. Wait for `thegn-admin session list --json` to succeed, and for `/health` and
   `/ready` when `serve.health_bind` is set. Check the startup log for the
   expected version and endpoints before connecting or upgrading any client.
5. Upgrade clients only after the new server is ready; server first is the
   supported compatibility order.
6. Only then resume agents and pane work.

## After an unplanned restart

A crash, an out-of-memory kill or host maintenance ends the running agents
without step 1 above. The dispatch roster in `/data/thegn/thegn.db` survives, so
tracked agents can be recovered:

1. Wait for `/health` and `/ready`, then run `thegn dispatch list`. The new
   server records each lost worker as exited, with the note
   `daemon restarted; worker lost`. About a minute later it closes finished rows
   and parks interrupted ones in `waiting_human`.
2. Run `thegn dispatch status <row>` to read the row's notes in full; the list
   shortens them. For a worker whose harness accepts a session id at launch
   (today a headless `claude` run), the newest note ends in a
   `thegn session open … --resume <id>` command. If the note names an env, check
   that the worktree still uses it, because the conversation lives there.
3. Run that command on the server. It continues the same conversation, with the
   sandbox and credentials of a normal launch. The row does not record
   per-launch grants, so add `--permissions` again if the original launch
   narrowed them. The resumed session is not tied to the old row, so close that
   row yourself when the work is done (`thegn dispatch set-status`).
4. A row without a command has no recorded conversation. Check the worktree for
   uncommitted work, then dispatch it again. A pipeline row can use
   `thegn session open --resume-work <row>`.

Output that a lost agent had printed is not kept: `thegn agent result` reports
the exit but has no output tail after a restart. Sessions opened without
`--track` or a stage have no roster row and leave no note.

### Back up the running server

On Fly, this runbook needs an app with exactly one Machine. Find it by its data
volume: `fly volumes list --app thegn-server` shows the `thegn_data` volume, its
ID and the attached Machine ID. If `fly machine list --app thegn-server` shows
more than one Machine, stop here: a deploy changes all of them, and these steps
back up and restore only one volume.

Open a root shell in the server
(`fly ssh console --app thegn-server --machine <machine-id>`, or
`podman exec -it <container> /bin/sh`) and paste this block. The image includes
`sqlite3`.

<!-- server-backup:begin (test/server-image-smoke.sh runs this block) -->

```sh
su-exec 1000:1000 sh -eu <<'EOF'
umask 077
backup="/data/backups/pre-upgrade-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$backup"
sqlite3 -readonly /data/thegn/thegn.db ".timeout 5000" "BEGIN" "PRAGMA user_version" \
  ".backup '$backup/thegn.db'"
sqlite3 "$backup/thegn.db" "PRAGMA integrity_check"
if [ -e /data/.config/thegn/config.toml ]; then
  cp /data/.config/thegn/config.toml "$backup/config.toml"
fi
echo "$backup"
EOF
```

<!-- server-backup:end -->

It prints the schema version, `ok` from the integrity check, and the backup
directory. Record all three with the previous image tag. If it does not print
`ok`, do not upgrade. The `BEGIN` and `PRAGMA user_version` hold one read
snapshot for the whole copy; without them, `.backup` starts again after each
write from the server and may never finish.

The backup can contain live credentials, so keep it private. It is on the same
volume as the database, so it does not protect against losing the volume. For
that, also request a volume snapshot and wait until the list shows it as
created:

```sh
fly volumes list --app thegn-server
fly volumes snapshots create <volume-id> --app thegn-server
fly volumes snapshots list <volume-id> --app thegn-server
```

A snapshot captures the whole volume at one point, including the WAL, so it is
also a valid recovery point on its own.

## Rolling back the server on Fly

Deploying the old tag is not enough if the upgrade migrated the database: an
older binary refuses a newer schema. Restore the matching database first.
Anything the server saved after that backup is lost.

`thegn daemon stop` does not work for this. The machine's `policy = "always"`
restarts the server, which opens the database again.

1. Disconnect the clients. Find the ID of the Machine attached to the
   `thegn_data` volume with `fly volumes list --app thegn-server`, and confirm
   that it is the app's only Machine.
2. Replace the server process with an idle one. This stops `thegn serve` and
   keeps the machine and `/data` available:

   ```sh
   fly machine update <machine-id> --app thegn-server \
     --entrypoint "/bin/sleep infinity" --restart no --skip-health-checks
   ```

   The health checks fail until step 5.

3. Open `fly ssh console --app thegn-server --machine <machine-id>`. Confirm
   that `ps -e` shows no `thegn` process, then compare the live schema version
   with the one you recorded before the upgrade:

   ```sh
   su-exec 1000:1000 sqlite3 -readonly /data/thegn/thegn.db "PRAGMA user_version"
   ls -l /data/thegn/thegn.db.pre-migrate-*.bak
   ```

   If the versions are the same, the old binary can open this database: go to
   step 5. Otherwise restore the backup from the upgrade you are reverting. That
   is the `pre-migrate` file whose `-v<old schema>` is the recorded version and
   whose timestamp is later than the one in your own backup directory's name.
   If several match, take the earliest. An older file is from an earlier
   attempt. If none matches (thegn migrates even when that backup fails), use
   the `thegn.db` from your own backup directory.

4. Restore it. Set `restore` to the file you picked and `expected` to the
   recorded schema version. The block copies the file next to the live database
   and checks that copy before it moves anything. It then moves the migrated
   database and its WAL aside, instead of deleting them, and installs the copy.
   If a step fails, it puts the original files back:

   ```sh
   su-exec 1000:1000 sh -eu <<'EOF'
   umask 077
   restore="/data/thegn/REPLACE_WITH_BACKUP_NAME"
   expected="REPLACE_WITH_RECORDED_VERSION"
   stage=/data/thegn/thegn.db.restore
   [ -f "$restore" ]
   rm -f "$stage" "$stage-wal" "$stage-shm"
   cp "$restore" "$stage"
   [ "$(sqlite3 "$stage" "PRAGMA integrity_check")" = ok ]
   [ "$(sqlite3 "$stage" "PRAGMA user_version")" = "$expected" ]
   aside="/data/backups/rolled-back-$(date -u +%Y%m%dT%H%M%SZ)"
   mkdir -p "$aside"
   put_back() {
     for file in thegn.db thegn.db-wal thegn.db-shm; do
       if [ -e "$aside/$file" ]; then mv "$aside/$file" "/data/thegn/$file"; fi
     done
   }
   trap put_back EXIT
   trap 'exit 1' HUP INT TERM
   for file in thegn.db thegn.db-wal thegn.db-shm; do
     if [ -e "/data/thegn/$file" ]; then mv "/data/thegn/$file" "$aside/"; fi
   done
   mv "$stage" /data/thegn/thegn.db
   trap - EXIT
   echo restored
   EOF
   ```

   It must print `restored`. If it does not, do not go to step 5: fix the cause
   (for example a full volume) and run the block again. If the shell was killed
   partway, first move any files in the newest `/data/backups/rolled-back-*`
   directory back to `/data/thegn`. If you changed the config for the new
   release, also copy `config.toml` back from your backup directory.

5. Deploy the previous tag. This also puts back the image's own entrypoint and
   the `always` restart policy from `fly.toml`:

   ```sh
   fly deploy --config packaging/fly-server/fly.toml \
     --image registry.fly.io/thegn-server:<previous-tag> --app thegn-server
   ```

6. Wait for `/health` and `/ready`, then check `thegn-admin doctor`. Return any
   upgraded client to the previous release before it connects.

If neither database copy is usable, restore the volume snapshot you took before
the upgrade. An existing Machine cannot switch volumes, so create a new volume,
clone the idle Machine onto it, and destroy the old Machine. The new volume must
be at least as large as the old one (40 GB in this recipe) and in the same app
and region:

```sh
fly volumes snapshots list <old-volume-id> --app thegn-server
fly volumes create thegn_data --snapshot-id <snapshot-id> \
  --region iad --size 40 --snapshot-retention 14 --app thegn-server
fly machine clone <old-machine-id> --region iad \
  --attach-volume <new-volume-id>:/data --app thegn-server
fly machine destroy <old-machine-id> --force --app thegn-server
```

Confirm with `fly volumes list --app thegn-server` that the new Machine is
attached to the new volume, then continue from step 5. Keep the old volume until
the rollback is verified. See
[Fly's snapshot restore guide](https://fly.io/docs/volumes/snapshots/#restore-a-volume-from-a-snapshot).

## Run without installing

`nix run github:blakeashleyjr/thegn` builds the stable host and starts it
straight from the flake, with nothing added to a Nix profile. The bare
reference resolves `apps.default`, which names the same `bin/thegn` wrapper
`.#default` installs, so the pinned yazi and the runtime tools are on `PATH`
exactly as they are for an installed package.

```sh
nix run github:blakeashleyjr/thegn        # stable host, one command
nix run github:blakeashleyjr/thegn#dev    # dev channel, as thegn-dev
nix run github:blakeashleyjr/thegn/v<tag> # pin a published release tag
```

The first run compiles the workspace and its dependencies — and on x86_64
Linux also the musl bridge that `.#default` carries — so it is a long build, not
a download. Later runs reuse the store paths, so the only files that change are
the ones thegn itself keeps in its state directory.

## Bridge discovery

Release archives, Homebrew and the deb/rpm/AUR packages ship the same bridge as
`thegn-musl` beside `thegn` (x86_64 Linux musl; Sprites and Vercel sandboxes are
x86_64 Linux, including when the host is a Mac).

The host checks `THEGN_BRIDGE_BINARY` first, then looks for an adjacent
`thegn-musl` next to the running executable. If neither is available, it runs
without a resident bridge. `thegn doctor` reports `artifact none` and says
provider connects run without a resident bridge, with a hint to set
`THEGN_BRIDGE_BINARY` or install `thegn-musl` beside `thegn`.

Before a push the host runs `uname -m` in the sandbox and uses only a bridge
built for that CPU: `THEGN_BRIDGE_BINARY`, then `thegn-musl-amd64` or
`thegn-musl-arm64` beside `thegn`, then `thegn-musl`. With no match it logs a
warning and pushes nothing. No arm64 bridge is shipped yet.

The dev package uses the explicit environment-variable reference to the Nix
store path of the bridge. The default package uses the adjacent binary. These
can share a profile without colliding at `bin/thegn-musl`.

## Build cost

On x86_64-linux, `.#default` and `.#dev` each pull in the musl cross-compile of
the workspace, about double the cost of a plain stable build. `.#thegn-nobridge`
avoids that compile and is what CI builds routinely. These are qualitative
build-cost descriptions; no timing or closure-size measurements are claimed.

The same applies to `nix run github:blakeashleyjr/thegn`: the default app is
`.#default`, so the first bare run pays for the native build plus the musl
cross-build.

## Module defaults and stable users

The Home Manager and nix-darwin modules default `programs.thegn.package` to
`.#default`. Stable-channel builds support Sprites, Vercel and SSH/mosh remote
environments; provider environments are opt-in and need their credentials. The
adjacent bridge, where the package supplies one, serves those environments.
Other providers are not live-verified; the Lead meta agent remains dev-channel
only.

## Platform limits

Linux x86_64 is the supported platform for the public alpha; macOS is
best-effort. The bridge build is available only for x86_64-linux. Other
non-x86_64-linux systems have no bridge build, and `.#dev` on those systems has
no `THEGN_BRIDGE_BINARY` reference. Windows is deferred.
