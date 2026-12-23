# Seam: the zone link

**Built: phase 1** (crate `site-link`, on when `SITE_LINK_KEY` is set). The zone link (spec
`zone-link`, 0.4.0) is the authenticated WebSocket a zone dials out to the site on. This page says
where the site end lives in this service and what it needs from accounts. The routes are in
`docs/api.md`.

## Where it lives

A new crate, `site-link`, beside `site-accounts`:

- the WebSocket endpoint `wss://<site>/link/v1` (subprotocol `zone-link.1`), served by the same
  HTTP server under `/link/`;
- tables `link_zones`, `link_codes` (claim and bind codes) and `link_bindings` (schema 3), and the
  live connections (in memory);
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
  so the site can bind on the first login it sees, with no code. *Not built yet*: phase 1 binds by
  code everywhere.
- Unbinding (`?unlink`, or from the site) deletes the row and sends `unbind`.
- Deleting an account deletes its bindings (`ON DELETE CASCADE` from `accounts`).

## Zone secrets

The link authenticates a zone with an HMAC challenge keyed by the zone's secret. To check a proof
the site needs the secret itself, not a hash of it, so secrets are stored **encrypted** with a key
from the environment (`SITE_LINK_KEY`), never in the clear: a copy of the database alone cannot
impersonate a zone. Revoking a zone deletes its secret and sends `revoked`.

## Types shared with the zone end

oss-server's `zonelink` module speaks the same messages. `site-link`'s `proto` module is a copy of
oss-server's, and both test against the spec's conformance vectors (copied in
`crates/site-link/tests/vectors/`), so they cannot drift unnoticed. A small shared crate can replace
both copies later.

## As built

- A zone belongs to the account whose claim code linked it; only that account can revoke it.
  Accounts with a binding there see it too, without the revoke.
- Zone and binding ids are random (`z` or `b` and 16 hex digits). Codes are 40 random bits,
  stored as the SHA-256 of their normal form, single use, valid 10 minutes.
- The secret is sealed with XChaCha20-Poly1305 under `SITE_LINK_KEY`, bound to its zone id. A
  proof is compared in constant time; an unknown zone and a wrong proof get the same
  `unauthorized`.
- A request is relayed as the account's binding in that zone (the first, or the one named), with
  at most 8 in flight per zone. The site relays the five read ops (and since 0.28.0 `my_rights`),
  the seven feature ops and the
  sixteen arena ops (the owner writes and `arena_content` among them), nothing else; it waits 10
  seconds for a read op, 60 for `configure_feature`, `remove_feature` and the arena ops that
  change records or arenas, 90 for the owner writes that fetch a file, 180 for the ops that fetch
  a bundle.
- `my_rights` (0.28.0) is read by the spec's rules (`site_link::rights`) and kept nowhere: each
  call to `/api/me/zones/{zone_id}/rights` asks the zone again. A level, source or record state the
  site does not know reads as unknown, and capability names the spec does not have are dropped; a
  zone that lists no `my_rights` in its `hello` is not asked.
- `arena_event` frames (0.3.0) are checked member by member (a bad one closes the connection) and
  kept in `link_arena_events` (schema 5), the last 2000 per zone; `link_arenas` holds the owner,
  state, pitch and creation time they imply, for the public arena list and log. The site keeps
  no account data with them. Since 0.3.1 a frame's `record` sets the owner, state and pitch, and
  `ready` carries `arena_after` so a zone catches the site up; since 0.4.0 the site asks for
  `changed` events (`arena_changes`) and keeps only their summary (`change`, schema 6). Where
  the frames leave a gap (a `welcome` connection, a `seq` skipped, a catch-up of the full 2000),
  the site reads the rest with `arena_log` as the zone's first binding.
- Owner uploads (`SITE_UPLOADS`) are files on disk under random names, with a row each in
  `uploads` (schema 6) saying whose they are, and one in `upload_log` per upload made, for the
  limits and housekeeping. Only an account owning an arena in a linked zone uploads. The site never
  serves them as pages, and from another host than its own.
- A feature op that fetches names its bundle by id and version; the site fills in the address,
  hash and signature from the Hub's catalogue (`SITE_FEATURES`), and relays nothing else. The
  zone still checks the source, hash and signature itself.
- `progress` frames go to the request they name, if this connection has it in flight; any other
  is ignored. The request's stages end when its `res` comes, and reach the page as server-sent
  events.
- A binding's name is the zone's claim; the site cannot check who a zone's player is. Binding a
  name the zone already has a binding for (in any case) **replaces** it, whichever account had
  it. So a bind needs a code from the account it binds to, and wrong codes are limited: the site
  waits 1 second after each before it reads the zone's next frame (so codes sent together are
  still checked one a second), a connection is closed at its 5th, a player (by name) who types 5
  in an hour has their binds refused (`too_many_tries`) for the rest of that hour, and a zone that
  sends 60 in an hour (over all its connections and names) has every bind refused. An expired
  code was real, so it does not count. A linked zone cannot guess its way through the 40-bit
  codes, and one player's typos hold up only that player.
- A connection must be ready (claimed, or proved) within 10 seconds of opening, or it is closed.
  At most 64 connections may be open and not yet ready at once; past that, new ones are closed
  at once.
- Hourly housekeeping removes expired link codes.

## Order of work

1. Done: `site-link`: claim, challenge, `ready`, `revoked`; the zones table; the conformance
   vectors as tests.
2. Done here: bindings, link codes and the "My zones" API. The pages are the website's.
3. Requests the zone checks one by one (settings, maps), as the spec grows.
