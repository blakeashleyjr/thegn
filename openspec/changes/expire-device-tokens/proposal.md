# Expire paired-device tokens after inactivity

THE-3150 implements M-POL-10 decision D7: paired-device tokens use a 30-day
sliding idle window and a 90-day hard cap from creation. Authenticated use
refreshes a token only when less than half its idle window remains. Phones must
pair again when the cap is reached. Device `/v1/me` replies expose both expiry
timestamps so clients can warn before a token stops working.

Legacy phone rows without an expiry are backfilled on first authenticated use,
bounded by their creation time plus the hard cap. A parked phone pairing still
expires before approval when its idle deadline passes.
