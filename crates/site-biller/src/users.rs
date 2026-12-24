//! oss-biller's [`UserStore`] over the site's accounts.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use oss_biller::UserStore;
use oss_biller::db::{Score, Squad, User};
use rusqlite::{Connection, OptionalExtension, params};
use site_accounts::{Clock, rules, secret};

use crate::guests::{GUEST_ID_BASE, GUEST_LOGIN, GuestBook, is_guest};
use crate::{Result, StoreError, connect, refused};

/// The site's pilot names as biller users.
///
/// - Each pilot name held now is one biller user, made the first time the name is looked up, with
///   its own play time, banner, squad, `?chat` channels and scores. When a name passes to another
///   account, all of that starts afresh, so nothing of its old holder follows it.
/// - A name logs in with its account's password, or once with a live game pass for that name.
///   An account whose email address is not confirmed cannot log in: its names are `banned` to
///   the biller, which refuses them before any password check, so a zone's trusted login (which
///   stands in for the password check) cannot log one in either.
/// - Names and passwords are made on the site: [`UserStore::create_user`] and
///   [`UserStore::set_password`] are refused (`?password` in game answers "not changed").
/// - `guest` logs in under a fresh guest name, for that session only ([`crate::guests`]).
pub struct SiteUsers {
    db: Connection,
    clock: Arc<dyn Clock>,
    guests: Mutex<GuestBook>,
}

const USER_COLS: &str = "b.biller_id, n.name, n.created_at, b.seconds, b.banner, b.squad, b.chats,
    NOT (a.email IS NULL OR a.email_verified_at IS NOT NULL)";

/// The biller rows whose name is still held by the account they were made for.
const LIVE: &str = "biller_users b JOIN pilot_names n
    ON n.name_key = b.name_key AND n.account_id = b.account_id AND n.released_at IS NULL";

fn user_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: r.get(0)?,
        name: r.get(1)?,
        created: r.get(2)?,
        seconds: r.get(3)?,
        banner: r.get(4)?,
        squad: r.get(5)?,
        chats: r.get(6)?,
        banned: r.get(7)?,
    })
}

fn hashing(e: site_accounts::Error) -> StoreError {
    refused(&format!("hashing a password: {e}"))
}

impl SiteUsers {
    /// Opens the site's database at `path` (already at the current schema).
    pub fn open(path: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        Ok(Self {
            db: connect(path)?,
            clock,
            guests: Mutex::new(GuestBook::default()),
        })
    }

    fn guests(&self) -> MutexGuard<'_, GuestBook> {
        self.guests.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A fresh guest for one login: a name no account holds or holds back, and no guest has.
    fn new_guest(&self) -> Result<User> {
        let now = self.clock.now();
        let mut taken_err = None;
        let issued = self.guests().issue(now, |name| {
            match self
                .db
                .query_row(
                    "SELECT 1 FROM pilot_names WHERE name_key = ?1",
                    params![rules::name_key(name)],
                    |_| Ok(()),
                )
                .optional()
            {
                Ok(found) => found.is_some(),
                Err(e) => {
                    taken_err.get_or_insert(e);
                    true
                }
            }
        });
        if let Some(e) = taken_err {
            return Err(e.into());
        }
        let (id, name) = issued.ok_or_else(|| refused("no guest name is free"))?;
        Ok(guest_user(id, name, now))
    }

    /// Starts a biller user afresh for a new holder of its name: clears its play time, banner,
    /// squad, channels and scores, and dissolves the squads it owned.
    fn reset(&self, id: u32, account_id: i64) -> Result<()> {
        let mut owned = self
            .db
            .prepare("SELECT name FROM biller_squads WHERE owner = ?1")?;
        let owned: Vec<String> = owned
            .query_map(params![id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for squad in owned {
            self.dissolve_squad(&squad)?;
        }
        self.db.execute(
            "DELETE FROM biller_scores WHERE biller_id = ?1",
            params![id],
        )?;
        self.db.execute(
            "UPDATE biller_users SET account_id = ?2, seconds = 0, banner = X'', squad = '',
                chats = '', demographics = NULL
             WHERE biller_id = ?1",
            params![id, account_id],
        )?;
        Ok(())
    }

    fn update(&self, sql: &str, id: u32, value: impl rusqlite::ToSql) -> Result<()> {
        self.db.execute(sql, params![id, value])?;
        Ok(())
    }
}

/// A guest as a biller user: nothing kept.
fn guest_user(id: u32, name: String, created: i64) -> User {
    User {
        id,
        name,
        created,
        seconds: 0,
        banner: Vec::new(),
        squad: String::new(),
        chats: String::new(),
        banned: false,
    }
}

impl UserStore for SiteUsers {
    type Error = StoreError;

    fn user(&self, name: &str) -> Result<Option<User>> {
        let key = rules::name_key(name.trim());
        if key == GUEST_LOGIN {
            return self.new_guest().map(Some);
        }
        let tx = self.db.unchecked_transaction()?;
        let Some(account_id): Option<i64> = tx
            .query_row(
                "SELECT account_id FROM pilot_names WHERE name_key = ?1 AND released_at IS NULL",
                params![key],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let row: Option<(u32, i64)> = tx
            .query_row(
                "SELECT biller_id, account_id FROM biller_users WHERE name_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let id = match row {
            Some((id, holder)) if holder == account_id => id,
            Some((id, _)) => {
                self.reset(id, account_id)?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO biller_users (name_key, account_id) VALUES (?1, ?2)",
                    params![key, account_id],
                )?;
                u32::try_from(tx.last_insert_rowid())
                    .ok()
                    .filter(|id| *id < GUEST_ID_BASE)
                    .ok_or_else(|| refused("biller ids have run into the guests' range"))?
            }
        };
        tx.commit()?;
        self.user_by_id(id)
    }

    fn user_by_id(&self, id: u32) -> Result<Option<User>> {
        if is_guest(id) {
            return Ok(self
                .guests()
                .get(id)
                .map(|g| guest_user(id, g.name.clone(), g.since)));
        }
        self.db
            .query_row(
                &format!(
                    "SELECT {USER_COLS} FROM {LIVE} JOIN accounts a ON a.id = n.account_id
                     WHERE b.biller_id = ?1"
                ),
                params![id],
                user_row,
            )
            .optional()
            .map_err(StoreError::from)
    }

    fn create_user(&self, _name: &str, _password: &str, _now: i64) -> Result<User> {
        Err(refused("pilot names are made on the site, not at login"))
    }

    fn check_password(&self, id: u32, password: &str) -> Result<bool> {
        if is_guest(id) {
            // Any password, or none: the guest is online from here.
            return Ok(self.guests().log_in(id));
        }
        let row: Option<(String, i64, String, bool)> = self
            .db
            .query_row(
                &format!(
                    "SELECT b.name_key, a.id, a.password_hash,
                        a.email IS NULL OR a.email_verified_at IS NOT NULL
                     FROM {LIVE} JOIN accounts a ON a.id = n.account_id
                     WHERE b.biller_id = ?1"
                ),
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((name_key, account_id, hash, active)) = row else {
            return Ok(false);
        };
        if !active {
            tracing::debug!(target: "biller", "login refused: account {account_id} is not confirmed");
            return Ok(false);
        }
        // A game pass is used up by any login that presents it, right or not in time.
        let pass: Option<i64> = self
            .db
            .query_row(
                "DELETE FROM game_passes WHERE hash = ?1 AND name_key = ?2 AND account_id = ?3
                 RETURNING expires_at",
                params![&secret::token_hash(password)[..], name_key, account_id],
                |r| r.get(0),
            )
            .optional()?;
        if pass.is_some_and(|expires_at| expires_at > self.clock.now()) {
            return Ok(true);
        }
        match secret::check_password(&hash, password) {
            secret::Check::Wrong => Ok(false),
            secret::Check::Right { rehash } => {
                if rehash {
                    match secret::hash_password(password) {
                        Ok(new) => {
                            self.db.execute(
                                "UPDATE accounts SET password_hash = ?3
                                 WHERE id = ?1 AND password_hash = ?2",
                                params![account_id, hash, new],
                            )?;
                        }
                        Err(e) => tracing::warn!(target: "biller", "re-hashing a password: {e}"),
                    }
                }
                Ok(true)
            }
        }
    }

    fn set_password(&self, _id: u32, _password: &str) -> Result<()> {
        Err(refused("passwords are changed on the site"))
    }

    fn add_seconds(&self, id: u32, secs: u32) -> Result<()> {
        if is_guest(id) {
            // The biller saves play time when a session ends: the guest name is free again.
            self.guests().end(id);
            return Ok(());
        }
        self.update(
            "UPDATE biller_users SET seconds = seconds + ?2 WHERE biller_id = ?1",
            id,
            secs,
        )
    }

    fn set_banner(&self, id: u32, banner: &[u8]) -> Result<()> {
        self.update(
            "UPDATE biller_users SET banner = ?2 WHERE biller_id = ?1",
            id,
            banner,
        )
    }

    fn set_chats(&self, id: u32, chats: &str) -> Result<()> {
        self.update(
            "UPDATE biller_users SET chats = ?2 WHERE biller_id = ?1",
            id,
            chats,
        )
    }

    fn set_demographics(&self, id: u32, data: &[u8]) -> Result<()> {
        self.update(
            "UPDATE biller_users SET demographics = ?2 WHERE biller_id = ?1",
            id,
            data,
        )
    }

    fn score(&self, id: u32, score_id: u32) -> Result<Option<Score>> {
        // oss-biller looks up the score once a login has gone through, and only then, password
        // checked or not: a zone's trusted login (zone-link "Token logins through a biller")
        // stands in for check_password, which marks a guest online on the other path. A guest
        // keeps no scores.
        if is_guest(id) {
            self.guests().log_in(id);
            return Ok(None);
        }
        self.db
            .query_row(
                "SELECT kills, deaths, flags, points, flag_points FROM biller_scores
                 WHERE biller_id = ?1 AND score_id = ?2",
                params![id, score_id],
                |r| {
                    Ok(Score {
                        kills: r.get(0)?,
                        deaths: r.get(1)?,
                        flags: r.get(2)?,
                        points: r.get(3)?,
                        flag_points: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    fn set_score(&self, id: u32, score_id: u32, s: &Score) -> Result<()> {
        if is_guest(id) {
            return Ok(());
        }
        self.db.execute(
            "INSERT INTO biller_scores
                (biller_id, score_id, kills, deaths, flags, points, flag_points)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (biller_id, score_id) DO UPDATE SET kills = ?3, deaths = ?4,
                flags = ?5, points = ?6, flag_points = ?7",
            params![
                id,
                score_id,
                s.kills,
                s.deaths,
                s.flags,
                s.points,
                s.flag_points
            ],
        )?;
        Ok(())
    }

    fn squad(&self, name: &str) -> Result<Option<Squad>> {
        self.db
            .query_row(
                "SELECT name, owner FROM biller_squads WHERE name = ?1",
                params![name],
                |r| {
                    Ok(Squad {
                        name: r.get(0)?,
                        owner: r.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    fn create_squad(&self, name: &str, password: &str, owner: u32, now: i64) -> Result<()> {
        if is_guest(owner) {
            return Err(refused("guests do not make squads"));
        }
        let hash = secret::hash_password(password).map_err(hashing)?;
        self.db.execute(
            "INSERT INTO biller_squads (name, password_hash, owner, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![name, hash, owner, now],
        )?;
        self.set_squad(owner, name)
    }

    fn check_squad_password(&self, name: &str, password: &str) -> Result<bool> {
        let hash: Option<String> = self
            .db
            .query_row(
                "SELECT password_hash FROM biller_squads WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hash.is_some_and(|h| secret::check_password(&h, password) != secret::Check::Wrong))
    }

    fn set_squad_password(&self, name: &str, password: &str) -> Result<()> {
        let hash = secret::hash_password(password).map_err(hashing)?;
        self.db.execute(
            "UPDATE biller_squads SET password_hash = ?2 WHERE name = ?1",
            params![name, hash],
        )?;
        Ok(())
    }

    fn set_squad_owner(&self, name: &str, owner: u32) -> Result<()> {
        if is_guest(owner) {
            return Err(refused("guests do not own squads"));
        }
        self.db.execute(
            "UPDATE biller_squads SET owner = ?2 WHERE name = ?1",
            params![name, owner],
        )?;
        Ok(())
    }

    fn set_squad(&self, id: u32, squad: &str) -> Result<()> {
        self.update(
            "UPDATE biller_users SET squad = ?2 WHERE biller_id = ?1",
            id,
            squad,
        )
    }

    fn squad_members(&self, name: &str) -> Result<Vec<String>> {
        let mut st = self.db.prepare(&format!(
            "SELECT n.name FROM {LIVE} WHERE b.squad = ?1 COLLATE NOCASE ORDER BY n.name_key"
        ))?;
        let rows = st.query_map(params![name], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn dissolve_squad(&self, name: &str) -> Result<()> {
        self.db.execute(
            "UPDATE biller_users SET squad = '' WHERE squad = ?1 COLLATE NOCASE",
            params![name],
        )?;
        self.db
            .execute("DELETE FROM biller_squads WHERE name = ?1", params![name])?;
        Ok(())
    }
}
