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
| `GET /api/me` | | `200 account`, with `admin`: `true` if the account is an admin (see [Admins](#admins)) |
| `POST /api/me/names` | `{name}` | `200 account` |
| `DELETE /api/me/names/{name}` | | `200 account` |
| `POST /api/me/password` | `{current, new}` | `204`; other sessions end |
| `POST /api/me/email` | `{email, current}`, for an account without an address; `current` is the account's password (`401 wrong_credentials` if wrong) | `202 {"status": "check_email"}`: a link to confirm it goes to the address, and following it (`/api/accounts/verify`) adds it. If the address already has an account, nothing changes and its owner is emailed instead; the answer is the same. `409 email_set` if the account has an address |
| `POST /api/me/link-codes` | `{kind}`: `"claim"` (link a zone) or `"bind"` (bind a player in a linked zone) | `200 {kind, code, expires_at}`: a code like `7KQ2-M9XD`, single use, valid 10 minutes, typed in game as `?link <code>` |
| `GET /api/me/zones` | | `200 {zones: [{zone_id, owner, online, software, ops, scopes, linked_at, seen_at, bindings: [{binding, name, bound_at}]}]}`: zones the account linked or has a player bound in |
| `DELETE /api/me/zones/{zone_id}` | | `204`; the owner revokes the zone (it hears `revoked` and is refused after) |
| `DELETE /api/me/bindings/{binding}` | | `204`; the site stops using this binding |
| `POST /api/me/zones/{zone_id}/ops` | `{op, args?, binding?}`; `op` one of the read ops `zone_info`, `list_arenas`, `get_settings`, `get_map`, `list_files`, `my_rights` (0.28.0), or the feature ops `list_features`, `check_feature`, `install_feature`, `configure_feature`, `update_feature`, `remove_feature`, `feature_log`, the zone-pack ops `list_zone_packs` and `configure_zone_pack` (0.23.0), or the arena ops `request_arena`, `arena_status`, `list_my_arenas`, `arena_log`, `approve_arena`, `decline_arena`, `suspend_arena`, `archive_arena`, `revive_arena`, `transfer_arena`, `adopt_arena` (0.20.1), `create_arena`, `set_arena_limit`, `list_arena_limits` (0.21.0), or the owner writes `set_arena_settings`, `set_arena_map`, `add_arena_file`, `remove_arena_file`, `set_arena_pack` and `arena_content`, or the bot ops `list_bots` and `set_bots`, or the co-moderator ops `add_arena_comod` and `remove_arena_comod`, or the owner feature ops `install_arena_feature`, `set_arena_feature_settings` and `remove_arena_feature`, or the control ops `arena_controls`, `set_arena_privacy`, `restart_arena`, `cancel_restart` and `set_arena_messages`, or the owner script ops `list_arena_scripts`, `get_arena_script`, `set_arena_script`, `remove_arena_script`, `set_arena_script_enabled`, `arena_script_log` and `wipe_arena_script_data` (0.27.0), or the owner timer ops `get_arena_timers` and `set_arena_timers` (0.32.0), or the owner look ops `arena_zone_packs` and `set_arena_zone_pack` (0.41.0) (spec `zone-link` 0.21.0; see [Feature operations](#feature-operations), [Arenas](#arenas), [Owner writes](#owner-writes), [Owner features](#owner-features), [Bots](#bots), [Co-moderators](#co-moderators), [Arena controls](#arena-controls), [Owner scripts and timers](#owner-scripts-and-timers) and [Owner zone pack looks](#owner-zone-pack-looks)). The session is checked before the body is read; the body may then be up to 192 KiB, for a script's source, and must arrive within 30 seconds (`408 request_timeout`). Other JSON requests keep 16 KiB; the upload routes, which take a file as the body, have their own limits (an owner upload 2 MiB for a map and 5 MiB for a file or pack, an Armory file up to 5 MiB by kind) | `200 {ok: <the zone's result>}`, or for `install_feature` and `update_feature` with `Accept: text/event-stream` a stream of events. The zone's refusal is `error.code` `zone_error` with its own code in `error.zone_code` and the spec's other members of a feature or arena op's error (`stage`, `rolled_back`, `arena`, `check`, `unmet`, `settings`, `by`, `limit`, `section`, `key`, `index`, `errors`, `field`) in `error.detail`, cut to size (text to 300 characters, lists to 64 items) and at most 4 KiB in all, or `{"omitted": true}` past that; `no_binding`, `zone_offline`, `zone_busy`, `zone_timeout` are the site's |
| `GET /api/me/zones/{zone_id}/rights[?binding=]` | | `200 {ok: {zone, arenas}}`: what the account's player there (that binding, or its first) may do, asked of the zone now; `200 {ok: null}` when the zone does not offer `my_rights` (see [Staff rights](#staff-rights)). The zone's refusal is `zone_error` as for `ops`; `502 zone_bad_answer` when its answer is not a `my_rights` result |
| `GET /api/me/zones/{zone_id}/catalogue[?binding=]` | | `200 {features: [...], blocked, installed_known}`: the Foundation's feature catalogue, each entry marked for this zone (see [Feature operations](#feature-operations)) |
| `GET /api/arenas[?zone=&q=&name=&owner=&after=&limit=]` | | Public; a session is optional (a signed-in viewer also gets its own hidden and invite-only arenas). `200 {arenas: [...], next}`: the [arena directory](#the-arena-directory), active owned arenas of every linked zone that are not hidden or invite only, most recently changed first. `400 bad_request` for a bad query |
| `GET /api/zones/{zone_id}/arenas` | | Public, no session. `200 {arenas: [{name, owner, pitch, created, comods}]}`: the linked zone's active owned arenas that are not hidden or invite only, each with its co-moderators (player names in lower case, `[]` for none), by name (see [Arenas](#arenas)); `404 not_found` for a zone that is not linked |
| `POST /api/me/uploads?kind=map\|file\|pack` | the file itself as the body | `201 {name, kind, url, size, sha256, created_at, expires_at}`: kept for an owner write to name by `url` and `sha256` (see [Owner uploads](#owner-uploads)). Needs the site's `Origin` and an arena the account owns. `403 not_an_owner`, `413 too_large`, `422 invalid_file` (not a file of that kind), `429 limit_reached` (`error.detail.limit` `"per_day"`), `409 limit_reached` (`"storage"`), `507 limit_reached` (`"site"`); `404 not_found` when the site takes no uploads |
| `GET /api/me/uploads` | | `200 {uploads: [...], limits: {map, file, pack, per_day, storage, keep_days}}`, newest first |
| `DELETE /api/me/uploads/{name}` | | `204`; `404 no_such_upload` if the account has none of that name. A zone that fetched it keeps its copy |
| `GET /api/me/armory[?kind=]` | | `200 {items: [{id, kind, name, made_by, feature?, file?, url?, sha256?, sheet?, credit?, size, created_at, updated_at, kept_from?, shared?}], limits: {modes, mode_bytes, name_chars, format, files, file_bytes, file_max, prompt_chars}}`: the account's [Armory](#armory), last changed first, without bodies. `kind` is `mode`, `map`, `tileset`, `graphic`, `banner`, `mapobject` or `lvz`; `400 bad_request` for another |
| `POST /api/me/armory/files?kind=&name=&made_by=[&sheet=][&credit=]` | the file itself as the body | `201` the item, with `file`, `url`, `sha256` and `credit` if given: a map, tileset, graphic, banner, map object or level file kept in the Armory (see [Armory files](#armory-files)). `credit` is how it was made, a JSON object in the query (see [Credits](#credits)). Needs the site's `Origin`. `422 wrong_kind` (a good file of another kind: the message says what it is), `422 which_sheet` (a graphic whose size fits several stock sheets, without `sheet`), `422 invalid_file`, `422 invalid_item` (name, `made_by` or `credit`), `413 too_large`, `409 armory_full`, `507 limit_reached` (`"site"`); `404 not_found` when the site takes no uploads |
| `POST /api/me/armory` | a `foundation.mode/1` game mode | `201` the item with its `mode`. `422 invalid_item` (the message says what is wrong), `409 armory_full`, `413 too_large` |
| `GET /api/me/armory/{id}` | | `200` the item with its `mode`; `404 no_such_item` for an item that is not the account's, as for one that does not exist |
| `PUT /api/me/armory/{id}` | a `foundation.mode/1` game mode | `200` the item: it now holds this mode (a rename is a replace with a new `name`); its `id` and `created_at` stay. Errors as for `POST`, and `404 no_such_item` |
| `PATCH /api/me/armory/{id}` | `{name}` | `200` the item, renamed: any kind (a game mode's `name` in its `mode` too). The name is 1 to 48 characters, no control characters, kept trimmed; a shared snapshot keeps the old name until the item is shared again. `422 invalid_item`, `404 no_such_item`, `400 bad_request` for another member |
| `GET /api/me/armory/{id}/file` | | `200` a file item's bytes on the site's own origin, with the download headers of `/a/` (see [Armory files](#armory-files)); `404 no_such_item` for a game mode, as for an item that is not the account's |
| `DELETE /api/me/armory/{id}` | | `204`; `404 no_such_item`. It also stops sharing the item |
| `POST /api/me/armory/{id}/share` | | `200 {fid, state, reason?, shared_at, updated_at}`: shares the item in the [Foundry](#foundry), or shares it again. `404 no_such_item`, `422 invalid_item` (not credited to one of the account's own names), `409 provider_terms` (its `credit` names a provider whose terms do not allow sharing: see [Credits](#credits)), `409 taken_down`, `409 shared_full`, `429 share_limit` |
| `DELETE /api/me/armory/{id}/share` | | `204`: stops sharing it. `404 no_such_item`, `404 not_shared` |
| `GET /api/me/armory/slots` | | `200 {slots: [{slot, ship, item}], patches: [{item, cells}], cells: {id: [n]}, rules: {per_ship, ships}}`: what the account [wears](#wearing-armory-items) |
| `PUT /api/me/armory/slots` | `{slot, ship, item}` | `200` as `GET`: `item` (an id, or `null` to empty the slot) on `slot` for `ship`. `422 invalid_item` (the message says why: the wrong sheet for the slot, a ship number the slot doesn't take, a kind that isn't worn), `404 no_such_item` |
| `PUT /api/me/armory/{id}/cells` | `{cells}` | `200` as `GET /api/me/armory/slots`: the icons an item of the `icons` sheet holds (cell numbers 0 to 53; `null` or all 54 for the whole sheet). It is taken off wherever it was worn. `422 invalid_item`, `404 no_such_item` |
| `POST /api/me/armory/{id}/wear` | | `200` as `GET /api/me/armory/slots`: wears a single-icon item over the icons sheet, taking off any worn one holding one of its cells. `422 invalid_item` (a whole sheet), `404 no_such_item` |
| `POST /api/me/armory/{id}/off` | | `200` as `GET /api/me/armory/slots`: takes a worn single-icon item off. `422 invalid_item` (not worn), `404 no_such_item` |
| `GET /api/me/armory/sets` | | `200 {sets: [{id, name, created_at, items: [id]}], limits: {sets, name_chars}}`: the account's sets, oldest first, items in the order they were put in |
| `POST /api/me/armory/sets` | `{name}` | `201` the new, empty set. `422 invalid_item` (the name, or 50 sets already) |
| `PATCH /api/me/armory/sets/{id}` | `{name}` | `200` the set, renamed. `422 invalid_item`, `404 no_such_set` |
| `DELETE /api/me/armory/sets/{id}` | | `204`; its items stay in the Armory, in no set. `404 no_such_set` |
| `PUT /api/me/armory/sets/{id}/items` | `{item, in}` | `200` the set: with `in: true` the item goes at its end (out of any other set); with `in: false` it comes out. `422 invalid_item` (not in this set), `404 no_such_set`, `404 no_such_item` |
| `POST /api/me/armory/sets/{id}/apply` | `{ships?, preview?}` | `200 {steps: [{item, name, slot, ship, over, replaces, same}], skipped: [{item, name, why}], applied}`: wears the set (see [Wearing Armory items](#wearing-armory-items)), or with `preview: true` only says what it would do. `ships` maps a ship item's id to its ship (1 to 8, or 0 to leave it out). `422 invalid_item` (two ships on one ship: nothing changes), `404 no_such_set` |
| `GET /api/foundry[?kind=mode&feature=&made_by=&q=&sort=&page=]` | | Public. `200 {items: [{fid, kind, name, made_by, feature, size, shared_at, updated_at, mine?, kept?}], page, next, per_page}`: newest share first, or most kept first with `sort=kept`; `made_by` keeps one pilot's work and `q` searches names (see [Foundry](#foundry)). `400 bad_request` for another kind, a feature that is not a feature id, a maker that is not 3 to 19 characters on one line (a blank one too), a search of more than 8 words, a word over 32 characters or over 200 characters in all, a sort other than `new` or `kept`, or a page below 1 |
| `GET /api/foundry/pilots` | | Public. `200 {pilots: [{name, count}]}`: everyone who shared something in the listing, A to Z, with how many items each (names only, at most 2000); a name whose profile is hidden or doesn't show its contributions is left out. A name's `count` is what `?made_by=` lists for it. Limited with `GET /api/foundry` |
| `GET /api/foundry/{fid}` | | Public. `200` the item with its `mode`; `404 not_shared` |
| `GET /api/foundry/{fid}/file` | | Public. `200` a shared file's bytes on the site's own origin, with the download headers of `/a/`; `404 not_shared` for a game mode, as for an item that is not shared, is under review or was taken down. Limited as `GET /api/foundry/{fid}` |
| `POST /api/foundry/{fid}/keep` | | `201` the copy, now in the account's Armory. `404 not_shared`, `409 own_item`, `409 already_kept`, `409 armory_full` |
| `POST /api/foundry/{fid}/report` | `{reason, note?}` | `202 {status: "reported"}`. `422 invalid_report`, `404 not_shared`, `409 own_item`, `409 already_reported` |
| `GET /api/admin/foundry/reports` | | Admins only. `200 {items: [{item, owner_id, reports: [{rid, fid, account_id, reason, note, created_at}]}], reasons}` |
| `POST /api/admin/foundry/reports/{rid}/dismiss` | | Admins only. `204`; `404 no_such_report` |
| `POST /api/admin/foundry/{fid}/takedown` | `{reason, remove_copies?}` | Admins only. `200 {removed_copies}`. `422 invalid_report` (no reason), `404 not_shared`, `409 taken_down` |
| `GET /api/board` | | Public; a session is optional. `200 {me, staff, columns, cards, milestones, max}`: the [features board](#features-board) |
| `POST /api/board` | `{title, body?, status?}` | `200 {message, card}`: a new card. `422 invalid_card`, `429 suggest_limit` |
| `POST /api/board/vote` | `{id, vote}`: 1, -1, or 0 to take it back | `200 {message, card}`. `404 no_such_card`, `409 voting_closed`, `422 invalid_card` |
| `POST /api/board/edit` | `{id, title, body?}` | `200 {message, card}`. `403 not_yours`, `404 no_such_card`, `422 invalid_card` |
| `POST /api/board/move` | `{id, status, note?}` | Staff. `200 {message, card}`. `403 staff_only`, `404 no_such_card`, `422 invalid_card` |
| `POST /api/board/merge` | `{id, into}` | Staff. `200 {message, card}`, the card kept. `403 staff_only`, `404 no_such_card`, `422 invalid_card` |
| `POST /api/board/remove` | `{id}` | Staff. `200 {message}`. `403 staff_only`, `404 no_such_card` |
| `POST /api/board/milestones` | `{milestones: [{title, state, note?}]}` | Staff. `200 {message, milestones}`: the whole path, replaced. `403 staff_only`, `422 invalid_card` |
| `GET /api/profiles/{name}` | | Public; a session is optional. `200` the [pilot profile](#pilot-profiles). `404 no_such_pilot` when nobody holds the name, or its profile is hidden and the viewer is neither its owner nor an admin |
| `GET /api/profiles/{name}/avatar` | | Public; a session is optional. `200` the avatar's image, as a download (a ship sheet of 10 by 4 frames of 36 pixels). `404 no_such_pilot` when the pilot has no avatar, or as above |
| `GET /api/profiles/{name}/wall[?before=]` | | Public; a session is optional. `200 {posts, more, can_post, max}`: a page of the wall, newest thread first. `400 bad_request` for a bad query, `404 no_such_pilot` as above |
| `POST /api/profiles/{name}/wall` | `{text, reply_to?, as?}` | `200 {message, post}`. `404 no_such_pilot`, `404 not_your_name` (`as` is not one of the account's names), `404 no_such_post` (`reply_to` is gone or on another wall), `422 invalid_post` (also a full thread), `429 wall_limit` |
| `DELETE /api/profiles/{name}/wall/{id}` | | `204`. `403 not_yours`, `429 rate_limited`, `404 no_such_post` (also any message on a hidden wall, except to its owner and admins) |
| `POST /api/me/profile` | `{name, bio?, avatar?, show_contribs?, show_arenas?}` | `200` the profile, as its owner sees it. `404 not_your_name`, `422 invalid_profile` |
| `POST /api/admin/profiles/{name}` | `{clear_bio?, hidden?}` | Admins only. `200` the profile. `404 no_such_pilot`, `429 rate_limited` |
| `GET /api/me/friends` | | `200 {friends, incoming, outgoing, max}`: the account's [friends](#friends) and requests |
| `POST /api/me/friends` | `{name, as?}` | Asks `name` to be friends as the account's name `as`, or accepts its request. `200 {message, state, name, as, list}`: `state` is `asked` or `friends`, `list` as `GET`. `404 no_such_pilot` (also a hidden profile, unless it asked), `404 not_your_name`, `422 own_name`, `422 as_required` (it asked more than one of the account's names: say which), `409 request_limit`, `409 friend_limit`, `429 rate_limited` |
| `DELETE /api/me/friends/{name}[?as=]` | | Ends the friendship between `name` and the account's name `as` (every name of the account when left out), and removes requests between them either way. `200 {message, ended, withdrawn, declined, list}`. `404 no_such_pilot` (also a hidden profile with nothing between them), `404 not_your_name`, `404 not_friends` (nothing between them), `400 bad_request` for another query member, `429 rate_limited` |
| `GET /api/me/inbox` | | `200 {counts, notes, conversations}`: the account's [inbox](#inbox). `429 rate_limited` |
| `GET /api/me/inbox/count[?after=<note id>]` | | `200 {notes, messages, latest, latest_message, fresh}`: how much is unread (`messages` counts the conversations the inbox lists; `latest` is where the notes stand: the newest unread note's id, or the point they are read up to when none is unread, 0 for none; `latest_message` is the newest message to the account in those conversations, 0 for none, which rises with each message that comes even when `messages` stays level; it can also fall, when a name is let go or a conversation drops off the list, so a new message is a value above the highest seen), and in `fresh` up to 3 unread notes newer than `after`, newest first, when `after` is given and below `latest` (else `[]`): what the header pops up. The header passes back the `latest` it last saw, 0 when there was none, and leaves `after` out on its first check. `400 bad_request` for another query member, `429 rate_limited` |
| `POST /api/me/inbox/read` | `{upto?}` | The notes are read up to note `upto` (an `upto` past `latest` stops at `latest`), or all of them when left out; the point never moves back. `200 {notes, messages, latest, latest_message}`, `400 bad_request` for a malformed body or another member, `429 rate_limited` |
| `GET /api/me/messages?with=<name>[&as=<name>][&before=<id>]` or `?message=<id>[&before=<id>]` | | A page of one [conversation](#inbox), which marks the messages the account received in it read: with pilot `with` as the account's name `as` (its only name when left out), or the one message `message` belongs to. `200 {with, as, linked, messages, more}`. `404 no_such_pilot` (nobody holds `with` and there is no conversation with it, or a hidden profile with none), `404 not_your_name`, `404 no_such_conversation`, `422 own_name`, `422 as_required`, `400 bad_request` for neither or both of `with` and `message`, or another query member |
| `POST /api/me/messages` | `{to, as?, text}` | Sends a direct message to pilot `to` as the account's name `as` (its only name when left out). `200 {message, sent}`: `sent` is the message as in a conversation. `404 no_such_pilot` (also a hidden profile), `404 not_your_name`, `422 own_name`, `422 as_required`, `422 invalid_message` (also from a name whose profile is hidden), `429 message_limit` |
| `GET /api/names?q=<prefix>` | | `200 {names}`: up to 8 held pilot names starting with `q` (2 or more characters, any case), in name order; `[]` for a shorter `q` or one longer than any name. Hidden profiles are left out. `400 bad_request` for another query member, `429 rate_limited` |
| `GET /u/{name}` | | Public. An upload, only ever as a download (see [Owner uploads](#owner-uploads)); `404` for any other name |
| `GET /a/{name}` | | Public. An Armory file something still names, only ever as a download, on the upload host only (see [Armory files](#armory-files)); `404` for any other name |
| `GET /api/zones/{zone_id}/arena-log[?after=&arena=]` | | Public, no session. `200 {events: [{seq, at, arena, kind, owner, by, reason, change?}]}`: the linked zone's arena log as the site has it, events with `seq` above `after` (default 0), of `arena` only if given, oldest first, at most 200. `400 bad_request` for an unknown query member or a name that is not an arena name |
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
| Requests relayed to zones | account | 120 per 10 minutes |
| Feature ops that fetch or change | account and zone | 20 an hour |
| `request_arena` relayed | account, in any zone | 3 a day |
| Arena staff ops relayed | account and zone | 60 an hour |
| Owner writes relayed | account and zone | 60 an hour |
| Uploads | account | 10 per 10 minutes (and 30 a day, 40 MiB kept) |
| Armory changes (save, replace, remove, share, stop sharing, keep a copy) | account | 60 an hour (reads are not limited) |
| Foundry listing and item reads | client address | 60 a minute |
| Foundry reports | account | 10 an hour |
| Public arena directory, list and log reads | client address | 60 a minute, shared |
| Features board reads | client address | 60 a minute |
| Features board votes | account | 60 a minute |
| Pilot profile, avatar and wall reads | client address | 120 a minute, shared |
| Profile saves | account | 30 an hour |
| Wall message removals | account | 60 an hour |
| Profile moderation | admin | 120 an hour |
| Wall messages | account | one in 15 seconds, 30 an hour (`429 wall_limit`) |
| Friend requests and acceptances (refused ones too; a malformed body or name does not count) | account | 30 an hour |
| Friendships ended, requests withdrawn or turned down | account | 60 an hour |
| Direct messages | account | one in 2 seconds, 120 an hour, 10 to one pilot name before it writes back (`429 message_limit`) |
| Pilot name lookups (`GET /api/names`) | account | 120 a minute |
| Inbox reads (`GET /api/me/inbox` and `/api/me/inbox/count`, and `POST /api/me/inbox/read`; a malformed query or body does not count). The counts and the pop-ups read only the notes after the account's read point; `GET /api/me/inbox` lists the newest 40 notes, read or not ([Inbox](#inbox)) | account | 60 a minute |

Refused sign-ups (a bad name, say) do not count, and successful sign-ins do not count against the
account. A reset asked for by pilot name counts against the name, not the account's address:
a limit on the address that tripped for a name would say which name the address holds. Failed sign-ins are counted per account *and* client address, so a stranger's wrong
guesses stop only the stranger's address, and nobody can lock a pilot out by failing on purpose.

## Admins

Who is an admin is set only in the service's admin file (`SITE_ADMINS`, see the runbook), read at
start and on `SIGHUP`. Admin is by account id: a pilot name in the file stands for the account
that held it when the file was read, never whoever holds it later. Nothing in the API grants, revokes or lists admins. `GET /api/me` says
whether the signed-in account is one (`"admin": true`).

| Method and path | Body | Answer |
|---|---|---|
| `GET /api/admin/pages/{page}` | | `200`, `text/html`: the admin page `page` (1 to 64 of `a`-`z`, `0`-`9`, `-`), to a signed-in admin. To anyone else, signed in or not, and for a page that is not there, the same `404 not_found` as any path that does not exist, so the answer never says whether a page exists |

Each admin page request by a signed-in account is logged under the `admin` target with the
account id and the page (quoted, control characters escaped); signed-out requests only at
`debug`. The admin list, with the account id each name resolved to, is logged each time it is
read.

## The zone link

Zones dial `wss://<site>/link/v1` with the WebSocket subprotocol `zone-link.1` (spec `zone-link`
0.4.0 in subspace-extensions). The site's `ready` asks a known zone to catch it up on its arena
log (`arena_after`: the highest `seq` the site has, 0 for none) and for `changed` events
(`arena_changes: true`); a zone before 0.3.1 ignores both. The site also reads the log itself
with `arena_log` (`with_changes`, as the zone's first binding, a page at a time until level):
after a `welcome` (which asks for no changes), when an event comes after a gap in `seq`, and
when a catch-up sends all 2000 frames it may, so nothing in between is skipped. The routes above are off (`503 link_off`) unless the service has a
link key (`SITE_LINK_KEY`). Relayed requests are limited per account (120 per 10 minutes), zone
connections per client address (30 per 10 minutes). A zone connection must be ready within 10 seconds, at most 64 may wait
to be ready at once, and wrong bind codes are limited (5 per connection, 5 per player and 60 per zone an
hour, each followed by a 1-second pause before the zone's next frame is read).

## Feature operations

The site relays the zone link's feature ops (spec `zone-link` 0.2.1) as the account's binding,
like any op; the zone checks that binding against its own staff groups and decides. These rules
are the site's:

- **Only the Foundation's bundles.** The site reads its catalogue from `SITE_FEATURES`, the Hub's
  `features.json`. For `check_feature`, `install_feature` and `update_feature` the page names the
  bundle by `id` and `version` only; the site fills in `url`, `sha256` and `signature` from that
  entry. A request that sends any of the three is `400 bad_request`; a bundle not in the
  catalogue is `404 not_official`. Without `SITE_FEATURES` those ops are `503 catalogue_off`.
  Zones still fetch only from their own sources and install only bundles signed by a key they
  trust, so the site cannot make a zone run anything else.
- **Zone packs.** Since zone-link 0.23.0 the site also relays `list_zone_packs` and
  `configure_zone_pack`, which the zone allows only to staff with the `features` scope; its
  refusal reaches the page as `403 zone_error`. `configure_zone_pack` without `preview` is a
  change, as `configure_feature` is; with `preview` it is a read.
- **From the site's own pages.** Those three, `remove_feature`, and `configure_feature` and
  `configure_zone_pack` without `preview` need an `Origin` header that is the site's (`403 bad_origin` without one, unlike other
  requests), on top of the session cookie.
- **Waits.** The site waits 180 seconds for `check_feature`, `install_feature` and
  `update_feature` (the zone may take 60 seconds to fetch, then checks and starts the module), 60
  for `configure_feature`, `remove_feature` and `configure_zone_pack` without `preview`, 10 for
  the rest, then answers `504 zone_timeout`.
  The zone may still finish; `list_features` shows what it did.
- Feature ops count against the account's relayed requests and, those that fetch or change, also
  against 20 an hour per account and zone (see [Rate limits](#rate-limits)).

## Arenas

Since `zone-link` 0.3.0 a zone with the scope `arenas` lets its players own arenas. The site relays
the arena ops as the account's binding, like any op, and keeps the zone's public arena log.

- **The zone decides.** Any bound player may use `request_arena`, `arena_status`,
  `list_my_arenas` and `arena_log`. The staff ops (`approve_arena`, `decline_arena`,
  `suspend_arena`, `archive_arena`, `revive_arena`, `transfer_arena`, and since zone-link 0.20.1
  `adopt_arena`, which gives an arena from the zone's own configuration its first owner, and since
  0.21.0 `create_arena`, `set_arena_limit` and `list_arena_limits`) work only when the zone
  gives the bound player's group `zonelink_arenas` (and `revive_arena` for an archived arena's
  owner); the site does not know a zone's groups, so it relays them and passes on the zone's
  `forbidden`. The zone's refusals `name_refused`, `name_taken`, `limit_reached` (with
  `error.detail.limit`, `"per_player"` or `"per_day"`), `wrong_state`, `unknown_player` and
  `occupied` are `409 zone_error`.
- **Staff and limits (zone-link 0.21.0).** The zone's limits bind players, not staff. `create_arena`
  (`name`, and optionally `to`, `pitch`, `template`) makes an `active` arena for the staff player
  or another, past every limit; the zone logs it as `requested`, `approved` and `created`, so the
  site keeps it like any approved request. `set_arena_limit` (`player`, `per_player`: 0–65535, or
  `null` for the zone's `PerPlayer`) gives one player a limit of their own, and `list_arena_limits`
  lists them. `list_my_arenas` answers with `per_player`, the player's limit, or `null` for staff.
  A zone before 0.21.0 answers the new ops `unknown_op`; offer them only when `zone_info` lists
  them.
- **From the site's own pages.** `request_arena` and the staff ops (`list_arena_limits`, a read,
  aside) need the site's `Origin`, as the feature ops that change do. The site waits 60 seconds for them, 10 for the reads.
- **Limits.** On top of the account's relayed requests, `request_arena` is limited to 3 a day per
  account over all zones (a name the zone refuses, `name_taken` or `name_refused`, is not counted), and the staff ops to 60 an hour per account and zone. `create_arena` and `set_arena_limit` count as staff ops, not as requests, so staff making arenas are never held back by the 3 a day. The zone's own
  policy (one arena per player, a few requests a day) is the real limit.
- **The public log.** Zones send each change as an `arena_event` frame. The site keeps the last
  2000 events of each zone and the state, owner and creation time each implies, for at most 1000
  arenas per zone (active ones kept longest); a malformed event closes the connection, a repeat
  (same `seq`) changes nothing, and a different event under a `seq` the site has (the zone's log
  started again) is not kept and is logged. Since 0.3.1 each frame carries the arena's `record`,
  which the site takes whole (owner, state and pitch). For a zone that does not send records yet,
  the site takes them from the arena records in relayed answers instead, until its connection sends
  one. The public list and log show only player names (in lower case),
  arena names, kinds, times, pitches and the zone's public reasons, never anything about accounts
  or addresses. Unlinking or revoking a zone removes them. A player asking for an arena should be
  told that their pitch and the decision will be public.
- **Text shown publicly.** Zone names, pitches and reasons are shown only if they have no control
  characters (Cc) and no format characters (Cf: bidi overrides and isolates, zero-width spaces,
  the byte order mark and the like). Two Cf uses are kept, because emoji need them: a zero width
  joiner (U+200D) between two emoji (a family, a rainbow flag; the first may end in a skin tone or
  U+FE0F), and tags (U+E0020–E007F) in a flag tag sequence (U+1F3F4, tag digits or small letters,
  then U+E007F, as in the flag of England). A lone or misplaced joiner or tag is refused. A reason
  that breaks these rules is shown as `null`, and its event is still in the log.
- **Changes.** A `changed` event (0.4.0) is kept as its summary only: `what` and, for that
  `what`, `settings` (`section`, `key`, `value`), a file's `name`, `size` and `sha256`, or the
  `pack`'s `id`, `version` and `sha256`, text cut to size. Anything else the zone sends with it,
  a URL included, is dropped. The public log shows it as `change`.

### The arena directory

`GET /api/arenas` lists the active owned arenas of every linked zone, from what the site keeps of
their arena logs. Requested, declined, suspended and archived arenas are never listed, nor are hidden
and invite-only ones (zone-link 0.16.0 privacy, from the arena's latest `privacy` change in the
log), except that `name` finds a hidden arena (anyone who knows its name may enter it, and a
page that plays one looks it up so), and a signed-in viewer also gets its own: the hidden and
invite-only arenas it owns or helps with as a co-moderator, by a binding in their zone. That answer
is `Cache-Control: private`; every answer says `Vary: Cookie`. An arena whose latest privacy
change the site had already dropped from its log (it keeps the latest 2000 events of each zone)
when it began keeping privacy shows as open until its privacy changes again. It never asks
a zone anything: a zone's name and play address and an arena's players are what the zone said in the
last answers the site relayed for a signed-in page (`zone_info` and `list_arenas`).

| Query | Meaning |
|---|---|
| `zone` | Only this zone's arenas (a zone id). |
| `q` | Only arenas whose name or pitch holds this text, ASCII letters in any case; at most 64 characters, on one line. |
| `name` | Only arenas of exactly this name (one per zone; with `zone`, at most one), ASCII letters in any case: a page that wants one arena's entry (its `join`) asks for it by name, rather than searching with `q`. 1 to 64 characters, on one line. |
| `after` | The page after this one: a page's `next`, as given. |
| `owner` | Only the arenas of this Foundation pilot, for the pilot's profile: arenas whose owner is this name (ASCII letters in any case) in a zone where that name is bound to the account holding the pilot name now. A zone's player of the same name who is not that pilot never counts, and neither do the account's other names, so the answer says nothing the profile doesn't already. 3 to 19 characters, on one line. |
| `limit` | At most this many, 1 to 100 (default 50). |

Each entry:

```json
{
  "zone": {"id": "z1", "name": "Vega Station"},
  "arena": "duel-pit",
  "owner": "nova",
  "pitch": "One on one, warbirds only.",
  "created_at": 1800000003,
  "changed_at": 1800000003,
  "players": 2,
  "join": "https://play.example.org/vega?arena=duel-pit"
}
```

- `zone.name` is `null` until a relayed `zone_info` gives one: 1–64 characters, shown as
  [text shown publicly](#arenas) must be. A name that breaks these rules clears the one the site
  had.
- `pitch` and `created_at` are `null` when the site has not seen them. A pitch that breaks those
  rules is kept as `null` on all the site's public arena pages; the arena itself is still listed.
- `players` is `null` unless a relayed `list_arenas` counted them in the last 10 minutes.
- `join` is a link to play in the arena, from the `play_url` of the zone's last relayed
  `zone_info` (`zone-link` 0.7.0): `play_url?arena=<name>`, or `&arena=` when `play_url` already
  has a query, the name percent-encoded. It is `null` when the zone gave no `play_url` or one that
  breaks the spec's rules (an `https` address of at most 512 printable ASCII bytes, with a plain
  host and optional port, no credentials and no fragment); such a `zone_info` clears the one the
  site had.

The order is `changed_at`, newest first, then zone id and arena name, so a page boundary is exact.
`changed_at` is the time of the arena's last event as the zone gives it, but never later than when
the site received it, so a zone cannot keep its arenas at the top by dating events in the future.
The public log keeps the zone's own times.
`next` is `null` on the last page. Only the public fields above are listed: no account, email,
binding or upload URL.

Answers carry `Cache-Control: public, max-age=60` and an `ETag`. An `If-None-Match` that matches
gets `304`. The directory shares the public arena pages' rate limit.

## Owner writes

Since `zone-link` 0.4.0 an arena's owner (or staff) may change the arena itself: owner settings,
its map, its level files and a cosmetic pack. The site relays `set_arena_settings`,
`set_arena_map`, `add_arena_file`, `remove_arena_file`, `set_arena_pack` and `arena_content` like
the other arena ops; the zone decides who may write what (`OwnerWrites`, `OwnerSettings`,
`Sources`) and checks every file it fetches.

- **From the site's own pages.** The five writes need the site's `Origin`; `arena_content` is a
  read and does not, and nor does a dry run of `set_arena_settings` (`dry_run` `true`, 0.14.0),
  which changes nothing and is relayed as a read ([Owner zone pack looks](#owner-zone-pack-looks)).
- **Waits.** 90 seconds for `set_arena_map`, `add_arena_file` and `set_arena_pack` (the zone gives
  a fetch 30 seconds, then checks the file and waits its turn), 60 for the other writes.
- **Limits.** 60 writes an hour per account and zone, apart from the staff ops; the zone's
  `WritesPerMinute` is the real limit.
- **Refusals.** `bad_value` (with `error.detail.section` and `key`), `invalid_file`,
  `invalid_pack` (with `error.detail.check`), `has_scripts`, `not_cosmetic`, `source_denied` and
  `hash_mismatch` are `422 zone_error`; `pack_conflict` and `limit_reached` (`"per_minute"`,
  `"files"`) `409`; `no_such_file` `404`; `fetch_failed` `502`.

## Bots

Since `zone-link` 0.6.0 a zone can run headless bots in an arena. The site relays `list_bots` and
`set_bots` like the other arena ops; the zone decides who may (the owner of an open arena when its
`OwnerWrites` lists `bots`, and staff whose global group has `zonelink_arenas` in any arena) and
applies a `set_bots` call's changes all or none.

- **From the site's own pages.** `set_bots` needs the site's `Origin`; `list_bots` is a read and
  does not.
- **Waits and limits.** `set_bots` waits 60 seconds and counts with the owner writes, 60 an hour per
  account and zone; the zone's `WritesPerMinute` is the real limit. `list_bots` waits like the reads.
- **Refusals.** `error.detail.index` says which change was refused, from 0. `bad_team` and
  `no_such_region` are `422 zone_error`; `not_running`, `bots_off`, `name_refused`, `name_taken`
  and `limit_reached` (`"per_minute"`, `"bots"`, `"bots_per_player"`, `"matches"`) `409`;
  `no_such_bot` `404`.
- **The arena log.** A `changed` event's `what` is open since 0.6.0: the site keeps a summary of
  the kinds it knows (`settings`, `map`, `file_added`, `file_removed`, `pack`, the
  `feature_installed`, `feature_settings` and `feature_removed` of 0.5.0, and `bots` with the
  names `added`, `removed` and `set` and the `matches` set), and keeps any other well-formed kind
  with its `what` alone, so a newer zone never costs an arena its record.

## Owner features

Since `zone-link` 0.5.0 an arena's owner may add a feature (a game mode, say) to their own open
arena, change its settings there and take it out again, when the zone's operator lists that
feature for owners; since 0.10.0 its co-moderators may change its settings too. The site relays
`install_arena_feature` (`{name, id, version, settings?}`), `set_arena_feature_settings` (`{name,
id, settings}`, a `null` value removing a key) and `remove_arena_feature` (`{name, id}`) like the
other arena ops; the zone decides who may, and which settings an owner may set (those the bundle's
`[owner]` names, within its limits).

- **Only official bundles.** As for `install_feature`, the page names the bundle by `id` and
  `version`, and the site fills in its `url`, `sha256` and `signature` from its catalogue; a
  request that names them itself is `400`, and one not on the list `404 not_official`.
- **Stages.** With `Accept: text/event-stream`, `install_arena_feature` answers with its stages as
  server-sent events, as `install_feature` does. The site waits 180 seconds for it, 60 for the
  other two.
- **From the site's own pages.** All three need the site's `Origin`, except a dry run of
  `set_arena_feature_settings` (`dry_run` `true`, 0.30.0), which changes nothing and is relayed
  as a read ([Owner zone pack looks](#owner-zone-pack-looks)).
- **Limits.** All three count with the owner writes, 60 an hour per account and zone, as the zone
  counts them towards its `WritesPerMinute`; a dry run does not.
- **Refusals.** `not_for_owners` (a bundle with no `[owner]` table), `bad_settings` (with
  `error.detail.settings`), `unmet` and the bundle checks are `422 zone_error`;
  `already_installed`, `not_installed`, `wrong_version` (another version is installed),
  `in_use`, `blocked`, `pack_conflict`, `wrong_state` and `limit_reached` (`"per_minute"`, or
  `"features"` at the arena's `FeaturesMax`, or `"arenas"` for a feature in 64 arenas already)
  are `409`; `forbidden` (the operator does not list the feature for owners) is `403`. The
  errors carry `stage` and `rolled_back` as the feature ops' do.
- **The arena log.** Their `changed` events are kept as summaries: `feature_installed` with `id`
  and `version`, `feature_settings` and `feature_removed` with `id` (the settings themselves are
  not kept).

## Co-moderators

Since `zone-link` 0.10.0 an arena's owner may name a few other players as its co-moderators, who
may change the arena's settings, its features' settings and its bots as the owner may. The site
relays `add_arena_comod` and `remove_arena_comod` (`{name, player}`) like the other arena ops; the
zone decides who may (the owner, and staff whose global group has `zonelink_arenas`, and for
`remove_arena_comod` the co-moderator it names, stepping down) and passes on its `forbidden`.
A co-moderator uses the arena ops the zone allows them with their own binding, as an owner does.

- **From the site's own pages.** Both need the site's `Origin`, and wait 60 seconds.
- **Limits.** `add_arena_comod` counts with the owner writes, 60 an hour per account and zone, as
  the zone counts it towards its `WritesPerMinute`. `remove_arena_comod` counts with the staff
  ops, 60 an hour per account and zone; the zone does not limit it, so a co-moderator can always
  step down.
- **Refusals.** `wrong_state` (the arena is not active, or the player is its owner or already a
  co-moderator), `unknown_player` and `limit_reached` (`"per_minute"`, or `"comods"` at the zone's
  `CoModsMax`) are `409 zone_error`; `not_comod` (`remove_arena_comod` naming a player who is not
  one) is `404`.
- **My zones.** `list_my_arenas` answers, as the zone gives them, with `helping` besides `arenas`:
  the records of the arenas the player is a co-moderator of, left out when there are none.
- **The records.** The site keeps each arena's co-moderators with its record: from a record's
  `comods`, which it takes whole, and from the arena log's `changed` events with `what`
  `comods`, kept as their summary (`added` or `removed`, a player name in lower case). A
  `transferred` event clears them, as the zone does, and so does a new request for a declined
  arena's name. For a zone that does not send records yet, the records in relayed answers,
  `helping` included, give them instead. The public list of a zone's arenas shows them as
  `comods`.

## Arena controls

Since `zone-link` 0.16.0 an arena's owner, its co-moderators and staff may run the arena beyond
its settings: who may enter it and whether it is listed, a restart now or at a set time, and its
greeting and timed messages. The site relays `arena_controls` (`{name}`), `set_arena_privacy`
(`{name, privacy, invited?}`), `restart_arena` (`{name, at?}`), `cancel_restart` (`{name}`) and
`set_arena_messages` (`{name, greeting?, timed?}`) like the other arena ops; each answers the
arena's controls (`privacy`, `invited`, `restart_at`, `greeting`, `timed`). The zone decides who
may (the owner and staff for all of them; co-moderators of an active arena for all but
`set_arena_privacy`) and which kinds its operator allows (`OwnerControls`), and passes on its
`forbidden`.

- **From the site's own pages.** The four that change an arena need the site's `Origin` and wait
  60 seconds; `arena_controls` is a read and does not.
- **Limits.** The four count with the owner writes, 60 an hour per account and zone, as the zone
  counts them towards its `WritesPerMinute`; `arena_controls` counts only towards the account's
  requests.
- **Refusals.** `wrong_state` (the arena is not active), `unknown_player` (with `index`, the
  name's place in `invited`), `not_running` (a restart now of an arena that is not live),
  `no_restart` (`cancel_restart` with none set) and `limit_reached` are `409 zone_error`;
  `limit_reached` says which in `limit`: `"per_minute"`, `"invites"`, `"messages"`,
  `"message_secs"` (with `index`, the timed message's place) or `"restarts"`. `bad_time` (an `at`
  not in the next seven days) is `422`.
- **The log.** The `changed` events of the control ops are kept as their summary only: `what`
  `privacy` with `privacy` and `invited` (how many names, never the names), `restart` with `at`
  (`null` when cancelled), `restarted`, and `messages` with `greeting` (whether there is one) and
  `timed` (how many), never the text.

## Owner scripts and timers

Since `zone-link` 0.27.0 an arena's owner may keep up to eight Lua scripts in their arena, which
the zone compiles before it keeps them and runs in its sandbox; since 0.32.0 an arena may have up
to 16 HUD timers. The site relays the **owner script ops** `list_arena_scripts` (`{name}`),
`get_arena_script` (`{name, script}`), `set_arena_script` (`{name, script, source}`),
`remove_arena_script` (`{name, script}`), `set_arena_script_enabled` (`{name, script, enabled}`),
`arena_script_log` (`{name, script?}`) and `wipe_arena_script_data` (`{name, confirm}`), and the
**owner timer ops** `get_arena_timers` (`{name}`) and `set_arena_timers` (`{name, timers}`), like
the other arena ops, and passes on the zone's answers whole. The zone decides who may (the owner
and staff; a co-moderator reads scripts and never changes them, and timers as its rights say) and
whether its operator allows it (`OwnerScripts`, `OwnerWrites`), and passes on its `forbidden`.

- **From the site's own pages.** `set_arena_script`, `remove_arena_script`,
  `set_arena_script_enabled`, `wipe_arena_script_data` and `set_arena_timers` change an arena,
  so they need the site's `Origin`; the four that read do not.
- **Limits.** Those five count with the owner writes, as the zone counts them towards its
  `WritesPerMinute`; the reads count only towards the account's requests.
- **A script's source.** Up to 64 KiB of UTF-8, so this route takes a body of up to 192 KiB.
- **Refusals.** `compile_failed` (with `errors`, the compiler's first error as
  `[{"line", "message"}]`) and `bad_timer` (with `index`, the timer's place in `timers`, and
  `field`, the member that breaks the rules) are `422 zone_error`; `no_such_script` is `404`;
  `too_large` is `413`; `limit_reached` is `409`, with `limit` `"scripts"` or `"timers"`.
- **The log.** Their `changed` events are kept as their summary only: `what` `script` with
  `script`, `sha256` (`null` once removed) and `enabled`, never the source; `script_data`, a
  wipe, alone; and `timers` with `timers`, how many the arena has, never their text.

## Owner zone pack looks

Since `zone-link` 0.41.0 an arena's owner may set their own arena's values for the look of one of
the zone's packs. The site relays the **owner look ops** `arena_zone_packs` (`{name}`), the zone's
packs that declare a look with the values set for the zone and for the arena, and
`set_arena_zone_pack` (`{name, pack_id, settings, dry_run?}`), like the other arena ops, and
passes on the zone's answers whole. The zone decides who may (the owner, co-moderators and staff
as its rights say) and whether its operator allows it (`OwnerWrites` `look`).

- **From the site's own pages.** `set_arena_zone_pack` changes an arena, so it needs the site's
  `Origin`; `arena_zone_packs` does not.
- **Limits.** `set_arena_zone_pack` counts with the owner writes, as the zone counts it towards
  its `WritesPerMinute`; `arena_zone_packs` counts only towards the account's requests.
- **Dry runs.** With `dry_run` `true`, `set_arena_zone_pack`, `set_arena_settings` and
  `set_arena_feature_settings` change, count and log nothing at the zone, so the site relays
  them as reads: they need no `Origin`, count only towards the account's requests, and wait the
  read timeout.
- **Refusals.** `bad_settings` (with `settings`) is `422 zone_error`; `no_such_pack` is `404`;
  `name_refused` is `409`, as for the other owner ops.
- **The log.** A `changed` event with `what` `zone_pack` is kept as its summary only: `pack_id`
  and `keys`, the look values' names that the change set or removed (at most 64, each cut to 48 characters, in byte order),
  never their text.

## Staff rights

Since `zone-link` 0.28.0 a zone's staff have the classic levels (`default`, `mod`, `smod`,
`sysop`), and staff whom the zone names for one arena may use the owner ops there at their level.
`GET /api/me/zones/{zone_id}/rights` asks the zone `my_rights` for the account's player, so a page
shows each player the tools they have:

```json
{"ok": {
  "zone": {"group": "default", "level": "default", "capabilities": []},
  "arenas": [
    {"arena": "skyhall", "group": "arenaowner", "level": "smod", "from": "owner",
     "record": "active",
     "staff": {"group": "mod", "level": "mod",
               "capabilities": ["arena_bots", "arena_controls", "arena_settings"]},
     "capabilities": ["arena_bots", "arena_settings"]}
  ]
}}
```

- **`zone`** is the player's zone-wide group, its level and its capabilities; **`arenas`** has one
  entry for each arena where they have an arena group or own or co-moderate a record, sorted by
  name, with their effective group there, its level, where it comes from (`zone`, `staff`, `owner`
  or `comod`), the record's state when it is theirs, and the capabilities that hold for an op
  naming that arena. An arena with no entry has the zone-wide group's. Since 0.28.1 an entry from
  the staff list names the base name it covers (`duel` also covers `duel2`), and `(public)` the
  zone's public arenas; an owner's or co-mod's entry names exactly the record's arena.
- **`staff`** (since 0.34.0) is the staff list's line for the player for that arena on its own:
  its group, its level and the capabilities it gives in an arena (never a zone-wide-only one:
  `zonelink_zone`, `zonelink_link`, `zonelink_features`, `zonelink_arenas`), or `null` when the
  staff list has no line for them there. A zone before 0.34.0 gives none, and the entry then has
  no `staff` member at all: that is not `null`, it means the site can't tell.
- **Which entry an arena takes.** To find the rights for an arena, look up its entry from the
  arena's side: a public arena (an all-digit name, such as `0`) takes the `(public)` entry; a
  numbered copy (`duel2`) with no record of its own takes only what the staff list gives under
  its base name (`duel`); any other arena takes the entry with its own name. A record counts only
  in the arena it names: an owner's or co-mod's entry names exactly the record's arena, and the
  record's group and capabilities do not carry to the copy. So a numbered copy with no entry of
  its own takes its base entry's `staff`: what holds there is `zone`'s capabilities together with
  that `staff`'s, and only `zone`'s when `staff` is `null`. When the base entry has no `staff`
  member (a zone before 0.34.0), the answer cannot say what carries to the copy, so a page should
  not offer owner tools in a copy on its strength. The zone decides each request either way. An
  arena with none of these has the zone-wide group's.
- **The site trusts nothing beyond the answer.** A level, source or record state the site does not
  know is `null`, and capability names the spec does not have are left out. A second entry for an
  arena (the first stands), or one without an arena name, group or capability list, is left out.
  An entry's `staff` that is neither `null` nor an object with a group and a capability list is
  left out of the entry, which then reads as from a zone before 0.34.0; a zone-wide-only
  capability in it is left out.
  An answer with more than 4096 arena entries is `502 zone_bad_answer`.
- **Use this route, not `ops`.** `POST .../ops` with `op: "my_rights"` relays the zone's answer as
  it came, unread and unfiltered. Pages show rights from `GET .../rights` only.
- **Group names are the zone's text.** A group name is 1 to 64 characters with no control
  characters, but it may hold bidirectional characters (right-to-left marks, overrides,
  isolates). A page shows it isolated (in its own `<bdi>`, or `unicode-bidi: isolate`) so it
  cannot reorder the text around it.
- **Nothing is kept.** Each call asks the zone again; a page asks again rather than remember. A
  capability does not make an op succeed: the zone checks every request afresh, with its
  operator's switches.
- **Older zones.** A zone before 0.28.0 lists no `my_rights` in its ops, and the answer is
  `{"ok": null}`: offer the tools as before and let the zone decide.
- **Limits.** Each call counts towards the account's zone requests, as `ops` does.

## Owner uploads

An owner write names a file by URL. With `SITE_UPLOADS` the site keeps files owners upload and
serves them for zones to fetch: a zone lists the upload host in `[Arenas] Sources` to take them.
What owners upload is untrusted, so:

- **Who.** A signed-in account, from the site's own pages (`Origin` required) that owns an arena, or has
  asked for one, in a linked zone (by one of its bindings, as the zone's log says; anyone else
  is `403 not_an_owner`). 10 per 10 minutes, 30 a day (removing uploads does not give any
  back), and at most 40 MiB kept per account. A map is at most 2 MiB, a level file 5 MiB, a pack
  5 MiB; larger is refused before or while it is read.
- **The site's room.** All uploads together hold at most `SITE_UPLOADS_MAX` (default 2 GiB),
  and an upload that would leave less than 1 GiB free on the disk is refused (on Unix): both
  are `507 limit_reached` with `error.detail.limit` `"site"`.
- **What.** The site checks each file for its kind before it keeps it: a map's tileset and tiles,
  a level file's headers (sections, names, at most 16 MiB unpacked, nothing after the last), a
  pack's zip structure. The zone checks it again in full. Anything else is `422 invalid_file`, and
  nothing is kept.
- **Where.** Under a random name (`<32 hex digits>.lvl|lvz|zip`) that says nothing about the
  account, in a folder of its own. It is written aside, recorded, then put in place, so a name is
  only ever served whole.
- **How it is served.** `GET /u/{name}` serves only recorded names, as `application/octet-stream`
  with `Content-Disposition: attachment`, `X-Content-Type-Options: nosniff` and
  `Content-Security-Policy: default-src 'none'; sandbox`: never as a page. `SITE_UPLOADS_URL`
  must be on another host than the site, and `/u/` answers only requests whose `Host` is that
  URL's host (`404` otherwise), so nothing an owner uploads comes from the site's origin.
- **How long.** 30 days; a zone keeps its own copy once it has fetched one. The hourly
  housekeeping removes older uploads, and files in the folder that no account holds (its account
  was removed, or an upload stopped half way) once they are an hour old.

### Progress as events

`install_feature` and `update_feature` posted with `Accept: text/event-stream` are answered `200`
with server-sent events once the request is on its way to the zone. Refusals before that (no
session, no binding, offline, rate limited, not in the catalogue) are ordinary JSON errors.

```text
event: progress
data: {"stage":"fetching"}

event: progress
data: {"stage":"checking"}

event: done
data: {"ok":{"feature":{...}}}
```

Stages are `fetching`, `checking`, `installing` and `starting`, in that order, each at most once
(a stage may be missing): the site drops a stage the zone repeats or sends out of order. The stream ends with one `done` (`{ok}`, the zone's result) or one
`failed` (`{error}`, as in a JSON answer, with `error.detail.stage` saying where it stopped) and
then closes. A page that goes away does not stop the op.

### The catalogue

`GET /api/me/zones/{zone_id}/catalogue` asks the zone for `zone_info` and, if the zone has the
`features` scope, `list_features`, then answers every catalogue entry as the list has it, plus:

| Member | Meaning |
|---|---|
| `installed` | The version installed in this zone, or `null`. |
| `runnable` | `true` if it can run here in some scope it allows, `false` if not, `null` if the zone does not report what it can run. |
| `unmet` | With `runnable` `false` from resolving: every reason, `{kind, name, need, have}`, as the spec `feature-bundle` resolves a bundle against a zone (`server_api`, `module_api`, `module_taken`, `module_changed`, `capability`, `feature`, `scope`). |
| `reason` | A sentence for the page when `runnable` is not `true`, or `null`. |

`blocked` is `list_features`'s (the zone must be recovered before any change). A zone without the
`features` scope has every entry `runnable` `false`. When the zone refuses `list_features` to the
account's binding (it has no feature rights there: `forbidden` or `scope_denied`, or
`owner_route_removed` for an arena's owner when the zone's `OwnerMay` is `listed`), the catalogue
still comes, with
`installed_known` `false`, `blocked` `null`, and every entry `installed` and `runnable` `null`.

The site resolves from `zone_info`'s `server_api`, `capabilities` (`{name: version}`) and
`modules` (`{module_id: feature_id or null}`), which a zone sends with the `features` scope from
zone-link 0.2.1, and `list_features`'s installed versions. A zone that does not send those three
members, or sends them partly or malformed (the spec's `zone_facts`), gets `runnable` `null`.

### `features.json`

The Hub builds the catalogue; the site reads only this much of it:

```json
{"format": 1, "features": [
  {"id": "example.round-mode", "version": "0.2.0",
   "url": "https://example.org/features/files/example.round-mode-0.2.0.feature.zip",
   "sha256": "<64 lower-case hex digits>",
   "signature": "<the text of the bundle's signature file>",
   "module": {"id": "round_mode", "api": "0.4.0"},
   "requires": {"server_api": ">=0.4, <1", "server": ["ledger>=1"], "features": []},
   "uses": {"scope": ["zone", "arena"]}}
]}
```

`id`, `version`, `url` (`https://`), `sha256` and `signature` (at most 512 characters) are
required. When `SITE_PUBLIC_ORIGIN` is itself `http://` on this machine (the host written exactly
`localhost`, `127.0.0.1` or `[::1]`, with an optional port: a test stack), `url` may also be
`http://` on one of those hosts, with an optional port and a path, as a zone's `[Features] Sources`
takes a loopback source (oss-server docs/zone-link.md); a site on any other origin takes
`https://` only; `module`, `requires` and `uses.scope` (default both scopes) are as in the bundle's
`feature.toml`. Any other member (a name, a summary, the publisher's key, `[uses]`) is passed to
the page as it is. An entry that breaks these rules, or repeats an `id` and `version`, is left
out and logged. The file is read again when it changes; one that cannot be read keeps the last
good list.

## Armory

An account's Armory holds what it keeps on the site for itself. Nothing in it is public, and an
item that is not the caller's answers `404 no_such_item`, as one that does not exist. This
version keeps **game modes**, as the game mode wizard saves them:

```json
{
  "format": "foundation.mode/1",
  "name": "Fast duel",
  "made_by": "Nova",
  "feature": {"id": "foundation.duel", "version": "0.2.0"},
  "settings": {"rounds": 3, "sudden_death": true},
  "placed": {"map_sha256": "<64 hex digits>", "settings": {"arena_box": [10, 10, 40, 40]}},
  "graphics": {"flag": {"from": "mine", "id": "<an Armory item id>", "name": "Gold flag"}}
}
```

| Member | Rule |
|---|---|
| `format` | `"foundation.mode/1"`. |
| `name` | 1 to 48 characters, no control characters; kept trimmed. |
| `made_by` | One of the account's own pilot names, in any case; kept as the account spells it. Replacing a copy kept from the [Foundry](#foundry) may also keep its maker's name. |
| `feature` | `{id, version}`: the feature the mode configures, by the `feature-bundle` id (1 to 64 of `a`-`z`, `0`-`9`, `.`, `_`, `-`) and version (`major.minor.patch`) rules. It need not be in the Hub's catalogue: zones also offer their operator's own modules. |
| `settings` | The owner settings that differ from the feature's defaults, at most 200. A key is 1 to 64 printable characters with no space; a value is a string, a number, `true` or `false`, or a list of numbers or of lists of numbers (a region, a path), at most 512 numbers. |
| `placed` | Optional. Map-bound settings (`settings`, as above) and the SHA-256 of the map they were placed on (`map_sha256`, lower-case hex), so a page can tell whether they fit another arena's map. |
| `graphics` | Optional. The owner's pick for each graphics slot of the mode's bundle (the flag, the Escort beacon: the site's slot table says which a bundle has), at most 8, by slot id (1 to 32 of `a`-`z`, `0`-`9`, `_`, `-`). A pick is `{"from": "stock"}` (the slot's stock picture, or the game's own), or `{"from": "mine" \| "foundry", "id", "name"}`: a file in the owner's Armory or a Foundry share, by its id (1 to 64 of `A`-`Z`, `a`-`z`, `0`-`9`, `_`, `-`), with an optional `name` of at most 48 characters and no control characters, shown on the pick. Nothing else may be in a pick. The site doesn't check that the file exists or fits the slot: that is checked when the mode is applied. A Foundry share and a kept copy carry the picks as they are. |

Nothing else may be in the object, and it is at most 16 KiB. The site checks the shape only: the
zone checks every setting again when the mode is installed, as for any owner install. An
account keeps at most 100 modes; replacing one does not count as keeping another. Item ids are
16 random base64url characters and say nothing about the account. Removing an account removes
its Armory.

An item kept from the Foundry has `kept_from`, the Foundry id it came from. A shared item has
`shared`: its Foundry id (`fid`), `state` (`shared`, `under_review` or `taken_down`), staff's
`reason` when taken down, `shared_at` and `updated_at`.

## Armory files

The Armory also keeps files, uploaded raw to `POST /api/me/armory/files` with the item's `kind`,
`name` and `made_by` (one of the account's own pilot names) in the query. Each is checked from
its bytes first, then by kind; a good file of another kind is refused with what it is ("This is
a tileset, not a map.").

| Kind | What it is | Largest |
|---|---|---|
| `map` | A `.lvl`, checked as for [owner uploads](#owner-uploads): an optional tileset, then whole tiles on the map. | 2 MiB |
| `tileset` | A 304×160, 8-bit BMP. | 64 KiB |
| `graphic` | A BMP or PNG exactly the size of a stock sheet, below. The item's `sheet` names which. | 2 MiB |
| `banner` | A 12×8, 8-bit BMP. A full 256-colour palette makes one 1,174 bytes. | 2 KiB |
| `lvz` | A `.lvz` checked as for [owner uploads](#owner-uploads). Section headers, names and sizes must account for the whole file. The site does not unpack the sections. | 5 MiB |
| `mapobject` | A BMP or PNG of any size up to 1024×1024: an image a zone places on a map (an LVZ image, such as an escort beacon). Only when the upload asks for it: an image the size of a stock sheet is a map object if `kind=mapobject`. | 1 MiB |

The stock sheets a graphic can stand in for (pixel size, frame size): `ships` 360×1152 (36×36),
`ship1` to `ship8` 360×144 (36×36), `bullets` 20×50 (5×5), `bombs` 160×208 (16×16), `mines`
160×128 (16×16), `shrapnel` 80×48 (8×8), `prizes` 160×16 (16×16), `explode0` 112×16 (16×16),
`explode1` 288×288 (48×48), `explode2` 320×880 (80×80), `empburst` 400×160 (80×80), `warp`
288×144 (48×48), `exhaust` 304×32 (16×16), `trail` 160×80 (16×16), `rocket` 312×48 (24×24),
`repel` 480×192 (96×96), `shield` 160×16 (16×16), `super` 160×16 (16×16), `powerb` 160×48
(16×16), `goal` 144×32 (16×16), `flag` 160×32 (16×16), `warppnt` 160×16 (16×16), `wall` 160×32
(16×16), `over1` 240×32 (16×16), `over2` 320×96 (32×32), `over3` 240×32 (16×16), `over4`
480×192 (96×96), `over5` 320×480 (80×80), `gradient` 14×8, and the screen and HUD sheets: `engyfont` 160×24 (16×24, the
energy digits), `hlthbar` 232×28 (116×28), `icons` 234×144 (26×24), `icondoor` 132×26 (11×13),
`tallfont` 384×192 (8×12) and `colors` 128×40 (one frame). Where sheets share a size
(`ship1`–`ship8`; `prizes`, `shield`, `super`, `warppnt`; `flag`, `wall`; `over1`, `over3`;
`repel`, `over4`), the upload names one with `sheet`, or is refused with `which_sheet` and the
names that fit. Only the headers are read: previews are the browser's own work, and a zone or
client that uses a file checks it again.

- **Storage.** Files are kept in the uploads folder's `armory/`, under random names, once per
  content: an item, a shared snapshot and every kept copy of the same bytes name the same file
  (`file`, served at `url`). A file is served while something names it. The tidy removes files
  nothing names (an hour after they were kept, so an upload under way is safe); the 30-day
  upload tidy does not touch them.
- **Limits.** An account keeps at most 300 file items of at most 200 MiB together; a kept copy
  counts too. Armory files count with owner uploads against the site's total (`SITE_UPLOADS_MAX`)
  and the free-space floor; bytes the site already keeps take no more room. Uploads are Armory
  changes for the rate limit.
- **Serving.** `GET /a/{name}` answers only on the upload host (`SITE_UPLOADS_URL`'s; the path
  is that URL's with `/a` for its last part), with the same download headers as `/u/`. That
  stays for zones and downloads: with `Cross-Origin-Resource-Policy: same-origin` and no CORS,
  the site's own pages can neither `fetch` it nor show it in an `<img>`.
- **On the site's origin.** For previews and the map editor, the site's pages read a file's
  bytes from `GET /api/me/armory/{id}/file` (the account's own) and `GET /api/foundry/{fid}/file`
  (a shared one), same-origin, with the same download headers.
- **Rename.** `PATCH /api/me/armory/{id}` with `{name}` renames a file as it does a game mode.
- **Add to my arena.** A map's `url` and `sha256` are what an owner's map write names, so a map
  in the Armory needs no fresh upload; the zone fetches and checks it as for any owner write.
- A file is not replaced: `PUT /api/me/armory/{id}` is for game modes, and answers
  `422 invalid_item` for a file. The Foundry routes work for every kind; a shared file's listing
  has its `file`, `url`, `sha256`, `sheet` and `credit`.

### Credits

A file may say how it was made, with `credit` in the upload's query: a JSON object,
percent-encoded. It is kept with the item (a rename keeps it), copied into the shared snapshot
when the item is shared, and into every copy kept from the Foundry. An item uploaded without one
has no `credit`.

| Member | |
|---|---|
| `source` | Required. `procedural` (a generator, from a seed), `picture` (from a picture the maker drew or loaded), `model` (rendered from a 3D model), `prompt` (an image service, from a prompt) or `restyle` (an image service's restyle of a picture). |
| `provider` | The service or generator, as a short id such as `pixellab`, `tripo` or `shiplab`: 1 to 32 of `a`–`z`, `0`–`9`, `.`, `_`, `-`. Required for `prompt` and `restyle`. |
| `model` | The model or generator version: 1 to 64 characters, no control characters. |
| `prompt` | The prompt it was given: at most 500 characters (`limits.prompt_chars`), no control characters but line breaks; kept trimmed, and dropped when empty. |
| `made_at` | When it was made, in Unix seconds. |

Any other member, or a credit that breaks a rule, is `422 invalid_item`, checked before the file
is read. Whether a provider's output may be shared is the site's call: a provider named in
`SITE_SHIPLAB_SHARE_BLOCKED` (provider ids separated by commas; none by default) has terms that
do not allow it, and sharing such a file is `409 provider_terms`. It still may be kept in the
Armory. The list is for a provider whose terms change; the services the site uses today allow
sharing what they made for a paying account.

## Wearing Armory items

What an account wears from its Armory in place of the stock graphics: the website's previews
show it (a client may read it later; no zone does yet). Every write needs the site's `Origin`
and counts against the Armory rate limit.

- **Slots.** A slot is `ship` (with `ship` 1 to 8) or a sheet kind: the name of a stock sheet, or
  `banner`. A ship slot takes a graphic kept as any of `ship1` to `ship8` (all eight have the
  same layout); a sheet kind takes a graphic of that sheet (or a banner, for `banner`). The kinds
  a ship's own shots wear (`bullets`, `bombs`, `mines`, `shrapnel`) hold one item for every ship
  (`ship` 0) and one for each ship over it; every other kind holds one, with `ship` 0. The sheet
  of all eight ships (`ships`), maps, tilesets, game modes and map objects are not worn.
- **Single icons.** An item of the HUD icons sheet (`icons`: 26×24 cells, 9 to a row, 54 in all,
  numbered from the top left) may hold only some of its cells. It is not put on a slot: worn, it
  goes over whatever icons sheet is in use and changes only its cells. Any number are worn at
  once; wearing one takes off any worn one that holds one of the same cells, so each cell has one
  answer. Later ones are on top.
- **Sets.** Named groups of an account's items ("Money": coins as bullets, bags as bombs); an item
  is in at most one set. Applying a set wears each item: a ship on the ship chosen for it (at first
  ships 1, 2, 3… in set order), any other graphic on its kind for every ship, the set's first of a
  kind winning; single icons last, over the sheet, the first holding a cell winning. Items that
  can't be worn, or lose to an earlier one, are listed in `skipped` with why. Each step says what
  it `replaces` (by id) and whether it is the `same` as what is worn now.
- Removing an item takes it off every slot, out of its set and off the worn icons. Removing a set
  keeps its items.

## Foundry

The Foundry is what accounts share from their Armory for everyone to browse.

- **Sharing** makes a snapshot of an Armory item under a new random Foundry id. Edits in the
  Armory change nothing others see until the owner shares it again, which replaces the snapshot
  under the same id. Stopping sharing, or removing the Armory item, removes the snapshot. Only an
  item credited to one of the account's own pilot names can be shared: a copy kept from someone
  else is credited again first. An account shares at most 20 times in any 24 hours, and at most
  100 items at once (`429 share_limit`, `409 shared_full`).
- **Browsing** is public: newest share first, 24 a page, by `kind`, by `feature` id, and by
  `made_by`: only items credited to that pilot name (ASCII letters in any case) and shared by the
  account that holds the name now, so a name that changes hands doesn't bring its old holder's
  work to the new holder's profile. For a signed-in caller each item also says whether it is theirs (`mine`) and the id of the copy they
  kept (`kept`, `null` if none). Pages go up to 500.
- **Searching** (`q`) splits the search into words at anything but a letter, digit or combining
  mark (so `%` and `_` are never wildcards, and an accent typed after its letter stays in the
  word), each word once, at most 8 of up to 32 characters. An item is listed when each word
  starts a word of its name or of the pilot name it is credited to, ASCII letters in any case.
  In those names, ASCII punctuation and the usual Unicode punctuation and spaces part words:
  dashes, curly quotes and apostrophes, no-break and other spaces, ellipsis, middle dots,
  guillemets, and CJK and full-width punctuation (`Ice-cold` and `Ice—cold` both have `cold`).
  A search with no words lists everything.
- **Sorting** (`sort`) is `new`, the default, or `kept`: the most kept first (copies pilots keep
  in their Armory now), then newest; among equal counts, newest first. It goes with every filter
  and with the search.
- **Pilots** (`GET /api/foundry/pilots`) lists the pilot names that shared something in the
  listing, with how many items each: as `made_by` counts them, so a taken-down item, one under
  review, and a name's old holder's items don't count. A name whose [profile](#pilot-profiles)
  is hidden, or doesn't show its contributions (`show_contribs` off), is left out, as the names
  lookup leaves hidden profiles out; its items are still in the listing. It says nothing about
  an account but the name.
- **Keeping a copy** puts the snapshot in the caller's Armory, still credited to its maker, with
  `kept_from`. It counts against the Armory's limit, once per shared item.
- **Reports** have a `reason` of `spam`, `offensive`, `not_theirs`, `broken` or `other`, and an
  optional `note` of up to 280 characters. An account has one open report per item. An item with
  3 open reports from different accounts leaves the listing until staff look; its owner sees
  `under_review`.
- **Staff** are the site's admins (the admin file). Their routes answer everyone else with the
  plain 404 of a path that does not exist. Dismissing a report closes it; an item it had hidden
  comes back once fewer than 3 reports are open. A takedown needs a `reason` of up to 280
  characters: the item is hidden from everyone, its owner's Armory shows `taken_down` with the
  reason, it cannot be shared again, and its open reports close. With `remove_copies`, every copy
  others kept from it is removed; the owner's own item stays. Every takedown is logged, and kept
  after the item or its owner is gone.

Removing an account removes what it shares and its reports.

## Ship Lab

Set `SITE_SHIPLAB_WORKER_URL` to the worker's private HTTP origin. Without it all four
routes return 404. The job routes require a session (401) and both POSTs require the site's
Origin (403). Another account's job looks like a missing job (404).

- `GET /api/shiplab/status` is public. It returns only the boolean flags
  `{render, prompt, tripo}`, read from the worker's `/health`
  (`{ok, kinds, providers: {pixellab, tripo, blender}}`):
  - `render`: the worker makes `render` jobs and `providers.blender` is true;
  - `prompt`: it makes `ship` jobs and `providers.pixellab` is true;
  - `tripo`: it makes `tripo` jobs and both `providers.tripo` and `providers.blender` are true.

  Any other `/health` reply returns 502.
- `POST /api/me/shiplab/jobs` takes a JSON job, with the worker's limits on the job as sent to it
  (the account id included): a `render` job at most 28,027,564 bytes, which is a model of up to
  20 MiB (20,971,520 bytes) as base64 and 64 KiB for its options; any other job at most 3 MiB (3,145,728 bytes).
  Larger returns 413 and uses up no job.
  `kind: "render"` allows six jobs per hour per account. `front`, `turn` and `graphic`
  share 120 per hour per account. Free graphic modes are `random`, `procedural` and
  `picture`. Other kinds and modes return 404. Empty buckets return 429 with
  `Retry-After`. The reply includes the worker's job `id`.
- `GET /api/me/shiplab/jobs/{id}` returns the job without its account id.
- `POST /api/me/shiplab/jobs/{id}/keep` takes e.g.
  `{"name":"Scout","made_by":"Nova","sheet":"ship3"}`. Choose `ship1` through `ship8`
  for ships. Graphics use the result's stock sheet. A successful keep returns 201 with
  the Armory graphic and its credit. A job without a result returns 409 (`not_ready`).
  Keeping the same job again returns 409 with `{"error":"already_kept"}` without
  contacting the worker. The usual Armory file checks and limits apply.

The site posts to the worker's `/jobs?kind=<kind>` with the numeric `account_id` set from the
session; the worker reads a body over 3 MiB only when the address names its kind.
The worker must bind each id to that owner and return `account_id` and `kind` on
`GET /jobs/{id}`. Finished jobs include an Armory `credit` object and, for graphics,
`sheet`. `GET /jobs/{id}/file` supplies the raw result. The worker must accept HTTP/1.0
and send Content-Length. An unavailable worker returns 502.

## Pilot profiles

Each pilot name has a public profile and a wall while an account holds it. A name that changes
hands starts with neither: what the old holder wrote stays with the old holder's account and is
never shown again. Everything is plain text, stored as typed: pages insert it as text.

- **Reading** is public and tells nothing else about the account: never its email, ids, sign-in
  times or its other pilot names.
- **Saving**: only the account holding the name. `bio` is at most 280 characters (lines kept,
  other control characters go); `avatar` is the id of one of the account's own Armory graphics on
  a ship sheet (`ship1` to `ship8`), or `null` for none; `show_contribs` and `show_arenas` (both
  `true` at first) say whether a page shows the pilot's Foundry work
  (`GET /api/foundry?made_by=`) and arenas (`GET /api/arenas?owner=`). Those listings are public
  either way, as the whole Foundry and directory are: neither the flags nor a hide change them.
  An avatar whose Armory item is removed, or is no longer a ship sheet, stops showing. It is
  served as a download named `avatar` with the file's extension, not by its Armory file name,
  with `Cache-Control: private, no-cache`. A profile says only whether it has an avatar: the
  Armory item's id, which would say which profiles share an account, goes only to its owner.
- **Moderation**: the site's admins clear a bio and hide or show a profile. A hidden profile and
  its wall read as `404 no_such_pilot` to everyone but the owner and admins, and take no wall
  messages from anyone else, nor removals (`404 no_such_post`, whoever wrote the message). Its
  avatar, like the profile, shows only to the owner and admins. The owner's saves never undo a
  hide. Each moderation is logged under the `admin` target.
- **The wall**: a signed-in account leaves a message of 1 to 300 characters (after trimming) on
  any profile it can see, its own too, as one of its pilot names (`as`; its first when left out).
  A reply (`reply_to`) goes under the message that starts its thread, one level deep; a thread
  takes at most 50 replies (`422 invalid_post`). Each `@` that doesn't follow a letter or digit,
  followed by a held pilot name that ends where a word does, records a mention of that name (the
  longest that fits), for the inbox: each name once, at most 5 a message, from the message's first
  10 such `@` signs. Two names of one account are two mentions, so a message never says which
  names share an account. An account leaves at most one message in 15 seconds and 30 in an hour.
- **Removing**: a message's author, the wall's owner or an admin. A removed message is kept,
  marked, and never shown again; removing one that starts a thread hides its replies too.
- **Names that change hands**: a message keeps the name it was left as, but `author_linked` is
  `false` once the account that left it no longer holds that name, so a page shows it without a
  link to whoever holds it later. Mentions list only names still held by the account they were
  mentioned as.

Removing an account removes its profiles, its walls, and the messages it left with their replies.

A profile:

```json
{
  "name": "Nova", "since": 1800000000,
  "bio": "Flies fast.", "avatar": true,
  "show": {"contribs": true, "arenas": true},
  "hidden": false, "mine": true, "staff": false,
  "max": {"bio": 280},
  "avatar_id": "k3v9q2",
  "choices": [{"id": "k3v9q2", "name": "Red", "sheet": "ship2"}]
}
```

`since` is when the account took the name. `avatar` says whether there is one; its image is at
`GET /api/profiles/{name}/avatar`. `avatar_id` (the item shown, or `null`) and `choices` (the
graphics it may pick) are only for the owner.

A wall message:

```json
{
  "id": 12, "author": "Vega", "author_linked": true, "text": "Hi @Nova.",
  "created_at": 1800000100, "parent_id": null, "mentions": ["Nova"], "can_remove": false,
  "replies": [{"id": 13, "author": "Nova", "author_linked": true, "text": "Thanks.",
               "created_at": 1800000130, "parent_id": 12, "mentions": [],
               "can_remove": false, "replies": []}]
}
```

A page has at most 20 threads, each with all its replies, oldest first. `more` says whether
older threads are left: ask again with `before`, the last thread's `id`. `can_post` says whether
the viewer is signed in; `max` is the longest message.

## Friends

Friends join pilot names, not accounts. A signed-in account asks a name to be friends as one of
its own names (`as`; when left out, the name that name asked, else one of the account's names
already its friend, else one that already asked it, else the account's first name, so repeating
an ask or an accept changes nothing; when that name asked two or more of the account's names,
accepting needs `as`: `422 as_required`), and each side sees only the two names joined: never which other names share an account.
One account may be friends with a name as several of its names; each is a friendship of its own.

- **Asking and accepting**: a name asks, and the other accepts by asking back (or both ask): they
  are then friends, and the requests go. Asking again, or a name already a friend, changes
  nothing (`state` says which). A name whose profile the admins hid reads as `404 no_such_pilot`
  to a new request, as its profile does, and to a removal with nothing to remove; a request it
  made can still be accepted.
- **Removing**: `DELETE` ends a friendship, withdraws the account's request or turns down one it
  has had, for the name `as` or, left out, every name of the account.
- **Limits count per account**, over all its names: at most 200 friends and 25 requests waiting
  for an answer (`409 friend_limit`, `409 request_limit`). Accepting needs room on both sides; when
  the other side is full, the refusal names only the name asked, never its account's other names.
- **Names that change hands**: releasing a name ends its friendships and requests; a name taken
  again, by anyone, starts with none. Removing an account removes its friendships and requests.
- **Where a friend is**: not known yet. Each friend's `online`, `zone` and `arena` are `null`,
  "offline or unknown", until linked zones share it.

The list, each part sorted by the other name:

```json
{
  "friends": [{"name": "Vega", "as": "Nova", "since": 1800000060,
               "online": null, "zone": null, "arena": null}],
  "incoming": [{"name": "Lyra", "as": "Nova", "since": 1800000100}],
  "outgoing": [{"name": "Rigel", "as": "Star", "since": 1800000200}],
  "max": {"friends": 200, "waiting": 25}
}
```

`name` is the other pilot name, `as` the account's own, and `since` when the friendship or request
was made.

## Inbox

A signed-in account's inbox holds its notes and its direct messages. Everything is plain text,
stored and returned as typed (a message's line breaks become `\n` and other control characters
go): pages insert it as text, never as markup.

- **Notes** come from the walls: a reply in a thread one of the account's names started
  (`reply`; threads are one level deep, so a reply to a reply goes to the thread's starter), an
  @mention of one of its names (`mention`), or a message on one of its names' walls (`wall`).
  Each says which of the account's names it is for (`to`) and shows only while the account
  holds that name. They are read from the walls when asked for, so a removal or a hide
  applies at once: removed messages and the replies under them, the account's own messages, walls
  whose name changed hands, and hidden walls other than its own give none. One message gives one
  note: a reply before a mention before a wall message, and for the first of the account's names
  in name order. The inbox shows the newest 40 notes and the 50 most recent conversations; the
  unread count of messages counts those 50, so opening them clears it.
- **Read or not**: the account reads its notes up to a point (`POST /api/me/inbox/read`); notes
  after it are unread. The counts and the pop-ups read only the notes after that point from the
  walls, so what was read long ago costs nothing to count; the inbox itself lists the newest 40
  notes, read or not. Accounts that existed before the
  inbox start with everything before it read. A conversation's messages are read when it is
  opened.
- **Direct messages** go from one of the account's pilot names to a pilot name another account
  holds, at most 1000 characters (after trimming; lines are kept). A conversation is that pair of
  names, so the other side never learns the account's other names; each of its names has its own
  conversations, and each side sees a conversation while it holds its own name. When the other
  pilot lets its name go, or the admins hide its profile, the conversation stays readable with
  `linked` `false` (no profile link, nothing to write); once the name is let go, a message to
  that name goes to whoever holds it next, in a new conversation (open the old one by
  `?message=`). A name whose profile the admins hid takes no messages (`404 no_such_pilot`) and
  sends none (`422 invalid_message`).
- **Limits**: an account sends at most one message every 2 seconds and 120 an hour, and at most
  10 to one pilot name before that name writes back to any of its names (`429 message_limit`).
  The cap counts per name written to, so it never says which names share an account.
- **Removing an account** removes the messages it sent and received.

The inbox; a note's `thread` is the message that starts its thread, for a reply, and
`actor_linked` is `false` once the account that left it no longer holds that name:

```json
{
  "counts": {"notes": 1, "messages": 1, "latest": 12, "latest_message": 31},
  "notes": [{"id": 12, "kind": "mention", "to": "Star", "actor": "Vega", "actor_linked": true,
             "wall": "Lyra", "thread": 9, "text": "thanks @Star", "created_at": 1800000100,
             "read": false}],
  "conversations": [{"id": 31, "with": "Rigel", "as": "Nova", "linked": true, "last": "See you",
                     "at": 1800000200, "from_me": false, "unread": 1}]
}
```

A conversation's `id` is its last message's id (`?message=`). A page of one, oldest first, the
newest 50 older than `before`:

```json
{
  "with": "Rigel", "as": "Nova", "linked": true, "more": false,
  "messages": [{"id": 30, "from": "Nova", "to": "Rigel", "text": "Around tonight?",
                "created_at": 1800000150, "mine": true},
               {"id": 31, "from": "Rigel", "to": "Nova", "text": "See you",
                "created_at": 1800000200, "mine": false}]
}
```

`from` and `to` are the names as they were held when the message was sent. Direct messages have
no moderation yet; blocking and further limits on messages are to follow the ones planned for
friend requests.

## Features board

What pilots would like built, and the path staff are taking. Anyone may read it; a signed-in
account suggests cards and votes; the site's admins (see [Admins](#admins)) are its staff. A
member asking for a staff action gets `403 staff_only`: the board shows openly who its staff are.
Staff actions are logged under the `admin` target. Everything is plain text, stored as typed (a
`<script>` stays the text `<script>`): pages insert it as text.

- **Columns**, in order: `suggested` (under review), `planned`, `progress`, `shipped`,
  `declined`. A merged or removed card leaves the board; it is kept.
- **A card** starts under review with its author's up vote. Its author is the account's first
  pilot name when it suggested, kept as it was. Staff may give a new card any column. A title is
  one line of 4 to 100 characters (line breaks and tabs become spaces, other control characters
  go); a description at most 1000 characters (lines kept). Members may suggest 3 cards in any ten
  minutes and 10 a day (`429 suggest_limit`); staff are not limited.
- **Votes**: one per account and card, whichever pilot name it plays as: up, down or none,
  changeable. A shipped card takes no votes (`409 voting_closed`); a declined one still does.
- **Editing**: staff any time; a card's author while it is under review (`403 not_yours`).
- **Moving** (staff): to a column, with a note of at most 140 characters (empty clears it).
- **Merging** (staff): the duplicate's votes move to the card kept (an account that voted on
  both keeps its vote on the card kept), the cards merged into the duplicate follow it, and it is
  listed under the card kept.
- **Order**: by column, then net score (up less down), then up votes, then newest.
- **Milestones**: at most 12, each `{title, state, note}`: a title of at most 60 characters, a
  state of `done`, `now` or `next`, a note of at most 140. Saving replaces the whole path;
  milestones with a blank title are left out. A new site starts with five.

A card:

```json
{
  "id": 7, "title": "Zone-driven HUD", "body": "Let the zone place gauges.",
  "author": "Nova", "status": "suggested", "note": "",
  "created": 1800000000, "updated": 1800000000,
  "up": 3, "down": 1, "net": 2, "myVote": 1,
  "merged": [{"id": 9, "title": "Let zones draw the HUD"}],
  "canEdit": true, "canVote": true
}
```

`myVote` is the viewer's (0 signed out); `canEdit` says whether the viewer may change its words.
`GET /api/board` also gives `me` (the viewer's first pilot name, or `null`), `staff`, `columns`
and `max` (`{title, body, note, milestones}`).
