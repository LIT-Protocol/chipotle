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

Per-client rate limits use the TCP peer unless `TRUSTED_PROXY_IPS` names the
ingress (exact addresses or CIDR blocks), in which case the `X-Real-IP` value
that ingress supplies is used. Name only an ingress whose addresses are verified
and which overwrites caller-supplied `X-Real-IP`. `PEER_LIMIT_MULTIPLIER` (an
integer, default 1) scales the per-peer limits. Add both variables to the IaC
environment with `preserve()` when they are first set.

The service reads `LIT_API_URL` (default `https://api.chipotle.litprotocol.com`).

References: https://docs.railway.com/infrastructure-as-code and
https://docs.railway.com/networking/public-networking/specs-and-limits.
