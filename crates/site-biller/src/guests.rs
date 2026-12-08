//! Guest logins: the name `guest`, with any password or none, logs in under a fresh quirky space
//! name ("Wobbly Comet"), a new one at each login.
//!
//! - A guest name is an adjective and a noun from [`site_accounts::guest_names`], at most 19
//!   characters. When forty random pairs are all taken, a noun and a number ("Comet 417"). No
//!   account may take a name of that form, so a guest never shares a name with an account.
//! - It is never a name an account holds (or holds back after releasing it), never a guest name
//!   online now, and never one of the last [`RECENT`] given out.
//! - A guest is a biller user only for its session: its id is from [`GUEST_ID_BASE`] up, nothing
//!   about it is stored, and squads, scores, banners and play time are not kept.
//! - The biller asks the store for `guest` and then checks the password, so a guest becomes
//!   online at that check. Its session ends when the biller saves its play time, which it does at
//!   every logout, kick and zone disconnect. A guest asked for without a login (`?find guest`)
//!   is forgotten after [`UNCLAIMED_SECS`], and one whose session the biller never ends after
//!   [`ONLINE_MAX_SECS`].

use std::collections::{HashMap, VecDeque};

use site_accounts::guest_names::{ADJECTIVES, NOUNS};

/// The login name that asks for a guest name, compared without regard to case.
pub const GUEST_LOGIN: &str = "guest";

/// Guest biller ids start here; site users' ids (from `biller_users`) stay below.
pub const GUEST_ID_BASE: u32 = 0xF000_0000;

/// How many recent guest names are not given out again.
pub const RECENT: usize = 512;

/// How long a guest name asked for but never logged in with stays reserved, in seconds.
pub const UNCLAIMED_SECS: i64 = 60;

/// The longest a guest counts as online without the biller ending its session, in seconds. A
/// safety net: oss-biller ends every session it tracks, but it does not track a login from a zone
/// it has not registered, or one whose connection id it reuses, and the store cannot see either.
/// Past this, the name may be given out again.
pub const ONLINE_MAX_SECS: i64 = 24 * 3600;

/// A random number in `0..n`, from the operating system's generator.
fn below(n: usize) -> usize {
    let r = getrandom::u32().unwrap_or_else(|_| {
        // No randomness from the OS: fall back to the clock's nanoseconds, which still spreads
        // names out; a guest name is not a secret.
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos())
    });
    (r as usize) % n
}

/// A random guest name: an adjective and a noun.
pub fn pick() -> String {
    format!(
        "{} {}",
        ADJECTIVES[below(ADJECTIVES.len())],
        NOUNS[below(NOUNS.len())]
    )
}

/// A guest online (or asked for and not yet logged in).
#[derive(Debug, Clone)]
pub struct Guest {
    /// The name it was given.
    pub name: String,
    /// When it was given (Unix seconds).
    pub since: i64,
    /// Whether it has logged in (the password check passed).
    pub online: bool,
}

/// The guests the biller knows about now. Kept in memory only, like the biller's own list of
/// who is online: after a restart both start empty.
#[derive(Debug)]
pub struct GuestBook {
    next_id: u32,
    guests: HashMap<u32, Guest>,
    recent: VecDeque<String>,
}

impl Default for GuestBook {
    fn default() -> Self {
        Self {
            next_id: GUEST_ID_BASE,
            guests: HashMap::new(),
            recent: VecDeque::new(),
        }
    }
}

impl GuestBook {
    /// Gives out a fresh guest: an id and a name that `taken` (names accounts hold) does not
    /// claim, that no current guest has, and that was not given out recently. None when no name
    /// is free.
    pub fn issue(
        &mut self,
        now: i64,
        mut taken: impl FnMut(&str) -> bool,
    ) -> Option<(u32, String)> {
        self.guests.retain(|_, g| {
            now - g.since
                < if g.online {
                    ONLINE_MAX_SECS
                } else {
                    UNCLAIMED_SECS
                }
        });
        let name = (0..40)
            .map(|_| pick())
            .chain((0..40).map(|_| format!("{} {}", NOUNS[below(NOUNS.len())], 100 + below(900))))
            .find(|n| {
                !(self.guests.values().any(|g| g.name.eq_ignore_ascii_case(n))
                    || self.recent.iter().any(|r| r.eq_ignore_ascii_case(n))
                    || taken(n))
            })?;
        let id = self.free_id();
        self.guests.insert(
            id,
            Guest {
                name: name.clone(),
                since: now,
                online: false,
            },
        );
        self.recent.push_back(name.clone());
        if self.recent.len() > RECENT {
            self.recent.pop_front();
        }
        Some((id, name))
    }

    fn free_id(&mut self) -> u32 {
        loop {
            let id = self.next_id;
            self.next_id = if id == u32::MAX {
                GUEST_ID_BASE
            } else {
                id + 1
            };
            if !self.guests.contains_key(&id) {
                return id;
            }
        }
    }

    /// The guest with this id, if it is known.
    pub fn get(&self, id: u32) -> Option<&Guest> {
        self.guests.get(&id)
    }

    /// Marks a guest online (its login went through). False for an unknown id.
    pub fn log_in(&mut self, id: u32) -> bool {
        self.guests.get_mut(&id).map(|g| g.online = true).is_some()
    }

    /// Forgets a guest whose session ended.
    pub fn end(&mut self, id: u32) {
        self.guests.remove(&id);
    }
}

/// Whether a biller id is a guest's.
pub fn is_guest(id: u32) -> bool {
    id >= GUEST_ID_BASE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_a_guest_can_get_fits_the_game_and_no_account_can_take_it() {
        // `pilot_name` checks the guest form last, so this refusal also says every other rule
        // passed: zones carry a guest name like any other.
        let refused = Err(site_accounts::Error::InvalidName(
            site_accounts::rules::GUEST_FORM.into(),
        ));
        for a in ADJECTIVES {
            for n in NOUNS {
                let name = format!("{a} {n}");
                assert!(name.len() <= 19, "{name}");
                assert_eq!(site_accounts::rules::pilot_name(&name), refused, "{name}");
            }
        }
        for n in NOUNS {
            for d in [100, 417, 999] {
                let name = format!("{n} {d}");
                assert_eq!(site_accounts::rules::pilot_name(&name), refused, "{name}");
            }
        }
        for _ in 0..50 {
            assert!(site_accounts::guest_names::is_guest_name(&pick()));
        }
        assert!(site_accounts::rules::pilot_name("Guest").is_err());
    }

    #[test]
    fn a_guest_name_is_never_taken_online_or_recent() {
        let mut book = GuestBook::default();
        let mut given = std::collections::HashSet::new();
        for i in 0..300 {
            let (id, name) = book
                .issue(0, |n| n.starts_with("Wobbly"))
                .expect("a free name");
            assert!(is_guest(id));
            assert!(!name.starts_with("Wobbly"), "{name} is held by an account");
            assert!(
                given.insert(name.to_ascii_lowercase()),
                "{name} given twice ({i})"
            );
            assert!(book.log_in(id));
        }
    }

    #[test]
    fn an_unclaimed_guest_is_forgotten_and_an_ended_one_at_once() {
        let mut book = GuestBook::default();
        let (unclaimed, _) = book.issue(0, |_| false).expect("one");
        let (online, _) = book.issue(0, |_| false).expect("two");
        assert!(book.log_in(online));
        book.issue(UNCLAIMED_SECS, |_| false).expect("three");
        assert!(book.get(unclaimed).is_none(), "never logged in: forgotten");
        assert!(book.get(online).is_some(), "online: kept");
        book.end(online);
        assert!(book.get(online).is_none());
        assert!(!book.log_in(online));
    }

    #[test]
    fn a_guest_whose_session_never_ends_is_dropped_after_a_day() {
        let mut book = GuestBook::default();
        let (stuck, _) = book.issue(0, |_| false).expect("one");
        assert!(book.log_in(stuck));
        book.issue(ONLINE_MAX_SECS - 1, |_| false).expect("two");
        assert!(book.get(stuck).is_some(), "still online");
        book.issue(ONLINE_MAX_SECS, |_| false).expect("three");
        assert!(book.get(stuck).is_none(), "its name may be given again");
    }

    #[test]
    fn when_every_name_is_taken_there_is_no_guest() {
        let mut book = GuestBook::default();
        assert!(book.issue(0, |_| true).is_none());
    }
}
