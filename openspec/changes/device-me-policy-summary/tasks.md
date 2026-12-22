# Tasks — report the device policy summary from `/v1/me`

- [x] Add the `device` policy summary to the device branch of `GET /v1/me`
      while preserving the ordinary reply.
- [x] Add `device_me_includes_policy_summary` and
      `ordinary_me_has_no_device_key` regression tests.
- [x] Update the route type table and the control API route reference.
- [ ] Run the remote svc gates.
