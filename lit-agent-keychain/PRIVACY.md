# Keychain data and cookies

The [Lit Protocol Privacy Policy](https://www.litprotocol.com/legal/privacy-policy)
and [Terms of Service](https://www.litprotocol.com/legal/terms-of-service) cover
this hosted service. This page explains Keychain's product controls and data flow.
For privacy requests, contact support@litprotocol.com. Never send private keys,
secret values, recovery codes, or identity files to support.

## What the service stores

Keychain stores encrypted secret envelopes, names and metadata, signed permissions,
owner credential descriptors, agent public keys and labels, session and challenge
records, and management activity. Encryption does not make wallet addresses or
vault identifiers anonymous. Billing is processed through Stripe; the service
keeps customer/subscription identifiers and entitlement state. Authenticator setup
material is encrypted separately. Session cookies are needed for sign-in.

The API does not store plaintext secret values or owner/agent private keys.
Authorized Lit execution can decrypt secrets and, for connected-service actions,
send approved requests to that service. Exported values, local backups, blockchain
records and copies already received by agents are outside account deletion's reach.

## Optional analytics

Analytics is off until you select the optional analytics checkbox in the footer.
When enabled, Keychain sends explicit product events to PostHog in the United
States. Events include page sections, operation categories and outcomes; sign-in
identification uses a wallet address or hashed owner descriptor, with a vault ID
for account grouping. The `lit_analytics_v1` cookie lasts up to one year and is
shared across `litprotocol.com` subdomains. It supports session, attribution and
cross-product measurement. Secret values, private keys, secret names, raw error
messages and DOM/session recordings are not intentionally included.

Turn analytics off in the footer to stop Keychain event delivery and remove the
shared analytics cookie from this browser. Your consent choice is stored locally;
other Lit products have their own controls. Turning tracking off does not erase
previously collected events; contact support for a privacy request.

## Account controls and deletion

Security & sign-in provides global sign-out, execution-key rotation and vault
deletion. Global sign-out revokes application sessions and pending sign-in tokens;
it does not revoke agent grants or keys already copied. Execution-key rotation
replaces the vault's sponsored billing key, not the underlying encrypted secrets.

Deleting a vault removes its stored secrets, policies, owner data, sessions and
activity from the application database in one transaction. A durable cleanup job
retains only the encrypted execution keys, execution grant references and Stripe
customer/subscription identifiers needed to revoke remote access and expire open checkout sessions and cancel subscriptions, including a checkout completed during deletion.
Billing is cancelled first and independently of execution-key revocation; both retry with backoff during outages, and orphan on-chain group metadata may remain after keys have been revoked. The same vault cannot be reopened while
cleanup is pending.

Deletion needs your approval with a sign-in method, and an authenticator or
recovery code if two-factor sign-in is on. If you had changed the vault's sign-in
methods, one small record outlives deletion so that a sign-in method you removed
cannot reopen a vault under the same ID: the vault's pseudonymous ID, a digest of
its final list of sign-in methods (not the list itself), whether the original
method was still on it, and the deletion time. A vault that only ever had its
original sign-in method leaves nothing behind. Billing records held by Stripe, restricted backups until their
retention period ends, public blockchain history and copies held by agents are not
promised to disappear immediately. Use the privacy-request contact for retention
questions or deletion from connected service providers.
