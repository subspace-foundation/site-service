//! The central biller: oss-biller's engine answering from Foundation accounts, so that a site
//! account is a game login on every zone that bills through it (`docs/design/central-biller.md`).
//!
//! - [`SiteUsers`] is oss-biller's [`UserStore`] over the site's tables: one biller user per pilot
//!   name, logging in with its account's password or a game pass. Names and passwords are made
//!   and changed on the site only.
//! - [`SiteZones`] gives every trusted zone its own biller password ([`ZonePasswords`]), so one
//!   zone can be let in or shut out on its own.
//! - [`spawn`] runs the biller on its own thread and UDP socket.
//!
//! Both open their own connection to the site's database, which [`site_accounts::Accounts::open`]
//! has already brought to the current schema; they refuse an older one.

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

/// Opens a connection to the site's database for the biller, checking its schema.
fn connect(path: &Path) -> rusqlite::Result<Connection> {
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

/// An error for something this store will not do, in rusqlite's error type (oss-biller's
/// [`UserStore`] uses it).
fn refused(why: &str) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(why.to_owned().into())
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
    let io = |e: rusqlite::Error| std::io::Error::other(format!("biller database: {e}"));
    let users = SiteUsers::open(path, clock.clone()).map_err(io)?;
    let zones = SiteZones::open(path, clock).map_err(io)?;
    let cfg = BillerConfig {
        password: None,
        registration: Registration::Closed,
        identity: IDENTITY.to_vec(),
        zones: Some(ZoneCheck(Arc::new(zones))),
    };
    BillerHandle::spawn(addr, Biller::new(users, cfg))
}
