//! The central biller: oss-biller's engine answering from Foundation accounts, so that a site
//! account is a game login on every zone that bills through it (`docs/design/central-biller.md`).
//!
//! - [`SiteUsers`] is oss-biller's [`UserStore`] over the site's tables: one biller user per pilot
//!   name, logging in with its account's password or a game pass. Names and passwords are made
//!   and changed on the site only.
//! - The login name `guest` (any password) logs in under a fresh quirky space name for that
//!   session only ([`guests`]).
//! - [`SiteZones`] gives every trusted zone its own biller password ([`ZonePasswords`]), so one
//!   zone can be let in or shut out on its own, and says which zones' token logins (zone-link
//!   "Token logins through a biller") the biller honours: none unless set zone by zone.
//! - [`spawn`] runs the biller on its own thread and UDP socket.
//!
//! Both open their own connection to the site's database, which [`site_accounts::Accounts::open`]
//! has already brought to the current schema; they refuse an older one.

pub mod guests;
mod users;
mod zones;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use oss_biller::{Biller, BillerConfig, BillerHandle, Registration, ZoneCheck};
use rusqlite::Connection;
use site_accounts::Clock;

pub use oss_biller::{UserStore, ZonePasswords};
pub use users::SiteUsers;
pub use zones::{SiteZones, ZONE_PASSWORD_LEN, ZoneRow};

/// What the biller tells zones it is, after they connect.
pub const IDENTITY: &[u8] = b"SubSpace Foundation central biller";

/// What the site's biller store fails with: the database's own errors, and the things this store
/// will not do (make names or passwords at login, a database at another schema). oss-biller only
/// logs these.
#[derive(Debug)]
pub enum StoreError {
    /// The database failed.
    Db(rusqlite::Error),
    /// Something this store refuses, in words for the log.
    Refused(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(e) => write!(f, "database: {e}"),
            Self::Refused(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(e) => Some(e),
            Self::Refused(_) => None,
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e)
    }
}

/// The site biller store's results.
pub type Result<T> = std::result::Result<T, StoreError>;

/// Opens a connection to the site's database for the biller, checking its schema.
fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != site_accounts::store::SCHEMA_VERSION {
        return Err(refused(&format!(
            "the database is schema {version}, but this build's biller needs {}; \
             open it with the accounts store first",
            site_accounts::store::SCHEMA_VERSION
        )));
    }
    Ok(db)
}

/// An error for something this store will not do.
fn refused(why: &str) -> StoreError {
    StoreError::Refused(why.to_owned())
}

/// Starts the central biller on `addr`, over the site's database at `path`.
///
/// Zones log in with their own password from [`SiteZones`]; unknown names are refused (names are
/// made on the site, not at login).
pub fn spawn(
    path: &Path,
    addr: SocketAddr,
    clock: Arc<dyn Clock>,
) -> std::io::Result<BillerHandle> {
    let io = |e: StoreError| std::io::Error::other(format!("biller database: {e}"));
    let users = SiteUsers::open(path, clock.clone()).map_err(io)?;
    let zones = SiteZones::open(path, clock).map_err(io)?;
    let cfg = BillerConfig {
        password: None,
        registration: Registration::Closed,
        identity: IDENTITY.to_vec(),
        trusted_zones: zones.token_login_keys().map_err(io)?,
        trust_password_zone: false,
        zones: Some(ZoneCheck(Arc::new(zones))),
    };
    BillerHandle::spawn(addr, Biller::new(users, cfg))
}
