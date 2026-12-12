# Persist SQLite attempt recovery

Add the first SQLite runtime consumer for lease transitions: retain attempt
identity and usage, fence superseded workers, and replay acknowledged artifact
references after restart. Keep database code out of the portable `thegn-lease`
contract crate.

Impact: BC 764 / THE-2332. This is a local transaction slice only. It does not
qualify hosted pools, Postgres, independent blob storage, or availability.
