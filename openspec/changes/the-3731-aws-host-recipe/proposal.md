# AWS host recipe and server key sources (THE-3731, RT-H2)

The host-neutral server image (THE-3710) runs anywhere Podman does, but a
server on AWS still needs somewhere durable for state, a way in that is not the
internet, and a seal key that is not a file on the same disk as the sealed
store. This change adds a thin EC2 recipe over the unchanged image and three
key sources behind the existing `[secrets].key_source` seam.

## Scope

- `aws-secretsmanager:SECRET_ID` and `aws-kms:PATH` key sources. They sign
  `GetSecretValue` / `Decrypt` with SigV4 using the standard credential chain
  (environment, ECS/EKS container endpoint, EC2 IMDSv2) and read once during
  single-threaded startup, before the async runtime exists. No new crates.
- `systemd-creds:NAME`, the plain-Linux alternative, reading the service
  credential systemd places in `$CREDENTIALS_DIRECTORY`.
- `packaging/aws-host/`: user-data renderer (EBS volume at `/data`, key source
  config, unit install), a Podman systemd unit with host networking and a
  loopback-only backend, an SSM smoke script, and the recipe README with the
  IAM policy, snapshot lifecycle policy, and upgrade and rollback steps.

## Out of scope

- The server core's `/ready` endpoint, health supervision and upgrade
  machinery (THE-3721). The recipe's smoke script and unit gain a `/ready`
  probe when that lands; until then they rely on the image's exit-status
  contract and the startup endpoint line.
- Any change to the image, its entrypoint, or the `thegn serve` contract.
- An ECS/Fargate recipe (described as an alternative, not shipped).
