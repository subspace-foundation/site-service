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
//! - [`spawn`] runs the biller on its own thread and UDP socket ([`CentralBiller`]), with a
//!   watcher that drops a connected zone once its password, revocation or token-login trust
//!   changes, so it must reconnect and is checked again: the site's CLI, a separate process,
//!   changes the database, and the biller reads a zone's key and trust only when it connects.
//!
//! Both open their own connection to the site's database, which [`site_accounts::Accounts::open`]
//! has already brought to the current schema; they refuse an older one.

pub mod guests;
mod users;
mod zones;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

/// How often the running biller reads the zone table again for changed trust.
pub const WATCH_INTERVAL: Duration = Duration::from_secs(2);

/// The running central biller: oss-biller on its own thread and UDP socket, and a watcher thread
/// that drops a connected zone once what decides its key and trust changes (a new password,
/// revocation, token-login trust set or cleared). The zone reconnects by itself, and
/// [`SiteZones`] gives it its key as the database has it now: no trust once revoked, no
/// token-login trust once cleared, nothing for an old password. Stopped when dropped.
///
/// A cut-off (`off`, revocation, a new password) reaches a connected zone within
/// [`WATCH_INTERVAL`]; trust given (`on`) reaches it when it reconnects, after its own
/// `Billing:RetryInterval`. A change undone between two reads is not seen: token logins set `on`,
/// the zone reconnecting by itself, and `off` again before the next read leaves it connected with
/// the trust until its next connect.
pub struct CentralBiller {
    addr: SocketAddr,
    handle: Option<Arc<BillerHandle>>,
    stop: Arc<AtomicBool>,
    watch: Option<std::thread::JoinHandle<()>>,
}

impl CentralBiller {
    /// The address it listens on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops the watcher and the biller, and waits for both.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.watch.take() {
            let _ = w.join();
        }
        if let Some(h) = self.handle.take()
            && let Ok(h) = Arc::try_unwrap(h)
        {
            h.stop();
        }
    }
}

impl Drop for CentralBiller {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Starts the central biller on `addr`, over the site's database at `path`, reading the zone
/// table again every [`WATCH_INTERVAL`].
///
/// Zones log in with their own password from [`SiteZones`]; unknown names are refused (names are
/// made on the site, not at login).
pub fn spawn(
    path: &Path,
    addr: SocketAddr,
    clock: Arc<dyn Clock>,
) -> std::io::Result<CentralBiller> {
    spawn_watching(path, addr, clock, WATCH_INTERVAL)
}

/// [`spawn`], reading the zone table again every `every`.
pub fn spawn_watching(
    path: &Path,
    addr: SocketAddr,
    clock: Arc<dyn Clock>,
    every: Duration,
) -> std::io::Result<CentralBiller> {
    let io = |e: StoreError| std::io::Error::other(format!("biller database: {e}"));
    let users = SiteUsers::open(path, clock.clone()).map_err(io)?;
    let watched = SiteZones::open(path, clock.clone()).map_err(io)?;
    let zones = SiteZones::open(path, clock).map_err(io)?;
    let cfg = BillerConfig {
        password: None,
        registration: Registration::Closed,
        identity: IDENTITY.to_vec(),
        trusted_zones: zones.token_login_keys().map_err(io)?,
        trust_password_zone: false,
        zones: Some(ZoneCheck(Arc::new(zones))),
    };
    let last = watched.states().map_err(io)?;
    let handle = Arc::new(BillerHandle::spawn(addr, Biller::new(users, cfg))?);
    let stop = Arc::new(AtomicBool::new(false));
    let watch = {
        let (handle, stop) = (handle.clone(), stop.clone());
        std::thread::Builder::new()
            .name("biller-zones".into())
            .spawn(move || watch(&watched, &handle, &stop, every, last))?
    };
    Ok(CentralBiller {
        addr: handle.addr(),
        handle: Some(handle),
        stop,
        watch: Some(watch),
    })
}

/// The watcher: every `every`, reads the zone table and drops each connected zone whose state
/// changed since `last`, by both keys it may have connected under (its id, and its token-login
/// key). A drop the biller doesn't answer is logged and tried again at the next read.
fn watch(
    zones: &SiteZones,
    biller: &BillerHandle,
    stop: &AtomicBool,
    every: Duration,
    mut last: BTreeMap<String, zones::ZoneState>,
) {
    let mut pending: BTreeSet<String> = BTreeSet::new();
    while !stop.load(Ordering::Relaxed) {
        let until = Instant::now() + every;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(20).min(every));
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match zones.states() {
            Ok(now) => {
                changed(&last, &now, &mut pending);
                last = now;
            }
            Err(e) => tracing::warn!(target: "biller", "reading the zone table failed: {e}"),
        }
        drain(&mut pending, |key| biller.drop_zone(key));
    }
}

/// Adds to `pending` every zone in `now` whose state isn't as in `last`, a zone first seen
/// included: it may have been trusted, connected and revoked since the last read.
fn changed(
    last: &BTreeMap<String, zones::ZoneState>,
    now: &BTreeMap<String, zones::ZoneState>,
    pending: &mut BTreeSet<String>,
) {
    for (id, state) in now {
        if last.get(id) != Some(state) {
            pending.insert(id.clone());
        }
    }
}

/// Drops each pending zone by both keys it may have connected under, with `drop_zone`; a zone
/// whose drop wasn't answered (`None`) stays pending, to be tried again at the next read.
fn drain(pending: &mut BTreeSet<String>, mut drop_zone: impl FnMut(&str) -> Option<usize>) {
    pending.retain(|id| {
        let mut dropped = 0;
        for key in [id.clone(), zones::token_key(id)] {
            match drop_zone(&key) {
                Some(n) => dropped += n,
                None => {
                    tracing::warn!(
                        target: "biller",
                        zone = %id,
                        "the biller didn't answer dropping the zone; trying again"
                    );
                    return true;
                }
            }
        }
        if dropped > 0 {
            tracing::info!(
                target: "biller",
                zone = %id,
                dropped,
                "dropped the zone: its trust changed, and it is checked again as it reconnects"
            );
        }
        false
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(hash: u8, revoked_at: Option<i64>, token_logins: bool) -> zones::ZoneState {
        zones::ZoneState {
            password_hash: vec![hash],
            revoked_at,
            token_logins,
        }
    }

    #[test]
    fn a_zone_is_pending_when_new_or_changed_in_any_way() {
        let last = BTreeMap::from([
            ("same".to_owned(), state(1, None, true)),
            ("password".to_owned(), state(1, None, false)),
            ("revoked".to_owned(), state(1, None, false)),
            ("token".to_owned(), state(1, None, true)),
        ]);
        let now = BTreeMap::from([
            ("same".to_owned(), state(1, None, true)),
            ("password".to_owned(), state(2, None, false)),
            ("revoked".to_owned(), state(1, Some(5), false)),
            ("token".to_owned(), state(1, None, false)),
            ("new".to_owned(), state(1, Some(5), false)),
        ]);
        let mut pending = BTreeSet::new();
        changed(&last, &now, &mut pending);
        assert_eq!(
            pending.into_iter().collect::<Vec<_>>(),
            ["new", "password", "revoked", "token"]
        );
    }

    #[test]
    fn a_drop_the_biller_does_not_answer_is_tried_again() {
        let mut pending = BTreeSet::from(["z".to_owned()]);
        let mut asked = Vec::new();
        drain(&mut pending, |key| {
            asked.push(key.to_owned());
            None
        });
        assert_eq!(pending.len(), 1, "still pending");
        drain(&mut pending, |key| {
            asked.push(key.to_owned());
            Some(1)
        });
        assert!(pending.is_empty(), "dropped");
        assert_eq!(
            asked,
            ["z", "z", "z\ttoken logins"],
            "both keys, once answered"
        );
    }
}
