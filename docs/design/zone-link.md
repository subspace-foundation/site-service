# Seam: the zone link

**Designed, not built.** The zone link (spec `zone-link`, 0.1.0) is the authenticated WebSocket a
zone dials out to the site on. This page says where the site end will live in this service and
what it needs from accounts.

## Where it lives

A new crate, `site-link`, beside `site-accounts`:

- the WebSocket endpoint `wss://<site>/link/v1` (subprotocol `zone-link.1`), served by the same
  HTTP server under `/link/`;
- tables `zones`, `claim_codes`, `bindings`, and the live status cache (in memory);
- the "My zones" API under `/api/me/zones`.

`site-link` depends on `site-accounts` for exactly two things, both already there:

1. **Who is asking**: `Accounts::account_for_session(token)` turns the session cookie into an
   `Account` with its id. The link never sees passwords or the cookie itself.
2. **Which names are theirs**: `Account::names`, for zones that share accounts through the central
   biller, where a pilot name already is the zone login.

Nothing in `site-accounts` needs to know about zones.

## Bindings

A binding says "this Foundation account is the player *name* in zone *Z*". It is what the zone
checks before acting on a request from the site.

- **Own-account zones** keep their own logins. The account asks the site for a short code
  (`POST /api/me/link-codes`), and the player types `?link <code>` in that zone while logged in.
  The zone sends `bind{code, name}`; the site answers `bound{binding}` and stores
  `bindings (id, zone_id, account_id, zone_name, bound_at)`. The profile then shows "*name* in
  *Zone*". No password crosses.
- **Shared-account zones** (central biller): a login through the biller already proves the name,
  so the site can bind on the first login it sees, with no code.
- Unbinding (`?unlink`, or from the site) deletes the row and sends `unbind`.
- Deleting an account deletes its bindings (`ON DELETE CASCADE` from `accounts`).

## Zone secrets

The link authenticates a zone with an HMAC challenge keyed by the zone's secret. To check a proof
the site needs the secret itself, not a hash of it, so secrets are stored **encrypted** with a key
from the environment (`SITE_LINK_KEY`), never in the clear: a copy of the database alone cannot
impersonate a zone. Revoking a zone deletes its secret and sends `revoked`.

## Types shared with the zone end

oss-server's `zonelink` module speaks the same messages. The message types should come from one
place so the two ends cannot drift; where that crate lives (in oss-server's workspace, or a small
crate of its own) is decided when this is built. Until then both ends test against the spec's
conformance vectors.

## Order of work

1. `site-link`: claim, challenge, `ready`, `revoked`; the zones table; the conformance vectors as
   tests.
2. Bindings and link codes; "My zones" read-only (status, settings view).
3. Requests the zone checks one by one (settings, maps), as the spec grows.
