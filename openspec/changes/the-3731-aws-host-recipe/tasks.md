## Implementation

- [x] Add the AWS Secrets Manager and KMS key fetch with SigV4 and the standard credential chain (`thegn-svc::aws_key`).
- [x] Add `aws-secretsmanager:`, `aws-kms:` and `systemd-creds:` key sources to the host seal seam.
- [x] Add the EC2 recipe: user-data renderer, systemd unit, SSM smoke script and README.
- [x] Document the new key sources in help, the config example and the privacy page.

## Verification

- [x] Unit tests: HMAC and SigV4 published vectors; signed Secrets Manager and KMS calls against a loopback server with environment, ECS and IMDSv2 credentials; refusal and redaction; key-source parsing; systemd credential permissions; KMS ciphertext decoding.
- [ ] Deploy on AWS and run `packaging/aws-host/smoke.sh` (needs an AWS account).
- [ ] Configure and smoke `/ready` after the THE-3721 `serve.health_bind` contract lands in the combined core lane.
- [ ] Establish and verify a host-only boundary for AWS key-source access from server-local panes.
- [ ] Verify server-instance key availability and successful unlock after initial AWS key-source failure.
