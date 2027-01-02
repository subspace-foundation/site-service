//! Rate limits: token buckets in memory, keyed by what is being protected.
//!
//! Every account action that sends email, checks a password or tries a token is limited by the
//! client's address (so one machine cannot sweep many accounts) and, where there is one, by the
//! address it is aimed at (so many machines cannot flood one inbox).
//!
//! Failed sign-ins are counted per account *and* client address: all of an account's logins (any
//! pilot name, or the email address) share one bucket, but each client address has its own. Ten
//! wrong passwords from a stranger's machine therefore stop that machine guessing at the account,
//! and never stop its owner signing in from theirs. Successes do not count. Guessing from many
//! machines at once is held back by the per-address sign-in limit on each of them and by the cost
//! of every password check.
//!
//! IPv6 clients are keyed by their /64, the block a single household or server usually gets.
//! Buckets live in memory only; a restart forgives everyone, which is acceptable for limits this
//! size.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use site_accounts::Clock;

/// What a bucket protects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Sign-ups from one client address.
    SignUpIp,
    /// Sign-in attempts from one client address.
    SignInIp,
    /// Failed sign-ins at one account (by any of its logins) from one client address.
    SignInAccount,
    /// Emails asked for ("resend the link", "forgot password") from one client address.
    MailIp,
    /// Emails asked for, to one address.
    MailAddress,
    /// "Forgot password" asked for by one pilot name.
    MailName,
    /// Tries of a link token (confirm, reset) from one client address.
    TokenIp,
    /// Account changes (names, password) by one signed-in account.
    Account,
    /// Requests relayed to zones for one signed-in account.
    ZoneRequests,
    /// Feature ops that fetch a bundle or change features, by one account in one zone.
    FeatureOps,
    /// Zone connections opened from one client address.
    LinkIp,
    /// `request_arena` relayed for one signed-in account, in any zone. The zone's policy is the
    /// real limit; this keeps one account from spending a zone's daily requests through the site.
    ArenaRequests,
    /// Arena staff ops (approve, decline, suspend, archive, revive, transfer, adopt_arena,
    /// create_arena, set_arena_limit) relayed for one account in one zone.
    ArenaOps,
    /// Reads of the public arena list and log from one client address.
    PublicArenas,
    /// Owner writes (settings, map, files, pack) relayed for one account in one zone. The
    /// zone's `WritesPerMinute` is the real limit; this keeps one account from making a zone
    /// fetch for it all day.
    OwnerWrites,
    /// Files uploaded by one account (besides its daily and storage limits).
    Uploads,
    /// Armory changes (save, replace, remove, share, keep) by one signed-in account.
    Armory,
    /// Reads of the public Foundry listing from one client address.
    PublicFoundry,
    /// Foundry reports by one signed-in account.
    Report,
    /// Model renders by one account.
    ShipLabRender,
    /// Other free Ship Lab jobs by one account.
    ShipLabTweak,
    /// Reads of the features board from one client address.
    PublicBoard,
    /// Votes on the features board by one account.
    BoardVotes,
    /// Reads of pilot profiles and walls from one client address.
    PublicProfiles,
    /// Profile saves by one account (wall messages have their own limits, in the store).
    ProfileWrites,
    /// Wall message removals by one account.
    WallRemovals,
    /// Profile moderation by one admin.
    ProfileModeration,
    /// Friend requests and acceptances by one account.
    FriendAdds,
    /// Friendships ended and requests withdrawn or turned down by one account.
    FriendRemovals,
    /// Pilot name lookups (`GET /api/names`) by one account (direct messages have their own
    /// limits, in the store).
    NameLookups,
    /// Inbox reads (`GET /api/me/inbox` and its count) and marking notes read
    /// (`POST /api/me/inbox/read`) by one account.
    InboxReads,
}

/// A limit: `burst` actions at once, refilled evenly over `per_secs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    /// Actions allowed at once.
    pub burst: u32,
    /// Seconds for a full refill.
    pub per_secs: u32,
}

impl Scope {
    /// The default limit for this scope.
    pub fn default_limit(self) -> Limit {
        let l = |burst, per_secs| Limit { burst, per_secs };
        match self {
            Scope::SignUpIp => l(5, 3600),
            Scope::SignInIp => l(20, 900),
            Scope::SignInAccount => l(10, 900),
            Scope::MailIp => l(10, 3600),
            Scope::MailAddress => l(3, 3600),
            Scope::MailName => l(3, 3600),
            Scope::TokenIp => l(20, 900),
            Scope::Account => l(30, 3600),
            Scope::ZoneRequests => l(120, 600),
            Scope::FeatureOps => l(20, 3600),
            Scope::LinkIp => l(30, 600),
            Scope::ArenaRequests => l(3, 86_400),
            Scope::ArenaOps => l(60, 3600),
            Scope::PublicArenas => l(60, 60),
            Scope::OwnerWrites => l(60, 3600),
            Scope::Uploads => l(10, 600),
            Scope::Armory => l(60, 3600),
            Scope::PublicFoundry => l(60, 60),
            Scope::Report => l(10, 3600),
            Scope::ShipLabRender => l(6, 3600),
            Scope::ShipLabTweak => l(120, 3600),
            Scope::PublicBoard => l(60, 60),
            Scope::BoardVotes => l(60, 60),
            Scope::PublicProfiles => l(120, 60),
            Scope::ProfileWrites => l(30, 3600),
            Scope::WallRemovals => l(60, 3600),
            Scope::ProfileModeration => l(120, 3600),
            Scope::FriendAdds => l(30, 3600),
            Scope::FriendRemovals => l(60, 3600),
            Scope::NameLookups => l(120, 60),
            Scope::InboxReads => l(60, 60),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    updated: i64,
}

/// Refused: try again after this many seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryAfter(pub u64);

/// The rate limiter.
pub struct RateLimiter {
    clock: Arc<dyn Clock>,
    limits: HashMap<Scope, Limit>,
    buckets: Mutex<HashMap<(Scope, String), Bucket>>,
}

/// Above this many buckets, full ones are dropped on the next check.
const PRUNE_ABOVE: usize = 50_000;

impl RateLimiter {
    /// A limiter with the default limits.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            limits: HashMap::new(),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Replaces one scope's limit (tests, and later configuration).
    pub fn with_limit(mut self, scope: Scope, limit: Limit) -> Self {
        self.limits.insert(scope, limit);
        self
    }

    fn limit(&self, scope: Scope) -> Limit {
        self.limits
            .get(&scope)
            .copied()
            .unwrap_or_else(|| scope.default_limit())
    }

    /// Takes one action from the bucket, or says when to come back.
    pub fn take(&self, scope: Scope, key: &str) -> Result<(), RetryAfter> {
        self.with_bucket(scope, key, true)
    }

    /// Gives back one action taken from the bucket (one that turned out not to count).
    pub fn give_back(&self, scope: Scope, key: &str) {
        let burst = f64::from(self.limit(scope).burst);
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = buckets.get_mut(&(scope, key.to_owned())) {
            b.tokens = (b.tokens + 1.0).min(burst);
        }
    }

    /// Whether an action would be allowed now, without taking it.
    pub fn check(&self, scope: Scope, key: &str) -> Result<(), RetryAfter> {
        self.with_bucket(scope, key, false)
    }

    fn with_bucket(&self, scope: Scope, key: &str, take: bool) -> Result<(), RetryAfter> {
        let limit = self.limit(scope);
        let burst = f64::from(limit.burst);
        let rate = burst / f64::from(limit.per_secs.max(1)); // tokens per second
        let now = self.clock.now();
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if buckets.len() > PRUNE_ABOVE {
            let limits = |s: Scope| self.limit(s);
            buckets.retain(|(s, _), b| {
                let l = limits(*s);
                let r = f64::from(l.burst) / f64::from(l.per_secs.max(1));
                b.tokens + (now - b.updated) as f64 * r < f64::from(l.burst)
            });
        }
        let b = buckets.entry((scope, key.to_owned())).or_insert(Bucket {
            tokens: burst,
            updated: now,
        });
        b.tokens = (b.tokens + (now - b.updated).max(0) as f64 * rate).min(burst);
        b.updated = now;
        if b.tokens >= 1.0 {
            if take {
                b.tokens -= 1.0;
            }
            Ok(())
        } else {
            Err(RetryAfter(((1.0 - b.tokens) / rate).ceil().max(1.0) as u64))
        }
    }
}

/// The key a client address is limited by: the address itself for IPv4, its /64 for IPv6.
pub fn ip_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use site_accounts::ManualClock;

    #[test]
    fn a_bucket_empties_then_refills_evenly() {
        let clock = Arc::new(ManualClock::at(0));
        let rl = RateLimiter::new(clock.clone()).with_limit(
            Scope::SignUpIp,
            Limit {
                burst: 3,
                per_secs: 30,
            },
        );
        for _ in 0..3 {
            rl.take(Scope::SignUpIp, "a").expect("within burst");
        }
        assert_eq!(rl.take(Scope::SignUpIp, "a"), Err(RetryAfter(10)));
        assert!(
            rl.take(Scope::SignUpIp, "b").is_ok(),
            "other keys are separate"
        );
        assert!(
            rl.take(Scope::SignInIp, "a").is_ok(),
            "other scopes are separate"
        );
        clock.advance(10);
        rl.take(Scope::SignUpIp, "a").expect("one refilled");
        assert!(rl.take(Scope::SignUpIp, "a").is_err());
    }

    #[test]
    fn check_does_not_take() {
        let clock = Arc::new(ManualClock::at(0));
        let rl = RateLimiter::new(clock).with_limit(
            Scope::SignInAccount,
            Limit {
                burst: 1,
                per_secs: 60,
            },
        );
        for _ in 0..5 {
            rl.check(Scope::SignInAccount, "nova").expect("check only");
        }
        rl.take(Scope::SignInAccount, "nova").expect("take");
        assert_eq!(rl.check(Scope::SignInAccount, "nova"), Err(RetryAfter(60)));
    }

    #[test]
    fn ipv6_clients_share_their_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().expect("ip");
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().expect("ip");
        let c: IpAddr = "2001:db8:1:3::1".parse().expect("ip");
        assert_eq!(ip_key(a), ip_key(b));
        assert_ne!(ip_key(a), ip_key(c));
        assert_eq!(ip_key("::ffff:192.0.2.7".parse().expect("ip")), "192.0.2.7");
    }
}
