## Implementation

- [x] Add the AWS Secrets Manager and KMS key fetch with SigV4 and the standard credential chain (`thegn-svc::aws_key`).
- [x] Add `aws-secretsmanager:`, `aws-kms:` and `systemd-creds:` key sources to the host seal seam.
- [x] Add the EC2 recipe: user-data renderer, systemd unit, SSM smoke script and README.
- [x] Document the new key sources in help, the config example and the privacy page.

## Verification

- [x] Unit tests: HMAC and SigV4 published vectors; signed Secrets Manager and KMS calls against a loopback server with environment, ECS and IMDSv2 credentials; refusal and redaction; key-source parsing; systemd credential permissions; KMS ciphertext decoding.
- [ ] Deploy on AWS and run `packaging/aws-host/smoke.sh` (needs an AWS account).
- [ ] Add the `/ready` probe once THE-3721 lands.
