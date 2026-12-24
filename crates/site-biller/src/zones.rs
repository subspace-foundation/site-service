//! Every trusted zone's own biller password, and whether the biller honours its token logins.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use oss_biller::ZonePasswords;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use site_accounts::{Clock, secret};

use crate::{Result, connect, refused};

/// Length of a generated zone password: the most a zone can send (oss-biller's
/// `ZONE_PASSWORD_MAX`), in base64url characters, so about 186 random bits.
pub const ZONE_PASSWORD_LEN: usize = oss_biller::ZONE_PASSWORD_MAX;

/// A zone allowed to bill through the central biller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneRow {
    /// The zone's id (its zone-link id once zones are linked).
    pub zone_id: String,
    /// When it was trusted, or last given a new password (Unix seconds).
    pub trusted_at: i64,
    /// When it was shut out, if it was.
    pub revoked_at: Option<i64>,
    /// Whether the biller honours its token logins ([`SiteZones::set_token_logins`]).
    pub token_logins: bool,
}

/// What decides a zone's key and trust ([`SiteZones::states`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ZoneState {
    pub(crate) password_hash: Vec<u8>,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) token_logins: bool,
}

/// The key the biller knows a zone by when its token logins are honoured: its id and a tab. A zone
/// id has no control characters, so no other zone's id is ever this key.
pub(crate) fn token_key(zone_id: &str) -> String {
    format!("{zone_id}\ttoken logins")
}

/// The zones' biller passwords, stored as SHA-256 hashes.
///
/// A password is made here, shown once to whoever sets the zone up, and put in that zone's
/// `Billing:Password`. Giving a zone a new password, or revoking it, touches no other zone.
///
/// A zone may also have **token-login trust**, off by default: the biller then honours its
/// trusted logins (zone-link "Token logins through a biller"), which log a site account's chat
/// token holder in as their pilot name with no password. Such a zone can log in as any of its
/// chat-token holders, so the trust is given zone by zone. The biller tells a zone with it from
/// one without by the key [`ZonePasswords::zone_for`] gives at the zone's connect, so setting or
/// clearing it takes effect at the zone's next connect. The running biller drops a connected zone
/// whose password, revocation or token-login trust changes ([`crate::CentralBiller`]), so a
/// cut-off reaches it within a few seconds.
pub struct SiteZones {
    db: Mutex<Connection>,
    clock: Arc<dyn Clock>,
}

fn hash(password: &str) -> [u8; 32] {
    Sha256::digest(password.as_bytes()).into()
}

impl SiteZones {
    /// Opens the site's database at `path` (already at the current schema).
    pub fn open(path: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        Ok(Self {
            db: Mutex::new(connect(path)?),
            clock,
        })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        // SQLite stays consistent if a holder panicked, so a poisoned lock is safe to use.
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Trusts a zone, or gives a trusted or revoked one a new password, and returns the
    /// password. Its old password stops working at once.
    pub fn trust(&self, zone_id: &str) -> Result<String> {
        let zone_id = zone_id.trim();
        if zone_id.is_empty() || zone_id.len() > 64 || zone_id.chars().any(char::is_control) {
            return Err(refused(
                "a zone id is 1 to 64 characters with no control characters",
            ));
        }
        let password = secret::random_text(ZONE_PASSWORD_LEN)
            .map_err(|e| refused(&format!("making a zone password: {e}")))?;
        self.db().execute(
            "INSERT INTO biller_zones (zone_id, password_hash, trusted_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (zone_id) DO UPDATE SET password_hash = excluded.password_hash,
                trusted_at = excluded.trusted_at, revoked_at = NULL",
            params![zone_id, &hash(&password)[..], self.clock.now()],
        )?;
        Ok(password)
    }

    /// Shuts a zone out: its password stops working at its next connect (a running biller drops
    /// it within a few seconds, [`crate::CentralBiller`]), and its token-login trust is cleared.
    /// False if no such zone is trusted now.
    pub fn revoke(&self, zone_id: &str) -> Result<bool> {
        Ok(self.db().execute(
            "UPDATE biller_zones SET revoked_at = ?2, token_logins = 0
             WHERE zone_id = ?1 AND revoked_at IS NULL",
            params![zone_id.trim(), self.clock.now()],
        )? == 1)
    }

    /// Gives a trusted zone token-login trust, or takes it away, from the zone's next connect (a
    /// running biller drops it within a few seconds, [`crate::CentralBiller`], and it reconnects
    /// after its `Billing:RetryInterval`). A new password
    /// keeps it; revoking the zone clears it. False if no such zone is trusted now.
    pub fn set_token_logins(&self, zone_id: &str, on: bool) -> Result<bool> {
        Ok(self.db().execute(
            "UPDATE biller_zones SET token_logins = ?2 WHERE zone_id = ?1 AND revoked_at IS NULL",
            params![zone_id.trim(), on],
        )? == 1)
    }

    /// Every zone ever trusted, by id.
    pub fn list(&self) -> Result<Vec<ZoneRow>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT zone_id, trusted_at, revoked_at, token_logins FROM biller_zones
             ORDER BY zone_id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(ZoneRow {
                zone_id: r.get(0)?,
                trusted_at: r.get(1)?,
                revoked_at: r.get(2)?,
                token_logins: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What decides each zone's key and trust, by id: its password's hash, when it was revoked,
    /// and its token-login trust. The running biller compares these to notice a change.
    pub(crate) fn states(&self) -> Result<std::collections::BTreeMap<String, ZoneState>> {
        let db = self.db();
        let mut st = db
            .prepare("SELECT zone_id, password_hash, revoked_at, token_logins FROM biller_zones")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ZoneState {
                    password_hash: r.get(1)?,
                    revoked_at: r.get(2)?,
                    token_logins: r.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The keys of the zones whose token logins the biller may honour: every zone ever trusted,
    /// as [`ZonePasswords::zone_for`] gives it while the zone has token-login trust. The biller
    /// takes this list when it starts, so a zone first trusted after that has its token logins
    /// honoured only once the biller restarts; clearing the trust needs no restart.
    pub fn token_login_keys(&self) -> Result<BTreeSet<String>> {
        Ok(self
            .list()?
            .into_iter()
            .map(|z| token_key(&z.zone_id))
            .collect())
    }
}

impl ZonePasswords for SiteZones {
    /// The zone's id, or, while it has token-login trust, its token-login key.
    fn zone_for(&self, password: &str) -> Option<String> {
        self.db()
            .query_row(
                "SELECT zone_id, token_logins FROM biller_zones
                 WHERE password_hash = ?1 AND revoked_at IS NULL",
                params![&hash(password)[..]],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()
            .map(|z| z.map(|(id, token)| if token { token_key(&id) } else { id }))
            .unwrap_or_else(|e| {
                tracing::warn!(target: "biller", "zone lookup failed: {e}");
                None
            })
    }
}
