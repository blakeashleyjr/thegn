# Design

Thermal inventory refresh remains on the existing periodic re-list. Its
fingerprint includes each thermal zone and cooling-device entry's name and
filesystem identity, so an unregister/register cycle under a reused
`thermal_zoneN` name is detected. Rediscovery reuses detectors only for zones
whose directory identity is unchanged; replacement zones receive fresh state.

Zram keeps the `mm_stat` path beside its optional reader and retries opening
that path on subsequent reads while the reader is absent.

Slice scopes are filtered and sorted before applying the accepted-scope cap.
The directory walk remains bounded to 4,096 raw entries, so deterministic
selection is guaranteed among entries returned within that bound.
