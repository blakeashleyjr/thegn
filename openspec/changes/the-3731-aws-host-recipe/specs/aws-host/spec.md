# AWS host

## ADDED Requirements

### Requirement: EC2 recipe over the host-neutral image

The repository SHALL ship an AWS recipe that runs the unchanged `thegn-server`
image on EC2 under systemd, with an EBS volume at `/data`, no inbound network
rule, the control backend on loopback reached through SSM port forwarding, and
the seal key from KMS or Secrets Manager through the instance role. It SHALL
refuse an unpinned image reference.

#### Scenario: Smoke check after deploy

- **WHEN** an operator runs the recipe's smoke script against a deployed
  instance
- **THEN** it checks over SSM that the unit is active, `/data` is a mounted
  volume owned by uid 1000 with mode 0700, the server printed its endpoint and
  no pairing credential, the control and readiness listeners listen only on
  loopback, `/ready` returns a ready response, and the server's configured key
  source unlocks a sealed fixture without modifying the persistent store

#### Scenario: Instance role is unavailable to a standard pane

- **WHEN** a standard server-local pane attempts to reach instance metadata or
  the service credential directory
- **THEN** the attempt is denied while the server can still read its configured
  seal key source

#### Scenario: Unpinned image

- **WHEN** the user-data renderer is given an image reference without a
  release tag or digest, or tagged `latest`
- **THEN** it exits with an error and renders nothing

### Requirement: AWS recipe operations are documented

The recipe documentation SHALL give the instance role policy, a daily EBS
snapshot lifecycle policy, and upgrade and rollback by image tag with a
snapshot taken before each upgrade.

#### Scenario: Roll back an upgrade

- **WHEN** an operator follows the documented rollback after an upgrade
- **THEN** the previous image tag runs on the same volume, or on a volume
  restored from the pre-upgrade snapshot when the older release cannot use the
  newer state

#### Scenario: Rerun with a replacement EBS volume

- **WHEN** user data is rerun with a replacement volume ID after rollback
- **THEN** it replaces the managed `/data` fstab entry and refuses startup
  unless the requested volume UUID is mounted at `/data`
