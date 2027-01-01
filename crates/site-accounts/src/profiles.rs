//! Pilot profiles and their walls.
//!
//! - **A profile** belongs to a pilot name while one account holds it: a bio, an avatar (one of
//!   the account's own ship graphics from its [Armory](crate::armory)), and whether the profile
//!   shows the pilot's Foundry contributions and arenas. Anyone may read it, signed out too. It
//!   says nothing else about the account: never its email, ids, sign-in times or its other pilot
//!   names. A name that changes hands starts with no profile and an empty wall.
//! - **Only the account holding the name** saves its profile. The site's staff (the site's admins;
//!   the caller decides who they are) clear a bio, and hide or show a profile: a hidden profile,
//!   and its wall, read as unknown to everyone but its owner and staff. The owner's saves never
//!   undo a hide.
//! - **The wall**: signed-in pilots leave short, dated messages on a profile (their own too), as
//!   one of their pilot names, and reply to them, one level deep. A message's @mentions of pilot
//!   names are recorded (each name once, whichever account holds it: a message never says which
//!   names share an account), for the inbox. Its author, the wall's owner or staff can remove a
//!   message: it is kept, marked removed, and never shown again; removing one that starts a thread
//!   hides its replies. An account leaves at most one message every [`WALL_GAP_SECS`] seconds and
//!   [`WALL_PER_HOUR`] an hour.
//!
//! Everything is plain text, stored as typed: pages insert it as text.

use crate::board::clean_text;
use crate::store::{ProfileRow, Tx, WallRow};
use crate::{Accounts, Error, rules};

/// The longest bio, in characters.
pub const MAX_BIO: usize = 280;
/// The longest wall message, in characters.
pub const MAX_WALL: usize = 300;
/// Threads in a page of a wall.
pub const WALL_PAGE: i64 = 20;
/// An account leaves at most one wall message in this many seconds.
pub const WALL_GAP_SECS: i64 = 15;
/// And at most this many in an hour.
pub const WALL_PER_HOUR: i64 = 30;
/// At most this many pilots are recorded from one message's @mentions.
pub const MAX_MENTIONS: usize = 5;
/// Only this many of a message's `@` signs (those that don't follow a letter or digit) are looked
/// at for mentions.
pub const MENTION_SIGNS: usize = 10;
/// A thread takes at most this many replies.
pub const MAX_REPLIES: i64 = 50;
/// The stock sheets an avatar may stand in for: one ship's sheet, 10 frames by 4, whose first
/// frame (top left) is the ship pointing up.
pub const AVATAR_SHEETS: [&str; 8] = [
    "ship1", "ship2", "ship3", "ship4", "ship5", "ship6", "ship7", "ship8",
];

/// A pilot's public profile, as one viewer sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// The pilot name, as held.
    pub name: String,
    /// When its account took the name (Unix seconds).
    pub since: i64,
    /// The bio; may be empty.
    pub bio: String,
    /// The Armory item shown as the avatar, if any.
    pub avatar: Option<String>,
    /// Whether the profile shows the pilot's Foundry contributions.
    pub show_contribs: bool,
    /// Whether it shows the pilot's arenas.
    pub show_arenas: bool,
    /// Hidden by staff (only its owner and staff see it at all).
    pub hidden: bool,
    /// Whether the viewer's account holds the name.
    pub mine: bool,
}

/// A ship graphic of the account's own Armory that may be its avatar.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AvatarChoice {
    /// The Armory item's id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// The ship sheet it stands in for.
    pub sheet: String,
}

/// A wall message, as one viewer sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WallPost {
    /// Its id.
    pub id: i64,
    /// The pilot name it was left as.
    pub author: String,
    /// Whether the account that left it still holds that name: when not, a page shows the name
    /// without a link, which would lead to its new holder.
    pub author_linked: bool,
    /// What it says.
    pub text: String,
    /// When it was left (Unix seconds).
    pub created_at: i64,
    /// The message that starts its thread, for a reply.
    pub parent_id: Option<i64>,
    /// The pilot names it @mentions, as they were held, that the same accounts still hold.
    pub mentions: Vec<String>,
    /// Its replies, oldest first (none for a reply).
    pub replies: Vec<WallPost>,
    /// Whether the viewer may remove it.
    pub can_remove: bool,
}

/// Who holds a pilot name now: the account, the name as held, when it took it, and its key.
struct Holding {
    account: i64,
    name: String,
    since: i64,
    key: String,
}

fn holding(tx: &Tx<'_>, name: &str) -> Result<Option<Holding>, Error> {
    let key = rules::name_key(name.trim());
    Ok(tx
        .name_holding(&key)?
        .map(|(account, name, since)| Holding {
            account,
            name,
            since,
            key,
        }))
}

/// The profile its holder wrote, or the defaults (a row another holder wrote doesn't count).
fn settings(tx: &Tx<'_>, h: &Holding) -> Result<ProfileRow, Error> {
    Ok(tx
        .profile_row(&h.key)?
        .filter(|r| r.account_id == h.account)
        .unwrap_or(ProfileRow {
            account_id: h.account,
            bio: String::new(),
            avatar: None,
            show_contribs: true,
            show_arenas: true,
            hidden: false,
        }))
}

/// The account's Armory items that may be its avatar.
fn choices(tx: &Tx<'_>, account: i64) -> Result<Vec<AvatarChoice>, Error> {
    Ok(tx
        .armory_items(account, Some("graphic"))?
        .into_iter()
        .filter_map(|r| {
            let sheet = r.sheet.filter(|s| AVATAR_SHEETS.contains(&s.as_str()))?;
            r.file.as_ref()?;
            Some(AvatarChoice {
                id: r.id,
                name: r.name,
                sheet,
            })
        })
        .collect())
}

/// The avatar a profile may show: still one of its holder's ship graphics.
fn live_avatar(tx: &Tx<'_>, row: &ProfileRow) -> Result<Option<String>, Error> {
    let Some(id) = row.avatar.as_deref() else {
        return Ok(None);
    };
    Ok(choices(tx, row.account_id)?
        .into_iter()
        .any(|c| c.id == id)
        .then(|| id.to_owned()))
}

/// The pilots a message @mentions: after each `@` that doesn't follow a letter or digit (an email
/// address), the longest run of text that is a held pilot name and ends where a word does
/// ("@Iron Kite hi" finds Iron Kite). Each name once, at most [`MAX_MENTIONS`], from the first
/// [`MENTION_SIGNS`] such `@` signs. The name's key, its account and the name as held.
///
/// Names are kept apart even when one account holds several, so what a message records never
/// says which names share an account.
fn mentions(tx: &Tx<'_>, text: &str) -> Result<Vec<(String, i64, String)>, Error> {
    let chars: Vec<char> = text.chars().collect();
    let mut found: Vec<(String, i64, String)> = Vec::new();
    let mut signs = 0;
    for (i, &c) in chars.iter().enumerate() {
        if found.len() >= MAX_MENTIONS || signs >= MENTION_SIGNS {
            break;
        }
        if c != '@' || (i > 0 && chars[i - 1].is_alphanumeric()) {
            continue;
        }
        signs += 1;
        let rest = &chars[i + 1..];
        let longest = rest.len().min(rules::NAME_MAX);
        for len in (rules::NAME_MIN..=longest).rev() {
            let last = rest[len - 1];
            if last.is_whitespace() || rest.get(len).is_some_and(|n| n.is_alphanumeric()) {
                continue;
            }
            let key = rules::name_key(&rest[..len].iter().collect::<String>());
            if let Some((account, name, _)) = tx.name_holding(&key)? {
                if !found.iter().any(|(k, _, _)| *k == key) {
                    found.push((key, account, name));
                }
                break;
            }
        }
    }
    Ok(found)
}

fn post(row: WallRow, mentions: Vec<String>, replies: Vec<WallPost>, can_remove: bool) -> WallPost {
    WallPost {
        id: row.id,
        author: row.author,
        author_linked: row.author_linked,
        text: row.text,
        created_at: row.created_at,
        parent_id: row.parent_id,
        mentions,
        replies,
        can_remove,
    }
}

impl Accounts {
    /// The profile of pilot `name` (any case), as `viewer` (an account, or `None` signed out) sees
    /// it; `staff` when the viewer is the site's staff. [`Error::NoSuchPilot`] when nobody holds
    /// the name, or its profile is hidden and the viewer is neither its owner nor staff.
    pub fn profile(&self, name: &str, viewer: Option<i64>, staff: bool) -> Result<Profile, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let h = holding(&tx, name)?.ok_or(Error::NoSuchPilot)?;
        let mine = viewer == Some(h.account);
        let row = settings(&tx, &h)?;
        if row.hidden && !mine && !staff {
            return Err(Error::NoSuchPilot);
        }
        Ok(Profile {
            avatar: live_avatar(&tx, &row)?,
            name: h.name,
            since: h.since,
            bio: row.bio,
            show_contribs: row.show_contribs,
            show_arenas: row.show_arenas,
            hidden: row.hidden,
            mine,
        })
    }

    /// The ship graphics of the account's own Armory it may pick as an avatar.
    pub fn avatar_choices(&self, account_id: i64) -> Result<Vec<AvatarChoice>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        choices(&tx, account_id)
    }

    /// The file (in the Armory's folder) of pilot `name`'s avatar, as `viewer` may see it: `None`
    /// when it has none, or nobody holds the name, or its profile is hidden and the viewer is
    /// neither its owner nor staff.
    pub fn avatar_file(
        &self,
        name: &str,
        viewer: Option<i64>,
        staff: bool,
    ) -> Result<Option<String>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let Some(h) = holding(&tx, name)? else {
            return Ok(None);
        };
        let row = settings(&tx, &h)?;
        if row.hidden && viewer != Some(h.account) && !staff {
            return Ok(None);
        }
        let Some(id) = live_avatar(&tx, &row)? else {
            return Ok(None);
        };
        Ok(tx.armory_item(h.account, &id)?.and_then(|r| r.file))
    }

    /// The owner's save of the profile of `name`, one of `account_id`'s pilot names: the bio (at
    /// most [`MAX_BIO`] characters), the avatar (one of its [`avatar_choices`](Self::avatar_choices),
    /// or none) and which sections show. The profile as its owner now sees it.
    pub fn save_profile(
        &self,
        account_id: i64,
        name: &str,
        bio: &str,
        avatar: Option<&str>,
        show_contribs: bool,
        show_arenas: bool,
    ) -> Result<Profile, Error> {
        let bio = clean_text(bio);
        if bio.chars().count() > MAX_BIO {
            return Err(Error::InvalidProfile(format!(
                "Keep the bio to {MAX_BIO} characters."
            )));
        }
        let avatar = avatar.map(str::trim).filter(|a| !a.is_empty());
        let now = self.clock.now();
        {
            let mut db = self.db();
            let tx = db.tx()?;
            let h = holding(&tx, name)?
                .filter(|h| h.account == account_id)
                .ok_or(Error::NotYourName)?;
            if let Some(id) = avatar
                && !choices(&tx, account_id)?.iter().any(|c| c.id == id)
            {
                return Err(Error::InvalidProfile(
                    "Pick one of the ship graphics in your Armory.".into(),
                ));
            }
            tx.put_profile(
                &h.key,
                account_id,
                &bio,
                avatar,
                show_contribs,
                show_arenas,
                now,
            )?;
            tx.commit()?;
        }
        self.profile(name, Some(account_id), false)
    }

    /// Staff: clear the bio of pilot `name` and/or hide or show its profile. The caller checks
    /// that it is staff asking. The profile as staff now see it.
    pub fn moderate_profile(
        &self,
        name: &str,
        clear_bio: bool,
        hidden: Option<bool>,
    ) -> Result<Profile, Error> {
        let now = self.clock.now();
        {
            let mut db = self.db();
            let tx = db.tx()?;
            let h = holding(&tx, name)?.ok_or(Error::NoSuchPilot)?;
            tx.moderate_profile(&h.key, h.account, clear_bio, hidden, now)?;
            tx.commit()?;
        }
        self.profile(name, None, true)
    }

    /// A page of pilot `name`'s wall as `viewer` sees it: the newest [`WALL_PAGE`] threads, older
    /// than message `before` when given, each with its replies; and whether there are older ones.
    /// [`Error::NoSuchPilot`] as for [`profile`](Self::profile).
    pub fn wall(
        &self,
        name: &str,
        viewer: Option<i64>,
        staff: bool,
        before: Option<i64>,
    ) -> Result<(Vec<WallPost>, bool), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let h = holding(&tx, name)?.ok_or(Error::NoSuchPilot)?;
        let mine = viewer == Some(h.account);
        if settings(&tx, &h)?.hidden && !mine && !staff {
            return Err(Error::NoSuchPilot);
        }
        let can_remove = |r: &WallRow| mine || staff || viewer == Some(r.author_account);
        let mut tops = tx.wall_threads(&h.key, h.account, before, WALL_PAGE + 1)?;
        let more = tops.len() as i64 > WALL_PAGE;
        tops.truncate(WALL_PAGE as usize);
        let (Some(last), Some(first)) = (tops.first().map(|t| t.id), tops.last().map(|t| t.id))
        else {
            return Ok((Vec::new(), more));
        };
        // The page's replies and mentions, one query each, whatever the page holds.
        let mut mentions: std::collections::HashMap<i64, Vec<String>> = Default::default();
        for (id, name) in tx.wall_page_mentions(&h.key, h.account, first, last)? {
            mentions.entry(id).or_default().push(name);
        }
        let mut replies: std::collections::HashMap<i64, Vec<WallPost>> = Default::default();
        for r in tx.wall_replies(&h.key, h.account, first, last)? {
            let (Some(top), m, c) = (r.parent_id, mentions.remove(&r.id), can_remove(&r)) else {
                continue;
            };
            replies
                .entry(top)
                .or_default()
                .push(post(r, m.unwrap_or_default(), Vec::new(), c));
        }
        let out = tops
            .into_iter()
            .map(|top| {
                let m = mentions.remove(&top.id).unwrap_or_default();
                let rs = replies.remove(&top.id).unwrap_or_default();
                let c = can_remove(&top);
                post(top, m, rs, c)
            })
            .collect();
        Ok((out, more))
    }

    /// Leaves a message on pilot `wall`'s wall from `account_id`, as its pilot name `as_name`
    /// (its first when `None`), or a reply to message `reply_to` on that wall. The message as its
    /// author sees it.
    pub fn post_on_wall(
        &self,
        account_id: i64,
        wall: &str,
        as_name: Option<&str>,
        text: &str,
        reply_to: Option<i64>,
        staff: bool,
    ) -> Result<WallPost, Error> {
        let text = clean_text(text);
        if text.is_empty() {
            return Err(Error::InvalidPost("Write something first.".into()));
        }
        if text.chars().count() > MAX_WALL {
            return Err(Error::InvalidPost(format!(
                "Keep it to {MAX_WALL} characters."
            )));
        }
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let names = tx.names(account_id)?;
        let author = match as_name.map(str::trim).filter(|n| !n.is_empty()) {
            None => names.first().map(|n| n.name.clone()),
            Some(want) => names
                .iter()
                .find(|n| rules::name_key(&n.name) == rules::name_key(want))
                .map(|n| n.name.clone()),
        }
        .ok_or(Error::NotYourName)?;
        let h = holding(&tx, wall)?.ok_or(Error::NoSuchPilot)?;
        let mine = h.account == account_id;
        if settings(&tx, &h)?.hidden && !mine && !staff {
            return Err(Error::NoSuchPilot);
        }
        // A reply goes under the message that starts its thread.
        let parent = match reply_to {
            None => None,
            Some(id) => {
                let p = tx
                    .wall_post(id)?
                    .filter(|p| {
                        p.wall_key == h.key && p.wall_account == h.account && p.removed_at.is_none()
                    })
                    .ok_or(Error::NoSuchPost)?;
                match p.parent_id {
                    None => Some(p.id),
                    Some(top) => {
                        let t = tx.wall_post(top)?.ok_or(Error::NoSuchPost)?;
                        if t.removed_at.is_some() {
                            return Err(Error::NoSuchPost);
                        }
                        Some(top)
                    }
                }
            }
        };
        if let Some(top) = parent
            && tx.wall_reply_count(top)? >= MAX_REPLIES
        {
            return Err(Error::InvalidPost(
                "This thread is full: start a new one.".into(),
            ));
        }
        if tx.wall_posts_since(account_id, now - WALL_GAP_SECS)? > 0 {
            return Err(Error::WallLimit(
                "One message every few seconds: try again in a moment.".into(),
            ));
        }
        if tx.wall_posts_since(account_id, now - 3600)? >= WALL_PER_HOUR {
            return Err(Error::WallLimit(
                "That's a lot of messages for one hour. Try again later.".into(),
            ));
        }
        let found = mentions(&tx, &text)?;
        let id = tx.insert_wall_post(&h.key, h.account, account_id, &author, parent, &text, now)?;
        for (key, account, name) in &found {
            tx.insert_wall_mention(id, key, *account, name)?;
        }
        tx.commit()?;
        Ok(WallPost {
            id,
            author,
            author_linked: true,
            text,
            created_at: now,
            parent_id: parent,
            mentions: found.into_iter().map(|(_, _, n)| n).collect(),
            replies: Vec::new(),
            can_remove: true,
        })
    }

    /// Removes message `id` from pilot `wall`'s wall: its author, the wall's owner or staff may.
    /// On a hidden wall, as for reading it, only its owner and staff find any message.
    pub fn remove_wall_post(
        &self,
        account_id: i64,
        wall: &str,
        id: i64,
        staff: bool,
    ) -> Result<(), Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let h = holding(&tx, wall)?.ok_or(Error::NoSuchPost)?;
        if settings(&tx, &h)?.hidden && !staff && h.account != account_id {
            return Err(Error::NoSuchPost);
        }
        let p = tx
            .wall_post(id)?
            .filter(|p| {
                p.wall_key == h.key && p.wall_account == h.account && p.removed_at.is_none()
            })
            .ok_or(Error::NoSuchPost)?;
        if !staff && p.author_account != account_id && h.account != account_id {
            return Err(Error::NotPostRemover);
        }
        tx.remove_wall_post(id, account_id, now)?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{ManualClock, MemoryMailer, Session};

    const T0: i64 = 1_800_000_000;

    struct F {
        a: Accounts,
        clock: Arc<ManualClock>,
        nova: Session,
        vega: Session,
    }

    fn f() -> F {
        let clock = Arc::new(ManualClock::at(T0));
        let a = Accounts::in_memory(
            "https://example.org",
            clock.clone(),
            Arc::new(MemoryMailer::new()),
        )
        .expect("accounts");
        let nova = a
            .sign_up_without_email("Nova", "correct horse")
            .expect("nova");
        let vega = a
            .sign_up_without_email("Vega", "correct horse")
            .expect("vega");
        F {
            a,
            clock,
            nova,
            vega,
        }
    }

    /// A ship graphic in `who`'s Armory, straight into the store (the service checks the bytes).
    fn ship_graphic(f: &F, who: i64, id: &str, sheet: &str) {
        let mut db = f.a.db();
        let tx = db.tx().expect("tx");
        let row = crate::store::ArmoryRow {
            id: id.into(),
            kind: "graphic".into(),
            name: format!("{id} art"),
            made_by: "Nova".into(),
            feature_id: None,
            body: None,
            size: 1,
            sha256: format!("{id:0>64}"),
            kept_from: None,
            created_at: T0,
            updated_at: T0,
            file: Some(format!("{id}.bmp")),
            sheet: Some(sheet.into()),
            credit: None,
        };
        tx.insert_armory_item(who, &row).expect("graphic");
        tx.commit().expect("commit");
    }

    #[test]
    fn a_profile_is_public_and_says_nothing_else_about_the_account() {
        let f = f();
        let nv = f.nova.account.id;
        f.a.add_name(&f.nova.token, "Star").expect("second name");
        let p = f.a.profile("nova", None, false).expect("read");
        assert_eq!(p.name, "Nova", "as held");
        assert_eq!((p.bio.as_str(), p.avatar.as_deref()), ("", None));
        assert!(p.show_contribs && p.show_arenas && !p.hidden && !p.mine);
        assert!(f.a.profile("Nova", Some(nv), false).expect("own").mine);
        assert!(
            !f.a.profile("Nova", Some(f.vega.account.id), false)
                .expect("other")
                .mine
        );
        // Star is the same account's, but its profile is its own.
        f.a.save_profile(nv, "Nova", "Hello.", None, true, true)
            .expect("save");
        assert_eq!(f.a.profile("Star", None, false).expect("star").bio, "");
        assert_eq!(f.a.profile("Nobody", None, false), Err(Error::NoSuchPilot));
    }

    #[test]
    fn only_the_holder_saves_with_a_short_bio_and_its_own_ship_as_avatar() {
        let f = f();
        let (nv, vg) = (f.nova.account.id, f.vega.account.id);
        assert_eq!(
            f.a.save_profile(vg, "Nova", "Mine now.", None, true, true),
            Err(Error::NotYourName)
        );
        let long = "x".repeat(MAX_BIO + 1);
        assert!(matches!(
            f.a.save_profile(nv, "Nova", &long, None, true, true),
            Err(Error::InvalidProfile(_))
        ));
        ship_graphic(&f, nv, "shipone", "ship3");
        ship_graphic(&f, nv, "tilesx", "tiles");
        ship_graphic(&f, vg, "vegaship", "ship1");
        let ids: Vec<String> =
            f.a.avatar_choices(nv)
                .expect("choices")
                .into_iter()
                .map(|c| c.id)
                .collect();
        assert_eq!(ids, ["shipone"], "ship sheets only");
        for bad in ["tilesx", "vegaship", "nothing"] {
            assert!(matches!(
                f.a.save_profile(nv, "Nova", "", Some(bad), true, true),
                Err(Error::InvalidProfile(_))
            ));
        }
        let p =
            f.a.save_profile(
                nv,
                "nova",
                " Flies \r\n fast.\u{7} ",
                Some("shipone"),
                false,
                true,
            )
            .expect("save");
        assert_eq!(p.bio, "Flies \n fast.", "plain text, trimmed");
        assert_eq!(p.avatar.as_deref(), Some("shipone"));
        assert!(!p.show_contribs && p.show_arenas);
        assert!(
            f.a.avatar_file("Nova", None, false)
                .expect("file")
                .is_some()
        );
    }

    #[test]
    fn staff_hide_a_profile_and_its_wall_and_the_owner_cannot_undo_it() {
        let f = f();
        let (nv, vg) = (f.nova.account.id, f.vega.account.id);
        f.a.save_profile(nv, "Nova", "Rude words.", None, true, true)
            .expect("save");
        let lyra =
            f.a.sign_up_without_email("Lyra", "correct horse")
                .expect("lyra")
                .account
                .id;
        let msg =
            f.a.post_on_wall(lyra, "Nova", None, "Hi.", None, false)
                .expect("post")
                .id;
        let p =
            f.a.moderate_profile("Nova", true, Some(true))
                .expect("moderate");
        assert!(p.hidden && p.bio.is_empty());
        assert_eq!(f.a.profile("Nova", None, false), Err(Error::NoSuchPilot));
        assert_eq!(
            f.a.profile("Nova", Some(vg), false),
            Err(Error::NoSuchPilot)
        );
        assert_eq!(
            f.a.wall("Nova", Some(vg), false, None),
            Err(Error::NoSuchPilot)
        );
        assert_eq!(
            f.a.post_on_wall(vg, "Nova", None, "hi", None, false),
            Err(Error::NoSuchPilot)
        );
        assert_eq!(f.a.avatar_file("Nova", None, false), Ok(None));
        for who in [vg, lyra] {
            assert_eq!(
                f.a.remove_wall_post(who, "Nova", msg, false),
                Err(Error::NoSuchPost),
                "a hidden wall has no messages to find, even its author's"
            );
        }
        assert!(f.a.profile("Nova", Some(nv), false).expect("owner").hidden);
        assert!(f.a.profile("Nova", None, true).expect("staff").hidden);
        f.a.save_profile(nv, "Nova", "Sorry.", None, true, true)
            .expect("save");
        assert!(
            f.a.profile("Nova", Some(nv), false).expect("owner").hidden,
            "still hidden"
        );
        f.a.moderate_profile("Nova", false, Some(false))
            .expect("show");
        assert_eq!(
            f.a.profile("Nova", None, false).expect("shown").bio,
            "Sorry."
        );
        assert_eq!(
            f.a.moderate_profile("Nobody", true, None),
            Err(Error::NoSuchPilot)
        );
    }

    #[test]
    fn the_wall_has_threads_replies_and_mentions() {
        let f = f();
        let (nv, vg) = (f.nova.account.id, f.vega.account.id);
        f.a.add_name(&f.vega.token, "Iron Kite").expect("name");
        let top =
            f.a.post_on_wall(
                vg,
                "Nova",
                None,
                "Hi @nova, meet @Iron Kite. Mail me at x@vega.",
                None,
                false,
            )
            .expect("post");
        assert_eq!(top.author, "Vega", "the account's first name");
        assert_eq!(top.mentions, ["Nova", "Iron Kite"]);
        f.clock.advance(WALL_GAP_SECS + 1);
        let reply =
            f.a.post_on_wall(nv, "Nova", None, "Thanks.", Some(top.id), false)
                .expect("reply");
        assert_eq!(reply.parent_id, Some(top.id));
        f.clock.advance(WALL_GAP_SECS + 1);
        let deeper =
            f.a.post_on_wall(
                vg,
                "Nova",
                Some("iron kite"),
                "Welcome.",
                Some(reply.id),
                false,
            )
            .expect("reply to a reply");
        assert_eq!(deeper.parent_id, Some(top.id), "one level deep");
        assert_eq!(deeper.author, "Iron Kite");
        assert_eq!(
            f.a.post_on_wall(vg, "Nova", Some("Nova"), "As you.", None, false),
            Err(Error::NotYourName)
        );
        let (posts, more) = f.a.wall("Nova", None, false, None).expect("wall");
        assert!(!more);
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0].replies.iter().map(|r| r.id).collect::<Vec<_>>(),
            [reply.id, deeper.id]
        );
        assert!(!posts[0].can_remove, "signed out");
        let (as_owner, _) = f.a.wall("Nova", Some(nv), false, None).expect("owner");
        assert!(as_owner[0].can_remove && as_owner[0].replies.iter().all(|r| r.can_remove));
        // A reply to a message on another wall is refused.
        assert_eq!(
            f.a.post_on_wall(nv, "Vega", None, "Hi.", Some(top.id), false)
                .map(|p| p.id),
            Err(Error::NoSuchPost)
        );
    }

    #[test]
    fn mentions_keep_each_name_apart_and_follow_word_boundaries() {
        let f = f();
        let (nv, vg) = (f.nova.account.id, f.vega.account.id);
        f.a.add_name(&f.nova.token, "Star").expect("star");
        f.a.add_name(&f.nova.token, "Nova Prime").expect("longer");
        let said = |text: &str| -> Vec<String> {
            f.clock.advance(WALL_GAP_SECS + 1);
            f.a.post_on_wall(vg, "Vega", None, text, None, false)
                .expect("post")
                .mentions
        };
        // Two names of one account are two mentions: nothing says they share it.
        assert_eq!(said("@Nova and @Star"), ["Nova", "Star"]);
        assert_eq!(said("@nova @NOVA @Nova."), ["Nova"], "each name once");
        assert_eq!(
            said("@Nova Prime says hi"),
            ["Nova Prime"],
            "the longest held name"
        );
        assert_eq!(said("@Nova's ship"), ["Nova"]);
        assert_eq!(
            said("@Novas and @Novaé"),
            Vec::<String>::new(),
            "a word goes on"
        );
        assert_eq!(
            said("x@Nova é@Nova"),
            Vec::<String>::new(),
            "after a letter: an address"
        );
        assert_eq!(said("(@Vega)"), ["Vega"]);
        let lots = ["Alpha", "Bravo", "Cygnus", "Delta", "Echo", "Foxtrot"];
        for n in lots {
            f.a.sign_up_without_email(n, "correct horse")
                .expect("pilot");
        }
        let all = lots
            .iter()
            .map(|n| format!("@{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(said(&all), lots[..MAX_MENTIONS], "at most five");
        let late = format!("{} @Nova", "@x ".repeat(MENTION_SIGNS));
        assert_eq!(
            said(&late),
            Vec::<String>::new(),
            "only the first ten signs"
        );
        let (posts, _) = f.a.wall("Vega", Some(nv), false, None).expect("wall");
        let first = posts.last().expect("oldest");
        assert_eq!(first.mentions, ["Nova", "Star"], "as recorded");
    }

    #[test]
    fn a_name_that_changes_hands_leaves_its_messages_and_mentions_unlinked() {
        let f = f();
        let nv = f.nova.account.id;
        f.a.add_name(&f.vega.token, "Star").expect("star");
        let top =
            f.a.post_on_wall(
                f.vega.account.id,
                "Nova",
                Some("Star"),
                "I am @Star, hi @Nova.",
                None,
                false,
            )
            .expect("post");
        assert!(top.author_linked);
        assert_eq!(top.mentions, ["Star", "Nova"]);
        f.clock.advance(WALL_GAP_SECS + 1);
        f.a.post_on_wall(nv, "Nova", None, "Hello @Star.", Some(top.id), false)
            .expect("reply");
        let (posts, _) = f.a.wall("Nova", None, false, None).expect("wall");
        assert!(posts[0].author_linked);
        assert_eq!(posts[0].mentions, ["Star", "Nova"]);
        assert_eq!(posts[0].replies[0].mentions, ["Star"], "a reply's mentions");

        f.a.release_name(&f.vega.token, "Star").expect("release");
        let (posts, _) = f.a.wall("Nova", None, false, None).expect("wall");
        assert!(!posts[0].author_linked, "released");
        assert_eq!(posts[0].mentions, ["Nova"]);
        f.clock.advance((crate::NAME_HOLD_DAYS + 1) * crate::DAY);
        let lyra =
            f.a.sign_up_without_email("Lyra", "correct horse")
                .expect("lyra");
        f.a.add_name(&lyra.token, "Star")
            .expect("taken by another account");
        let (posts, _) = f.a.wall("Nova", None, false, None).expect("wall");
        assert_eq!(posts[0].author, "Star", "the name as it was left");
        assert!(!posts[0].author_linked, "never a link to the new holder");
        assert_eq!(posts[0].mentions, ["Nova"]);
        assert!(posts[0].replies[0].mentions.is_empty());
    }

    #[test]
    fn a_thread_takes_at_most_fifty_replies() {
        let f = f();
        let vg = f.vega.account.id;
        let top =
            f.a.post_on_wall(vg, "Nova", None, "Hi.", None, false)
                .expect("post");
        for i in 0..MAX_REPLIES {
            f.clock.advance(3600);
            f.a.post_on_wall(vg, "Nova", None, &format!("Re {i}."), Some(top.id), false)
                .expect("reply");
        }
        f.clock.advance(3600);
        assert!(matches!(
            f.a.post_on_wall(vg, "Nova", None, "One more.", Some(top.id), false),
            Err(Error::InvalidPost(_))
        ));
        f.a.post_on_wall(vg, "Nova", None, "New thread.", None, false)
            .expect("a new thread");
    }

    #[test]
    fn an_avatar_that_leaves_the_armory_stops_showing() {
        let f = f();
        let nv = f.nova.account.id;
        ship_graphic(&f, nv, "shipone", "ship3");
        f.a.save_profile(nv, "Nova", "", Some("shipone"), true, true)
            .expect("save");
        assert!(
            f.a.avatar_file("Nova", None, false)
                .expect("file")
                .is_some()
        );
        // Hidden, it shows to its owner and staff, as the profile does.
        f.a.moderate_profile("Nova", false, Some(true))
            .expect("hide");
        assert_eq!(f.a.avatar_file("Nova", None, false), Ok(None));
        assert_eq!(
            f.a.avatar_file("Nova", Some(f.vega.account.id), false),
            Ok(None)
        );
        assert!(
            f.a.avatar_file("Nova", Some(nv), false)
                .expect("owner")
                .is_some()
        );
        assert!(
            f.a.avatar_file("Nova", None, true)
                .expect("staff")
                .is_some()
        );
        f.a.moderate_profile("Nova", false, Some(false))
            .expect("show");
        {
            let mut db = f.a.db();
            let tx = db.tx().expect("tx");
            assert!(tx.delete_armory_item(nv, "shipone").expect("delete"));
            tx.commit().expect("commit");
        }
        assert_eq!(f.a.profile("Nova", None, false).expect("read").avatar, None);
        assert_eq!(f.a.avatar_file("Nova", None, false), Ok(None));
    }

    #[test]
    fn wall_messages_are_plain_short_and_limited() {
        let f = f();
        let vg = f.vega.account.id;
        assert!(matches!(
            f.a.post_on_wall(vg, "Nova", None, " \n ", None, false),
            Err(Error::InvalidPost(_))
        ));
        assert!(matches!(
            f.a.post_on_wall(vg, "Nova", None, &"x".repeat(MAX_WALL + 1), None, false),
            Err(Error::InvalidPost(_))
        ));
        assert_eq!(
            f.a.post_on_wall(vg, "Nobody", None, "Hi.", None, false)
                .map(|p| p.id),
            Err(Error::NoSuchPilot)
        );
        f.a.post_on_wall(vg, "Nova", None, "One.", None, false)
            .expect("first");
        assert!(matches!(
            f.a.post_on_wall(vg, "Nova", None, "Two.", None, false),
            Err(Error::WallLimit(_))
        ));
        for i in 1..WALL_PER_HOUR {
            f.clock.advance(WALL_GAP_SECS + 1);
            f.a.post_on_wall(vg, "Nova", None, &format!("Message {i}."), None, false)
                .expect("within the hour");
        }
        f.clock.advance(WALL_GAP_SECS + 1);
        assert!(matches!(
            f.a.post_on_wall(vg, "Nova", None, "Too many.", None, false),
            Err(Error::WallLimit(_))
        ));
        f.clock.advance(3600);
        f.a.post_on_wall(vg, "Nova", None, "Later.", None, false)
            .expect("an hour on");
    }

    #[test]
    fn a_wall_pages_newest_first() {
        let f = f();
        let vg = f.vega.account.id;
        let mut ids = Vec::new();
        for i in 0..(WALL_PAGE + 2) {
            f.clock.advance(3600);
            ids.push(
                f.a.post_on_wall(vg, "Nova", None, &format!("No. {i}"), None, false)
                    .expect("post")
                    .id,
            );
        }
        let (p1, more) = f.a.wall("Nova", None, false, None).expect("page 1");
        assert!(more);
        assert_eq!(p1.len() as i64, WALL_PAGE);
        assert_eq!(p1[0].id, *ids.last().expect("last"), "newest first");
        let (p2, more) =
            f.a.wall("Nova", None, false, Some(p1.last().expect("oldest").id))
                .expect("page 2");
        assert!(!more);
        assert_eq!(
            p2.iter().map(|p| p.id).collect::<Vec<_>>(),
            [ids[1], ids[0]]
        );
    }

    #[test]
    fn the_author_owner_or_staff_remove_a_message_and_its_thread_goes_with_it() {
        let f = f();
        let (nv, vg) = (f.nova.account.id, f.vega.account.id);
        let lyra =
            f.a.sign_up_without_email("Lyra", "correct horse")
                .expect("lyra")
                .account
                .id;
        let top =
            f.a.post_on_wall(vg, "Nova", None, "Hi.", None, false)
                .expect("post");
        let reply =
            f.a.post_on_wall(lyra, "Nova", None, "Hello.", Some(top.id), false)
                .expect("reply");
        assert_eq!(
            f.a.remove_wall_post(lyra, "Nova", top.id, false),
            Err(Error::NotPostRemover)
        );
        assert_eq!(
            f.a.remove_wall_post(nv, "Vega", top.id, false),
            Err(Error::NoSuchPost),
            "not that wall"
        );
        f.a.remove_wall_post(lyra, "Nova", reply.id, false)
            .expect("its author");
        f.clock.advance(WALL_GAP_SECS + 1);
        let again =
            f.a.post_on_wall(lyra, "Nova", None, "Back.", Some(top.id), false)
                .expect("reply");
        f.a.remove_wall_post(nv, "Nova", top.id, false)
            .expect("the wall's owner");
        assert!(
            f.a.wall("Nova", None, false, None)
                .expect("wall")
                .0
                .is_empty()
        );
        assert_eq!(
            f.a.post_on_wall(vg, "Nova", None, "Reply.", Some(again.id), false)
                .map(|p| p.id),
            Err(Error::NoSuchPost),
            "its thread is gone"
        );
        assert_eq!(
            f.a.remove_wall_post(nv, "Nova", top.id, false),
            Err(Error::NoSuchPost)
        );
        f.clock.advance(WALL_GAP_SECS + 1);
        let other =
            f.a.post_on_wall(vg, "Nova", None, "Again.", None, false)
                .expect("post");
        f.a.remove_wall_post(lyra, "Nova", other.id, true)
            .expect("staff");
    }

    #[test]
    fn a_name_that_changes_hands_starts_with_no_profile_and_an_empty_wall() {
        let f = f();
        let vg = f.vega.account.id;
        f.a.add_name(&f.nova.token, "Star").expect("star");
        f.a.save_profile(f.nova.account.id, "Star", "Old bio.", None, true, true)
            .expect("save");
        f.a.moderate_profile("Star", false, Some(true))
            .expect("hide");
        f.a.post_on_wall(vg, "Star", None, "Old message.", None, true)
            .expect("staff post");
        f.a.release_name(&f.nova.token, "Star").expect("release");
        assert_eq!(f.a.profile("Star", None, false), Err(Error::NoSuchPilot));
        f.clock.advance((crate::NAME_HOLD_DAYS + 1) * crate::DAY);
        let vega = f.a.sign_in("Vega", "correct horse").expect("sign in again");
        f.a.add_name(&vega.token, "Star").expect("taken again");
        let p = f.a.profile("Star", None, false).expect("fresh");
        assert!(p.bio.is_empty() && !p.hidden);
        assert!(
            f.a.wall("Star", None, false, None)
                .expect("wall")
                .0
                .is_empty()
        );
    }
}
