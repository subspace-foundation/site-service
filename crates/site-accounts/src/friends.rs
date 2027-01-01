//! Friends, between pilot names.
//!
//! - **A friendship joins two pilot names**, not two accounts: an account befriends a name as one
//!   of its own names (`as`; see [`Accounts::add_friend`] for the one picked when left out), and
//!   each side sees only the two names used.
//!   The account's other names stay unlinked, so a friend never learns which names share an
//!   account. One account may be friends with a name as several of its own names: each is its own
//!   friendship.
//! - **Asking**: one name asks, the other accepts by asking back (or both ask): then they are
//!   friends and the requests go. [`Accounts::remove_friend`] ends a friendship, or withdraws or
//!   turns down a request. A name whose profile staff have hidden can't be asked (it reads as
//!   unknown, as the profile does, and removing reads the same unless there is something to
//!   remove), though a request it made can still be accepted.
//! - **Limits count per account**, over all its names: at most [`MAX_FRIENDS`] friendships and
//!   [`MAX_WAITING`] requests waiting for an answer, so holding more names gives no more.
//! - **A released name** ends its friendships and requests; a name that changes hands starts with
//!   none. Removing an account removes its friendships and requests.
//!
//! Where a friend is online is not known yet: linked zones don't share it.

use crate::store::{FriendRow, Tx};
use crate::{Accounts, Error, rules};

/// The most friendships an account may have, over all its names.
pub const MAX_FRIENDS: i64 = 200;
/// The most requests an account may have waiting for an answer, over all its names.
pub const MAX_WAITING: i64 = 25;

/// A friend or a request, as the account sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendLine {
    /// The other pilot name.
    pub name: String,
    /// The account's own name in it.
    pub as_name: String,
    /// When the friendship or request was made (Unix seconds).
    pub since: i64,
}

/// An account's friends and requests, each sorted by name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FriendList {
    /// Its friendships.
    pub friends: Vec<FriendLine>,
    /// Requests it has had.
    pub incoming: Vec<FriendLine>,
    /// Requests it has sent, waiting for an answer.
    pub outgoing: Vec<FriendLine>,
}

/// What [`Accounts::add_friend`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendAdd {
    /// Asked the name to be friends.
    Asked,
    /// Had already asked; still waiting.
    AlreadyAsked,
    /// Accepted the name's request: now friends.
    Friends,
    /// Were already friends.
    AlreadyFriends,
}

/// What [`Accounts::add_friend`] or [`Accounts::remove_friend`] was about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendChange<T> {
    /// What happened.
    pub outcome: T,
    /// The other pilot name, as held.
    pub name: String,
    /// The account's own name it was done as (for a removal over all its names, its first).
    pub as_name: String,
}

/// What [`Accounts::remove_friend`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FriendRemove {
    /// Friendships ended.
    pub ended: usize,
    /// The account's own requests withdrawn.
    pub withdrawn: usize,
    /// Requests to the account turned down.
    pub declined: usize,
}

fn lines(mut rows: Vec<FriendRow>) -> Vec<FriendLine> {
    rows.sort_by(|a, b| {
        rules::name_key(&a.theirs)
            .cmp(&rules::name_key(&b.theirs))
            .then_with(|| rules::name_key(&a.mine).cmp(&rules::name_key(&b.mine)))
    });
    rows.into_iter()
        .map(|r| FriendLine {
            name: r.theirs,
            as_name: r.mine,
            since: r.at,
        })
        .collect()
}

/// The account holding `name` now: (account, name as held, its key).
fn holder(tx: &Tx<'_>, name: &str) -> Result<(i64, String, String), Error> {
    let key = rules::name_key(name.trim());
    let (account, held, _) = tx.name_holding(&key)?.ok_or(Error::NoSuchPilot)?;
    Ok((account, held, key))
}

/// Whether staff hid the profile of the name its account holds.
fn hidden(tx: &Tx<'_>, key: &str, account: i64) -> Result<bool, Error> {
    Ok(tx
        .profile_row(key)?
        .is_some_and(|p| p.account_id == account && p.hidden))
}

impl Accounts {
    /// The account's friends and the requests it has had and sent.
    pub fn friends(&self, account_id: i64) -> Result<FriendList, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        Ok(FriendList {
            friends: lines(tx.friendships_of(account_id)?),
            incoming: lines(tx.friend_requests_to(account_id)?),
            outgoing: lines(tx.friend_requests_from(account_id)?),
        })
    }

    /// Asks `name` to be friends as the account's name `as_name`, or accepts its request. Left
    /// out, `as_name` is the name `name` asked ([`Error::AsRequired`] when it asked several); else
    /// a name already its friend; else a name that already asked it; else the account's first
    /// name.
    pub fn add_friend(
        &self,
        account_id: i64,
        name: &str,
        as_name: Option<&str>,
    ) -> Result<FriendChange<FriendAdd>, Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let mine = tx.names(account_id)?;
        let (them, their_name, their_key) = holder(&tx, name)?;
        if them == account_id {
            return Err(Error::OwnName);
        }
        let my_key = match as_name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(want) => {
                let want = rules::name_key(want);
                mine.iter()
                    .map(|n| rules::name_key(&n.name))
                    .find(|k| *k == want)
                    .ok_or(Error::NotYourName)?
            }
            None => {
                // The name they asked (refused when they asked several); else one already their
                // friend; else one that already asked them; else the first. So repeating an
                // accept or an ask changes nothing.
                let keys: Vec<String> = mine.iter().map(|n| rules::name_key(&n.name)).collect();
                let mut asked = Vec::new();
                for k in &keys {
                    if tx.is_friend_request(&their_key, them, k, account_id)? {
                        asked.push(k.clone());
                    }
                }
                // Asked as two or more names: which to accept is the account's choice, not ours.
                if asked.len() > 1 {
                    return Err(Error::AsRequired(format!(
                        "{their_name} asked more than one of your names; say which one to answer as."
                    )));
                }
                let mut pick = asked.pop();
                if pick.is_none() {
                    for k in &keys {
                        if tx.is_friendship(k, account_id, &their_key, them)? {
                            pick = Some(k.clone());
                            break;
                        }
                    }
                }
                if pick.is_none() {
                    for k in &keys {
                        if tx.is_friend_request(k, account_id, &their_key, them)? {
                            pick = Some(k.clone());
                            break;
                        }
                    }
                }
                match pick {
                    Some(k) => k,
                    None => keys.into_iter().next().ok_or(Error::NotYourName)?,
                }
            }
        };
        let my_name = mine
            .iter()
            .find(|n| rules::name_key(&n.name) == my_key)
            .map(|n| n.name.clone())
            .ok_or(Error::NotYourName)?;
        let change = |outcome| FriendChange {
            outcome,
            name: their_name.clone(),
            as_name: my_name.clone(),
        };
        if tx.is_friendship(&my_key, account_id, &their_key, them)? {
            return Ok(change(FriendAdd::AlreadyFriends));
        }
        if tx.is_friend_request(&their_key, them, &my_key, account_id)? {
            if tx.friend_count(account_id)? >= MAX_FRIENDS {
                return Err(Error::FriendLimit(format!(
                    "You have {MAX_FRIENDS} friends, the most there can be; remove some first."
                )));
            }
            if tx.friend_count(them)? >= MAX_FRIENDS {
                return Err(Error::FriendLimit(format!(
                    "{their_name} can't take more friends just now."
                )));
            }
            tx.drop_friend_request(&their_key, them, &my_key, account_id)?;
            tx.put_friendship(&my_key, account_id, &their_key, them, now)?;
            tx.commit()?;
            return Ok(change(FriendAdd::Friends));
        }
        if tx.is_friend_request(&my_key, account_id, &their_key, them)? {
            return Ok(change(FriendAdd::AlreadyAsked));
        }
        if hidden(&tx, &their_key, them)? {
            return Err(Error::NoSuchPilot);
        }
        if tx.friend_requests_waiting(account_id)? >= MAX_WAITING {
            return Err(Error::RequestLimit(format!(
                "You have {MAX_WAITING} requests waiting for an answer; withdraw some first."
            )));
        }
        if tx.friend_count(account_id)? >= MAX_FRIENDS {
            return Err(Error::FriendLimit(format!(
                "You have {MAX_FRIENDS} friends, the most there can be; remove some first."
            )));
        }
        tx.put_friend_request(&my_key, account_id, &their_key, them, now)?;
        tx.commit()?;
        Ok(change(FriendAdd::Asked))
    }

    /// Ends the friendship between `name` and the account's name `as_name`, and removes any
    /// request between them either way. Left out, `as_name` means every name of the account.
    pub fn remove_friend(
        &self,
        account_id: i64,
        name: &str,
        as_name: Option<&str>,
    ) -> Result<FriendChange<FriendRemove>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let mine = tx.names(account_id)?;
        let (them, their_name, their_key) = holder(&tx, name)?;
        let chosen: Vec<_> = match as_name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(want) => {
                let want = rules::name_key(want);
                let n = mine
                    .iter()
                    .find(|n| rules::name_key(&n.name) == want)
                    .ok_or(Error::NotYourName)?;
                vec![n.name.clone()]
            }
            None => mine.iter().map(|n| n.name.clone()).collect(),
        };
        let mut out = FriendRemove::default();
        let mut first = None;
        if them != account_id {
            for my_name in &chosen {
                let my_key = rules::name_key(my_name);
                let before = out;
                out.ended +=
                    usize::from(tx.drop_friendship(&my_key, account_id, &their_key, them)?);
                out.withdrawn +=
                    usize::from(tx.drop_friend_request(&my_key, account_id, &their_key, them)?);
                out.declined +=
                    usize::from(tx.drop_friend_request(&their_key, them, &my_key, account_id)?);
                if first.is_none() && out != before {
                    first = Some(my_name.clone());
                }
            }
        }
        let Some(as_name) = first else {
            // A hidden profile reads as unknown to anyone it has nothing with, as on asking.
            if them != account_id && hidden(&tx, &their_key, them)? {
                return Err(Error::NoSuchPilot);
            }
            return Err(Error::NotFriends);
        };
        tx.commit()?;
        Ok(FriendChange {
            outcome: out,
            name: their_name,
            as_name,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{DAY, ManualClock, MemoryMailer, Session, UNVERIFIED_DAYS};

    struct F {
        a: Accounts,
        clock: Arc<ManualClock>,
        nova: Session,
        vega: Session,
        lyra: Session,
    }

    fn f() -> F {
        let clock = Arc::new(ManualClock::at(1_800_000_000));
        let a = Accounts::in_memory(
            "https://example.org",
            clock.clone(),
            Arc::new(MemoryMailer::new()),
        )
        .expect("accounts");
        let up = |n: &str| {
            a.sign_up_without_email(n, "correct horse")
                .expect("sign up")
        };
        let (nova, vega, lyra) = (up("Nova"), up("Vega"), up("Lyra"));
        F {
            a,
            clock,
            nova,
            vega,
            lyra,
        }
    }

    impl F {
        fn id(&self, s: &Session) -> i64 {
            s.account.id
        }
        fn list(&self, s: &Session) -> FriendList {
            self.a.friends(s.account.id).expect("list")
        }
        fn add(&self, s: &Session, name: &str, as_name: Option<&str>) -> Result<FriendAdd, Error> {
            self.a
                .add_friend(s.account.id, name, as_name)
                .map(|c| c.outcome)
        }
        /// `n` more accounts, named `{prefix}000` and on, as (id, name key).
        fn pilots(&self, n: i64, prefix: &str) -> Vec<(i64, String)> {
            (0..n)
                .map(|i| {
                    let s = self
                        .a
                        .sign_up_without_email(&format!("{prefix}{i:03}"), "correct horse")
                        .expect("sign up");
                    (s.account.id, rules::name_key(&s.account.names[0].name))
                })
                .collect()
        }
    }

    fn names(l: &[FriendLine]) -> Vec<(&str, &str)> {
        l.iter()
            .map(|x| (x.name.as_str(), x.as_name.as_str()))
            .collect()
    }

    #[test]
    fn asking_then_accepting_makes_friends_and_clears_the_requests() {
        let f = f();
        let asked = f.a.add_friend(f.id(&f.nova), "vega", None).expect("ask");
        assert_eq!(asked.outcome, FriendAdd::Asked);
        assert_eq!(
            (asked.name.as_str(), asked.as_name.as_str()),
            ("Vega", "Nova")
        );
        assert_eq!(f.add(&f.nova, "Vega", None), Ok(FriendAdd::AlreadyAsked));
        assert_eq!(names(&f.list(&f.nova).outgoing), [("Vega", "Nova")]);
        assert_eq!(names(&f.list(&f.vega).incoming), [("Nova", "Vega")]);
        assert_eq!(f.list(&f.lyra), FriendList::default(), "nothing for others");

        f.clock.advance(60);
        assert_eq!(f.add(&f.vega, "nova", None), Ok(FriendAdd::Friends));
        for (who, other) in [(&f.nova, "Vega"), (&f.vega, "Nova")] {
            let l = f.list(who);
            assert_eq!(l.friends.len(), 1);
            assert_eq!(l.friends[0].name, other);
            assert_eq!(l.friends[0].since, 1_800_000_060);
            assert!(l.incoming.is_empty() && l.outgoing.is_empty(), "{l:?}");
        }
        assert_eq!(f.add(&f.nova, "Vega", None), Ok(FriendAdd::AlreadyFriends));
        assert_eq!(f.list(&f.lyra), FriendList::default(), "nothing for others");
    }

    #[test]
    fn asking_each_other_makes_friends() {
        let f = f();
        f.add(&f.nova, "Vega", None).unwrap();
        // Vega asks rather than accepts: the same thing.
        assert_eq!(f.add(&f.vega, "Nova", Some("Vega")), Ok(FriendAdd::Friends));
        assert_eq!(names(&f.list(&f.nova).friends), [("Vega", "Nova")]);
    }

    #[test]
    fn a_friendship_joins_only_the_names_used() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        f.add(&f.nova, "Vega", Some("star")).expect("ask as Star");
        assert_eq!(names(&f.list(&f.vega).incoming), [("Star", "Vega")]);
        f.add(&f.vega, "Star", None).expect("accept");
        assert_eq!(names(&f.list(&f.vega).friends), [("Star", "Vega")]);
        assert_eq!(names(&f.list(&f.nova).friends), [("Vega", "Star")]);
        // Nova, the account's other name, is not Vega's friend: Vega may ask it as a stranger.
        assert_eq!(f.add(&f.vega, "Nova", None), Ok(FriendAdd::Asked));
        assert_eq!(names(&f.list(&f.nova).incoming), [("Vega", "Nova")]);
    }

    #[test]
    fn accepting_without_as_picks_the_name_that_was_asked() {
        let f = f();
        f.a.add_name(&f.vega.token, "Comet").expect("second name");
        f.add(&f.nova, "Comet", None).expect("ask Comet");
        let yes = f.a.add_friend(f.id(&f.vega), "Nova", None).expect("accept");
        assert_eq!(yes.outcome, FriendAdd::Friends);
        assert_eq!(yes.as_name, "Comet");
    }

    #[test]
    fn repeating_without_as_keeps_to_the_name_already_used() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        // An ask repeated: Star asked Vega; asking again without `as` is Star's ask again.
        f.add(&f.nova, "Vega", Some("Star")).unwrap();
        let again = f.a.add_friend(f.id(&f.nova), "Vega", None).expect("again");
        assert_eq!(
            (again.outcome, again.as_name.as_str()),
            (FriendAdd::AlreadyAsked, "Star")
        );
        // An accept repeated: Vega asked Star, Star accepted; accepting again is Star's.
        f.add(&f.vega, "Star", None).unwrap();
        let known = f.a.add_friend(f.id(&f.nova), "Vega", None).expect("again");
        assert_eq!(
            (known.outcome, known.as_name.as_str()),
            (FriendAdd::AlreadyFriends, "Star")
        );
        f.add(&f.lyra, "Star", None).unwrap();
        f.add(&f.nova, "Lyra", None).unwrap();
        let known = f.a.add_friend(f.id(&f.nova), "Lyra", None).expect("again");
        assert_eq!(
            (known.outcome, known.as_name.as_str()),
            (FriendAdd::AlreadyFriends, "Star")
        );
        // No new request from Nova, the first name, to either.
        for s in [&f.vega, &f.lyra] {
            assert!(f.list(s).incoming.is_empty(), "{:?}", f.list(s));
        }
        assert!(f.list(&f.nova).outgoing.is_empty());
        // Friends already beats a request waiting: Nova asks Vega too, then a plain add.
        f.add(&f.nova, "Vega", Some("Nova")).unwrap();
        let known = f.a.add_friend(f.id(&f.nova), "Vega", None).expect("again");
        assert_eq!(
            (known.outcome, known.as_name.as_str()),
            (FriendAdd::AlreadyFriends, "Star")
        );
        // With nothing between them, the first name asks.
        f.a.add_name(&f.lyra.token, "Comet")
            .expect("Lyra's second name");
        let fresh = f.a.add_friend(f.id(&f.nova), "Comet", None).expect("ask");
        assert_eq!(
            (fresh.outcome, fresh.as_name.as_str()),
            (FriendAdd::Asked, "Nova")
        );
    }

    #[test]
    fn two_names_asked_need_as_to_accept() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        f.add(&f.vega, "Nova", None).unwrap();
        f.clock.advance(5);
        f.add(&f.vega, "Star", None).unwrap();
        let Err(Error::AsRequired(why)) = f.add(&f.nova, "Vega", None) else {
            panic!("which name to accept as is the account's choice")
        };
        assert_eq!(
            why,
            "Vega asked more than one of your names; say which one to answer as."
        );
        assert!(f.list(&f.nova).friends.is_empty(), "nothing accepted");
        assert_eq!(f.add(&f.nova, "Vega", Some("Star")), Ok(FriendAdd::Friends));
        assert_eq!(names(&f.list(&f.vega).friends), [("Star", "Vega")]);
        assert_eq!(names(&f.list(&f.vega).outgoing), [("Nova", "Vega")]);
        // One ask left: accepting without `as` answers it.
        let yes = f.a.add_friend(f.id(&f.nova), "Vega", None).expect("accept");
        assert_eq!(
            (yes.outcome, yes.as_name.as_str()),
            (FriendAdd::Friends, "Nova")
        );
    }

    #[test]
    fn an_ask_on_another_name_comes_before_a_friendship_already_made() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        f.add(&f.nova, "Vega", Some("Star")).unwrap();
        f.add(&f.vega, "Star", None).unwrap();
        // Vega, already Star's friend, asks Nova too: a plain add by the account accepts it.
        f.add(&f.vega, "Nova", None).unwrap();
        let yes = f.a.add_friend(f.id(&f.nova), "Vega", None).expect("accept");
        assert_eq!(
            (yes.outcome, yes.as_name.as_str()),
            (FriendAdd::Friends, "Nova")
        );
        assert_eq!(
            names(&f.list(&f.vega).friends),
            [("Nova", "Vega"), ("Star", "Vega")]
        );
    }

    #[test]
    fn own_names_unknown_names_and_names_not_held_are_refused() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        assert_eq!(f.add(&f.nova, "Star", None), Err(Error::OwnName));
        assert_eq!(f.add(&f.nova, "Nobody", None), Err(Error::NoSuchPilot));
        assert_eq!(
            f.add(&f.nova, "Vega", Some("Lyra")),
            Err(Error::NotYourName)
        );
        let rm = |name, as_name| f.a.remove_friend(f.id(&f.nova), name, as_name).err();
        assert_eq!(rm("Vega", None), Some(Error::NotFriends));
        assert_eq!(rm("Star", None), Some(Error::NotFriends));
        assert_eq!(rm("Nobody", None), Some(Error::NoSuchPilot));
        assert_eq!(rm("Vega", Some("Lyra")), Some(Error::NotYourName));
    }

    #[test]
    fn a_hidden_profile_cannot_be_asked_but_its_request_can_be_accepted() {
        let f = f();
        f.add(&f.vega, "Lyra", None).expect("Vega asks Lyra");
        f.a.moderate_profile("Vega", false, Some(true))
            .expect("hide");
        assert_eq!(f.add(&f.nova, "Vega", None), Err(Error::NoSuchPilot));
        assert_eq!(
            f.a.remove_friend(f.id(&f.nova), "Vega", None).err(),
            Some(Error::NoSuchPilot),
            "nothing between them: unknown, as on asking"
        );
        assert_eq!(f.add(&f.lyra, "Vega", None), Ok(FriendAdd::Friends));
    }

    #[test]
    fn remove_ends_withdraws_or_turns_down() {
        let f = f();
        let rm = |s: &Session, name| f.a.remove_friend(f.id(s), name, None).expect("remove");
        f.add(&f.nova, "Vega", None).unwrap();
        let w = rm(&f.nova, "Vega");
        assert_eq!(
            w.outcome,
            FriendRemove {
                withdrawn: 1,
                ..Default::default()
            }
        );
        f.add(&f.nova, "Vega", None).unwrap();
        let d = rm(&f.vega, "Nova");
        assert_eq!(
            d.outcome,
            FriendRemove {
                declined: 1,
                ..Default::default()
            }
        );
        f.add(&f.nova, "Vega", None).unwrap();
        f.add(&f.vega, "Nova", None).unwrap();
        let e =
            f.a.remove_friend(f.id(&f.vega), "nova", Some("vega"))
                .expect("end");
        assert_eq!(
            e.outcome,
            FriendRemove {
                ended: 1,
                ..Default::default()
            }
        );
        assert_eq!((e.name.as_str(), e.as_name.as_str()), ("Nova", "Vega"));
        assert_eq!(f.list(&f.nova), FriendList::default());
        assert_eq!(f.list(&f.vega), FriendList::default());
    }

    #[test]
    fn remove_as_one_name_leaves_the_others() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        for as_name in ["Nova", "Star"] {
            f.add(&f.nova, "Vega", Some(as_name)).unwrap();
            f.add(&f.vega, as_name, None).unwrap();
        }
        assert_eq!(f.list(&f.vega).friends.len(), 2);
        let star =
            f.a.remove_friend(f.id(&f.nova), "Vega", Some("Star"))
                .expect("end Star's");
        assert_eq!(star.as_name, "Star");
        assert_eq!(names(&f.list(&f.vega).friends), [("Nova", "Vega")]);
        assert_eq!(
            f.a.remove_friend(f.id(&f.nova), "Vega", Some("Star")).err(),
            Some(Error::NotFriends)
        );
        // Left out, `as` means every name: the rest goes.
        let all =
            f.a.remove_friend(f.id(&f.nova), "Vega", None)
                .expect("end all");
        assert_eq!(all.outcome.ended, 1);
        assert_eq!(f.list(&f.vega), FriendList::default());
    }

    #[test]
    fn a_released_name_ends_its_friendships_and_requests() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        f.add(&f.nova, "Vega", Some("Star")).unwrap();
        f.add(&f.vega, "Star", None).unwrap();
        f.add(&f.nova, "Lyra", Some("Star")).unwrap();
        f.add(&f.nova, "Vega", Some("Nova")).unwrap();
        f.a.release_name(&f.nova.token, "Star").expect("release");
        assert_eq!(f.list(&f.lyra), FriendList::default());
        let vega = f.list(&f.vega);
        assert!(vega.friends.is_empty(), "{vega:?}");
        assert_eq!(
            names(&vega.incoming),
            [("Nova", "Vega")],
            "Nova's own request stays"
        );
        // Taken back by the same account: still nothing.
        f.a.add_name(&f.nova.token, "Star").expect("take it back");
        assert!(f.list(&f.vega).friends.is_empty());
        assert!(f.list(&f.lyra).incoming.is_empty());
    }

    #[test]
    fn requests_waiting_are_limited_per_account() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        f.pilots(MAX_WAITING, "Pilot");
        for i in 0..MAX_WAITING {
            let as_name = if i % 2 == 0 { "Nova" } else { "Star" };
            f.add(&f.nova, &format!("Pilot{i:03}"), Some(as_name))
                .expect("ask");
        }
        assert_eq!(f.list(&f.nova).outgoing.len() as i64, MAX_WAITING);
        assert!(matches!(
            f.add(&f.nova, "Vega", Some("Star")),
            Err(Error::RequestLimit(_))
        ));
        // Accepting isn't asking: it still works.
        f.add(&f.vega, "Nova", None).unwrap();
        assert_eq!(f.add(&f.nova, "Vega", None), Ok(FriendAdd::Friends));
    }

    #[test]
    fn friends_are_limited_per_account_on_both_sides() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        // Before Nova's account fills: Star asks Lyra, and Vega asks Nova.
        f.add(&f.nova, "Lyra", Some("Star")).unwrap();
        f.add(&f.vega, "Nova", None).unwrap();
        {
            let others = f.pilots(MAX_FRIENDS, "P");
            let mut db = f.a.db();
            let tx = db.tx().expect("tx");
            for (i, (id, key)) in others.iter().enumerate() {
                let as_key = if i % 2 == 0 { "nova" } else { "star" };
                tx.put_friendship(as_key, f.id(&f.nova), key, *id, 1)
                    .expect("friend");
            }
            tx.commit().expect("commit");
        }
        assert_eq!(f.list(&f.nova).friends.len() as i64, MAX_FRIENDS);
        // Full: Nova's account can't ask, nor accept.
        f.pilots(1, "Q");
        assert!(matches!(
            f.add(&f.nova, "Q000", Some("Star")),
            Err(Error::FriendLimit(_))
        ));
        let Err(Error::FriendLimit(own)) = f.add(&f.nova, "Vega", None) else {
            panic!("accepting with a full account")
        };
        assert!(own.starts_with("You have 200 friends"), "{own}");
        // Nor can the other side accept Star's request: its text names only the name asked.
        let Err(Error::FriendLimit(theirs)) = f.add(&f.lyra, "Star", None) else {
            panic!("accepting a full account's request")
        };
        assert_eq!(theirs, "Star can't take more friends just now.");
        assert_eq!(f.list(&f.lyra).friends.len(), 0);
    }

    #[test]
    fn rows_count_only_while_both_names_are_held() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        {
            let mut db = f.a.db();
            let tx = db.tx().expect("tx");
            let (nova, vega, lyra) = (f.id(&f.nova), f.id(&f.vega), f.id(&f.lyra));
            tx.put_friendship("star", nova, "vega", vega, 1)
                .expect("friends");
            tx.put_friend_request("star", nova, "lyra", lyra, 1)
                .expect("ask");
            tx.put_friend_request("vega", vega, "star", nova, 1)
                .expect("asked");
            // Released straight in the store, without the release's clean-up.
            tx.release_name(nova, "star", 2).expect("release");
            tx.commit().expect("commit");
        }
        for s in [&f.nova, &f.vega, &f.lyra] {
            assert_eq!(f.list(s), FriendList::default());
        }
        let mut db = f.a.db();
        let tx = db.tx().expect("tx");
        assert_eq!(tx.friend_count(f.id(&f.vega)).expect("count"), 0);
        assert_eq!(
            tx.friend_requests_waiting(f.id(&f.vega)).expect("waiting"),
            0
        );
    }

    #[test]
    fn rows_a_former_holder_left_count_for_nobody_and_are_replaced() {
        let f = f();
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        let (nova, vega, lyra) = (f.id(&f.nova), f.id(&f.vega), f.id(&f.lyra));
        {
            let mut db = f.a.db();
            let tx = db.tx().expect("tx");
            tx.put_friendship("star", nova, "vega", vega, 1)
                .expect("friends");
            tx.put_friend_request("star", nova, "vega", vega, 1)
                .expect("ask");
            // Star changes hands to Lyra's account with the old rows left in place, as no
            // release path allows: only the accounts stored with each row say they're stale.
            tx.release_name(nova, "star", 2).expect("release");
            tx.put_name(lyra, "Star", "star", 3).expect("retake");
            tx.commit().expect("commit");
        }
        for s in [&f.nova, &f.vega, &f.lyra] {
            assert_eq!(f.list(s), FriendList::default());
        }
        {
            let mut db = f.a.db();
            let tx = db.tx().expect("tx");
            assert_eq!(tx.friend_count(vega).expect("count"), 0);
            assert_eq!(tx.friend_count(lyra).expect("count"), 0);
            assert_eq!(tx.friend_requests_waiting(nova).expect("waiting"), 0);
        }
        // The new holder makes its own: each replaces the row the old holder left.
        assert_eq!(f.add(&f.lyra, "Vega", Some("Star")), Ok(FriendAdd::Asked));
        assert_eq!(names(&f.list(&f.vega).incoming), [("Star", "Vega")]);
        assert_eq!(f.add(&f.vega, "Star", None), Ok(FriendAdd::Friends));
        assert_eq!(names(&f.list(&f.lyra).friends), [("Vega", "Star")]);
        assert_eq!(f.list(&f.nova), FriendList::default());
    }

    #[test]
    fn removing_an_account_removes_its_friendships_and_requests() {
        let f = f();
        f.a.sign_up("Comet", "comet@example.org", "correct horse")
            .expect("unconfirmed account");
        f.add(&f.nova, "Comet", None).unwrap();
        f.add(&f.vega, "Comet", None).unwrap();
        let comet = {
            let mut db = f.a.db();
            let tx = db.tx().expect("tx");
            tx.name_holding("comet").expect("read").expect("held").0
        };
        f.a.add_friend(comet, "Nova", None).expect("accept");
        f.a.add_friend(comet, "Lyra", None).expect("ask");
        assert_eq!(f.list(&f.nova).friends.len(), 1);
        f.clock.advance(UNVERIFIED_DAYS * DAY + 1);
        assert_eq!(f.a.tidy().expect("tidy"), 1, "the unconfirmed account goes");
        for s in [&f.nova, &f.vega, &f.lyra] {
            assert_eq!(f.list(s), FriendList::default());
        }
    }
}
