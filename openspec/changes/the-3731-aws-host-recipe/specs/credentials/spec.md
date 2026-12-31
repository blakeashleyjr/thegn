# Credentials

## ADDED Requirements

### Requirement: Server seal key sources

`[secrets].key_source` SHALL also accept `systemd-creds:NAME`,
`aws-secretsmanager:SECRET_ID` and `aws-kms:PATH`, each read once during
single-threaded startup. The AWS sources SHALL sign their request with
credentials from the environment, the container credential endpoint or EC2
IMDSv2, and SHALL NOT put key material or credentials in errors.

#### Scenario: Seal key from AWS

- **WHEN** `key_source` names a Secrets Manager secret or a KMS ciphertext
  file and the process has AWS credentials allowed to read it
- **THEN** startup reads the key with one signed request and sealing is
  available; when the request is refused, sealing is unavailable with a
  normalized error and no key material, credentials, or credential-bearing URL
  in the message

#### Scenario: Seal key from a systemd credential

- **WHEN** `key_source` is `systemd-creds:NAME` and systemd provides `NAME` in
  `$CREDENTIALS_DIRECTORY`, with mode 0400, or 0440 where systemd grants the
  unit's `User=` access through an ACL
- **THEN** the credential is the key; a group-writable or world-accessible
  credential, a name with a path separator, or an unset directory leaves
  sealing unavailable
