# Linux metrics reader recovery

Linear: THE-3314

## Why

Linux thermal sysfs entries can be replaced under a reused name, zram devices
can be recreated after a reader becomes stale, and directory enumeration order
can change which slice scopes are sampled when a slice is large.

## What Changes

- Thermal rediscovery compares sysfs entry names and identities, and keeps
  alarm and plausibility state for zones whose identity is unchanged.
- Zram `mm_stat` readers retry opening their path after a missing or stale
  reader.
- Slice scope selection ignores cgroup control files and consistently selects
  at most 512 scopes from the first 4,096 directory entries walked.

## Out of scope

- Changing metric presentation, sampling cadence, or non-Linux collectors.
