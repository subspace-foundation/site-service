//! SQLite storage for accounts, pilot names, single-use tokens and sessions.
//!
//! The schema is versioned with `PRAGMA user_version`; [`Store::open`] brings an older database up
//! to [`SCHEMA_VERSION`] in one transaction per step and refuses a newer one. Times are Unix
//! seconds. Tokens and sessions are stored as the SHA-256 of their text (see [`crate::secret`]).

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::error::Error;

/// The schema version this build writes.
///
/// - 1: `accounts`, `pilot_names`, `tokens`, `sessions`.
/// - 2: the central biller's tables (`biller_users`, `biller_scores`, `biller_squads`,
///   `biller_zones`) and `game_passes`. The `site-biller` crate reads and writes them.
/// - 3: the zone link's tables (`link_zones`, `link_codes`, `link_bindings`). The `site-link`
///   crate reads and writes them.
/// - 4: an account's email address is optional (`email`, `email_key` may be NULL), and an address
///   being added to an account without one waits in `pending_email`, `pending_email_key` until its
///   link is followed.
/// - 5: the zones' public arena logs (`link_arena_events`) and the owned arenas they describe
///   (`link_arenas`), zone-link 0.3.0. The `site-link` crate reads and writes them.
/// - 6: what an owner write changed (`link_arena_events.change`, zone-link 0.4.0), and the files
///   owners upload for their arenas (`uploads`).
/// - 10: each account's Armory (`armory_items`): the game modes it keeps.
/// - 11: the Foundry, what accounts share from their Armory (`foundry_items`), reports on shared
///   items (`foundry_reports`), the shares made (`foundry_share_log`, for the daily limit) and
///   staff takedowns (`foundry_takedowns`).
/// - 12: Armory files (`armory_files`: maps, tilesets, graphics and banners, one per SHA-256),
///   and the `file` and `sheet` an Armory item or shared snapshot of a file kind names.
/// - 13: how an Armory file was made (`credit`).
/// - 14: what an account wears from its Armory (`armory_slots`), its sets (`armory_sets`,
///   `armory_set_items`), the icons a single-icon item holds (`armory_cells`) and the single-icon
///   items it wears (`armory_patches`); see `crate::armory_sets`.
/// - 15: Ship Lab jobs kept in the Armory.
/// - 16: an owned arena's privacy (zone-link 0.16.0), so the public lists leave out hidden and
///   invite-only arenas.
/// - 17: the features board (`board_items`, `board_votes`, `board_milestones`); see
///   `crate::board`.
/// - 18: a biller zone's token-login trust (`biller_zones.token_logins`, off for every zone).
/// - 19: pilot profiles (`pilot_profiles`), their walls (`wall_posts`) and who each wall message
///   @mentions (`wall_mentions`); see `crate::profiles`.
/// - 20: friends (`friendships`) and requests to be friends (`friend_requests`), between pilot
///   names; see `crate::friends`.
/// - 21: the inbox (`crate::inbox`): how far each account has read its notes (`inbox_reads`),
///   direct messages between pilot names (`direct_messages`), and an index of the walls' messages
///   by the wall's account, for the notes.
/// - 22: drops `wall_mentions_account`, which `wall_mentions_account_post` (21) covers.
pub const SCHEMA_VERSION: i64 = 22;

/// Schema 21: the inbox (`crate::inbox`). Notes aren't stored: they are read from the walls when
/// asked for, so a removal or a hide applies at once; `inbox_reads` keeps the newest wall message
/// an account has read its notes up to, and accounts that already exist start with everything
/// left before read. A direct message joins two pilot names, each with the
/// account that held it when it was sent, and the names as they were held then.
const SCHEMA_21: &str = "
CREATE TABLE inbox_reads (
    account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    notes_upto INTEGER NOT NULL
);

CREATE TABLE direct_messages (
    id           INTEGER PRIMARY KEY,
    from_key     TEXT NOT NULL,
    from_account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    from_name    TEXT NOT NULL,
    to_key       TEXT NOT NULL,
    to_account   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    to_name      TEXT NOT NULL,
    text         TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    read_at      INTEGER
);
CREATE INDEX direct_messages_from ON direct_messages(from_account, created_at);
CREATE INDEX direct_messages_to ON direct_messages(to_account, read_at);
CREATE INDEX direct_messages_pair ON direct_messages(from_key, to_key, id);

CREATE INDEX wall_posts_wall_account ON wall_posts(wall_account, id);
CREATE INDEX wall_mentions_account_post ON wall_mentions(account_id, post_id);

INSERT INTO inbox_reads (account_id, notes_upto)
SELECT id, (SELECT coalesce(max(id), 0) FROM wall_posts) FROM accounts;
";

/// Schema 20: friends (`crate::friends`). A friendship or a request joins two pilot names, each
/// with the account that held it when it was made; it counts only while both accounts still hold
/// those names (a released name's rows are removed with it). A friendship's pair is stored once,
/// `a_key` before `b_key`.
const SCHEMA_20: &str = "
CREATE TABLE friendships (
    a_key     TEXT NOT NULL,
    a_account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    b_key     TEXT NOT NULL,
    b_account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    since     INTEGER NOT NULL,
    PRIMARY KEY (a_key, b_key)
);
CREATE INDEX friendships_a_account ON friendships(a_account);
CREATE INDEX friendships_b_account ON friendships(b_account);

CREATE TABLE friend_requests (
    from_key     TEXT NOT NULL,
    from_account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    to_key       TEXT NOT NULL,
    to_account   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (from_key, to_key)
);
CREATE INDEX friend_requests_from ON friend_requests(from_account);
CREATE INDEX friend_requests_to ON friend_requests(to_account);
";

/// Schema 19: pilot profiles and their walls (`crate::profiles`). A profile and a wall belong to a
/// pilot name while one account holds it: each row keeps that account, and a name that changes
/// hands starts with no profile and an empty wall. A removed wall message is kept, marked, so a
/// moderator can see what was removed; it is never shown.
const SCHEMA_19: &str = "
CREATE TABLE pilot_profiles (
    name_key      TEXT PRIMARY KEY,
    account_id    INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    bio           TEXT NOT NULL DEFAULT '',
    avatar        TEXT,
    show_contribs INTEGER NOT NULL DEFAULT 1,
    show_arenas   INTEGER NOT NULL DEFAULT 1,
    hidden        INTEGER NOT NULL DEFAULT 0,
    updated_at    INTEGER NOT NULL
);
CREATE INDEX pilot_profiles_account ON pilot_profiles(account_id);

CREATE TABLE wall_posts (
    id             INTEGER PRIMARY KEY,
    wall_key       TEXT NOT NULL,
    wall_account   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    author_account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    author         TEXT NOT NULL,
    parent_id      INTEGER REFERENCES wall_posts(id) ON DELETE CASCADE,
    text           TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    removed_at     INTEGER,
    removed_by     INTEGER
);
CREATE INDEX wall_posts_wall ON wall_posts(wall_key, wall_account, id);
CREATE INDEX wall_posts_parent ON wall_posts(parent_id);
CREATE INDEX wall_posts_author ON wall_posts(author_account, created_at);

CREATE TABLE wall_mentions (
    post_id    INTEGER NOT NULL REFERENCES wall_posts(id) ON DELETE CASCADE,
    name_key   TEXT NOT NULL,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    PRIMARY KEY (post_id, name_key)
);
CREATE INDEX wall_mentions_account ON wall_mentions(account_id);
";

/// Schema 22: `wall_mentions_account_post` (account, post; schema 21) serves every lookup by
/// account, the notes' floor and the account's cascade alike, so the index on the account alone
/// (schema 19) goes.
const SCHEMA_22: &str = "DROP INDEX IF EXISTS wall_mentions_account;";

/// A zone the central biller honours chat-token logins from (zone-link "Token logins through a
/// biller"). Off for every zone until set with `site-service biller-zone token-logins`.
const SCHEMA_18: &str = "
ALTER TABLE biller_zones ADD COLUMN token_logins INTEGER NOT NULL DEFAULT 0;
";

const SCHEMA_15: &str = "
CREATE TABLE shiplab_keeps (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    job_id TEXT NOT NULL,
    PRIMARY KEY (account_id, job_id)
);
";

/// Schema 16: an owned arena's privacy (zone-link 0.16.0), `hidden` or `invite` from its latest
/// `changed` event with `what` `privacy`, `NULL` when open. Kept from those events as they come
/// (`site_link`), since the site keeps only the latest events of each zone; existing arenas take it
/// from the events the site still has, since the arena's latest request (a new record starts open).
const SCHEMA_16: &str = "
ALTER TABLE link_arenas ADD COLUMN privacy TEXT;
UPDATE link_arenas SET privacy = (
    SELECT json_extract(e.change, '$.privacy') FROM link_arena_events e
    WHERE e.zone_id = link_arenas.zone_id AND e.arena = link_arenas.name
      AND e.kind = 'changed' AND json_valid(e.change)
      AND json_extract(e.change, '$.what') = 'privacy'
      AND json_extract(e.change, '$.privacy') IN ('open', 'hidden', 'invite')
      AND e.seq > coalesce((SELECT max(r.seq) FROM link_arena_events r
                            WHERE r.zone_id = e.zone_id AND r.arena = e.arena
                              AND r.kind = 'requested'), 0)
    ORDER BY e.seq DESC LIMIT 1);
UPDATE link_arenas SET privacy = NULL WHERE privacy = 'open';
";

/// Schema 17: the features board (`crate::board`). A card keeps its author's pilot name as it was
/// when they suggested it; removing the account leaves the card (`account_id` NULL) and takes its
/// votes. One vote per account and card. The milestone path starts with the first five steps.
const SCHEMA_17: &str = "
CREATE TABLE board_items (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL,
    author      TEXT NOT NULL,
    account_id  INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
    status      TEXT NOT NULL,
    note        TEXT NOT NULL DEFAULT '',
    merged_into INTEGER,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX board_items_status ON board_items(status);
CREATE INDEX board_items_account ON board_items(account_id, created_at);
CREATE TABLE board_votes (
    item_id    INTEGER NOT NULL REFERENCES board_items(id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    vote       INTEGER NOT NULL,
    at         INTEGER NOT NULL,
    PRIMARY KEY (item_id, account_id)
);
CREATE INDEX board_votes_account ON board_votes(account_id);
CREATE TABLE board_milestones (
    pos   INTEGER PRIMARY KEY,
    title TEXT NOT NULL,
    state TEXT NOT NULL,
    note  TEXT NOT NULL DEFAULT ''
);
INSERT INTO board_milestones (pos, title, state, note) VALUES
    (0, 'Client extensions spec', 'now', 'What a zone may ask of a client, written down and agreed'),
    (1, 'Zone-managed HUD and menus', 'next', ''),
    (2, 'Zone-uploaded voice phrases', 'next', ''),
    (3, 'Zone-delivered skins and content', 'next', ''),
    (4, 'Engine/shell split', 'next', '');
";

const SCHEMA_1: &str = "
CREATE TABLE accounts (
    id                  INTEGER PRIMARY KEY,
    email               TEXT NOT NULL,
    email_key           TEXT NOT NULL UNIQUE,
    email_verified_at   INTEGER,
    password_hash       TEXT NOT NULL,
    created_at          INTEGER NOT NULL,
    password_changed_at INTEGER NOT NULL
);
CREATE INDEX accounts_unverified ON accounts(created_at) WHERE email_verified_at IS NULL;

-- One row per pilot name ever held and not yet free. A released name keeps its row (with
-- released_at) for a while, so nobody else can take it at once and pass as its old holder.
CREATE TABLE pilot_names (
    name_key    TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at  INTEGER NOT NULL,
    released_at INTEGER
);
CREATE INDEX pilot_names_account ON pilot_names(account_id);

-- Email links. email_key is the address the link was sent to: a link only works while the
-- account still has that address.
CREATE TABLE tokens (
    hash       BLOB PRIMARY KEY,
    purpose    TEXT NOT NULL CHECK (purpose IN ('verify', 'reset')),
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    email_key  TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX tokens_account ON tokens(account_id);

CREATE TABLE sessions (
    hash       BLOB PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX sessions_account ON sessions(account_id);
";

/// The central biller (`docs/design/central-biller.md`). One biller user per pilot name, made the
/// first time the name logs in; `account_id` is the account that held the name then, so a name
/// that passes to another account starts afresh. Deleting the name's row (an unconfirmed account
/// removed, or a hold that ran out) deletes its biller user, scores and game passes too, and
/// dissolves the squads it owned. Biller ids are never reused (`AUTOINCREMENT`).
const SCHEMA_2: &str = "
CREATE TABLE biller_users (
    biller_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    name_key     TEXT NOT NULL UNIQUE REFERENCES pilot_names(name_key) ON DELETE CASCADE,
    account_id   INTEGER NOT NULL,
    seconds      INTEGER NOT NULL DEFAULT 0,
    banner       BLOB NOT NULL DEFAULT X'',
    squad        TEXT NOT NULL DEFAULT '',
    chats        TEXT NOT NULL DEFAULT '',
    demographics BLOB
);

CREATE TABLE biller_scores (
    biller_id   INTEGER NOT NULL REFERENCES biller_users(biller_id) ON DELETE CASCADE,
    score_id    INTEGER NOT NULL,
    kills       INTEGER NOT NULL,
    deaths      INTEGER NOT NULL,
    flags       INTEGER NOT NULL,
    points      INTEGER NOT NULL,
    flag_points INTEGER NOT NULL,
    PRIMARY KEY (biller_id, score_id)
);

CREATE TABLE biller_squads (
    name          TEXT PRIMARY KEY COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    owner         INTEGER NOT NULL,
    created_at    INTEGER NOT NULL
);

CREATE TRIGGER biller_user_gone AFTER DELETE ON biller_users BEGIN
    UPDATE biller_users SET squad = ''
        WHERE squad COLLATE NOCASE IN (SELECT name FROM biller_squads WHERE owner = OLD.biller_id);
    DELETE FROM biller_squads WHERE owner = OLD.biller_id;
END;

-- One row per zone allowed to log players in. password_hash is the SHA-256 of a generated
-- password of 31 base64url characters (186 random bits), so a fast hash is enough and the biller can look a zone up by it.
CREATE TABLE biller_zones (
    zone_id       TEXT PRIMARY KEY,
    password_hash BLOB NOT NULL UNIQUE,
    trusted_at    INTEGER NOT NULL,
    revoked_at    INTEGER
);

-- Single-use passes the browser client logs in with instead of a password.
CREATE TABLE game_passes (
    hash       BLOB PRIMARY KEY,
    name_key   TEXT NOT NULL REFERENCES pilot_names(name_key) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX game_passes_expiry ON game_passes(expires_at);
";

/// The zone link (`docs/design/zone-link.md`). A zone belongs to the account whose claim code linked
/// it. Its secret is stored sealed with the service's link key, never in the clear. Removing an
/// account removes its zones, codes and bindings; removing a zone removes its bindings.
const SCHEMA_3: &str = "
CREATE TABLE link_zones (
    zone_id    TEXT PRIMARY KEY,
    owner_id   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    secret     BLOB NOT NULL,
    software   TEXT NOT NULL DEFAULT '',
    linked_at  INTEGER NOT NULL,
    seen_at    INTEGER
);
CREATE INDEX link_zones_owner ON link_zones(owner_id);

-- Codes a person types in a zone: 'claim' links a zone, 'bind' binds a player. Stored as the
-- SHA-256 of their normal form.
CREATE TABLE link_codes (
    hash       BLOB PRIMARY KEY,
    kind       TEXT NOT NULL CHECK (kind IN ('claim', 'bind')),
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX link_codes_account ON link_codes(account_id);

-- 'This account is the player zone_name in zone zone_id.' One account per name in a zone.
CREATE TABLE link_bindings (
    binding_id TEXT PRIMARY KEY,
    zone_id    TEXT NOT NULL REFERENCES link_zones(zone_id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    zone_name  TEXT NOT NULL,
    name_key   TEXT NOT NULL,
    bound_at   INTEGER NOT NULL,
    UNIQUE (zone_id, name_key)
);
CREATE INDEX link_bindings_account ON link_bindings(account_id);
";

/// Schema 5: what linked zones report of their owned arenas (zone-link 0.3.0 `arena_event`). Each
/// zone's events are kept as it sent them, at most a bounded number (the oldest are pruned); each
/// owned arena's owner, state and pitch follow from them. All of it is public in the zone's own
/// log: player names, arena names, states and reasons, nothing about accounts. Removing a zone
/// removes them.
const SCHEMA_5: &str = "
CREATE TABLE link_arena_events (
    zone_id     TEXT NOT NULL REFERENCES link_zones(zone_id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    at          INTEGER NOT NULL,
    arena       TEXT NOT NULL,
    kind        TEXT NOT NULL,
    owner       TEXT NOT NULL,
    by_name     TEXT,
    reason      TEXT,
    received_at INTEGER NOT NULL,
    PRIMARY KEY (zone_id, seq)
);
CREATE INDEX link_arena_events_arena ON link_arena_events(zone_id, arena, seq);

CREATE TABLE link_arenas (
    zone_id    TEXT NOT NULL REFERENCES link_zones(zone_id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    owner      TEXT NOT NULL,
    state      TEXT NOT NULL,
    pitch      TEXT,
    created_at INTEGER,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (zone_id, name)
);
";

/// Schema 6: a `changed` event's summary, as JSON (zone-link 0.4.0), and owner uploads. An upload
/// is a file in the site's upload folder under a random name; its row says whose it is, so limits
/// can be kept and old files removed. The name never says whose it is. Removing an account
/// removes its rows; the service then removes the files.
const SCHEMA_6: &str = "
ALTER TABLE link_arena_events ADD COLUMN change TEXT;

CREATE TABLE uploads (
    name       TEXT PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,
    size       INTEGER NOT NULL,
    sha256     TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX uploads_account ON uploads(account_id, created_at);
CREATE INDEX uploads_created ON uploads(created_at);

-- Every upload made, kept a day whether or not the upload is removed, for the daily limit.
CREATE TABLE upload_log (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL
);
CREATE INDEX upload_log_account ON upload_log(account_id, created_at);
";

/// Schema 7: what zones said of themselves in answers the site relayed, for the public arena
/// directory, which never asks a zone anything: a zone's name (from `zone_info`), and the players
/// in its owned arenas (from `list_arenas`) with when that was seen.
const SCHEMA_7: &str = "
ALTER TABLE link_zones ADD COLUMN zone_name TEXT;

CREATE TABLE link_arena_players (
    zone_id TEXT NOT NULL REFERENCES link_zones(zone_id) ON DELETE CASCADE,
    name    TEXT NOT NULL,
    players INTEGER NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY (zone_id, name)
);
-- The directory's order, so a page after a cursor is a seek.
CREATE INDEX link_arenas_directory ON link_arenas(state, changed_at, zone_id, name);
";

/// Schema 4 rebuilds `accounts` (SQLite cannot drop a NOT NULL), keeping every row and id. It
/// runs with foreign keys off, as SQLite's documented table rebuild needs, and checks them after.
/// Schema 8: where a zone's players play from a web page (`zone_info`'s `play_url`, zone-link
/// 0.7.0), for the directory's join links; `NULL` until a relayed `zone_info` gives a valid one.
const SCHEMA_8: &str = "
ALTER TABLE link_zones ADD COLUMN play_url TEXT;
";

/// Schema 9: an owned arena's co-moderators (zone-link 0.10.0), as a JSON list of player names in
/// lower case, in the order they were added; `NULL` when it has none.
const SCHEMA_9: &str = "
ALTER TABLE link_arenas ADD COLUMN comods TEXT;
";

/// Schema 10: an account's Armory, the things it keeps on the site (`crate::armory`). `kind` is
/// `mode` (a `foundation.mode/1` game mode, kept in `body`); later kinds keep a file instead.
/// `kept_from` names the shared item a kept copy came from, once the Foundry exists. The id is
/// random, so it says nothing about the account or how many items there are.
const SCHEMA_10: &str = "
CREATE TABLE armory_items (
    id         TEXT PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,
    name       TEXT NOT NULL,
    made_by    TEXT NOT NULL,
    feature_id TEXT,
    body       TEXT,
    size       INTEGER NOT NULL,
    sha256     TEXT NOT NULL,
    kept_from  TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX armory_items_account ON armory_items(account_id, kind, updated_at);
";

/// Schema 12: Armory files. A file is kept once, by its SHA-256, under a random name in the
/// uploads folder's `armory/`; every item and shared snapshot of those bytes names it in `file`.
/// A file nothing names any more is removed by the tidy.
const SCHEMA_12: &str = "
CREATE TABLE armory_files (
    name       TEXT PRIMARY KEY,
    sha256     TEXT NOT NULL UNIQUE,
    size       INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
ALTER TABLE armory_items ADD COLUMN file TEXT;
ALTER TABLE armory_items ADD COLUMN sheet TEXT;
ALTER TABLE foundry_items ADD COLUMN file TEXT;
ALTER TABLE foundry_items ADD COLUMN sheet TEXT;
CREATE INDEX armory_items_file ON armory_items(file);
CREATE INDEX foundry_items_file ON foundry_items(file);
";

/// Schema 13: how an Armory file was made (`crate::armory::Credit`, as JSON), kept with the item
/// and with its shared snapshot; `NULL` when its uploader did not say.
const SCHEMA_13: &str = "
ALTER TABLE armory_items ADD COLUMN credit TEXT;
ALTER TABLE foundry_items ADD COLUMN credit TEXT;
";

/// Schema 14: wearing Armory items (`crate::armory_sets`). A slot is a ship (`slot` = `ship`,
/// `ship` 1 to 8) or a sheet kind (`slot` = the stock sheet's name, or `banner`), for every ship
/// (`ship` 0) or, for the kinds a ship's own shots wear, for one ship. An item is in at most one
/// set, at `pos` (the order it was put in). Removing an item takes it out of every slot, set and
/// worn patch; removing a set leaves its items, outside any set.
const SCHEMA_14: &str = "
CREATE TABLE armory_slots (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    slot       TEXT NOT NULL,
    ship       INTEGER NOT NULL,
    item_id    TEXT NOT NULL REFERENCES armory_items(id) ON DELETE CASCADE,
    PRIMARY KEY (account_id, slot, ship)
);
CREATE INDEX armory_slots_item ON armory_slots(item_id);
CREATE TABLE armory_sets (
    id         TEXT PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX armory_sets_account ON armory_sets(account_id, created_at);
CREATE TABLE armory_set_items (
    item_id TEXT PRIMARY KEY REFERENCES armory_items(id) ON DELETE CASCADE,
    set_id  TEXT NOT NULL REFERENCES armory_sets(id) ON DELETE CASCADE,
    pos     INTEGER NOT NULL
);
CREATE INDEX armory_set_items_set ON armory_set_items(set_id, pos);
CREATE TABLE armory_cells (
    item_id TEXT PRIMARY KEY REFERENCES armory_items(id) ON DELETE CASCADE,
    cells   TEXT NOT NULL
);
CREATE TABLE armory_patches (
    item_id    TEXT PRIMARY KEY REFERENCES armory_items(id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    pos        INTEGER NOT NULL
);
CREATE INDEX armory_patches_account ON armory_patches(account_id, pos);
";

/// Schema 11: the Foundry (`crate::foundry`). A shared item is a snapshot of an Armory item: its
/// own copy of the name, credit and body, so later edits in the Armory change nothing others see
/// until it is shared again. Removing the Armory item stops sharing it. A takedown keeps the row,
/// hidden, so its owner sees why; the takedown log outlives it. Reports and the share log go with
/// their account.
const SCHEMA_11: &str = "
CREATE TABLE foundry_items (
    fid             TEXT PRIMARY KEY,
    account_id      INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    armory_id       TEXT NOT NULL UNIQUE REFERENCES armory_items(id) ON DELETE CASCADE,
    kind            TEXT NOT NULL,
    name            TEXT NOT NULL,
    made_by         TEXT NOT NULL,
    feature_id      TEXT,
    body            TEXT,
    size            INTEGER NOT NULL,
    sha256          TEXT NOT NULL,
    shared_at       INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    taken_down_at   INTEGER,
    takedown_reason TEXT
);
CREATE INDEX foundry_items_listing ON foundry_items(kind, updated_at);
CREATE INDEX foundry_items_feature ON foundry_items(feature_id, updated_at);
CREATE INDEX foundry_items_account ON foundry_items(account_id);
CREATE INDEX armory_items_kept_from ON armory_items(kept_from);

CREATE TABLE foundry_reports (
    rid        TEXT PRIMARY KEY,
    fid        TEXT NOT NULL REFERENCES foundry_items(fid) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    reason     TEXT NOT NULL,
    note       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    -- 'open', 'dismissed' or 'actioned'
    state      TEXT NOT NULL DEFAULT 'open',
    closed_by  INTEGER,
    closed_at  INTEGER
);
CREATE UNIQUE INDEX foundry_reports_one_open ON foundry_reports(fid, account_id) WHERE state = 'open';
CREATE INDEX foundry_reports_state ON foundry_reports(state, created_at);

CREATE TABLE foundry_share_log (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL
);
CREATE INDEX foundry_share_log_account ON foundry_share_log(account_id, created_at);

-- Every takedown: kept after the item, its owner or the staff account is gone.
CREATE TABLE foundry_takedowns (
    fid            TEXT NOT NULL,
    owner_id       INTEGER NOT NULL,
    by_id          INTEGER NOT NULL,
    reason         TEXT NOT NULL,
    removed_copies INTEGER NOT NULL,
    at             INTEGER NOT NULL
);
";

const SCHEMA_4: &str = "
CREATE TABLE accounts_new (
    id                  INTEGER PRIMARY KEY,
    email               TEXT,
    email_key           TEXT UNIQUE,
    email_verified_at   INTEGER,
    pending_email       TEXT,
    pending_email_key   TEXT,
    password_hash       TEXT NOT NULL,
    created_at          INTEGER NOT NULL,
    password_changed_at INTEGER NOT NULL,
    CHECK ((email IS NULL) = (email_key IS NULL)),
    CHECK ((pending_email IS NULL) = (pending_email_key IS NULL))
);
INSERT INTO accounts_new (id, email, email_key, email_verified_at, password_hash, created_at,
    password_changed_at)
SELECT id, email, email_key, email_verified_at, password_hash, created_at, password_changed_at
FROM accounts;
DROP TABLE accounts;
ALTER TABLE accounts_new RENAME TO accounts;
CREATE INDEX accounts_unverified ON accounts(created_at)
    WHERE email IS NOT NULL AND email_verified_at IS NULL;
";

/// What a token is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Confirms the account's email address.
    Verify,
    /// Sets a new password.
    Reset,
}

impl Purpose {
    fn as_str(self) -> &'static str {
        match self {
            Purpose::Verify => "verify",
            Purpose::Reset => "reset",
        }
    }
}

/// An account row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    /// Account id.
    pub id: i64,
    /// Email address as given; none for an account made without one.
    pub email: Option<String>,
    /// When the address was confirmed.
    pub email_verified_at: Option<i64>,
    /// Argon2id PHC string.
    pub password_hash: String,
    /// When the account was made.
    pub created_at: i64,
}

impl AccountRow {
    /// Whether the account may sign in and log in to games: its address is confirmed, or it has
    /// none (an account made without one is active at once).
    pub fn active(&self) -> bool {
        self.email.is_none() || self.email_verified_at.is_some()
    }
}

/// A pilot name an account holds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PilotName {
    /// The name as chosen.
    pub name: String,
    /// When the account took it.
    pub created_at: i64,
}

/// Who holds a pilot name now, if anyone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameHolder {
    /// Nobody: the name is free.
    Free,
    /// An account holds it.
    Held(i64),
    /// An account gave it up at `released_at` and still has first claim on it.
    Released {
        /// The account that gave it up.
        account_id: i64,
        /// When.
        released_at: i64,
    },
}

/// The database.
pub struct Store {
    db: Connection,
}

const ACCOUNT_COLS: &str = "id, email, email_verified_at, password_hash, created_at";

fn account_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRow> {
    Ok(AccountRow {
        id: r.get(0)?,
        email: r.get(1)?,
        email_verified_at: r.get(2)?,
        password_hash: r.get(3)?,
        created_at: r.get(4)?,
    })
}

impl Store {
    /// Opens (or creates) the database at `path` and migrates it.
    pub fn open(path: &Path) -> Result<Self, Error> {
        Self::init(Connection::open(path)?)
    }

    /// Opens the database at `path` for reading only: no file is made, nothing is migrated, and
    /// a database at another schema than this build's is refused. For tools that must not change
    /// the database or mistake a wrong path for an empty site. The error is a sentence for the
    /// operator.
    pub fn open_read_only(path: &Path) -> Result<Self, String> {
        use rusqlite::OpenFlags;
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("opening {} read-only: {e}", path.display()))?;
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        if version != SCHEMA_VERSION {
            return Err(format!(
                "{} is schema {version}, not this build's {SCHEMA_VERSION}: is it the site's database, \
                 and has the service opened it since its last upgrade?",
                path.display()
            ));
        }
        db.execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        Ok(Self { db })
    }

    /// A database in memory, for tests.
    pub fn in_memory() -> Result<Self, Error> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(db: Connection) -> Result<Self, Error> {
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )?;
        let mut store = Self { db };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<(), Error> {
        let version: i64 = self.db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            tracing::error!(
                target: "accounts",
                "the database is schema {version}, newer than this build's {SCHEMA_VERSION}; \
                 refusing to open it"
            );
            return Err(Error::Internal);
        }
        if version < 1 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_1)?;
            tx.execute_batch("PRAGMA user_version = 1")?;
            tx.commit()?;
        }
        if version < 2 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_2)?;
            tx.execute_batch("PRAGMA user_version = 2")?;
            tx.commit()?;
        }
        if version < 3 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_3)?;
            tx.execute_batch("PRAGMA user_version = 3")?;
            tx.commit()?;
        }
        if version < 4 {
            self.db.execute_batch("PRAGMA foreign_keys = OFF")?;
            let step = (|| -> Result<(), Error> {
                let tx = self.db.transaction()?;
                tx.execute_batch(SCHEMA_4)?;
                let broken: i64 =
                    tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                        r.get(0)
                    })?;
                if broken != 0 {
                    tracing::error!(target: "accounts", "schema 4: {broken} broken foreign keys");
                    return Err(Error::Internal);
                }
                tx.execute_batch("PRAGMA user_version = 4")?;
                tx.commit()?;
                Ok(())
            })();
            self.db.execute_batch("PRAGMA foreign_keys = ON")?;
            step?;
        }
        if version < 5 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_5)?;
            tx.execute_batch("PRAGMA user_version = 5")?;
            tx.commit()?;
        }
        if version < 6 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_6)?;
            tx.execute_batch("PRAGMA user_version = 6")?;
            tx.commit()?;
        }
        if version < 7 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_7)?;
            tx.execute_batch("PRAGMA user_version = 7")?;
            tx.commit()?;
        }
        if version < 8 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_8)?;
            tx.execute_batch("PRAGMA user_version = 8")?;
            tx.commit()?;
        }
        if version < 9 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_9)?;
            tx.execute_batch("PRAGMA user_version = 9")?;
            tx.commit()?;
        }
        if version < 10 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_10)?;
            tx.execute_batch("PRAGMA user_version = 10")?;
            tx.commit()?;
        }
        if version < 11 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_11)?;
            tx.execute_batch("PRAGMA user_version = 11")?;
            tx.commit()?;
        }
        if version < 12 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_12)?;
            tx.execute_batch("PRAGMA user_version = 12")?;
            tx.commit()?;
        }
        if version < 13 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_13)?;
            tx.execute_batch("PRAGMA user_version = 13")?;
            tx.commit()?;
        }
        if version < 14 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_14)?;
            tx.execute_batch("PRAGMA user_version = 14")?;
            tx.commit()?;
        }
        if version < 15 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_15)?;
            tx.execute_batch("PRAGMA user_version = 15")?;
            tx.commit()?;
        }
        if version < 16 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_16)?;
            tx.execute_batch("PRAGMA user_version = 16")?;
            tx.commit()?;
        }
        if version < 17 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_17)?;
            tx.execute_batch("PRAGMA user_version = 17")?;
            tx.commit()?;
        }
        if version < 18 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_18)?;
            tx.execute_batch("PRAGMA user_version = 18")?;
            tx.commit()?;
        }
        if version < 19 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_19)?;
            tx.execute_batch("PRAGMA user_version = 19")?;
            tx.commit()?;
        }
        if version < 20 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_20)?;
            tx.execute_batch("PRAGMA user_version = 20")?;
            tx.commit()?;
        }
        if version < 21 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_21)?;
            tx.execute_batch("PRAGMA user_version = 21")?;
            tx.commit()?;
        }
        if version < 22 {
            let tx = self.db.transaction()?;
            tx.execute_batch(SCHEMA_22)?;
            tx.execute_batch("PRAGMA user_version = 22")?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Starts a transaction. Every multi-step change goes through one.
    pub fn tx(&mut self) -> Result<Tx<'_>, Error> {
        Ok(Tx(self.db.transaction()?))
    }
}

impl crate::Accounts {
    /// Claims a Ship Lab job before fetching it. Concurrent or repeated keeps return false.
    pub fn claim_shiplab_job(&self, account: i64, job: &str) -> Result<bool, Error> {
        Ok(self.db().db.execute(
            "INSERT INTO shiplab_keeps(account_id, job_id) VALUES (?, ?)
             ON CONFLICT(account_id, job_id) DO NOTHING",
            params![account, job],
        )? == 1)
    }

    /// Allows a retry when keeping the job failed.
    pub fn release_shiplab_job(&self, account: i64, job: &str) -> Result<(), Error> {
        self.db().db.execute(
            "DELETE FROM shiplab_keeps WHERE account_id = ? AND job_id = ?",
            params![account, job],
        )?;
        Ok(())
    }
}

/// A file an owner uploaded (schema 6). The name is the random one it is served under.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Upload {
    /// The random file name it is served under, like `3f…a1.lvl`.
    pub name: String,
    /// `map`, `file` or `pack`.
    pub kind: String,
    /// Its length in bytes.
    pub size: i64,
    /// Its SHA-256, in lower-case hex.
    pub sha256: String,
    /// When it was uploaded.
    pub created_at: i64,
}

/// One thing an account keeps in its Armory (schema 10), as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmoryRow {
    /// Its random id.
    pub id: String,
    /// What it is: `mode`.
    pub kind: String,
    /// Its name, as its owner gave it.
    pub name: String,
    /// The pilot name it is credited to.
    pub made_by: String,
    /// For a game mode, the feature it configures.
    pub feature_id: Option<String>,
    /// For a game mode, its `foundation.mode/1` JSON.
    pub body: Option<String>,
    /// The body's (or file's) length in bytes.
    pub size: i64,
    /// Its SHA-256, in lower-case hex.
    pub sha256: String,
    /// The shared item a kept copy came from.
    pub kept_from: Option<String>,
    /// When it was first kept.
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
    /// For a file kind, the name of its file in `armory_files`.
    pub file: Option<String>,
    /// For a graphic, the stock sheet it replaces.
    pub sheet: Option<String>,
    /// For a file kind, how it was made (a `Credit` as JSON), if its uploader said.
    pub credit: Option<String>,
}

/// A shared item in the Foundry (schema 11), as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundryRow {
    /// Its random Foundry id.
    pub fid: String,
    /// The account that shared it.
    pub account_id: i64,
    /// The Armory item it is a snapshot of.
    pub armory_id: String,
    /// What it is: `mode`.
    pub kind: String,
    /// Its name.
    pub name: String,
    /// The pilot name it is credited to.
    pub made_by: String,
    /// For a game mode, the feature it configures.
    pub feature_id: Option<String>,
    /// For a game mode, its `foundation.mode/1` JSON.
    pub body: Option<String>,
    /// The body's (or file's) length in bytes.
    pub size: i64,
    /// Its SHA-256, in lower-case hex.
    pub sha256: String,
    /// When it was first shared.
    pub shared_at: i64,
    /// When it was last shared again.
    pub updated_at: i64,
    /// When staff took it down, if they did.
    pub taken_down_at: Option<i64>,
    /// Why, as staff said.
    pub takedown_reason: Option<String>,
    /// For a file kind, the name of its file in `armory_files`.
    pub file: Option<String>,
    /// For a graphic, the stock sheet it replaces.
    pub sheet: Option<String>,
    /// How it was made, as the Armory item said when it was shared.
    pub credit: Option<String>,
}

const FOUNDRY_COLS: &str = "fid, account_id, armory_id, kind, name, made_by, feature_id, body, \
                            size, sha256, shared_at, updated_at, taken_down_at, takedown_reason, \
                            file, sheet, credit";

/// How many words the Foundry listing's search takes (`foundry::SEARCH_WORDS` is the same).
pub const SEARCH_SLOTS: usize = 8;

/// What a Foundry search reads as a space between words of a name: ASCII punctuation, and the
/// Unicode punctuation and spaces names are likely to hold (no-break and other spaces, dashes,
/// curly quotes and apostrophes, ellipsis, middle dots and bullets, guillemets, inverted marks,
/// full-width and CJK punctuation). A search's own words split at anything but a letter, digit
/// or combining mark (`foundry::search_words`).
const SEARCH_SPACES: &str = concat!(
    "-_.,:;!?'\"()[]{}/\\|&+*#@~<>=^%$`",
    // spaces
    "\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}",
    "\u{2009}\u{200a}\u{202f}\u{205f}\u{3000}",
    // dashes and minus
    "\u{2010}\u{2011}\u{2012}\u{2013}\u{2014}\u{2015}\u{2212}",
    // quotes, apostrophes and primes
    "\u{2018}\u{2019}\u{201a}\u{201b}\u{201c}\u{201d}\u{201e}\u{201f}\u{2032}\u{2033}",
    // ellipsis, dots and bullets, guillemets, inverted marks
    "\u{2026}\u{b7}\u{2022}\u{2027}\u{30fb}\u{ab}\u{bb}\u{2039}\u{203a}\u{a1}\u{bf}",
    // CJK and full-width punctuation
    "\u{3001}\u{3002}\u{ff0c}\u{ff0e}\u{ff01}\u{ff1f}\u{ff1a}\u{ff1b}",
);

/// SQL for column `col` with each of [`SEARCH_SPACES`] replaced by a space (built from constants,
/// no input).
fn spaced(col: &str) -> String {
    SEARCH_SPACES.chars().fold(col.to_owned(), |e, c| {
        let lit = if c == '\'' {
            "''".to_owned()
        } else {
            c.to_string()
        };
        format!("replace({e}, '{lit}', ' ')")
    })
}

fn foundry_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FoundryRow> {
    Ok(FoundryRow {
        fid: r.get(0)?,
        account_id: r.get(1)?,
        armory_id: r.get(2)?,
        kind: r.get(3)?,
        name: r.get(4)?,
        made_by: r.get(5)?,
        feature_id: r.get(6)?,
        body: r.get(7)?,
        size: r.get(8)?,
        sha256: r.get(9)?,
        shared_at: r.get(10)?,
        updated_at: r.get(11)?,
        taken_down_at: r.get(12)?,
        takedown_reason: r.get(13)?,
        file: r.get(14)?,
        sheet: r.get(15)?,
        credit: r.get(16)?,
    })
}

/// A card of the features board as stored, with its vote counts and how one account voted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardRow {
    /// Its number.
    pub id: i64,
    /// Its title, one line.
    pub title: String,
    /// What it asks for; may be empty.
    pub body: String,
    /// The pilot name that suggested it, as it was then.
    pub author: String,
    /// The author's account, `None` once it is removed.
    pub account_id: Option<i64>,
    /// Its column.
    pub status: String,
    /// Staff's short note on it.
    pub note: String,
    /// When it was suggested (Unix seconds).
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
    /// Up votes.
    pub up: i64,
    /// Down votes.
    pub down: i64,
    /// The viewer's vote: -1, 0 (none, or signed out) or 1.
    pub my_vote: i64,
}

/// One step of the features board's milestone path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Milestone {
    /// What it is, one line.
    pub title: String,
    /// `done`, `now` or `next`.
    pub state: String,
    /// A short note; may be empty.
    pub note: String,
}

/// An open report on a shared item, for staff.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReportRow {
    /// Its random id.
    pub rid: String,
    /// The item reported.
    pub fid: String,
    /// The account that reported it.
    pub account_id: i64,
    /// One of the fixed reasons.
    pub reason: String,
    /// The reporter's note, possibly empty.
    pub note: String,
    /// When it was made.
    pub created_at: i64,
}

/// How many open reports, from different accounts, hide a shared item until staff look.
pub const REPORTS_TO_HIDE: i64 = 3;

const ARMORY_COLS: &str = "id, kind, name, made_by, feature_id, body, size, sha256, kept_from, \
                           created_at, updated_at, file, sheet, credit";

fn armory_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ArmoryRow> {
    Ok(ArmoryRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        name: r.get(2)?,
        made_by: r.get(3)?,
        feature_id: r.get(4)?,
        body: r.get(5)?,
        size: r.get(6)?,
        sha256: r.get(7)?,
        kept_from: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        file: r.get(11)?,
        sheet: r.get(12)?,
        credit: r.get(13)?,
    })
}

/// A transaction on the store. Dropped without [`commit`](Tx::commit), it rolls back.
pub struct Tx<'a>(Transaction<'a>);

impl Tx<'_> {
    /// Commits.
    pub fn commit(self) -> Result<(), Error> {
        Ok(self.0.commit()?)
    }

    /// The account with this email address (any case).
    pub fn account_by_email_key(&self, email_key: &str) -> Result<Option<AccountRow>, Error> {
        Ok(self
            .0
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE email_key = ?1"),
                params![email_key],
                account_row,
            )
            .optional()?)
    }

    /// The account with this id.
    pub fn account(&self, id: i64) -> Result<Option<AccountRow>, Error> {
        Ok(self
            .0
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = ?1"),
                params![id],
                account_row,
            )
            .optional()?)
    }

    /// The account that holds this pilot name now (not one that released it).
    pub fn account_by_name_key(&self, name_key: &str) -> Result<Option<AccountRow>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT a.id, a.email, a.email_verified_at, a.password_hash, a.created_at
                 FROM accounts a JOIN pilot_names n ON n.account_id = a.id
                 WHERE n.name_key = ?1 AND n.released_at IS NULL",
                params![name_key],
                account_row,
            )
            .optional()?)
    }

    /// Makes an account, with an address (the caller has checked it is free) or without one.
    pub fn insert_account(
        &self,
        email: Option<&str>,
        email_key: Option<&str>,
        password_hash: &str,
        now: i64,
    ) -> Result<i64, Error> {
        self.0.execute(
            "INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![email, email_key, password_hash, now],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    /// Marks the account's address as confirmed (if it was not already). An account without an
    /// address takes the one waiting in `pending_email` instead. Returns false if that address
    /// has meanwhile gone to another account; the pending address is then dropped.
    pub fn mark_verified(&self, account_id: i64, now: i64) -> Result<bool, Error> {
        let pending: Option<(String, String)> = self
            .0
            .query_row(
                "SELECT pending_email, pending_email_key FROM accounts
                 WHERE id = ?1 AND email IS NULL AND pending_email IS NOT NULL",
                params![account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((email, key)) = pending {
            if self.account_by_email_key(&key)?.is_some() {
                self.0.execute(
                    "UPDATE accounts SET pending_email = NULL, pending_email_key = NULL
                     WHERE id = ?1",
                    params![account_id],
                )?;
                return Ok(false);
            }
            self.0.execute(
                "UPDATE accounts SET email = ?2, email_key = ?3, email_verified_at = ?4,
                    pending_email = NULL, pending_email_key = NULL
                 WHERE id = ?1",
                params![account_id, email, key, now],
            )?;
            return Ok(true);
        }
        self.0.execute(
            "UPDATE accounts SET email_verified_at = ?2
             WHERE id = ?1 AND email_verified_at IS NULL",
            params![account_id, now],
        )?;
        Ok(true)
    }

    /// Sets the address waiting to be added to an account that has none.
    pub fn set_pending_email(&self, account_id: i64, email: &str, key: &str) -> Result<(), Error> {
        self.0.execute(
            "UPDATE accounts SET pending_email = ?2, pending_email_key = ?3
             WHERE id = ?1 AND email IS NULL",
            params![account_id, email, key],
        )?;
        Ok(())
    }

    /// Replaces the password hash.
    pub fn set_password_hash(&self, account_id: i64, hash: &str, now: i64) -> Result<(), Error> {
        self.0.execute(
            "UPDATE accounts SET password_hash = ?2, password_changed_at = ?3 WHERE id = ?1",
            params![account_id, hash, now],
        )?;
        Ok(())
    }

    /// Replaces the password hash only if it is still `old` (a re-hash after sign-in must never
    /// undo a password change that happened in between).
    pub fn upgrade_password_hash(
        &self,
        account_id: i64,
        old: &str,
        new: &str,
    ) -> Result<(), Error> {
        self.0.execute(
            "UPDATE accounts SET password_hash = ?3 WHERE id = ?1 AND password_hash = ?2",
            params![account_id, old, new],
        )?;
        Ok(())
    }

    /// Who holds a pilot name.
    pub fn name_holder(&self, name_key: &str) -> Result<NameHolder, Error> {
        let row: Option<(i64, Option<i64>)> = self
            .0
            .query_row(
                "SELECT account_id, released_at FROM pilot_names WHERE name_key = ?1",
                params![name_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            None => NameHolder::Free,
            Some((id, None)) => NameHolder::Held(id),
            Some((account_id, Some(released_at))) => NameHolder::Released {
                account_id,
                released_at,
            },
        })
    }

    /// Gives a pilot name to an account, replacing any released row for it. The caller has
    /// checked the name may be taken.
    pub fn put_name(
        &self,
        account_id: i64,
        name: &str,
        name_key: &str,
        now: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO pilot_names (name_key, name, account_id, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(name_key) DO UPDATE SET
                name = excluded.name, account_id = excluded.account_id,
                created_at = excluded.created_at, released_at = NULL",
            params![name_key, name, account_id, now],
        )?;
        Ok(())
    }

    /// Marks a held name as released.
    pub fn release_name(&self, account_id: i64, name_key: &str, now: i64) -> Result<bool, Error> {
        Ok(self.0.execute(
            "UPDATE pilot_names SET released_at = ?3
             WHERE name_key = ?2 AND account_id = ?1 AND released_at IS NULL",
            params![account_id, name_key, now],
        )? == 1)
    }

    /// The names an account holds now, oldest first.
    pub fn names(&self, account_id: i64) -> Result<Vec<PilotName>, Error> {
        let mut st = self.0.prepare(
            "SELECT name, created_at FROM pilot_names
             WHERE account_id = ?1 AND released_at IS NULL ORDER BY created_at, rowid",
        )?;
        let rows = st.query_map(params![account_id], |r| {
            Ok(PilotName {
                name: r.get(0)?,
                created_at: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Stores a token.
    pub fn insert_token(
        &self,
        hash: &[u8; 32],
        purpose: Purpose,
        account_id: i64,
        email_key: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO tokens (hash, purpose, account_id, email_key, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &hash[..],
                purpose.as_str(),
                account_id,
                email_key,
                now,
                expires_at
            ],
        )?;
        Ok(())
    }

    /// Uses a token up: deletes it and returns its account, if it was for `purpose`, has not
    /// expired, and the account still has the address it was sent to.
    pub fn take_token(
        &self,
        hash: &[u8; 32],
        purpose: Purpose,
        now: i64,
    ) -> Result<Option<i64>, Error> {
        let row: Option<(i64, i64, bool)> = self
            .0
            .query_row(
                "SELECT t.account_id, t.expires_at,
                    t.email_key = coalesce(a.email_key, a.pending_email_key)
                 FROM tokens t JOIN accounts a ON a.id = t.account_id
                 WHERE t.hash = ?1 AND t.purpose = ?2",
                params![&hash[..], purpose.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((account_id, expires_at, same_address)) = row else {
            return Ok(None);
        };
        self.0
            .execute("DELETE FROM tokens WHERE hash = ?1", params![&hash[..]])?;
        Ok((expires_at > now && same_address).then_some(account_id))
    }

    /// The account a live token is for, without using it up.
    pub fn peek_token(
        &self,
        hash: &[u8; 32],
        purpose: Purpose,
        now: i64,
    ) -> Result<Option<i64>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT t.account_id FROM tokens t JOIN accounts a ON a.id = t.account_id
                 WHERE t.hash = ?1 AND t.purpose = ?2 AND t.expires_at > ?3
                   AND t.email_key = coalesce(a.email_key, a.pending_email_key)",
                params![&hash[..], purpose.as_str(), now],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Deletes an account's tokens for one purpose.
    pub fn delete_tokens(&self, account_id: i64, purpose: Purpose) -> Result<(), Error> {
        self.0.execute(
            "DELETE FROM tokens WHERE account_id = ?1 AND purpose = ?2",
            params![account_id, purpose.as_str()],
        )?;
        Ok(())
    }

    /// Stores a session.
    pub fn insert_session(
        &self,
        hash: &[u8; 32],
        account_id: i64,
        now: i64,
        expires_at: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO sessions (hash, account_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![&hash[..], account_id, now, expires_at],
        )?;
        Ok(())
    }

    /// The account a live session belongs to.
    pub fn session_account(&self, hash: &[u8; 32], now: i64) -> Result<Option<i64>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT account_id FROM sessions WHERE hash = ?1 AND expires_at > ?2",
                params![&hash[..], now],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Ends one session.
    pub fn delete_session(&self, hash: &[u8; 32]) -> Result<(), Error> {
        self.0
            .execute("DELETE FROM sessions WHERE hash = ?1", params![&hash[..]])?;
        Ok(())
    }

    /// Ends every session of an account except `keep`.
    pub fn delete_sessions(&self, account_id: i64, keep: Option<&[u8; 32]>) -> Result<(), Error> {
        let keep: &[u8] = keep.map_or(&[], |k| &k[..]);
        self.0.execute(
            "DELETE FROM sessions WHERE account_id = ?1 AND hash != ?2",
            params![account_id, keep],
        )?;
        Ok(())
    }

    /// Stores a game pass for one of an account's pilot names.
    pub fn insert_game_pass(
        &self,
        hash: &[u8; 32],
        name_key: &str,
        account_id: i64,
        now: i64,
        expires_at: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO game_passes (hash, name_key, account_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![&hash[..], name_key, account_id, now, expires_at],
        )?;
        Ok(())
    }

    /// The account's uploads, newest first.
    pub fn uploads(&self, account_id: i64) -> Result<Vec<Upload>, Error> {
        let mut st = self.0.prepare(
            "SELECT name, kind, size, sha256, created_at FROM uploads
             WHERE account_id = ?1 ORDER BY created_at DESC, name",
        )?;
        let rows = st.query_map(params![account_id], |r| {
            Ok(Upload {
                name: r.get(0)?,
                kind: r.get(1)?,
                size: r.get(2)?,
                sha256: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// How many uploads the account made after `since` (removed ones too), and the bytes all
    /// its uploads hold.
    pub fn upload_use(&self, account_id: i64, since: i64) -> Result<(i64, i64), Error> {
        let made: i64 = self.0.query_row(
            "SELECT count(*) FROM upload_log WHERE account_id = ?1 AND created_at > ?2",
            params![account_id, since],
            |r| r.get(0),
        )?;
        let bytes: i64 = self.0.query_row(
            "SELECT coalesce(sum(size), 0) FROM uploads WHERE account_id = ?1",
            params![account_id],
            |r| r.get(0),
        )?;
        Ok((made, bytes))
    }

    /// The bytes every account's uploads hold.
    pub fn uploads_total(&self) -> Result<i64, Error> {
        Ok(self.0.query_row(
            "SELECT (SELECT coalesce(sum(size), 0) FROM uploads)
                      + (SELECT coalesce(sum(size), 0) FROM armory_files)",
            [],
            |r| r.get(0),
        )?)
    }

    /// Records an upload.
    pub fn insert_upload(&self, account_id: i64, u: &Upload) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO uploads (name, account_id, kind, size, sha256, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![u.name, account_id, u.kind, u.size, u.sha256, u.created_at],
        )?;
        self.0.execute(
            "INSERT INTO upload_log (account_id, created_at) VALUES (?1, ?2)",
            params![account_id, u.created_at],
        )?;
        Ok(())
    }

    /// Forgets one of the account's uploads. False if it has none of that name.
    pub fn delete_upload(&self, account_id: i64, name: &str) -> Result<bool, Error> {
        Ok(self.0.execute(
            "DELETE FROM uploads WHERE account_id = ?1 AND name = ?2",
            params![account_id, name],
        )? > 0)
    }

    /// The account's Armory items of `kind` (all kinds when `None`), last changed first.
    pub fn armory_items(
        &self,
        account_id: i64,
        kind: Option<&str>,
    ) -> Result<Vec<ArmoryRow>, Error> {
        let mut st = self.0.prepare(&format!(
            "SELECT {ARMORY_COLS} FROM armory_items
             WHERE account_id = ?1 AND (?2 IS NULL OR kind = ?2)
             ORDER BY updated_at DESC, created_at DESC, id"
        ))?;
        let rows = st.query_map(params![account_id, kind], armory_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// One of the account's Armory items, or `None` if it has none with that id.
    pub fn armory_item(&self, account_id: i64, id: &str) -> Result<Option<ArmoryRow>, Error> {
        Ok(self
            .0
            .query_row(
                &format!(
                    "SELECT {ARMORY_COLS} FROM armory_items WHERE account_id = ?1 AND id = ?2"
                ),
                params![account_id, id],
                armory_row,
            )
            .optional()?)
    }

    /// How many Armory items of `kind` the account keeps.
    pub fn armory_count(&self, account_id: i64, kind: &str) -> Result<i64, Error> {
        Ok(self.0.query_row(
            "SELECT COUNT(*) FROM armory_items WHERE account_id = ?1 AND kind = ?2",
            params![account_id, kind],
            |r| r.get(0),
        )?)
    }

    /// Keeps a new Armory item for the account.
    pub fn insert_armory_item(&self, account_id: i64, row: &ArmoryRow) -> Result<(), Error> {
        self.0.execute(
            &format!(
                "INSERT INTO armory_items (account_id, {ARMORY_COLS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
            ),
            params![
                account_id,
                row.id,
                row.kind,
                row.name,
                row.made_by,
                row.feature_id,
                row.body,
                row.size,
                row.sha256,
                row.kept_from,
                row.created_at,
                row.updated_at,
                row.file,
                row.sheet,
                row.credit
            ],
        )?;
        Ok(())
    }

    /// Replaces what one of the account's Armory items holds (its id, kind, origin and creation
    /// time stay). False if the account has no item with that id.
    pub fn replace_armory_item(&self, account_id: i64, row: &ArmoryRow) -> Result<bool, Error> {
        Ok(self.0.execute(
            "UPDATE armory_items
             SET name = ?3, made_by = ?4, feature_id = ?5, body = ?6, size = ?7, sha256 = ?8,
                 updated_at = ?9
             WHERE account_id = ?1 AND id = ?2",
            params![
                account_id,
                row.id,
                row.name,
                row.made_by,
                row.feature_id,
                row.body,
                row.size,
                row.sha256,
                row.updated_at
            ],
        )? > 0)
    }

    /// Removes one of the account's Armory items. False if it has none with that id.
    pub fn delete_armory_item(&self, account_id: i64, id: &str) -> Result<bool, Error> {
        Ok(self.0.execute(
            "DELETE FROM armory_items WHERE account_id = ?1 AND id = ?2",
            params![account_id, id],
        )? > 0)
    }

    /// The shared item with this Foundry id, whatever its state.
    pub fn foundry_item(&self, fid: &str) -> Result<Option<FoundryRow>, Error> {
        Ok(self
            .0
            .query_row(
                &format!("SELECT {FOUNDRY_COLS} FROM foundry_items WHERE fid = ?1"),
                params![fid],
                foundry_row,
            )
            .optional()?)
    }

    /// The shared snapshot of an Armory item, if it is shared.
    pub fn foundry_for_armory(&self, armory_id: &str) -> Result<Option<FoundryRow>, Error> {
        Ok(self
            .0
            .query_row(
                &format!("SELECT {FOUNDRY_COLS} FROM foundry_items WHERE armory_id = ?1"),
                params![armory_id],
                foundry_row,
            )
            .optional()?)
    }

    /// The account's shared items, each with how many open reports it has.
    pub fn foundry_of_account(&self, account_id: i64) -> Result<Vec<(FoundryRow, i64)>, Error> {
        let mut st = self.0.prepare(&format!(
            "SELECT {FOUNDRY_COLS},
                    (SELECT COUNT(*) FROM foundry_reports r
                     WHERE r.fid = foundry_items.fid AND r.state = 'open')
             FROM foundry_items WHERE account_id = ?1"
        ))?;
        let rows = st.query_map(params![account_id], |r| Ok((foundry_row(r)?, r.get(17)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether a shared item is in the public listing: not taken down, and with fewer than
    /// [`REPORTS_TO_HIDE`] open reports.
    pub fn foundry_visible(&self, fid: &str) -> Result<bool, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM foundry_items f
                 WHERE f.fid = ?1 AND f.taken_down_at IS NULL
                   AND (SELECT COUNT(*) FROM foundry_reports r
                        WHERE r.fid = f.fid AND r.state = 'open') < ?2",
                params![fid, REPORTS_TO_HIDE],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// A page of the public listing: `limit` items after skipping `offset`, of `kind` and
    /// `feature_id` when given, by `made_by_key` (a [`rules::name_key`](crate::rules::name_key))
    /// when given, and matching every one of `words` (at most [`SEARCH_SLOTS`]; letters, digits
    /// and combining marks only, as `foundry::search_words` makes them): each word starts a word of the item's name or
    /// of the name it is credited to, ASCII letters in any case. Newest share first, or with
    /// `kept_first` the most kept first (copies pilots keep now), then newest.
    #[allow(clippy::too_many_arguments)]
    pub fn foundry_listing(
        &self,
        kind: Option<&str>,
        feature_id: Option<&str>,
        made_by_key: Option<&str>,
        words: &[String],
        kept_first: bool,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<FoundryRow>, Error> {
        // One LIKE pattern a word slot, none for an unused one. A word has no LIKE wildcard in it:
        // it is letters, digits and combining marks only.
        let mut pattern: [Option<String>; SEARCH_SLOTS] = Default::default();
        for (slot, w) in pattern.iter_mut().zip(words) {
            debug_assert!(!w.contains(['%', '_', '\\']), "no LIKE wildcard");
            *slot = Some(format!("% {w}%"));
        }
        // By maker: credited to that pilot name and shared by the account that holds it now, so a
        // name that changed hands doesn't carry its old holder's items.
        let hay = format!("' ' || {} || ' ' || {}", spaced("name"), spaced("made_by"));
        let mut st = self.0.prepare(&format!(
            "SELECT {FOUNDRY_COLS} FROM (SELECT *, {hay} AS hay FROM foundry_items) f
             WHERE f.taken_down_at IS NULL
               AND (?1 IS NULL OR f.kind = ?1)
               AND (?2 IS NULL OR f.feature_id = ?2)
               AND (?6 IS NULL OR (lower(f.made_by) = ?6 AND EXISTS (
                    SELECT 1 FROM pilot_names n
                    WHERE n.name_key = ?6 AND n.released_at IS NULL AND n.account_id = f.account_id)))
               AND (SELECT COUNT(*) FROM foundry_reports r
                    WHERE r.fid = f.fid AND r.state = 'open') < ?3
               AND (?8 IS NULL OR f.hay LIKE ?8) AND (?9 IS NULL OR f.hay LIKE ?9)
               AND (?10 IS NULL OR f.hay LIKE ?10) AND (?11 IS NULL OR f.hay LIKE ?11)
               AND (?12 IS NULL OR f.hay LIKE ?12) AND (?13 IS NULL OR f.hay LIKE ?13)
               AND (?14 IS NULL OR f.hay LIKE ?14) AND (?15 IS NULL OR f.hay LIKE ?15)
             ORDER BY CASE WHEN ?7 THEN (SELECT COUNT(*) FROM armory_items k
                                         WHERE k.kept_from = f.fid) ELSE 0 END DESC,
                      f.updated_at DESC, f.fid
             LIMIT ?4 OFFSET ?5"
        ))?;
        let [p0, p1, p2, p3, p4, p5, p6, p7] = pattern;
        let rows = st.query_map(
            params![
                kind,
                feature_id,
                REPORTS_TO_HIDE,
                limit,
                offset,
                made_by_key,
                kept_first,
                p0,
                p1,
                p2,
                p3,
                p4,
                p5,
                p6,
                p7
            ],
            foundry_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The pilot names that shared something in the public listing, A to Z (ignoring ASCII case),
    /// with how many items each: as [`foundry_listing`](Self::foundry_listing) by that name lists
    /// them, so a name that changed hands doesn't count its old holder's items. A name whose
    /// profile is hidden, or doesn't show its contributions, is left out (as the names lookup
    /// leaves hidden profiles out). At most `limit`.
    pub fn foundry_pilots(&self, limit: i64) -> Result<Vec<(String, i64)>, Error> {
        let mut st = self.0.prepare(
            "SELECT n.name, COUNT(*) FROM foundry_items f
             JOIN pilot_names n ON n.name_key = lower(f.made_by)
                               AND n.released_at IS NULL AND n.account_id = f.account_id
             WHERE f.taken_down_at IS NULL
               AND (SELECT COUNT(*) FROM foundry_reports r
                    WHERE r.fid = f.fid AND r.state = 'open') < ?1
               AND NOT EXISTS (SELECT 1 FROM pilot_profiles h
                               WHERE h.name_key = n.name_key AND h.account_id = n.account_id
                                 AND (h.hidden = 1 OR h.show_contribs = 0))
             GROUP BY n.name_key
             ORDER BY n.name_key
             LIMIT ?2",
        )?;
        let rows = st.query_map(params![REPORTS_TO_HIDE, limit], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Shares a snapshot (a new row), or replaces the snapshot under the same Foundry id.
    pub fn put_foundry_item(&self, row: &FoundryRow) -> Result<(), Error> {
        self.0.execute(
            &format!(
                "INSERT INTO foundry_items ({FOUNDRY_COLS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                         ?17)
                 ON CONFLICT(fid) DO UPDATE SET
                    name = excluded.name, made_by = excluded.made_by,
                    feature_id = excluded.feature_id, body = excluded.body,
                    size = excluded.size, sha256 = excluded.sha256,
                    updated_at = excluded.updated_at, file = excluded.file,
                    sheet = excluded.sheet, credit = excluded.credit"
            ),
            params![
                row.fid,
                row.account_id,
                row.armory_id,
                row.kind,
                row.name,
                row.made_by,
                row.feature_id,
                row.body,
                row.size,
                row.sha256,
                row.shared_at,
                row.updated_at,
                row.taken_down_at,
                row.takedown_reason,
                row.file,
                row.sheet,
                row.credit
            ],
        )?;
        Ok(())
    }

    /// Stops sharing: removes the snapshot and its reports. False if there was none.
    pub fn delete_foundry_item(&self, fid: &str) -> Result<bool, Error> {
        Ok(self
            .0
            .execute("DELETE FROM foundry_items WHERE fid = ?1", params![fid])?
            > 0)
    }

    /// Notes a share, for the daily limit.
    pub fn log_share(&self, account_id: i64, at: i64) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO foundry_share_log (account_id, created_at) VALUES (?1, ?2)",
            params![account_id, at],
        )?;
        Ok(())
    }

    /// Shares the account made after `since`, and the items it shares now.
    pub fn share_use(&self, account_id: i64, since: i64) -> Result<(i64, i64), Error> {
        let today = self.0.query_row(
            "SELECT COUNT(*) FROM foundry_share_log WHERE account_id = ?1 AND created_at > ?2",
            params![account_id, since],
            |r| r.get(0),
        )?;
        let shared = self.0.query_row(
            "SELECT COUNT(*) FROM foundry_items WHERE account_id = ?1",
            params![account_id],
            |r| r.get(0),
        )?;
        Ok((today, shared))
    }

    /// Forgets the share log before `before`.
    pub fn prune_share_log(&self, before: i64) -> Result<(), Error> {
        self.0.execute(
            "DELETE FROM foundry_share_log WHERE created_at < ?1",
            params![before],
        )?;
        Ok(())
    }

    /// The account's Armory item kept from this shared item, if it kept one.
    pub fn kept_copy(&self, account_id: i64, fid: &str) -> Result<Option<String>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT id FROM armory_items WHERE account_id = ?1 AND kept_from = ?2",
                params![account_id, fid],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The Foundry ids, of those given, the account has kept a copy of.
    pub fn kept_of(&self, account_id: i64) -> Result<Vec<String>, Error> {
        let mut st = self.0.prepare(
            "SELECT kept_from FROM armory_items WHERE account_id = ?1 AND kept_from IS NOT NULL",
        )?;
        let rows = st.query_map(params![account_id], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Removes every Armory copy kept from a shared item, but not the sharer's own item. Returns
    /// how many went.
    pub fn delete_kept_copies(&self, fid: &str) -> Result<usize, Error> {
        Ok(self.0.execute(
            "DELETE FROM armory_items WHERE kept_from = ?1",
            params![fid],
        )?)
    }

    /// Records a report. False if the account already has an open report on the item.
    pub fn insert_report(&self, r: &ReportRow) -> Result<bool, Error> {
        Ok(self.0.execute(
            "INSERT INTO foundry_reports (rid, fid, account_id, reason, note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT DO NOTHING",
            params![r.rid, r.fid, r.account_id, r.reason, r.note, r.created_at],
        )? > 0)
    }

    /// Every open report, oldest first.
    pub fn open_reports(&self) -> Result<Vec<ReportRow>, Error> {
        let mut st = self.0.prepare(
            "SELECT rid, fid, account_id, reason, note, created_at FROM foundry_reports
             WHERE state = 'open' ORDER BY created_at, rid",
        )?;
        let rows = st.query_map([], |r| {
            Ok(ReportRow {
                rid: r.get(0)?,
                fid: r.get(1)?,
                account_id: r.get(2)?,
                reason: r.get(3)?,
                note: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Closes one open report as `state` (`dismissed`). False if there is no open report with
    /// that id.
    pub fn close_report(&self, rid: &str, by: i64, at: i64) -> Result<bool, Error> {
        Ok(self.0.execute(
            "UPDATE foundry_reports SET state = 'dismissed', closed_by = ?2, closed_at = ?3
             WHERE rid = ?1 AND state = 'open'",
            params![rid, by, at],
        )? > 0)
    }

    /// Takes a shared item down: hides it, closes its open reports as actioned and logs it.
    pub fn take_down(
        &self,
        item: &FoundryRow,
        by: i64,
        reason: &str,
        removed_copies: usize,
        at: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "UPDATE foundry_items SET taken_down_at = ?2, takedown_reason = ?3 WHERE fid = ?1",
            params![item.fid, at, reason],
        )?;
        self.0.execute(
            "UPDATE foundry_reports SET state = 'actioned', closed_by = ?2, closed_at = ?3
             WHERE fid = ?1 AND state = 'open'",
            params![item.fid, by, at],
        )?;
        self.0.execute(
            "INSERT INTO foundry_takedowns (fid, owner_id, by_id, reason, removed_copies, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                item.fid,
                item.account_id,
                by,
                reason,
                removed_copies as i64,
                at
            ],
        )?;
        Ok(())
    }

    /// The name of the Armory file holding these bytes, if one does.
    pub fn armory_file_by_sha(&self, sha256: &str) -> Result<Option<String>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT name FROM armory_files WHERE sha256 = ?1",
                params![sha256],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Records an Armory file, unless one with the same bytes is recorded already. Returns the
    /// name the bytes are kept under: `name`, or the one recorded before.
    pub fn insert_armory_file(
        &self,
        name: &str,
        sha256: &str,
        size: i64,
        at: i64,
    ) -> Result<String, Error> {
        self.0.execute(
            "INSERT INTO armory_files (name, sha256, size, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(sha256) DO NOTHING",
            params![name, sha256, size, at],
        )?;
        self.armory_file_by_sha(sha256)?.ok_or(Error::Internal)
    }

    /// Whether an Armory file is recorded and something still names it.
    pub fn armory_file_live(&self, name: &str) -> Result<bool, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM armory_files f WHERE f.name = ?1
                   AND (EXISTS (SELECT 1 FROM armory_items WHERE file = f.name)
                        OR EXISTS (SELECT 1 FROM foundry_items WHERE file = f.name))",
                params![name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether an Armory file is recorded, named or not.
    pub fn armory_file_known(&self, name: &str) -> Result<bool, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM armory_files WHERE name = ?1",
                params![name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Forgets the Armory files no item or snapshot names, recorded before `before`, and returns
    /// their names.
    pub fn prune_armory_files(&self, before: i64) -> Result<Vec<String>, Error> {
        let mut st = self.0.prepare(
            "DELETE FROM armory_files
             WHERE created_at < ?1
               AND NOT EXISTS (SELECT 1 FROM armory_items WHERE file = armory_files.name)
               AND NOT EXISTS (SELECT 1 FROM foundry_items WHERE file = armory_files.name)
             RETURNING name",
        )?;
        let rows = st.query_map(params![before], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---- wearing Armory items (schema 14, `crate::armory_sets`) ----

    /// The account's slots: (slot, ship, item id), in a stable order.
    pub fn armory_slots(&self, account_id: i64) -> Result<Vec<(String, i64, String)>, Error> {
        let mut st = self.0.prepare(
            "SELECT slot, ship, item_id FROM armory_slots WHERE account_id = ?1 ORDER BY slot, ship",
        )?;
        let rows = st.query_map(params![account_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Puts `item_id` on a slot, replacing what was there.
    pub fn put_armory_slot(
        &self,
        account_id: i64,
        slot: &str,
        ship: i64,
        item_id: &str,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT OR REPLACE INTO armory_slots (account_id, slot, ship, item_id) VALUES (?1, ?2, ?3, ?4)",
            params![account_id, slot, ship, item_id],
        )?;
        Ok(())
    }

    /// Empties a slot. False if it was empty.
    pub fn clear_armory_slot(&self, account_id: i64, slot: &str, ship: i64) -> Result<bool, Error> {
        Ok(self.0.execute(
            "DELETE FROM armory_slots WHERE account_id = ?1 AND slot = ?2 AND ship = ?3",
            params![account_id, slot, ship],
        )? > 0)
    }

    /// The account's sets: (id, name, created at), oldest first.
    pub fn armory_sets(&self, account_id: i64) -> Result<Vec<(String, String, i64)>, Error> {
        let mut st = self.0.prepare(
            "SELECT id, name, created_at FROM armory_sets WHERE account_id = ?1 ORDER BY created_at, rowid",
        )?;
        let rows = st.query_map(params![account_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Where the account's items stand in its sets: (set id, item id, place), in set order.
    pub fn armory_set_items(&self, account_id: i64) -> Result<Vec<(String, String, i64)>, Error> {
        let mut st = self.0.prepare(
            "SELECT m.set_id, m.item_id, m.pos FROM armory_set_items m
             JOIN armory_sets s ON s.id = m.set_id
             WHERE s.account_id = ?1 ORDER BY m.set_id, m.pos, m.item_id",
        )?;
        let rows = st.query_map(params![account_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Adds a set.
    pub fn insert_armory_set(
        &self,
        account_id: i64,
        id: &str,
        name: &str,
        now: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO armory_sets (id, account_id, name, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![id, account_id, name, now],
        )?;
        Ok(())
    }

    /// Renames one of the account's sets. False if it has none with that id.
    pub fn rename_armory_set(&self, account_id: i64, id: &str, name: &str) -> Result<bool, Error> {
        Ok(self.0.execute(
            "UPDATE armory_sets SET name = ?3 WHERE account_id = ?1 AND id = ?2",
            params![account_id, id, name],
        )? > 0)
    }

    /// Removes one of the account's sets (its items stay, in no set). False if it has none with that id.
    pub fn delete_armory_set(&self, account_id: i64, id: &str) -> Result<bool, Error> {
        Ok(self.0.execute(
            "DELETE FROM armory_sets WHERE account_id = ?1 AND id = ?2",
            params![account_id, id],
        )? > 0)
    }

    /// Puts an item at the end of a set, out of any other.
    pub fn put_in_armory_set(&self, set_id: &str, item_id: &str) -> Result<(), Error> {
        self.0.execute(
            "INSERT OR REPLACE INTO armory_set_items (item_id, set_id, pos)
             VALUES (?2, ?1, (SELECT COALESCE(MAX(pos), 0) + 1 FROM armory_set_items WHERE set_id = ?1))",
            params![set_id, item_id],
        )?;
        Ok(())
    }

    /// Takes an item out of whatever set it is in. False if it was in none.
    pub fn take_out_of_armory_set(&self, item_id: &str) -> Result<bool, Error> {
        Ok(self.0.execute(
            "DELETE FROM armory_set_items WHERE item_id = ?1",
            params![item_id],
        )? > 0)
    }

    /// The account's single-icon items: (item id, cells as kept, "13,23").
    pub fn armory_cells(&self, account_id: i64) -> Result<Vec<(String, String)>, Error> {
        let mut st = self.0.prepare(
            "SELECT c.item_id, c.cells FROM armory_cells c JOIN armory_items i ON i.id = c.item_id
             WHERE i.account_id = ?1 ORDER BY c.item_id",
        )?;
        let rows = st.query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Sets the cells an item holds, or makes it a whole sheet again with `None`.
    pub fn set_armory_cells(&self, item_id: &str, cells: Option<&str>) -> Result<(), Error> {
        match cells {
            Some(c) => self.0.execute(
                "INSERT OR REPLACE INTO armory_cells (item_id, cells) VALUES (?1, ?2)",
                params![item_id, c],
            )?,
            None => self.0.execute(
                "DELETE FROM armory_cells WHERE item_id = ?1",
                params![item_id],
            )?,
        };
        Ok(())
    }

    /// The single-icon items the account wears, in the order they were put on (later on top).
    pub fn armory_patches(&self, account_id: i64) -> Result<Vec<String>, Error> {
        let mut st = self.0.prepare(
            "SELECT item_id FROM armory_patches WHERE account_id = ?1 ORDER BY pos, item_id",
        )?;
        let rows = st.query_map(params![account_id], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Wears a single-icon item on top of the others.
    pub fn wear_armory_patch(&self, account_id: i64, item_id: &str) -> Result<(), Error> {
        self.0.execute(
            "INSERT OR REPLACE INTO armory_patches (item_id, account_id, pos)
             VALUES (?2, ?1, (SELECT COALESCE(MAX(pos), 0) + 1 FROM armory_patches WHERE account_id = ?1))",
            params![account_id, item_id],
        )?;
        Ok(())
    }

    /// Takes off a worn single-icon item. False if it was not worn.
    pub fn take_off_armory_patch(&self, account_id: i64, item_id: &str) -> Result<bool, Error> {
        Ok(self.0.execute(
            "DELETE FROM armory_patches WHERE account_id = ?1 AND item_id = ?2",
            params![account_id, item_id],
        )? > 0)
    }

    /// How many file items the account keeps, and their bytes together.
    pub fn armory_file_use(&self, account_id: i64) -> Result<(i64, i64), Error> {
        Ok(self.0.query_row(
            "SELECT COUNT(*), coalesce(sum(size), 0) FROM armory_items
             WHERE account_id = ?1 AND file IS NOT NULL",
            params![account_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Forgets the upload log before `before`.
    pub fn prune_upload_log(&self, before: i64) -> Result<(), Error> {
        self.0.execute(
            "DELETE FROM upload_log WHERE created_at < ?1",
            params![before],
        )?;
        Ok(())
    }

    /// Forgets every upload made before `before`; returns their names.
    pub fn prune_uploads(&self, before: i64) -> Result<Vec<String>, Error> {
        let mut st = self
            .0
            .prepare("DELETE FROM uploads WHERE created_at < ?1 RETURNING name")?;
        let rows = st.query_map(params![before], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether an upload of this name is recorded (for anyone).
    pub fn upload_exists(&self, name: &str) -> Result<bool, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM uploads WHERE name = ?1",
                params![name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Housekeeping: deletes accounts with an address never confirmed and made before `unverified_before` (which
    /// frees their names), released names held since before `released_before`, and expired
    /// tokens and sessions. Returns how many accounts were deleted.
    pub fn tidy(
        &self,
        now: i64,
        unverified_before: i64,
        released_before: i64,
    ) -> Result<usize, Error> {
        let accounts = self.0.execute(
            "DELETE FROM accounts
             WHERE email IS NOT NULL AND email_verified_at IS NULL AND created_at < ?1",
            params![unverified_before],
        )?;
        self.0.execute(
            "DELETE FROM pilot_names WHERE released_at IS NOT NULL AND released_at < ?1",
            params![released_before],
        )?;
        self.0
            .execute("DELETE FROM tokens WHERE expires_at <= ?1", params![now])?;
        self.0
            .execute("DELETE FROM sessions WHERE expires_at <= ?1", params![now])?;
        self.0.execute(
            "DELETE FROM game_passes WHERE expires_at <= ?1",
            params![now],
        )?;
        Ok(accounts)
    }
}

/// A pilot profile as stored (`crate::profiles`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRow {
    /// The account that held the name when the row was written.
    pub account_id: i64,
    /// The bio, plain text.
    pub bio: String,
    /// The Armory item shown as the avatar, if any.
    pub avatar: Option<String>,
    /// Whether the profile shows the pilot's Foundry contributions.
    pub show_contribs: bool,
    /// Whether it shows the pilot's arenas.
    pub show_arenas: bool,
    /// Hidden by the site's admins.
    pub hidden: bool,
}

/// A wall message as stored (`crate::profiles`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WallRow {
    /// Its id.
    pub id: i64,
    /// The wall's pilot name, as a key.
    pub wall_key: String,
    /// The account that held the wall's name when it was left.
    pub wall_account: i64,
    /// The account that left it.
    pub author_account: i64,
    /// The pilot name it was left as.
    pub author: String,
    /// The message that starts its thread, for a reply.
    pub parent_id: Option<i64>,
    /// What it says.
    pub text: String,
    /// When it was left.
    pub created_at: i64,
    /// When it was removed, if it was.
    pub removed_at: Option<i64>,
    /// Whether the account that left it still holds the name it was left as.
    pub author_linked: bool,
}

const WALL_COLS: &str = "id, wall_key, wall_account, author_account, author, parent_id, text,
    created_at, removed_at,
    EXISTS (SELECT 1 FROM pilot_names n WHERE n.name_key = lower(wall_posts.author)
            AND n.account_id = wall_posts.author_account AND n.released_at IS NULL)";

fn wall_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WallRow> {
    Ok(WallRow {
        id: r.get(0)?,
        wall_key: r.get(1)?,
        wall_account: r.get(2)?,
        author_account: r.get(3)?,
        author: r.get(4)?,
        parent_id: r.get(5)?,
        text: r.get(6)?,
        created_at: r.get(7)?,
        removed_at: r.get(8)?,
        author_linked: r.get(9)?,
    })
}

/// Pilot profiles and walls (`crate::profiles`).
impl Tx<'_> {
    /// Who holds this pilot name now: the account, the name as held, and when it took it.
    pub fn name_holding(&self, name_key: &str) -> Result<Option<(i64, String, i64)>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT account_id, name, created_at FROM pilot_names
                 WHERE name_key = ?1 AND released_at IS NULL",
                params![name_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    /// The stored profile of a pilot name, whoever held it when it was written.
    pub fn profile_row(&self, name_key: &str) -> Result<Option<ProfileRow>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT account_id, bio, avatar, show_contribs, show_arenas, hidden
                 FROM pilot_profiles WHERE name_key = ?1",
                params![name_key],
                |r| {
                    Ok(ProfileRow {
                        account_id: r.get(0)?,
                        bio: r.get(1)?,
                        avatar: r.get(2)?,
                        show_contribs: r.get::<_, i64>(3)? != 0,
                        show_arenas: r.get::<_, i64>(4)? != 0,
                        hidden: r.get::<_, i64>(5)? != 0,
                    })
                },
            )
            .optional()?)
    }

    /// The owner's save. A row another account wrote (the name changed hands since) is replaced
    /// whole; the owner's own row keeps its hidden flag, which only admins change.
    #[allow(clippy::too_many_arguments)]
    pub fn put_profile(
        &self,
        name_key: &str,
        account_id: i64,
        bio: &str,
        avatar: Option<&str>,
        show_contribs: bool,
        show_arenas: bool,
        now: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO pilot_profiles
                (name_key, account_id, bio, avatar, show_contribs, show_arenas, hidden, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)
             ON CONFLICT(name_key) DO UPDATE SET
                hidden = CASE WHEN account_id = excluded.account_id THEN hidden ELSE 0 END,
                account_id = excluded.account_id, bio = excluded.bio, avatar = excluded.avatar,
                show_contribs = excluded.show_contribs, show_arenas = excluded.show_arenas,
                updated_at = excluded.updated_at",
            params![
                name_key,
                account_id,
                bio,
                avatar,
                show_contribs,
                show_arenas,
                now
            ],
        )?;
        Ok(())
    }

    /// Admins: clear the bio and/or hide or show the profile of a name `account_id` holds. A row
    /// another account wrote is started afresh first.
    pub fn moderate_profile(
        &self,
        name_key: &str,
        account_id: i64,
        clear_bio: bool,
        hidden: Option<bool>,
        now: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO pilot_profiles (name_key, account_id, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(name_key) DO UPDATE SET
                bio = CASE WHEN account_id = excluded.account_id THEN bio ELSE '' END,
                avatar = CASE WHEN account_id = excluded.account_id THEN avatar END,
                show_contribs = CASE WHEN account_id = excluded.account_id THEN show_contribs ELSE 1 END,
                show_arenas = CASE WHEN account_id = excluded.account_id THEN show_arenas ELSE 1 END,
                hidden = CASE WHEN account_id = excluded.account_id THEN hidden ELSE 0 END,
                account_id = excluded.account_id",
            params![name_key, account_id, now],
        )?;
        if clear_bio {
            self.0.execute(
                "UPDATE pilot_profiles SET bio = '', updated_at = ?2 WHERE name_key = ?1",
                params![name_key, now],
            )?;
        }
        if let Some(h) = hidden {
            self.0.execute(
                "UPDATE pilot_profiles SET hidden = ?2, updated_at = ?3 WHERE name_key = ?1",
                params![name_key, h, now],
            )?;
        }
        Ok(())
    }

    /// The newest messages that start a thread on a wall (not removed), newest first, older than
    /// `before` when given.
    pub fn wall_threads(
        &self,
        wall_key: &str,
        wall_account: i64,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WallRow>, Error> {
        let mut st = self.0.prepare(&format!(
            "SELECT {WALL_COLS} FROM wall_posts
             WHERE wall_key = ?1 AND wall_account = ?2 AND parent_id IS NULL AND removed_at IS NULL
               AND (?3 IS NULL OR id < ?3)
             ORDER BY id DESC LIMIT ?4"
        ))?;
        let rows = st.query_map(params![wall_key, wall_account, before, limit], wall_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The replies (not removed) on a wall under the threads whose ids are `first..=last`, oldest
    /// first: a page of threads, in one query.
    pub fn wall_replies(
        &self,
        wall_key: &str,
        wall_account: i64,
        first: i64,
        last: i64,
    ) -> Result<Vec<WallRow>, Error> {
        let mut st = self.0.prepare(&format!(
            "SELECT {WALL_COLS} FROM wall_posts
             WHERE wall_key = ?1 AND wall_account = ?2 AND parent_id BETWEEN ?3 AND ?4
               AND removed_at IS NULL
             ORDER BY id"
        ))?;
        let rows = st.query_map(params![wall_key, wall_account, first, last], wall_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The mentions in the messages of a page of threads (ids `first..=last`, and their replies)
    /// on a wall, in one query: the message's id and the name, in the order each message mentions
    /// them. Only names still held by the account they were mentioned as, so a mention never
    /// points at a later holder of the name.
    pub fn wall_page_mentions(
        &self,
        wall_key: &str,
        wall_account: i64,
        first: i64,
        last: i64,
    ) -> Result<Vec<(i64, String)>, Error> {
        let mut st = self.0.prepare(
            "SELECT m.post_id, m.name FROM wall_mentions m
             JOIN wall_posts p ON p.id = m.post_id
             JOIN pilot_names n ON n.name_key = m.name_key AND n.account_id = m.account_id
                               AND n.released_at IS NULL
             WHERE p.wall_key = ?1 AND p.wall_account = ?2 AND p.removed_at IS NULL
               AND (p.id BETWEEN ?3 AND ?4 OR p.parent_id BETWEEN ?3 AND ?4)
             ORDER BY m.rowid",
        )?;
        let rows = st.query_map(params![wall_key, wall_account, first, last], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// One wall message, removed or not.
    pub fn wall_post(&self, id: i64) -> Result<Option<WallRow>, Error> {
        Ok(self
            .0
            .query_row(
                &format!("SELECT {WALL_COLS} FROM wall_posts WHERE id = ?1"),
                params![id],
                wall_row,
            )
            .optional()?)
    }

    /// How many wall messages an account left after `since`, removed ones included.
    pub fn wall_posts_since(&self, author_account: i64, since: i64) -> Result<i64, Error> {
        Ok(self.0.query_row(
            "SELECT count(*) FROM wall_posts WHERE author_account = ?1 AND created_at > ?2",
            params![author_account, since],
            |r| r.get(0),
        )?)
    }

    /// A new wall message; its id.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_wall_post(
        &self,
        wall_key: &str,
        wall_account: i64,
        author_account: i64,
        author: &str,
        parent_id: Option<i64>,
        text: &str,
        now: i64,
    ) -> Result<i64, Error> {
        self.0.execute(
            "INSERT INTO wall_posts
                (wall_key, wall_account, author_account, author, parent_id, text, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                wall_key,
                wall_account,
                author_account,
                author,
                parent_id,
                text,
                now
            ],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    /// Records that a message @mentions the account holding `name`.
    pub fn insert_wall_mention(
        &self,
        post_id: i64,
        name_key: &str,
        account_id: i64,
        name: &str,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT OR IGNORE INTO wall_mentions (post_id, name_key, account_id, name)
             VALUES (?1, ?2, ?3, ?4)",
            params![post_id, name_key, account_id, name],
        )?;
        Ok(())
    }

    /// How many replies to message `parent_id` are not removed.
    pub fn wall_reply_count(&self, parent_id: i64) -> Result<i64, Error> {
        Ok(self.0.query_row(
            "SELECT count(*) FROM wall_posts WHERE parent_id = ?1 AND removed_at IS NULL",
            params![parent_id],
            |r| r.get(0),
        )?)
    }

    /// Marks a wall message removed, by `by`.
    pub fn remove_wall_post(&self, id: i64, by: i64, now: i64) -> Result<(), Error> {
        self.0.execute(
            "UPDATE wall_posts SET removed_at = ?2, removed_by = ?3 WHERE id = ?1 AND removed_at IS NULL",
            params![id, now, by],
        )?;
        Ok(())
    }
}

/// A friendship or a request to be friends, as one account sees it (`crate::friends`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendRow {
    /// The account's own pilot name in it, as held now.
    pub mine: String,
    /// The other pilot name, as held now.
    pub theirs: String,
    /// When it was made (Unix seconds).
    pub at: i64,
}

/// The friendships of account `?1`: its own name, the other name (each as held now) and since. A
/// row counts only while both accounts still hold their names, as the joins check.
const FRIENDSHIPS_OF: &str = "
SELECT me.name, them.name, x.at FROM (
    SELECT a_key AS my_key, b_key AS their_key, b_account AS their_account, since AS at
      FROM friendships WHERE a_account = ?1
    UNION ALL
    SELECT b_key, a_key, a_account, since FROM friendships WHERE b_account = ?1
) x
JOIN pilot_names me ON me.name_key = x.my_key AND me.account_id = ?1 AND me.released_at IS NULL
JOIN pilot_names them ON them.name_key = x.their_key AND them.account_id = x.their_account
     AND them.released_at IS NULL";

/// The requests account `?1` has had (`to`) or sent (`from`); `{me}` and `{them}` are the sides.
fn requests_sql(me: &str, them: &str) -> String {
    format!(
        "SELECT me.name, them.name, r.created_at FROM friend_requests r
         JOIN pilot_names me ON me.name_key = r.{me}_key AND me.account_id = r.{me}_account
              AND me.released_at IS NULL
         JOIN pilot_names them ON them.name_key = r.{them}_key AND them.account_id = r.{them}_account
              AND them.released_at IS NULL
         WHERE r.{me}_account = ?1"
    )
}

/// A friendship's two sides in stored order.
fn pair<'a>(k1: &'a str, acc1: i64, k2: &'a str, acc2: i64) -> (&'a str, i64, &'a str, i64) {
    if k1 < k2 {
        (k1, acc1, k2, acc2)
    } else {
        (k2, acc2, k1, acc1)
    }
}

/// Friends and requests to be friends (`crate::friends`).
impl Tx<'_> {
    fn friend_rows(&self, sql: &str, account: i64) -> Result<Vec<FriendRow>, Error> {
        let mut st = self.0.prepare(sql)?;
        let rows = st.query_map(params![account], |r| {
            Ok(FriendRow {
                mine: r.get(0)?,
                theirs: r.get(1)?,
                at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The account's friendships.
    pub fn friendships_of(&self, account: i64) -> Result<Vec<FriendRow>, Error> {
        self.friend_rows(FRIENDSHIPS_OF, account)
    }

    /// The requests the account has had.
    pub fn friend_requests_to(&self, account: i64) -> Result<Vec<FriendRow>, Error> {
        self.friend_rows(&requests_sql("to", "from"), account)
    }

    /// The requests the account has sent that wait for an answer.
    pub fn friend_requests_from(&self, account: i64) -> Result<Vec<FriendRow>, Error> {
        self.friend_rows(&requests_sql("from", "to"), account)
    }

    /// How many friendships the account has, over all its names.
    pub fn friend_count(&self, account: i64) -> Result<i64, Error> {
        Ok(self.0.query_row(
            &format!("SELECT COUNT(*) FROM ({FRIENDSHIPS_OF})"),
            params![account],
            |r| r.get(0),
        )?)
    }

    /// How many of the account's requests wait for an answer, over all its names.
    pub fn friend_requests_waiting(&self, account: i64) -> Result<i64, Error> {
        Ok(self.0.query_row(
            &format!("SELECT COUNT(*) FROM ({})", requests_sql("from", "to")),
            params![account],
            |r| r.get(0),
        )?)
    }

    /// Whether the two names, held by those accounts, are friends.
    pub fn is_friendship(&self, k1: &str, acc1: i64, k2: &str, acc2: i64) -> Result<bool, Error> {
        let (a, aa, b, ba) = pair(k1, acc1, k2, acc2);
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM friendships
                 WHERE a_key = ?1 AND a_account = ?2 AND b_key = ?3 AND b_account = ?4",
                params![a, aa, b, ba],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether one name, held by that account, asked the other.
    pub fn is_friend_request(
        &self,
        from_key: &str,
        from_account: i64,
        to_key: &str,
        to_account: i64,
    ) -> Result<bool, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM friend_requests
                 WHERE from_key = ?1 AND from_account = ?2 AND to_key = ?3 AND to_account = ?4",
                params![from_key, from_account, to_key, to_account],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Makes the two names friends (replacing any row a former holder of either left).
    pub fn put_friendship(
        &self,
        k1: &str,
        acc1: i64,
        k2: &str,
        acc2: i64,
        now: i64,
    ) -> Result<(), Error> {
        let (a, aa, b, ba) = pair(k1, acc1, k2, acc2);
        self.0.execute(
            "INSERT INTO friendships (a_key, a_account, b_key, b_account, since)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(a_key, b_key) DO UPDATE SET
                a_account = excluded.a_account, b_account = excluded.b_account,
                since = excluded.since",
            params![a, aa, b, ba, now],
        )?;
        Ok(())
    }

    /// Records a request (replacing any row a former holder of either name left).
    pub fn put_friend_request(
        &self,
        from_key: &str,
        from_account: i64,
        to_key: &str,
        to_account: i64,
        now: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO friend_requests (from_key, from_account, to_key, to_account, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(from_key, to_key) DO UPDATE SET
                from_account = excluded.from_account, to_account = excluded.to_account,
                created_at = excluded.created_at",
            params![from_key, from_account, to_key, to_account, now],
        )?;
        Ok(())
    }

    /// Ends the two names' friendship; whether there was one.
    pub fn drop_friendship(&self, k1: &str, acc1: i64, k2: &str, acc2: i64) -> Result<bool, Error> {
        let (a, aa, b, ba) = pair(k1, acc1, k2, acc2);
        Ok(self.0.execute(
            "DELETE FROM friendships
             WHERE a_key = ?1 AND a_account = ?2 AND b_key = ?3 AND b_account = ?4",
            params![a, aa, b, ba],
        )? > 0)
    }

    /// Removes one name's request to the other; whether there was one.
    pub fn drop_friend_request(
        &self,
        from_key: &str,
        from_account: i64,
        to_key: &str,
        to_account: i64,
    ) -> Result<bool, Error> {
        Ok(self.0.execute(
            "DELETE FROM friend_requests
             WHERE from_key = ?1 AND from_account = ?2 AND to_key = ?3 AND to_account = ?4",
            params![from_key, from_account, to_key, to_account],
        )? > 0)
    }

    /// Ends every friendship and request of a name its account is releasing.
    pub fn drop_name_friends(&self, name_key: &str, account: i64) -> Result<(), Error> {
        self.0.execute(
            "DELETE FROM friendships
             WHERE (a_key = ?1 AND a_account = ?2) OR (b_key = ?1 AND b_account = ?2)",
            params![name_key, account],
        )?;
        self.0.execute(
            "DELETE FROM friend_requests
             WHERE (from_key = ?1 AND from_account = ?2) OR (to_key = ?1 AND to_account = ?2)",
            params![name_key, account],
        )?;
        Ok(())
    }
}

/// One of an account's inbox notes, as stored on the walls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteRow {
    /// The wall message's id.
    pub id: i64,
    /// "reply", "mention" or "wall".
    pub kind: String,
    /// Which of the account's names it is for, as held.
    pub to_name: String,
    /// The pilot name the message was left as.
    pub author: String,
    /// Whether the account that left it still holds that name.
    pub author_linked: bool,
    /// Whose wall it is on, as held.
    pub wall: String,
    /// The message that starts its thread, for a reply.
    pub parent_id: Option<i64>,
    /// What it says.
    pub text: String,
    /// When it was left.
    pub created_at: i64,
}

/// One conversation in an account's inbox: the last message between one of its names and
/// another pilot's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationRow {
    /// The last message's id.
    pub last_id: i64,
    /// The account's name in it.
    pub my_name: String,
    /// The other pilot's name, as held when the last message was sent.
    pub other_name: String,
    /// Whether the account the other name belonged to still holds it.
    pub linked: bool,
    /// The last message's text.
    pub text: String,
    /// When it was sent.
    pub created_at: i64,
    /// Whether the account sent it.
    pub from_me: bool,
    /// How many messages to the account in it are unread.
    pub unread: i64,
}

/// One direct message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRow {
    /// Its id.
    pub id: i64,
    /// The account that sent it.
    pub from_account: i64,
    /// The name it was sent as, as held then.
    pub from_name: String,
    /// The name it was sent to, as held then.
    pub to_name: String,
    /// What it says.
    pub text: String,
    /// When it was sent.
    pub created_at: i64,
}

/// One side of a conversation: an account's pilot name (its key), the other pilot name's key,
/// and the account that held the other name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    /// The account's name key.
    pub my_key: String,
    /// The other name's key.
    pub other_key: String,
    /// The account that held the other name.
    pub other_account: i64,
}

/// An account's notes (`?1`) newer than wall message `?2`, one per wall message, as the table
/// `notes` (the floor keeps a count of unread ones to the messages after the read point):
/// replies in threads started as one of its names, mentions of its names, and messages on its
/// names' walls, while the account still holds the name. A message that is more than one of these is a reply before a
/// mention before a wall message, and for the first of its names in name order. Left out:
/// removed messages and replies under a removed one, the account's own messages, walls whose
/// name is no longer held by their account, and hidden walls other than its own.
const NOTES_OF: &str = "
WITH cand(post_id, kind, rank, to_name) AS (
    SELECT p.id, 'reply', 0, n.name FROM wall_posts t
      JOIN pilot_names n ON n.name_key = lower(t.author) AND n.account_id = t.author_account
                        AND n.released_at IS NULL
      JOIN wall_posts p ON p.parent_id = t.id AND p.id > ?2
     WHERE t.author_account = ?1
    UNION ALL
    SELECT m.post_id, 'mention', 1, n.name FROM wall_mentions m
      JOIN pilot_names n ON n.name_key = m.name_key AND n.account_id = m.account_id
                        AND n.released_at IS NULL
     WHERE m.account_id = ?1 AND m.post_id > ?2
    UNION ALL
    SELECT p.id, 'wall', 2, n.name FROM wall_posts p
      JOIN pilot_names n ON n.name_key = p.wall_key AND n.account_id = p.wall_account
                        AND n.released_at IS NULL
     WHERE p.wall_account = ?1 AND p.id > ?2
),
best AS (
    SELECT post_id, kind, to_name FROM (
        SELECT post_id, kind, to_name,
               row_number() OVER (PARTITION BY post_id ORDER BY rank, lower(to_name)) AS n
          FROM cand)
     WHERE n = 1
),
notes AS (
    SELECT p.id, b.kind, b.to_name, p.author,
           EXISTS (SELECT 1 FROM pilot_names a WHERE a.name_key = lower(p.author)
                   AND a.account_id = p.author_account AND a.released_at IS NULL) AS linked,
           w.name AS wall, p.parent_id, p.text, p.created_at
      FROM best b
      JOIN wall_posts p ON p.id = b.post_id
      JOIN pilot_names w ON w.name_key = p.wall_key AND w.account_id = p.wall_account
                        AND w.released_at IS NULL
      LEFT JOIN wall_posts t ON t.id = p.parent_id
     WHERE p.removed_at IS NULL AND t.removed_at IS NULL AND p.author_account <> ?1
       AND (p.wall_account = ?1 OR NOT EXISTS (
            SELECT 1 FROM pilot_profiles h WHERE h.name_key = p.wall_key
               AND h.account_id = p.wall_account AND h.hidden = 1))
)";

/// An account's (`?1`) conversations as the tables `held` (their messages, from the account's
/// side, for the names it still holds) and `last` (one row a conversation: its last message's id,
/// how many messages to the account in it are unread, and its newest message to the account).
const CONVERSATIONS_OF: &str = "
WITH mine AS (
    SELECT id, from_key AS my_key, from_name AS my_name, to_key AS other_key,
           to_account AS other_account, to_name AS other_name, 1 AS from_me,
           0 AS unread, text, created_at
      FROM direct_messages WHERE from_account = ?1
    UNION ALL
    SELECT id, to_key, to_name, from_key, from_account, from_name, 0,
           read_at IS NULL, text, created_at
      FROM direct_messages WHERE to_account = ?1
),
held AS (
    SELECT * FROM mine m WHERE EXISTS (
        SELECT 1 FROM pilot_names n WHERE n.name_key = m.my_key
           AND n.account_id = ?1 AND n.released_at IS NULL)
),
last AS (
    SELECT max(id) AS last_id, sum(unread) AS unread,
           max(CASE WHEN from_me = 0 THEN id END) AS last_in FROM held
     GROUP BY my_key, other_key, other_account
)";

/// The inbox (`crate::inbox`).
impl Tx<'_> {
    /// The account's newest notes newer than `after`, newest first.
    pub fn inbox_notes(&self, account: i64, after: i64, limit: i64) -> Result<Vec<NoteRow>, Error> {
        let mut st = self.0.prepare(&format!(
            "{NOTES_OF}
             SELECT id, kind, to_name, author, linked, wall, parent_id, text, created_at
               FROM notes ORDER BY id DESC LIMIT ?3"
        ))?;
        let rows = st.query_map(params![account, after, limit], |r| {
            Ok(NoteRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                to_name: r.get(2)?,
                author: r.get(3)?,
                author_linked: r.get(4)?,
                wall: r.get(5)?,
                parent_id: r.get(6)?,
                text: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many of the account's notes are newer than `upto`, and the newest one's id (0 for
    /// none). Only the notes after `upto` are read from the walls.
    pub fn inbox_note_counts(&self, account: i64, upto: i64) -> Result<(i64, i64), Error> {
        Ok(self.0.query_row(
            &format!(
                "{NOTES_OF}
                 SELECT count(*), coalesce(max(id), 0) FROM notes"
            ),
            params![account, upto],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// The wall message the account has read its notes up to (0 for none).
    pub fn inbox_read_upto(&self, account: i64) -> Result<i64, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT notes_upto FROM inbox_reads WHERE account_id = ?1",
                params![account],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// Records that the account has read its notes up to wall message `upto`.
    pub fn set_inbox_read_upto(&self, account: i64, upto: i64) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO inbox_reads (account_id, notes_upto) VALUES (?1, ?2)
             ON CONFLICT (account_id) DO UPDATE SET notes_upto = excluded.notes_upto",
            params![account, upto],
        )?;
        Ok(())
    }

    /// How many direct messages the account sent after `since`.
    pub fn messages_sent_since(&self, account: i64, since: i64) -> Result<i64, Error> {
        Ok(self.0.query_row(
            "SELECT count(*) FROM direct_messages WHERE from_account = ?1 AND created_at > ?2",
            params![account, since],
            |r| r.get(0),
        )?)
    }

    /// How many direct messages the account sent to name `to_key`, held by `to_account`, since
    /// that name last wrote to any of the account's names.
    pub fn messages_unanswered(
        &self,
        account: i64,
        to_key: &str,
        to_account: i64,
    ) -> Result<i64, Error> {
        Ok(self.0.query_row(
            "SELECT count(*) FROM direct_messages
              WHERE from_account = ?1 AND to_key = ?2 AND to_account = ?3
                AND id > coalesce((SELECT max(id) FROM direct_messages
                                    WHERE from_key = ?2 AND from_account = ?3
                                      AND to_account = ?1), 0)",
            params![account, to_key, to_account],
            |r| r.get(0),
        )?)
    }

    /// A new direct message, from and to (name key, account, name as held); its id.
    pub fn insert_message(
        &self,
        from: (&str, i64, &str),
        to: (&str, i64, &str),
        text: &str,
        now: i64,
    ) -> Result<i64, Error> {
        self.0.execute(
            "INSERT INTO direct_messages
                (from_key, from_account, from_name, to_key, to_account, to_name, text, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![from.0, from.1, from.2, to.0, to.1, to.2, text, now],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    /// The account's conversations, the most recent first: those of the names it still holds.
    pub fn conversations(&self, account: i64, limit: i64) -> Result<Vec<ConversationRow>, Error> {
        let mut st = self.0.prepare(&format!(
            "{CONVERSATIONS_OF}
             SELECT h.id, h.my_name, h.other_name,
                    EXISTS (SELECT 1 FROM pilot_names n WHERE n.name_key = h.other_key
                            AND n.account_id = h.other_account AND n.released_at IS NULL)
                    AND NOT EXISTS (SELECT 1 FROM pilot_profiles p WHERE p.name_key = h.other_key
                            AND p.account_id = h.other_account AND p.hidden = 1),
                    h.text, h.created_at, h.from_me, l.unread
               FROM last l JOIN held h ON h.id = l.last_id
              ORDER BY l.last_id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![account, limit], |r| {
            Ok(ConversationRow {
                last_id: r.get(0)?,
                my_name: r.get(1)?,
                other_name: r.get(2)?,
                linked: r.get(3)?,
                text: r.get(4)?,
                created_at: r.get(5)?,
                from_me: r.get(6)?,
                unread: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// In the account's `limit` most recent conversations (those the inbox lists, so opening
    /// them clears the count): how many direct messages to the account are unread, and the
    /// newest message to it (0 for none), which rises with every message that comes.
    pub fn message_counts(&self, account: i64, limit: i64) -> Result<(i64, i64), Error> {
        Ok(self.0.query_row(
            &format!(
                "{CONVERSATIONS_OF}
                 SELECT coalesce(sum(unread), 0), coalesce(max(last_in), 0) FROM (
                     SELECT unread, last_in FROM last ORDER BY last_id DESC LIMIT ?2)"
            ),
            params![account, limit],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// The conversation direct message `id` belongs to, from the side of the account, if it sent
    /// or received it.
    pub fn message_pair(&self, account: i64, id: i64) -> Result<Option<Pair>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT CASE WHEN from_account = ?1 THEN from_key ELSE to_key END,
                        CASE WHEN from_account = ?1 THEN to_key ELSE from_key END,
                        CASE WHEN from_account = ?1 THEN to_account ELSE from_account END
                   FROM direct_messages
                  WHERE id = ?2 AND (from_account = ?1 OR to_account = ?1)",
                params![account, id],
                |r| {
                    Ok(Pair {
                        my_key: r.get(0)?,
                        other_key: r.get(1)?,
                        other_account: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// The account that held name `other_key` in the account's latest message between its name
    /// `my_key` and that name, if they have any.
    pub fn last_other_account(
        &self,
        account: i64,
        my_key: &str,
        other_key: &str,
    ) -> Result<Option<i64>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT other FROM (
                     SELECT id, to_account AS other FROM direct_messages
                      WHERE from_account = ?1 AND from_key = ?2 AND to_key = ?3
                     UNION ALL
                     SELECT id, from_account FROM direct_messages
                      WHERE to_account = ?1 AND to_key = ?2 AND from_key = ?3
                 ) ORDER BY id DESC LIMIT 1",
                params![account, my_key, other_key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The newest messages of a conversation, older than `before` when given, newest first.
    pub fn conversation_messages(
        &self,
        account: i64,
        pair: &Pair,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<MessageRow>, Error> {
        let mut st = self.0.prepare(
            "SELECT id, from_account, from_name, to_name, text, created_at FROM direct_messages
              WHERE ((from_account = ?1 AND from_key = ?2 AND to_key = ?3 AND to_account = ?4)
                  OR (to_account = ?1 AND to_key = ?2 AND from_key = ?3 AND from_account = ?4))
                AND (?5 IS NULL OR id < ?5)
              ORDER BY id DESC LIMIT ?6",
        )?;
        let rows = st.query_map(
            params![
                account,
                pair.my_key,
                pair.other_key,
                pair.other_account,
                before,
                limit
            ],
            |r| {
                Ok(MessageRow {
                    id: r.get(0)?,
                    from_account: r.get(1)?,
                    from_name: r.get(2)?,
                    to_name: r.get(3)?,
                    text: r.get(4)?,
                    created_at: r.get(5)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks the messages the account received in a conversation read.
    pub fn mark_conversation_read(&self, account: i64, pair: &Pair, now: i64) -> Result<(), Error> {
        self.0.execute(
            "UPDATE direct_messages SET read_at = ?5
              WHERE to_account = ?1 AND to_key = ?2 AND from_key = ?3 AND from_account = ?4
                AND read_at IS NULL",
            params![
                account,
                pair.my_key,
                pair.other_key,
                pair.other_account,
                now
            ],
        )?;
        Ok(())
    }

    /// Held pilot names whose key starts with `prefix_key` (already in lower case), in key order,
    /// leaving out hidden profiles.
    pub fn names_starting(&self, prefix_key: &str, limit: i64) -> Result<Vec<String>, Error> {
        let mut st = self.0.prepare(
            "SELECT n.name FROM pilot_names n
              WHERE n.released_at IS NULL
                AND n.name_key >= ?1 AND n.name_key < ?1 || char(1114111)
                AND NOT EXISTS (SELECT 1 FROM pilot_profiles h WHERE h.name_key = n.name_key
                                AND h.account_id = n.account_id AND h.hidden = 1)
              ORDER BY n.name_key LIMIT ?2",
        )?;
        let rows = st.query_map(params![prefix_key, limit], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// The features board (`crate::board`).
impl Tx<'_> {
    /// A new card with its author's up vote; its id.
    #[allow(clippy::too_many_arguments)]
    pub fn board_insert(
        &self,
        title: &str,
        body: &str,
        author: &str,
        account_id: i64,
        status: &str,
        now: i64,
    ) -> Result<i64, Error> {
        self.0.execute(
            "INSERT INTO board_items (title, body, author, account_id, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![title, body, author, account_id, status, now],
        )?;
        let id = self.0.last_insert_rowid();
        self.board_vote(id, account_id, 1, now)?;
        Ok(id)
    }

    /// How many cards the account suggested after `since`.
    pub fn board_suggested_since(&self, account_id: i64, since: i64) -> Result<i64, Error> {
        Ok(self.0.query_row(
            "SELECT count(*) FROM board_items WHERE account_id = ?1 AND created_at > ?2",
            params![account_id, since],
            |r| r.get(0),
        )?)
    }

    /// A card's status and author's account, or `None` when there is no such card.
    pub fn board_item(&self, id: i64) -> Result<Option<(String, Option<i64>)>, Error> {
        Ok(self
            .0
            .query_row(
                "SELECT status, account_id FROM board_items WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// The account's vote on a card: 1 or -1 sets it, 0 takes it back.
    pub fn board_vote(&self, id: i64, account_id: i64, vote: i64, now: i64) -> Result<(), Error> {
        if vote == 0 {
            self.0.execute(
                "DELETE FROM board_votes WHERE item_id = ?1 AND account_id = ?2",
                params![id, account_id],
            )?;
        } else {
            self.0.execute(
                "INSERT INTO board_votes (item_id, account_id, vote, at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (item_id, account_id) DO UPDATE SET vote = ?3, at = ?4",
                params![id, account_id, vote, now],
            )?;
        }
        Ok(())
    }

    /// New words for a card.
    pub fn board_words(&self, id: i64, title: &str, body: &str, now: i64) -> Result<(), Error> {
        self.0.execute(
            "UPDATE board_items SET title = ?2, body = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, title, body, now],
        )?;
        Ok(())
    }

    /// A card's column and note; also `merged` and `removed`, which take it off the board.
    pub fn board_status(
        &self,
        id: i64,
        status: &str,
        note: Option<&str>,
        now: i64,
    ) -> Result<(), Error> {
        self.0.execute(
            "UPDATE board_items SET status = ?2, note = coalesce(?3, note), updated_at = ?4
             WHERE id = ?1",
            params![id, status, note, now],
        )?;
        Ok(())
    }

    /// Card `from` is a duplicate of `into`: its votes move over (an account that voted on both
    /// keeps its vote on `into`), the cards merged into it follow it, and it is listed under
    /// `into`.
    pub fn board_merge(&self, from: i64, into: i64, now: i64) -> Result<(), Error> {
        self.0.execute(
            "INSERT INTO board_votes (item_id, account_id, vote, at)
             SELECT ?2, account_id, vote, at FROM board_votes WHERE item_id = ?1
             ON CONFLICT (item_id, account_id) DO NOTHING",
            params![from, into],
        )?;
        self.0
            .execute("DELETE FROM board_votes WHERE item_id = ?1", params![from])?;
        self.0.execute(
            "UPDATE board_items SET merged_into = ?2 WHERE merged_into = ?1",
            params![from, into],
        )?;
        self.0.execute(
            "UPDATE board_items SET status = 'merged', merged_into = ?2, updated_at = ?3 WHERE id = ?1",
            params![from, into, now],
        )?;
        self.0.execute(
            "UPDATE board_items SET updated_at = ?2 WHERE id = ?1",
            params![into, now],
        )?;
        Ok(())
    }

    /// The cards on the board (not merged or removed), with their votes and the viewer's.
    pub fn board_cards(&self, viewer: Option<i64>) -> Result<Vec<BoardRow>, Error> {
        let mut st = self.0.prepare(
            "SELECT f.id, f.title, f.body, f.author, f.account_id, f.status, f.note, f.created_at,
                    f.updated_at,
                    (SELECT count(*) FROM board_votes v WHERE v.item_id = f.id AND v.vote > 0),
                    (SELECT count(*) FROM board_votes v WHERE v.item_id = f.id AND v.vote < 0),
                    coalesce((SELECT v.vote FROM board_votes v
                              WHERE v.item_id = f.id AND v.account_id = ?1), 0)
             FROM board_items f
             WHERE f.status IN ('suggested', 'planned', 'progress', 'shipped', 'declined')",
        )?;
        let rows = st.query_map(params![viewer], |r| {
            Ok(BoardRow {
                id: r.get(0)?,
                title: r.get(1)?,
                body: r.get(2)?,
                author: r.get(3)?,
                account_id: r.get(4)?,
                status: r.get(5)?,
                note: r.get(6)?,
                created_at: r.get(7)?,
                updated_at: r.get(8)?,
                up: r.get(9)?,
                down: r.get(10)?,
                my_vote: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Merged cards: (id, title, the card they are listed under), oldest first.
    pub fn board_merged(&self) -> Result<Vec<(i64, String, i64)>, Error> {
        let mut st = self.0.prepare(
            "SELECT id, title, merged_into FROM board_items
             WHERE status = 'merged' AND merged_into IS NOT NULL ORDER BY id",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The milestone path, in order.
    pub fn board_milestones(&self) -> Result<Vec<Milestone>, Error> {
        let mut st = self
            .0
            .prepare("SELECT title, state, note FROM board_milestones ORDER BY pos")?;
        let rows = st.query_map([], |r| {
            Ok(Milestone {
                title: r.get(0)?,
                state: r.get(1)?,
                note: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replaces the milestone path.
    pub fn board_set_milestones(&self, list: &[Milestone]) -> Result<(), Error> {
        self.0.execute("DELETE FROM board_milestones", [])?;
        for (pos, m) in list.iter().enumerate() {
            self.0.execute(
                "INSERT INTO board_milestones (pos, title, state, note) VALUES (?1, ?2, ?3, ?4)",
                params![pos as i64, m.title, m.state, m.note],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// Takes a full database back before schema 21.
    const DROP_21: &str = "DROP TABLE direct_messages; DROP TABLE inbox_reads;
                           DROP INDEX wall_posts_wall_account;
                           DROP INDEX wall_mentions_account_post;
                           CREATE INDEX wall_mentions_account ON wall_mentions(account_id);";
    /// Takes a full database back before schema 20 (and 21).
    const DROP_20: &str = "DROP TABLE direct_messages; DROP TABLE inbox_reads;
                           DROP INDEX wall_posts_wall_account;
                           DROP INDEX wall_mentions_account_post;
                           CREATE INDEX wall_mentions_account ON wall_mentions(account_id);
                           DROP TABLE friend_requests; DROP TABLE friendships;";
    /// Takes a full database back before schema 19 (and 20, 21).
    const DROP_19: &str = "DROP TABLE direct_messages; DROP TABLE inbox_reads;
                           DROP TABLE friend_requests; DROP TABLE friendships;
                           DROP TABLE wall_mentions; DROP TABLE wall_posts; DROP TABLE pilot_profiles;";
    /// Takes a full database back before schema 18 (and 19 to 21).
    const DROP_18: &str = "DROP TABLE direct_messages; DROP TABLE inbox_reads;
                           DROP TABLE friend_requests; DROP TABLE friendships;
                           DROP TABLE wall_mentions; DROP TABLE wall_posts; DROP TABLE pilot_profiles;
                           ALTER TABLE biller_zones DROP COLUMN token_logins;";
    /// Takes a full database back before schema 16 (and 17 to 21), for a test of an older one.
    const DROP_16: &str = "DROP TABLE direct_messages; DROP TABLE inbox_reads;
                           DROP TABLE friend_requests; DROP TABLE friendships;
                           DROP TABLE wall_mentions; DROP TABLE wall_posts; DROP TABLE pilot_profiles;
                           ALTER TABLE biller_zones DROP COLUMN token_logins;
                           DROP TABLE board_votes; DROP TABLE board_milestones; DROP TABLE board_items;
                           ALTER TABLE link_arenas DROP COLUMN privacy;";
    /// Drops schema 14's tables, as the first step back to an older database.
    const DROP_14: &str = "DROP TABLE IF EXISTS shiplab_keeps; DROP TABLE IF EXISTS armory_patches; DROP TABLE IF EXISTS armory_cells;
                           DROP TABLE IF EXISTS armory_set_items; DROP TABLE IF EXISTS armory_sets;
                           DROP TABLE IF EXISTS armory_slots;";

    use super::*;

    #[test]
    fn a_new_database_is_at_the_current_schema() {
        let s = Store::in_memory().expect("open");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("v");
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn a_newer_database_is_refused() {
        let dir = std::env::temp_dir().join(format!("site-accounts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("newer.db");
        let _ = std::fs::remove_file(&path);
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch("PRAGMA user_version = 99").expect("bump");
        }
        assert!(Store::open(&path).is_err());
        // An existing current database opens again.
        let path2 = dir.join("current.db");
        let _ = std::fs::remove_file(&path2);
        drop(Store::open(&path2).expect("first"));
        assert!(Store::open(&path2).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_13_keeps_armory_files_and_adds_credits() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v12-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v12.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 12 database with an account and a kept file.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "ALTER TABLE armory_items DROP COLUMN credit;
                 ALTER TABLE foundry_items DROP COLUMN credit;
                 PRAGMA user_version = 12;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO armory_items (id, account_id, kind, name, made_by, size, sha256,
                                           created_at, updated_at, file)
                 VALUES ('x', 1, 'banner', 'Flag', 'Nova', 2, '00', 1, 1, 'f.bmp');",
            )
            .expect("v12 rows");
        }
        let mut s = Store::open(&path).expect("migrate");
        let version: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        let items = tx.armory_items(1, None).expect("armory");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].file.as_deref(), Some("f.bmp"));
        assert_eq!(
            items[0].credit, None,
            "what was kept before says nothing of how"
        );
        drop(tx);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_12_keeps_the_foundry_and_adds_armory_files() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v11-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v11.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 11 database with an account and a kept mode.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "ALTER TABLE armory_items DROP COLUMN credit;
                 ALTER TABLE foundry_items DROP COLUMN credit;
                 DROP INDEX armory_items_file;
                 DROP INDEX foundry_items_file;
                 ALTER TABLE armory_items DROP COLUMN file;
                 ALTER TABLE armory_items DROP COLUMN sheet;
                 ALTER TABLE foundry_items DROP COLUMN file;
                 ALTER TABLE foundry_items DROP COLUMN sheet;
                 DROP TABLE armory_files;
                 PRAGMA user_version = 11;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO armory_items (id, account_id, kind, name, made_by, size, sha256,
                                           created_at, updated_at)
                 VALUES ('x', 1, 'mode', 'Fast duel', 'Nova', 2, '00', 1, 1);",
            )
            .expect("v11 rows");
        }
        let mut s = Store::open(&path).expect("migrate");
        let version: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        let items = tx.armory_items(1, None).expect("armory");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].file, None);
        assert_eq!(tx.armory_file_use(1).expect("use"), (0, 0));
        assert_eq!(tx.uploads_total().expect("total"), 0);
        drop(tx);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_11_keeps_the_armory_and_adds_the_foundry() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v10-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v10.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 10 database with an account and a kept mode.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "ALTER TABLE armory_items DROP COLUMN credit;
                 ALTER TABLE foundry_items DROP COLUMN credit;
                 DROP INDEX armory_items_file;
                 DROP INDEX foundry_items_file;
                 ALTER TABLE armory_items DROP COLUMN file;
                 ALTER TABLE armory_items DROP COLUMN sheet;
                 ALTER TABLE foundry_items DROP COLUMN file;
                 ALTER TABLE foundry_items DROP COLUMN sheet;
                 DROP TABLE armory_files;
                 DROP TABLE foundry_takedowns;
                 DROP TABLE foundry_share_log;
                 DROP TABLE foundry_reports;
                 DROP TABLE foundry_items;
                 DROP INDEX armory_items_kept_from;
                 PRAGMA user_version = 10;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO armory_items (id, account_id, kind, name, made_by, size, sha256,
                                           created_at, updated_at)
                 VALUES ('x', 1, 'mode', 'Fast duel', 'Nova', 2, '00', 1, 1);",
            )
            .expect("v10 rows");
        }
        let mut s = Store::open(&path).expect("migrate");
        let version: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        assert_eq!(tx.armory_items(1, None).expect("armory").len(), 1);
        assert!(tx.foundry_for_armory("x").expect("foundry").is_none());
        assert!(tx.open_reports().expect("reports").is_empty());
        drop(tx);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_10_keeps_accounts_and_adds_the_armory() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v9-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v9.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 9 database with an account.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "DROP TABLE armory_items;
                 DROP TABLE armory_files;
                 DROP TABLE foundry_takedowns;
                 DROP TABLE foundry_share_log;
                 DROP TABLE foundry_reports;
                 DROP TABLE foundry_items;
                 PRAGMA user_version = 9;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);",
            )
            .expect("v9 rows");
        }
        let mut s = Store::open(&path).expect("migrate");
        let version: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        assert!(tx.armory_items(1, None).expect("armory").is_empty());
        let row = ArmoryRow {
            id: "x".into(),
            kind: "mode".into(),
            name: "Fast duel".into(),
            made_by: "Nova".into(),
            feature_id: Some("foundation.duel".into()),
            body: Some("{}".into()),
            size: 2,
            sha256: "00".into(),
            kept_from: None,
            created_at: 1,
            updated_at: 1,
            file: None,
            sheet: None,
            credit: Some(r#"{"source":"procedural"}"#.into()),
        };
        tx.insert_armory_item(1, &row).expect("insert");
        assert_eq!(tx.armory_item(1, "x").expect("read"), Some(row));
        tx.commit().expect("commit");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_22_drops_the_mention_index_the_pair_covers() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v21-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v21.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(
                "CREATE INDEX wall_mentions_account ON wall_mentions(account_id);
                 PRAGMA user_version = 21;",
            )
            .expect("v21");
        }
        let s = Store::open(&path).expect("migrate");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(v, 22);
        let names: Vec<String> = s
            .db
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'wall_mentions' AND sql IS NOT NULL ORDER BY name")
            .expect("prepare")
            .query_map([], |r| r.get(0))
            .expect("indexes")
            .collect::<Result<_, _>>()
            .expect("names");
        assert_eq!(names, ["wall_mentions_account_post"]);
        // a lookup by account alone still uses it
        let plan: String =
            s.db.query_row(
                "EXPLAIN QUERY PLAN SELECT post_id FROM wall_mentions WHERE account_id = 1",
                [],
                |r| r.get(3),
            )
            .expect("plan");
        assert!(plan.contains("wall_mentions_account_post"), "{plan}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_21_adds_an_empty_inbox_and_keeps_the_walls() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v20-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v20.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_21).expect("back before schema 21");
            c.execute_batch(
                "PRAGMA user_version = 20;
                 INSERT INTO accounts (id, email, email_key, email_verified_at, password_hash,
                                       created_at, password_changed_at)
                 VALUES (1, 'nova@example.org', 'nova@example.org', 5, 'x', 5, 5),
                        (2, 'vega@example.org', 'vega@example.org', 5, 'x', 5, 5);
                 INSERT INTO pilot_names (name_key, name, account_id, created_at)
                 VALUES ('nova', 'Nova', 1, 5), ('vega', 'Vega', 2, 5);
                 INSERT INTO wall_posts (id, wall_key, wall_account, author_account, author,
                                         text, created_at)
                 VALUES (7, 'nova', 1, 2, 'Vega', 'hi', 6);",
            )
            .expect("v20");
        }
        let mut s = Store::open(&path).expect("migrate");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(v, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        // The wall message left before is a note, read: existing accounts don't start with
        // the walls' whole past unread.
        assert_eq!(tx.inbox_read_upto(1).expect("upto"), 7);
        assert_eq!(tx.inbox_read_upto(2).expect("upto"), 7);
        // only notes after the read point are read from the walls, and there are none
        assert_eq!(tx.inbox_note_counts(1, 7).expect("counts"), (0, 0));
        assert!(tx.conversations(1, 10).expect("conversations").is_empty());
        // the floors in the notes have their indexes; schema 22 leaves out the one it covers
        let indexes: Vec<String> =
            tx.0.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index'
                  AND name IN ('wall_posts_wall_account', 'wall_mentions_account_post',
                               'wall_mentions_account') ORDER BY name",
            )
            .expect("prepare")
            .query_map([], |r| r.get(0))
            .expect("indexes")
            .collect::<Result<_, _>>()
            .expect("names");
        assert_eq!(
            indexes,
            ["wall_mentions_account_post", "wall_posts_wall_account"]
        );
        tx.insert_message(("vega", 2, "Vega"), ("nova", 1, "Nova"), "hello", 9)
            .expect("message");
        let hello = tx.message_counts(1, 10).expect("counts").1;
        assert_eq!(tx.message_counts(1, 10).expect("counts"), (1, hello));
        assert!(hello > 0);
        // the account's own messages are not news
        tx.insert_message(("nova", 1, "Nova"), ("vega", 2, "Vega"), "back", 10)
            .expect("message");
        assert_eq!(tx.message_counts(1, 10).expect("counts"), (1, hello));
        // Only the conversations the inbox lists count: the most recent `limit`.
        tx.insert_message(("star", 2, "Star"), ("nova", 1, "Nova"), "hi", 11)
            .expect("message");
        tx.insert_message(("star", 2, "Star"), ("nova", 1, "Nova"), "there", 12)
            .expect("message");
        let there = tx.message_counts(1, 1).expect("counts").1;
        assert!(there > hello);
        assert_eq!(tx.message_counts(1, 10).expect("counts"), (3, there));
        assert_eq!(tx.message_counts(1, 1).expect("counts"), (2, there));
        tx.commit().expect("commit");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_20_adds_no_friends_and_keeps_the_accounts() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v19-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v19.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_20).expect("back before schema 20");
            c.execute_batch(
                "PRAGMA user_version = 19;
                 INSERT INTO accounts (id, email, email_key, email_verified_at, password_hash,
                                       created_at, password_changed_at)
                 VALUES (1, 'nova@example.org', 'nova@example.org', 5, 'x', 5, 5),
                        (2, 'vega@example.org', 'vega@example.org', 5, 'x', 5, 5);
                 INSERT INTO pilot_names (name_key, name, account_id, created_at)
                 VALUES ('nova', 'Nova', 1, 5), ('vega', 'Vega', 2, 5);",
            )
            .expect("v19");
        }
        let mut s = Store::open(&path).expect("migrate");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(v, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        assert_eq!(
            tx.name_holding("vega").expect("name"),
            Some((2, "Vega".into(), 5))
        );
        assert!(tx.friendships_of(1).expect("friends").is_empty());
        assert!(tx.friend_requests_to(2).expect("requests").is_empty());
        tx.put_friend_request("nova", 1, "vega", 2, 9).expect("ask");
        tx.put_friendship("vega", 2, "nova", 1, 9).expect("friends");
        let row = FriendRow {
            mine: "Vega".into(),
            theirs: "Nova".into(),
            at: 9,
        };
        assert_eq!(
            tx.friendships_of(2).expect("friends"),
            std::slice::from_ref(&row)
        );
        assert_eq!(tx.friend_requests_to(2).expect("requests"), [row]);
        tx.commit().expect("commit");
        // They go with either account.
        s.db.execute("DELETE FROM accounts WHERE id = 1", [])
            .expect("delete");
        let left: i64 = s
            .db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM friendships) + (SELECT COUNT(*) FROM friend_requests)",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(left, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_19_adds_empty_profiles_and_walls_and_keeps_the_accounts() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v18-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v18.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_19).expect("back before schema 19");
            c.execute_batch(
                "PRAGMA user_version = 18;
                 INSERT INTO accounts (id, email, email_key, email_verified_at, password_hash,
                                       created_at, password_changed_at)
                 VALUES (1, 'nova@example.org', 'nova@example.org', 5, 'x', 5, 5);
                 INSERT INTO pilot_names (name_key, name, account_id, created_at)
                 VALUES ('nova', 'Nova', 1, 5);",
            )
            .expect("v18");
        }
        let mut s = Store::open(&path).expect("migrate");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(v, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        assert_eq!(
            tx.name_holding("nova").expect("name"),
            Some((1, "Nova".into(), 5))
        );
        assert_eq!(tx.profile_row("nova").expect("profile"), None);
        assert!(
            tx.wall_threads("nova", 1, None, 20)
                .expect("wall")
                .is_empty()
        );
        tx.put_profile("nova", 1, "Hi.", None, true, false, 9)
            .expect("save");
        let id = tx
            .insert_wall_post("nova", 1, 1, "Nova", None, "First.", 9)
            .expect("post");
        tx.insert_wall_mention(id, "nova", 1, "Nova")
            .expect("mention");
        assert_eq!(
            tx.wall_page_mentions("nova", 1, id, id).expect("mentions"),
            [(id, "Nova".to_owned())]
        );
        tx.commit().expect("commit");
        // They go with the account.
        s.db.execute("DELETE FROM accounts WHERE id = 1", [])
            .expect("delete");
        let left: i64 =
            s.db.query_row(
                "SELECT (SELECT count(*) FROM pilot_profiles) + (SELECT count(*) FROM wall_posts)
                      + (SELECT count(*) FROM wall_mentions)",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(left, 0);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_18_leaves_every_biller_zone_without_token_logins() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v17-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v17.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_18).expect("back before schema 18");
            c.execute_batch(
                "PRAGMA user_version = 17;
                 INSERT INTO biller_zones (zone_id, password_hash, trusted_at, revoked_at)
                 VALUES ('zone-a', x'01', 5, NULL), ('zone-b', x'02', 5, 9);",
            )
            .expect("v17");
        }
        let s = Store::open(&path).expect("migrate");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(v, SCHEMA_VERSION);
        let rows: Vec<(String, i64)> =
            s.db.prepare("SELECT zone_id, token_logins FROM biller_zones ORDER BY zone_id")
                .expect("prepare")
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows");
        assert_eq!(rows, [("zone-a".to_owned(), 0), ("zone-b".to_owned(), 0)]);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_17_adds_the_board_with_its_first_milestones() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v16.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_18).expect("back before schema 18");
            c.execute_batch(
                "DROP TABLE board_votes; DROP TABLE board_milestones; DROP TABLE board_items;
                 PRAGMA user_version = 16;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);",
            )
            .expect("v16");
        }
        let mut s = Store::open(&path).expect("migrate");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("version");
        assert_eq!(v, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        let ms = tx.board_milestones().expect("milestones");
        assert_eq!(ms.len(), 5);
        assert_eq!(ms[0].state, "now");
        assert!(tx.board_cards(None).expect("cards").is_empty());
        let id = tx
            .board_insert("A new idea", "", "Nova", 1, "suggested", 9)
            .expect("insert");
        assert_eq!(tx.board_cards(Some(1)).expect("cards")[0].my_vote, 1);
        // removing an account keeps its cards and takes its votes
        tx.0.execute("DELETE FROM accounts WHERE id = 1", [])
            .expect("delete");
        let c = &tx.board_cards(None).expect("cards")[0];
        assert_eq!((c.id, c.account_id, c.up), (id, None, 0));
        drop(tx);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_16_takes_each_arenas_privacy_from_its_latest_events() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v15-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v15.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 15 database: ctf was hidden, maze hidden then open again, duel
            // hidden, declined and requested anew (a new record, open), pit never changed.
            let c = Connection::open(&path).expect("open");
            let ev = |seq: i64, arena: &str, kind: &str, change: &str| {
                format!(
                    "INSERT INTO link_arena_events (zone_id, seq, at, arena, kind, owner, received_at, change)
                     VALUES ('z1', {seq}, {seq}, '{arena}', '{kind}', 'nova', {seq}, {change});"
                )
            };
            let hidden = r#"'{"what":"privacy","privacy":"hidden","invited":0}'"#;
            let open = r#"'{"what":"privacy","privacy":"open","invited":0}'"#;
            let comods = r#"'{"what":"comods","added":"rhea"}'"#;
            let mut sql = String::from(DROP_16);
            sql.push_str(
                "PRAGMA user_version = 15;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO link_zones (zone_id, owner_id, secret, linked_at)
                 VALUES ('z1', 1, x'00', 0);
                 INSERT INTO link_arenas (zone_id, name, owner, state, changed_at) VALUES
                    ('z1', 'ctf', 'nova', 'active', 5), ('z1', 'maze', 'nova', 'active', 5),
                    ('z1', 'duel', 'nova', 'active', 5), ('z1', 'pit', 'nova', 'active', 5);",
            );
            for e in [
                ev(1, "ctf", "requested", "NULL"),
                ev(2, "ctf", "changed", hidden),
                ev(3, "ctf", "changed", comods),
                ev(4, "maze", "changed", hidden),
                ev(5, "maze", "changed", open),
                ev(6, "duel", "requested", "NULL"),
                ev(7, "duel", "changed", hidden),
                ev(8, "duel", "declined", "NULL"),
                ev(9, "duel", "requested", "NULL"),
                ev(10, "pit", "created", "NULL"),
            ] {
                sql.push_str(&e);
            }
            c.execute_batch(&sql).expect("v15 rows");
        }
        let s = Store::open(&path).expect("migrate");
        let mut q =
            s.db.prepare("SELECT name, privacy FROM link_arenas ORDER BY name")
                .expect("q");
        let rows: Vec<(String, Option<String>)> = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("all");
        assert_eq!(
            rows,
            vec![
                ("ctf".to_owned(), Some("hidden".to_owned())),
                ("duel".to_owned(), None),
                ("maze".to_owned(), None),
                ("pit".to_owned(), None),
            ]
        );
        drop(q);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_9_keeps_arenas_and_adds_their_comods() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v8-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v8.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 8 database with an owned arena.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "ALTER TABLE link_arenas DROP COLUMN comods;
                 DROP TABLE armory_items;
                 DROP TABLE armory_files;
                 DROP TABLE foundry_takedowns;
                 DROP TABLE foundry_share_log;
                 DROP TABLE foundry_reports;
                 DROP TABLE foundry_items;
                 PRAGMA user_version = 8;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO link_zones (zone_id, owner_id, secret, linked_at)
                 VALUES ('z1', 1, x'00', 0);
                 INSERT INTO link_arenas (zone_id, name, owner, state, changed_at)
                 VALUES ('z1', 'duel-pit', 'nova', 'active', 5);",
            )
            .expect("v8 rows");
        }
        let s = Store::open(&path).expect("migrate");
        let (owner, comods): (String, Option<String>) =
            s.db.query_row("SELECT owner, comods FROM link_arenas", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .expect("arena");
        assert_eq!(owner, "nova");
        assert_eq!(comods, None);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_8_keeps_what_zones_said_and_adds_where_they_play() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v7-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v7.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 7 database with a named zone.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "ALTER TABLE link_arenas DROP COLUMN comods;
                 ALTER TABLE link_zones DROP COLUMN play_url;
                 DROP TABLE armory_items;
                 DROP TABLE armory_files;
                 DROP TABLE foundry_takedowns;
                 DROP TABLE foundry_share_log;
                 DROP TABLE foundry_reports;
                 DROP TABLE foundry_items;
                 PRAGMA user_version = 7;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO link_zones (zone_id, owner_id, secret, linked_at, zone_name)
                 VALUES ('z1', 1, x'00', 0, 'Vega Station');",
            )
            .expect("v7 rows");
        }
        let s = Store::open(&path).expect("migrate");
        let (name, play_url): (Option<String>, Option<String>) =
            s.db.query_row("SELECT zone_name, play_url FROM link_zones", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .expect("zone");
        assert_eq!((name.as_deref(), play_url), (Some("Vega Station"), None));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_7_keeps_owned_arenas_and_adds_what_zones_said() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v6-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v6.db");
        let _ = std::fs::remove_file(&path);
        drop(Store::open(&path).expect("new"));
        {
            // Back to a schema 6 database with an owned arena.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "DROP TABLE link_arena_players;
                 DROP INDEX link_arenas_directory;
                 ALTER TABLE link_arenas DROP COLUMN comods;
                 ALTER TABLE link_zones DROP COLUMN play_url;
                 ALTER TABLE link_zones DROP COLUMN zone_name;
                 DROP TABLE armory_items;
                 DROP TABLE armory_files;
                 DROP TABLE foundry_takedowns;
                 DROP TABLE foundry_share_log;
                 DROP TABLE foundry_reports;
                 DROP TABLE foundry_items;
                 PRAGMA user_version = 6;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO link_zones (zone_id, owner_id, secret, linked_at)
                 VALUES ('z1', 1, x'00', 0);
                 INSERT INTO link_arenas (zone_id, name, owner, state, pitch, created_at, changed_at)
                 VALUES ('z1', 'duel-pit', 'nova', 'active', 'Duels.', 5, 6);",
            )
            .expect("v6 rows");
        }
        let s = Store::open(&path).expect("migrate");
        let (name, zone_name): (String, Option<String>) =
            s.db.query_row(
                "SELECT a.name, z.zone_name FROM link_arenas a JOIN link_zones z USING (zone_id)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("arena");
        assert_eq!((name.as_str(), zone_name), ("duel-pit", None));
        s.db.execute(
            "INSERT INTO link_arena_players (zone_id, name, players, seen_at) VALUES ('z1', 'duel-pit', 3, 7)",
            [],
        )
        .expect("players");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_6_keeps_the_arena_log_and_adds_uploads() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v5-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v5.db");
        let _ = std::fs::remove_file(&path);
        {
            let c = Connection::open(&path).expect("open");
            for (i, step) in [SCHEMA_1, SCHEMA_2, SCHEMA_3].iter().enumerate() {
                c.execute_batch(step).expect("step");
                c.execute_batch(&format!("PRAGMA user_version = {}", i + 1))
                    .expect("v");
            }
            drop(c);
            drop(Store::open(&path).expect("to 5 and on"));
        }
        {
            // Back to a schema 5 database with an event in its log.
            let c = Connection::open(&path).expect("open");
            c.execute_batch(DROP_16).expect("back before schema 16");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "DROP TABLE link_arena_players;
                 DROP INDEX link_arenas_directory;
                 ALTER TABLE link_arenas DROP COLUMN comods;
                 ALTER TABLE link_zones DROP COLUMN play_url;
                 ALTER TABLE link_zones DROP COLUMN zone_name;
                 DROP TABLE uploads;
                 DROP TABLE upload_log;
                 ALTER TABLE link_arena_events DROP COLUMN change;
                 DROP TABLE armory_items;
                 DROP TABLE armory_files;
                 DROP TABLE foundry_takedowns;
                 DROP TABLE foundry_share_log;
                 DROP TABLE foundry_reports;
                 DROP TABLE foundry_items;
                 PRAGMA user_version = 5;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);
                 INSERT INTO link_zones (zone_id, owner_id, secret, linked_at)
                 VALUES ('z1', 1, x'00', 0);
                 INSERT INTO link_arena_events
                    (zone_id, seq, at, arena, kind, owner, by_name, reason, received_at)
                 VALUES ('z1', 1, 0, 'duel-pit', 'requested', 'nova', 'nova', NULL, 0);",
            )
            .expect("v5 rows");
        }
        let mut s = Store::open(&path).expect("migrate");
        let (n, change): (i64, Option<String>) =
            s.db.query_row(
                "SELECT count(*), max(change) FROM link_arena_events",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("events");
        assert_eq!((n, change), (1, None));
        let tx = s.tx().expect("tx");
        let u = Upload {
            name: "0123456789abcdef0123456789abcdef.lvl".into(),
            kind: "map".into(),
            size: 4,
            sha256: "00".repeat(32),
            created_at: 10,
        };
        tx.insert_upload(1, &u).expect("upload");
        assert_eq!(tx.uploads(1).expect("list"), vec![u]);
        assert_eq!(tx.upload_use(1, 9).expect("use"), (1, 4));
        assert_eq!(tx.upload_use(1, 10).expect("use"), (0, 4));
        drop(tx);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_schema_1_database_is_brought_up_to_date_keeping_its_rows() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v1.db");
        let _ = std::fs::remove_file(&path);
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(SCHEMA_1).expect("schema 1");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "PRAGMA user_version = 1;
                 INSERT INTO accounts (email, email_key, password_hash, created_at, password_changed_at)
                 VALUES ('a@example.org', 'a@example.org', 'h', 0, 0);",
            )
            .expect("v1 rows");
        }
        let mut s = Store::open(&path).expect("migrate");
        let v: i64 =
            s.db.query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("v");
        assert_eq!(v, SCHEMA_VERSION);
        let tx = s.tx().expect("tx");
        assert!(tx.account(1).expect("acct").is_some());
        tx.put_name(1, "Nova", "nova", 0).expect("name");
        tx.insert_game_pass(&[3; 32], "nova", 1, 0, 10)
            .expect("pass");
        drop(tx);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_4_keeps_every_account_and_its_links_and_lets_the_address_be_empty() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v3.db");
        let _ = std::fs::remove_file(&path);
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(SCHEMA_1).expect("1");
            c.execute_batch(SCHEMA_2).expect("2");
            c.execute_batch(SCHEMA_3).expect("3");
            c.execute_batch(DROP_14).expect("back before schema 14");
            c.execute_batch(
                "PRAGMA user_version = 3;
                 INSERT INTO accounts (id, email, email_key, email_verified_at, password_hash,
                    created_at, password_changed_at)
                 VALUES (7, 'A@example.org', 'a@example.org', 5, 'h', 1, 2);
                 INSERT INTO pilot_names (name_key, name, account_id, created_at)
                 VALUES ('nova', 'Nova', 7, 1);
                 INSERT INTO sessions (hash, account_id, created_at, expires_at)
                 VALUES (X'01', 7, 1, 99);
                 INSERT INTO biller_users (name_key, account_id) VALUES ('nova', 7);",
            )
            .expect("v3 rows");
        }
        let mut s = Store::open(&path).expect("migrate");
        let fk: i64 =
            s.db.query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .expect("fk");
        assert_eq!(fk, 1, "foreign keys are back on");
        let tx = s.tx().expect("tx");
        let a = tx.account(7).expect("read").expect("kept, same id");
        assert_eq!(
            (a.email.as_deref(), a.email_verified_at, a.created_at),
            (Some("A@example.org"), Some(5), 1)
        );
        assert_eq!(
            tx.account_by_name_key("nova").expect("name").map(|a| a.id),
            Some(7)
        );
        let id = tx
            .insert_account(None, None, "h", 3)
            .expect("an account without an address");
        let id2 = tx.insert_account(None, None, "h", 3).expect("and another");
        assert_ne!(id, id2);
        assert!(tx.account(id).expect("read").expect("new").active());
        tx.commit().expect("commit");
        // Cascades still reach the rebuilt table.
        s.db.execute("DELETE FROM accounts WHERE id = 7", [])
            .expect("delete");
        let left: i64 =
            s.db.query_row(
                "SELECT (SELECT count(*) FROM pilot_names) + (SELECT count(*) FROM sessions)",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(left, 0);
        // Schema 5's arena tables are there, and go with their zone.
        s.db.execute_batch(
            "INSERT INTO accounts (id, password_hash, created_at, password_changed_at)
                VALUES (900, 'h', 1, 1);
             INSERT INTO link_zones (zone_id, owner_id, secret, linked_at)
                VALUES ('z1', 900, X'00', 1);
             INSERT INTO link_arena_events (zone_id, seq, at, arena, kind, owner, received_at)
                VALUES ('z1', 1, 1, 'duel-pit', 'requested', 'nova', 1);
             INSERT INTO link_arenas (zone_id, name, owner, state, changed_at)
                VALUES ('z1', 'duel-pit', 'nova', 'requested', 1);
             DELETE FROM link_zones WHERE zone_id = 'z1';",
        )
        .expect("schema 5");
        let left: i64 =
            s.db.query_row(
                "SELECT (SELECT count(*) FROM link_arena_events) + (SELECT count(*) FROM link_arenas)",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(left, 0);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_an_account_frees_its_names_tokens_and_sessions() {
        let mut s = Store::in_memory().expect("open");
        let tx = s.tx().expect("tx");
        let id = tx
            .insert_account(Some("a@example.org"), Some("a@example.org"), "h", 0)
            .expect("acct");
        tx.put_name(id, "Nova", "nova", 0).expect("name");
        tx.insert_token(&[1; 32], Purpose::Verify, id, "a@example.org", 0, 10)
            .expect("tok");
        tx.insert_session(&[2; 32], id, 0, 10).expect("sess");
        assert_eq!(tx.tidy(5, 1, 0).expect("tidy"), 1);
        assert_eq!(tx.name_holder("nova").expect("holder"), NameHolder::Free);
        assert_eq!(tx.session_account(&[2; 32], 5).expect("s"), None);
        assert_eq!(
            tx.take_token(&[1; 32], Purpose::Verify, 5).expect("t"),
            None
        );
    }
}
