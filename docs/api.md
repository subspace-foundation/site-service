# HTTP API

All paths are under `/api/`, on the same origin as the site. Requests and answers are JSON
(`Content-Type: application/json`, bodies at most 16 KiB). Unknown fields are refused. Every answer
carries `Cache-Control: no-store`.

## Conventions

**Errors** have one shape and a stable `code`:

```json
{"error": {"code": "name_taken", "message": "That pilot name is taken."}}
```

| Status | Codes |
|---|---|
| 400 | `bad_request` (unreadable JSON, unknown field), `invalid_token` |
| 401 | `not_signed_in`, `wrong_credentials` |
| 403 | `email_not_verified`, `bad_origin` |
| 404 | `not_your_name`, `not_found` |
| 409 | `name_taken`, `name_limit`, `last_name` |
| 422 | `invalid_name`, `invalid_email`, `invalid_password` (the message says which rule) |
| 429 | `rate_limited`, with a `Retry-After` header in seconds |
| 500 | `internal` |

**Sessions** are a cookie, `__Host-fsid`: `HttpOnly`, `Secure`, `SameSite=Lax`, `Path=/`, 30 days.
Answers that sign in set it; sign-out clears it.

**Cross-site requests**: a `POST` or `DELETE` whose `Origin` is not the site's own is refused with
`bad_origin` (as is one without `Origin` that a browser marks `Sec-Fetch-Site: cross-site`).

**An account** in answers:

```json
{
  "id": 17,
  "email": "pilot@example.org",
  "email_verified": true,
  "names": [{"name": "Nova", "created_at": 1800000000}],
  "created_at": 1800000000
}
```

`email` is `null` for an account made without an address: it is active at once and has no password
recovery until an address is added and confirmed (`POST /api/me/email`).

Times are Unix seconds.

## Endpoints

| Method and path | Body | Answer |
|---|---|---|
| `GET /api/health` | | `200 {"ok": true, "version"}` |
| `POST /api/accounts` | `{name, email, password}` | `202 {"status": "check_email"}` (also when the address already has an account: its owner is emailed instead) |
| `POST /api/accounts` | `{name, password}` (no `email`, or `null`) | `200 {account, expires_at}`: an account without an address, active at once; signs in. An empty `email` is `invalid_email`, not "no address" |
| `POST /api/accounts/verify` | `{token}` | `200 {account, expires_at}`, signs in |
| `POST /api/accounts/verify/resend` | `{email}` | `202 {"status": "check_email"}`, whether or not the address has an unconfirmed account |
| `POST /api/sessions` | `{login, password}`; `login` is any pilot name or the email address | `200 {account, expires_at}`, signs in |
| `DELETE /api/sessions/current` | | `204`, clears the cookie |
| `GET /api/me` | | `200 account` |
| `POST /api/me/names` | `{name}` | `200 account` |
| `DELETE /api/me/names/{name}` | | `200 account` |
| `POST /api/me/password` | `{current, new}` | `204`; other sessions end |
| `POST /api/me/email` | `{email, current}`, for an account without an address; `current` is the account's password (`401 wrong_credentials` if wrong) | `202 {"status": "check_email"}`: a link to confirm it goes to the address, and following it (`/api/accounts/verify`) adds it. If the address already has an account, nothing changes and its owner is emailed instead; the answer is the same. `409 email_set` if the account has an address |
| `POST /api/me/link-codes` | `{kind}`: `"claim"` (link a zone) or `"bind"` (bind a player in a linked zone) | `200 {kind, code, expires_at}`: a code like `7KQ2-M9XD`, single use, valid 10 minutes, typed in game as `?link <code>` |
| `GET /api/me/zones` | | `200 {zones: [{zone_id, owner, online, software, ops, scopes, linked_at, seen_at, bindings: [{binding, name, bound_at}]}]}`: zones the account linked or has a player bound in |
| `DELETE /api/me/zones/{zone_id}` | | `204`; the owner revokes the zone (it hears `revoked` and is refused after) |
| `DELETE /api/me/bindings/{binding}` | | `204`; the site stops using this binding |
| `POST /api/me/zones/{zone_id}/ops` | `{op, args?, binding?}`; `op` one of `zone_info`, `list_arenas`, `get_settings`, `get_map`, `list_files` (spec `zone-link` 0.1.0) | `200 {ok: <the zone's result>}`. The zone's refusal is `error.code` `zone_error` with its own code in `error.zone_code`; `no_binding`, `zone_offline`, `zone_busy`, `zone_timeout` (10 s) are the site's |
| `POST /api/me/game-pass` | `{name}`, a pilot name the account holds | `200 {name, pass, expires_at}`: a 22-character single-use password for that name, valid 60 seconds, for logging in to a zone on the central biller |
| `POST /api/password/forgot` | `{login}`: a pilot name, or an email address if it holds an `@` (older pages may send `{email}`; never both) | `202 {"status": "check_email"}`, whether or not an account holds the name or address. The link goes to the account's own address. A name is only checked for length (3 to 19 characters, `invalid_name`) |
| `POST /api/password/reset` | `{token, password}` | `200 {account, expires_at}`; every other session ends, signs in |

## Links in emails

The confirmation and reset emails link to pages on the site, with the token after `#`:

- `/sign-up/confirm/#t=<token>`: the page posts `{token}` to `/api/accounts/verify`;
- `/sign-in/reset/#t=<token>`: the page asks for a new password and posts `{token, password}` to
  `/api/password/reset`.

The notice sent when someone signs up with an address that already has an account links the sign-in
page `/sign-in/` and the reset request page `/sign-in/forgot/`. The paths are top-level, not under
`/account/`, because a hosting site may already serve other pages there. They are constants in
`site-accounts` (`mail::CONFIRM_PATH`, `RESET_PATH`, `SIGN_IN_PATH`, `FORGOT_PATH`).

The token never appears in a request line, so it never reaches a server log or a `Referer`.

## Rate limits

Token buckets, per client address (IPv6: per /64) and per target:

| What | Per | Default |
|---|---|---|
| Sign-ups that go through, with or without an address | client address | 5 an hour |
| Sign-in attempts | client address | 20 per 15 minutes |
| Failed sign-ins | account (any of its names, or its email) and client address | 10 per 15 minutes |
| "Resend the link", "forgot password", adding an address | client address | 10 an hour |
| Emails (any kind) | email address | 3 an hour |
| "Forgot password" by pilot name | pilot name, known or not | 3 an hour |
| Link tokens tried (confirm, reset) | client address | 20 per 15 minutes |
| Name, password and address changes | account | 30 an hour |

Refused sign-ups (a bad name, say) do not count, and successful sign-ins do not count against the
account. A reset asked for by pilot name counts against the name, not the account's address:
a limit on the address that tripped for a name would say which name the address holds. Failed sign-ins are counted per account *and* client address, so a stranger's wrong
guesses stop only the stranger's address, and nobody can lock a pilot out by failing on purpose.

## The zone link

Zones dial `wss://<site>/link/v1` with the WebSocket subprotocol `zone-link.1` (spec `zone-link`
0.1.0 in subspace-extensions). The routes above are off (`503 link_off`) unless the service has a
link key (`SITE_LINK_KEY`). Relayed requests are limited per account (120 per 10 minutes), zone
connections per client address (30 per 10 minutes). A zone connection must be ready within 10 seconds, at most 64 may wait
to be ready at once, and wrong bind codes are limited (5 per connection, 5 per player and 60 per zone an
hour, each followed by a 1-second pause before the zone's next frame is read).
