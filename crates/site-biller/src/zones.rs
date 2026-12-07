//! Every trusted zone's own biller password.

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
}

/// The zones' biller passwords, stored as SHA-256 hashes.
///
/// A password is made here, shown once to whoever sets the zone up, and put in that zone's
/// `Billing:Password`. Giving a zone a new password, or revoking it, touches no other zone.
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

    /// Shuts a zone out: its password stops working at its next connect. False if no such zone
    /// is trusted now.
    pub fn revoke(&self, zone_id: &str) -> Result<bool> {
        Ok(self.db().execute(
            "UPDATE biller_zones SET revoked_at = ?2 WHERE zone_id = ?1 AND revoked_at IS NULL",
            params![zone_id.trim(), self.clock.now()],
        )? == 1)
    }

    /// Every zone ever trusted, by id.
    pub fn list(&self) -> Result<Vec<ZoneRow>> {
        let db = self.db();
        let mut st = db
            .prepare("SELECT zone_id, trusted_at, revoked_at FROM biller_zones ORDER BY zone_id")?;
        let rows = st.query_map([], |r| {
            Ok(ZoneRow {
                zone_id: r.get(0)?,
                trusted_at: r.get(1)?,
                revoked_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

impl ZonePasswords for SiteZones {
    fn zone_for(&self, password: &str) -> Option<String> {
        self.db()
            .query_row(
                "SELECT zone_id FROM biller_zones WHERE password_hash = ?1 AND revoked_at IS NULL",
                params![&hash(password)[..]],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "biller", "zone lookup failed: {e}");
                None
            })
    }
}
