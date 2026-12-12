# Native GUI refill admission preflight

Add a read-only classifier for issue dispatch evidence so a refill coordinator
does not treat live, unverified, parked, or unknown workers as free capacity.
This is one admission step; dependency receipts, worker launch/recovery, and
native and guest acceptance remain separate gates.
