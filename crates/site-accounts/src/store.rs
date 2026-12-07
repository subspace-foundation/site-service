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
pub const SCHEMA_VERSION: i64 = 3;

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
    /// Email address as given.
    pub email: String,
    /// When the address was confirmed.
    pub email_verified_at: Option<i64>,
    /// Argon2id PHC string.
    pub password_hash: String,
    /// When the account was made.
    pub created_at: i64,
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
        Ok(())
    }

    /// Starts a transaction. Every multi-step change goes through one.
    pub fn tx(&mut self) -> Result<Tx<'_>, Error> {
        Ok(Tx(self.db.transaction()?))
    }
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

    /// Makes an account. The caller has checked the address is free.
    pub fn insert_account(
        &self,
        email: &str,
        email_key: &str,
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

    /// Marks the account's address as confirmed (if it was not already).
    pub fn mark_verified(&self, account_id: i64, now: i64) -> Result<(), Error> {
        self.0.execute(
            "UPDATE accounts SET email_verified_at = ?2
             WHERE id = ?1 AND email_verified_at IS NULL",
            params![account_id, now],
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
                "SELECT t.account_id, t.expires_at, t.email_key = a.email_key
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
                   AND t.email_key = a.email_key",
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

    /// Housekeeping: deletes accounts never confirmed and made before `unverified_before` (which
    /// frees their names), released names held since before `released_before`, and expired
    /// tokens and sessions. Returns how many accounts were deleted.
    pub fn tidy(
        &self,
        now: i64,
        unverified_before: i64,
        released_before: i64,
    ) -> Result<usize, Error> {
        let accounts = self.0.execute(
            "DELETE FROM accounts WHERE email_verified_at IS NULL AND created_at < ?1",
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

#[cfg(test)]
mod tests {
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
    fn a_schema_1_database_is_brought_up_to_date_keeping_its_rows() {
        let dir = std::env::temp_dir().join(format!("site-accounts-v1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("v1.db");
        let _ = std::fs::remove_file(&path);
        {
            let c = Connection::open(&path).expect("open");
            c.execute_batch(SCHEMA_1).expect("schema 1");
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
    fn deleting_an_account_frees_its_names_tokens_and_sessions() {
        let mut s = Store::in_memory().expect("open");
        let tx = s.tx().expect("tx");
        let id = tx
            .insert_account("a@example.org", "a@example.org", "h", 0)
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
