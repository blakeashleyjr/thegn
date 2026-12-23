# Print a direct invitation as a terminal QR code

A phone pairs by scanning. `thegn pair direct new --qr` renders the shared
direct invitation's QR text form (`Invitation::qr_text`: `thegn-invite:`
followed by the invitation's compact JSON, including any relay URLs) as a
Unicode half-block QR code with a four-module quiet zone and error-correction
level M. `--out` becomes optional when `--qr` is given.

The shared `Invitation::parse` reads that text form back with its endpoint ID,
addresses, relay URLs, one-time code and label intact, and still accepts
legacy base64url-encoded `thegn-invite:` texts. The compact JSON form keeps a
typical invitation (one relay URL, two addresses) within version 13-M so it
fits an 80-column terminal.

The command refuses, before persisting a pairing row or writing a file, when
the code is wider than the terminal. A one-line warning above the code says it
holds a one-time pairing code that must not be screenshotted or shared. The
code never appears in argv or logs.

Out of scope: scanning or redeeming the QR image on the phone side.
