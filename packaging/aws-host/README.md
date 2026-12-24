# AWS host recipe (EC2 + EBS)

A thin recipe that runs the host-neutral `thegn-server` image (see
[docs/nix-packages.md](../../docs/nix-packages.md)) on one EC2 instance. It adds no server behaviour: the image, its
entrypoint and its supervision contract are unchanged. What this recipe chooses is the AWS side: where the image runs,
where state lives, how the seal key reaches the server, and how nothing is reachable from the internet.

- `render-user-data.sh`: renders self-contained EC2 user data (Amazon Linux 2023) that mounts the data volume at
  `/data`, writes `[secrets].key_source`, and installs and starts the unit.
- `thegn-server.service`: systemd unit that pulls the pinned image and runs it with Podman.
- `smoke.sh`: post-deploy checks over SSM (unit, volume, loopback bind and uid).

## Shape

| Concern       | Choice                                                                                                 |
| ------------- | ------------------------------------------------------------------------------------------------------ |
| Compute       | One EC2 instance (Amazon Linux 2023, arm64 or x86_64 matching the image), Podman, systemd.             |
| State         | One encrypted EBS gp3 volume, XFS, mounted at `/data` (the image's `HOME` and `XDG_STATE_HOME`).       |
| Ingress       | None. The security group has no inbound rules; the control backend binds `127.0.0.1:5380`.            |
| Access        | SSM Session Manager port forwarding to `127.0.0.1:5380` (needs only outbound HTTPS to SSM).            |
| Seal key      | `aws-kms:/data/seal.key.kms` (KMS data key) or `aws-secretsmanager:<secret>`, via the instance role.   |
| Snapshots     | Data Lifecycle Manager: daily EBS snapshots of the tagged volume, 7 retained, plus one before upgrade. |
| Upgrade       | Change the pinned image tag in `/etc/thegn/server.env`, restart the unit.                              |

ECS on Fargate with EFS at `/data` also fits the image (task role credentials are picked up from
`AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`; set the EFS access point to uid/gid 1000 and mode 0700), but this recipe ships
and smoke-tests the EC2 form only.

## Before you start

- AWS CLI v2 with the Session Manager plugin, and Python 3 (used by `smoke.sh`).
- The server image published to a registry the instance can pull from. For ECR:
  `just server-image-publish <account>.dkr.ecr.<region>.amazonaws.com/thegn <tag> ./server-image`.
- A private subnet with outbound HTTPS (NAT, or VPC endpoints for `ssm`, `ssmmessages`, `ec2messages`, `kms` or
  `secretsmanager`, `ecr.api`, `ecr.dkr` and an S3 gateway endpoint). With interface endpoints and private DNS, the
  server's default AWS endpoints resolve privately; no thegn setting changes.
- IMDSv2 required on the instance (`HttpTokens=required`). The server's AWS client only speaks IMDSv2.

## Seal key

The server reads the key once at startup. Pick one.

**KMS data key (recommended).** Create a symmetric KMS key. On first boot the user data calls
`kms:GenerateDataKeyWithoutPlaintext` and stores only the encrypted data key in `/data/seal.key.kms`; at every start the
server calls `kms:Decrypt` on it. The plaintext key never touches disk, and a snapshot of `/data` is useless without
`kms:Decrypt` on that key.

**Secrets Manager.** Store random key material through a mode 0600 temporary file, then remove it:

```sh
key_file="$(mktemp)"
trap 'rm -f "$key_file"' EXIT
chmod 0600 "$key_file"
openssl rand -base64 32 >"$key_file"
aws secretsmanager create-secret --name thegn/seal --secret-string "file://$key_file"
```

Instance role policy (replace the ARNs; keep only the statement for the source you chose), plus the managed
`AmazonSSMManagedInstanceCore` and, for ECR, `AmazonEC2ContainerRegistryReadOnly`:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    { "Effect": "Allow", "Action": ["kms:Decrypt", "kms:GenerateDataKeyWithoutPlaintext"],
      "Resource": "arn:aws:kms:REGION:ACCOUNT:key/KEY_ID" },
    { "Effect": "Allow", "Action": "secretsmanager:GetSecretValue",
      "Resource": "arn:aws:secretsmanager:REGION:ACCOUNT:secret:thegn/seal-*" }
  ]
}
```

If the key cannot be read (missing permission, wrong region, KMS key disabled), the server still starts and sealing
reports unavailable with a sanitized reason. Rotating the KMS key's backing material keeps old
data keys decryptable; replacing the data key or the secret value means re-sealing (`thegn secret seal` after restoring
plaintext entries), so treat both as fixed for the life of the volume.

## Deploy

```sh
vol=$(aws ec2 create-volume --availability-zone us-east-1a --size 20 --volume-type gp3 --encrypted \
  --tag-specifications 'ResourceType=volume,Tags=[{Key=thegn-data,Value=true}]' --query VolumeId --output text)

packaging/aws-host/render-user-data.sh \
  --image 000000000000.dkr.ecr.us-east-1.amazonaws.com/thegn:v0.1.0 \
  --region us-east-1 --volume-id "$vol" --kms-key alias/thegn-seal > user-data.sh

aws ec2 run-instances --image-id <al2023-ami> --instance-type t4g.medium --subnet-id <private-subnet> \
  --security-group-ids <sg-with-no-inbound-rules> --iam-instance-profile Name=thegn-server \
  --metadata-options HttpTokens=required,HttpPutResponseHopLimit=1 \
  --placement AvailabilityZone=us-east-1a --user-data file://user-data.sh
aws ec2 attach-volume --volume-id "$vol" --instance-id <instance-id> --device /dev/sdf
```

The user data waits for the volume, formats it only when it has no filesystem, and is safe to re-run. Logs:
`journalctl -u thegn-server` (reach a shell with `aws ssm start-session --target <instance-id>`).

## Reach the server

No port is open. Forward the loopback backend to your machine and pair as usual:

```sh
aws ssm start-session --target <instance-id> --document-name AWS-StartPortForwardingSession \
  --parameters portNumber=5380,localPortNumber=5380
```

Startup never prints a pairing credential (`--no-pair-url`); mint one from a shell on the instance with
`podman exec -it --user 1000:1000 --env HOME=/data --env XDG_STATE_HOME=/data thegn-server thegn pair new`.

## Health

`smoke.sh --instance-id <id> --region <region>` checks, over SSM: the unit is active; `/data` is a mounted volume owned
by uid 1000 with mode 0700; the server printed its endpoint and no pairing credential; the backend listens on
`127.0.0.1:5380` and nowhere else; and the server runs as uid 1000. Seal-key and readiness probes remain blocked on the
private readiness and server-side key-health contract from THE-3721.

The private `/ready` listener and probe depend on THE-3721's `serve.health_bind` contract. That contract is not in this
checkout, so this recipe change cannot configure or qualify readiness. The combined core lane must bind health on
private loopback and make `smoke.sh` require an HTTP success response before this recipe is ready to deploy.

## Snapshots

Tag the data volume `thegn-data=true` (done above) and create a lifecycle policy once per account and region:

```sh
aws dlm create-lifecycle-policy --description "thegn data daily" --state ENABLED \
  --execution-role-arn arn:aws:iam::ACCOUNT:role/AWSDataLifecycleManagerDefaultRole \
  --policy-details '{"ResourceTypes":["VOLUME"],"TargetTags":[{"Key":"thegn-data","Value":"true"}],
    "Schedules":[{"Name":"daily","CreateRule":{"Interval":24,"IntervalUnit":"HOURS","Times":["05:00"]},
    "RetainRule":{"Count":7},"CopyTags":true}]}'
```

Snapshots are crash-consistent. They hold the sealed store and, for the KMS source, only the encrypted data key.

## Upgrade and rollback

Upgrade to a newer release:

1. Publish the new tag to the registry (`just server-image-publish ...`).
2. Snapshot first: `aws ec2 create-snapshot --volume-id "$vol" --description "thegn pre-upgrade <old-tag>"`.
3. On the instance, set `THEGN_IMAGE=<registry>/thegn:<new-tag>` in `/etc/thegn/server.env` and run
   `systemctl restart thegn-server`. The unit pulls the new tag, stops the old container (SIGTERM, 30 s grace) and starts
   the new one on the same volume.
4. Run `smoke.sh`.

Roll back by setting the previous tag and restarting. If the older release cannot use state written by the newer one,
stop the unit, unmount `/data`, detach the current volume, create a replacement from the pre-upgrade snapshot, attach
that replacement at `/dev/sdf`, regenerate user data with its replacement volume ID, run the generated script to replace
the managed `/data` fstab entry and mount it, then restart the unit with the previous tag. The renderer verifies that
the UUID mounted at `/data` is the requested volume before it starts the server.

## Plain Linux alternative: systemd credentials

Outside AWS, run `thegn serve` directly under systemd and give it the seal key as an encrypted service credential, read
with `key_source = "systemd-creds:thegn-seal"`:

```sh
openssl rand -base64 32 | sudo systemd-creds encrypt --name=thegn-seal - /etc/credstore.encrypted/thegn-seal
```

```ini
[Service]
User=thegn
LoadCredentialEncrypted=thegn-seal:/etc/credstore.encrypted/thegn-seal
ExecStart=/usr/local/bin/thegn serve --no-pair-url
```

systemd decrypts the credential (bound to the machine's TPM2 or host key) into `$CREDENTIALS_DIRECTORY` for the service
only. The credential must not be group- or world-readable.
