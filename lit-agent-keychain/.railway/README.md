# Keychain deployment configuration

This partial manages only the Keychain service. Database and volume resources
remain outside its ownership. Imported secrets use `preserve()`; no credential
values belong in this directory.

From `lit-agent-keychain`, run `npm ci`, link the intended Railway project and
environment, then `railway config plan`. Inspect the full plan before applying.
Applying infrastructure configuration is separate from merging a change, and
needs the release owner's approval of the plan.

`railway.json` has been replaced by this directory.

## Client addresses and rate limits

Per-client rate limits use the client address Railway's edge supplies in the
`X-Real-IP` header, falling back to the TCP peer. Keep the service reachable
only through that edge. `PEER_LIMIT_MULTIPLIER` (an integer, default 1) scales
the per-client limits; add it to the IaC environment with `preserve()` if it is
set.

The service reads `LIT_API_URL` (default `https://api2.chipotle.litprotocol.com`).

References: https://docs.railway.com/infrastructure-as-code and
https://docs.railway.com/networking/public-networking/specs-and-limits.
