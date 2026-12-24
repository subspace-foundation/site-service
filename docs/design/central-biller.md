# Seam: the central biller

**Built** (crate `site-biller`, off unless `SITE_BILLER_LISTEN` is set). This page says how the
site service runs a biller that zones log players in through, so that a Foundation account *is* a
game login, in any client. Where the build differs from the first design, the text below says so.

## What it is

Zones that set `Billing:IP` to the site's biller send every login to it over the classic SSC
billing protocol, as Continuum, ASSS and SubspaceServer zones always have. The biller answers from
the same tables the site's sign-in uses. Names are then global across those zones: whoever holds
"Nova" on the site is "Nova" in every such zone.

Only **trusted** zones may use it: in this protocol the zone sees each password on its way to the
biller. A zone is trusted after it has been linked (`zone-link.md`) and reviewed.

## The engine

oss-server's `oss-biller` crate already holds the protocol engine, and it does no I/O of its own:
`Biller::handle_datagram`, `tick` and `poll_transmit` are driven by a loop the caller owns. The
service will run that engine on its own thread with its own UDP socket, beside the HTTP server, in
the same process.

What the engine cannot do today is use another account store: `Biller::new` takes oss-biller's
concrete SQLite `Store`, whose `users` table has one password per name. The one change it needs is
a trait in oss-biller for what the engine asks of its store, implemented by oss-biller's own
`Store` (so standalone billers are unchanged) and by this service. Sketch:

```rust
/// What the billing engine needs from an account store. Names are compared without regard
/// to case. `UserId` is the biller's 32-bit user id, stable for a name.
pub trait UserStore {
    fn user(&self, name: &str) -> Result<Option<User>>;
    fn user_by_id(&self, id: u32) -> Result<Option<User>>;
    /// True if `password` is this user's password, or a live game pass for this user.
    fn check_password(&self, id: u32, password: &str) -> Result<bool>;
    /// Refused by stores that do not make accounts at login (this one: names are made on the site).
    fn create_user(&self, name: &str, password: &str, now: i64) -> Result<User>;
    fn add_seconds(&self, id: u32, secs: u32) -> Result<()>;
    fn set_banner(&self, id: u32, banner: &[u8]) -> Result<()>;
    fn set_chats(&self, id: u32, chats: &str) -> Result<()>;
    fn set_demographics(&self, id: u32, data: &[u8]) -> Result<()>;
    // scores and squads: as oss-biller's Store has them today
}
```

That change belongs in oss-server, with its own tests, before this service builds on it.

## The mapping

The biller thinks in **users**, one per name, each with its own play time, banner, squad, `?chat`
channels and scores. The site thinks in **accounts** with several names. So one biller user per
pilot name:

- a table `biller_users (name_key PRIMARY KEY REFERENCES pilot_names, biller_id INTEGER UNIQUE,
  seconds, banner, squad, chats, demographics)`, plus `biller_scores` and `biller_squads` with
  oss-biller's shapes, added by a schema migration when the biller lands;
- `check_password(id)` finds the name's account and checks the account's password hash with
  `site_accounts::secret::check_password`. Hashes are already Argon2id PHC strings with oss-biller's
  parameters, so no conversion is needed, and the re-hash rule is the same;
- an account whose address is not confirmed cannot log in, in game as on the site; an account made
  without an address can, at once;
- **guests**: the login name `guest`, with any password or none, logs in under a fresh quirky space
  name ("Wobbly Comet": an adjective and a noun, at most 19 characters), a new one at each login,
  or "Comet 417" if every pair is in use. No account can take a name of either form (`pilot_name`
  refuses it), so a guest never logs in as, or is mistaken for, an account. It is never a guest name
  online and never one of the last 512 given out. A guest is a biller user for its session only: its id
  is from `0xF0000000` up, kept in memory, and its play time, banner, scores and channels are not
  stored; it cannot make or own a squad. The store learns a guest's session has ended when the
  engine saves its play time (every logout, kick and zone disconnect); a guest still marked online
  after a day is dropped, in case the engine never ends its session. Guest names come back round,
  so anything a zone stores under a player's name (its own scores or settings, say) can carry over
  from one guest to a later one with the same name; zones should not keep anything for guests. `guest` is a reserved pilot
  name. The zone takes the name the biller answers with (`billing_ssc` uses the answer's name), so
  the player shows under the guest name;
- the biller answers an unknown name as oss-biller's `Registration::Closed` does ("not accepting
  new connections"): the protocol has no way to send a message to a player who is not logged in,
  so the site's sign-in pages and the zone's own help say where names are made;
- when a released name passes to another account (after its 30-day hold), its biller row is
  reset (time, banner, squad, channels, scores, and squads it owned are dissolved), so nothing of
  the old holder follows the name. If housekeeping deleted the name's row first, its biller row
  goes with it, and a later holder gets a new biller id (ids are never reused);
- names and passwords are made and changed on the site: the store refuses `create_user` and
  `set_password` (`?password` in game answers "Password not changed.").

## Browser play: the game pass

The browser client signs in on the site, not with a typed password. The site gives it a
**game pass**: a single-use token for one pilot name, valid for 60 seconds, which the biller
accepts in place of the password.

- issued by `POST /api/me/game-pass {name}` to a signed-in, confirmed account that holds the name;
- 16 random bytes, base64url: 22 characters, so it fits the login packet's 31-byte password field;
- stored as its SHA-256 in a table of its own, `game_passes` (name, account, expiry), rather than
  in `tokens`, whose purpose column is fixed by a `CHECK` that SQLite cannot change in place; used
  up by the first login for that name that presents it, in time or not.

## Zone passwords

Every trusted zone gets its own biller password, so revoking one zone touches no other:

- a table `biller_zones (zone_id PRIMARY KEY, password_hash, trusted_at, revoked_at)`, keyed by the
  zone-link zone id once zones are linked (any short id until then);
- the password is generated by the service: 31 base64url characters (the most a zone can send,
  about 186 random bits), shown once by `site-service biller-zone trust <zone-id>`. Being random
  and long, it is stored as its SHA-256, which lets the biller find the zone by it;
- oss-biller's `BillerConfig::zones` is the lookup the engine calls with the password a
  connecting zone sends (oss-server#87).

### Token-login trust

A zone whose webstatus bridge has verified a site account's chat token for a name may log that
name in through the biller with no password, as a **trusted login** (zone-link "Token logins
through a biller", oss-server#473): an empty password and the marker `54 5a` in the login's
`timezone_high`. oss-biller honours the marker only from a zone its `BillerConfig::trusted_zones`
names, by the key `zone_for` gave that zone's password, and a trusted login stands in for the
password check alone. The site's side:

- `biller_zones.token_logins` (schema 18), off for every zone, set and cleared with
  `site-service biller-zone token-logins <zone-id> on|off`. A new password keeps it; revoking the
  zone clears it.
- `zone_for` gives a zone with the flag a key of its own, its id and a tab (no zone id has a
  control character, so no other zone's id is that key), and `trusted_zones` holds that key for
  every zone in the table when the biller starts. So setting or clearing the flag takes effect at
  the zone's next connect; a zone first trusted after the biller started has its token logins
  refused until the service restarts.
- **A changed zone is dropped, and checked again as it reconnects.** oss-biller looks a zone's
  key up only at its connect, and the CLI that changes the table is a separate process. So the
  service reads the zone table every two seconds (`site_biller::WATCH_INTERVAL`) and, for each
  zone whose password hash, revocation or token-login flag changed, calls oss-biller's
  `BillerHandle::drop_zone` (oss-server#596) with both keys the zone may have connected under (its
  id and its token-login key). The table is already changed, so the zone's reconnect gets the key
  `zone_for` now gives: none after `revoke` or for the old password, its id after `off`. A drop
  the biller doesn't answer within its second is logged and tried again at the next read. A
  zone first seen at a read counts as changed (it may have been trusted, connected and revoked
  since the last one), so a fresh trust costs one needless drop. So `off`, `revoke` and a new
  password cut a connected zone off within a few seconds, with no restart; `on` reaches the zone
  when it reconnects, after its `Billing:RetryInterval` (180 s by default). A change undone between two reads (two seconds) is not seen: token logins set `on`, the zone
  reconnecting by itself, and `off` again before the next read leaves it connected with the trust
  until its next connect.
- A trusted login still meets everything but the password: a name no account holds is refused
  (a marked login never makes an account), and an account whose email is not confirmed is
  `banned` to the biller, which refuses it before any password check. It uses up no game pass
  and changes no password hash, since `check_password` is not called. A `guest` it logs in is
  marked online by the login's score lookup, as `check_password` marks one on the other path.
- oss-biller makes a token login's session read-only: it refuses `?password`, the squad
  commands that change anything and `?chat=` (`?find`, `?squad`, `?squadlist` and a bare
  `?chat` still answer), and keeps none of its banner or demographics.
- From a zone without the flag the marker is only an empty password, refused as a wrong one;
  oss-biller logs it.

**Security.** A zone with token-login trust can log in as any of its chat-token holders, with no
password, so the trust is given zone by zone and is off by default. oss-biller also refuses the
trust to a zone that connected with an empty password, or whose key another connected zone shares.

## Threads and storage

The biller thread opens its own SQLite connection to the same database (WAL mode lets the two
write without blocking each other for long). Logins are a few per second at most, and password
checks run on the biller thread, not under any lock the HTTP side holds.

## Order of work

1. Done: oss-server's `UserStore` trait and per-zone passwords in oss-biller (oss-server#87).
2. Done: the biller tables (schema 2), `site-biller`'s `UserStore` over them, and the biller
   thread behind `SITE_BILLER_LISTEN`, off by default. oss-biller is a path dependency on a sibling
   oss-server checkout pinned by `oss-server.rev`.
3. Done: the game pass endpoint.
4. A trusted test zone pointed at it, then the first real one.
