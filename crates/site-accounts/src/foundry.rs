//! The Foundry: what accounts share from their [Armory](crate::armory) for everyone.
//!
//! - **Sharing** makes a snapshot of an Armory item under its own random Foundry id. Sharing it
//!   again replaces the snapshot under the same id; the owner's edits in the Armory change nothing
//!   others see until then. Stopping sharing removes the snapshot; so does removing the Armory
//!   item. Only an item credited to one of the sharer's own pilot names can be shared, so nobody
//!   shares another pilot's work under that pilot's name. An account shares at most
//!   [`SHARES_PER_DAY`] times a day and [`SHARED_PER_ACCOUNT`] items at once. A file whose
//!   credit names a provider the site blocks ([`Accounts::set_share_blocked`]) is not shared:
//!   that provider's terms do not allow it. The snapshot keeps the item's credit.
//! - **Browsing** is public: newest share first, [`PAGE`] at a time, by kind and by feature.
//! - **Keeping a copy** puts the snapshot in the keeper's Armory, still credited to its maker and
//!   marked with the Foundry id it came from. It counts against the keeper's Armory limit.
//! - **Reports**: a signed-in account reports a shared item for one of [`REASONS`], with an
//!   optional note, once while its report is open. An item with
//!   [`REPORTS_TO_HIDE`] open reports from different accounts
//!   leaves the listing until staff look; its owner still sees it in their Armory.
//! - **Staff** (the site's admins; the service decides who they are) dismiss reports, or take an
//!   item down: it is hidden from everyone, its owner's Armory says so and why, and, if staff
//!   choose, every copy others kept from it is removed. Every takedown is logged.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::armory::{Credit, FeatureRef, ItemWithBody, Kind, MODES_PER_ACCOUNT, credit_of};
use crate::error::Error;
use crate::store::{ArmoryRow, FoundryRow, REPORTS_TO_HIDE, ReportRow};
use crate::{Accounts, DAY, rules, secret};

/// Shared items in a page of the listing.
pub const PAGE: i64 = 24;
/// The last page the listing serves.
pub const LAST_PAGE: i64 = 500;
/// Shares (new or again) one account makes in any 24 hours.
pub const SHARES_PER_DAY: i64 = 20;
/// Items one account shares at once.
pub const SHARED_PER_ACCOUNT: i64 = 100;
/// The most words a listing search takes.
pub const SEARCH_WORDS: usize = crate::store::SEARCH_SLOTS;
/// The longest word a listing search takes, in characters.
pub const SEARCH_WORD_CHARS: usize = 32;
/// The most pilot names [`Accounts::foundry_pilots`] lists.
pub const PILOTS_LISTED: i64 = 2000;

/// How the listing is ordered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sort {
    /// Newest share first (the default).
    #[default]
    New,
    /// The most kept first: how many copies pilots keep in their Armory now. Then newest.
    Kept,
}

impl Sort {
    /// `new` or `kept`.
    pub fn parse(s: &str) -> Option<Sort> {
        match s {
            "new" => Some(Sort::New),
            "kept" => Some(Sort::Kept),
            _ => None,
        }
    }
}

/// Whether `c` is a combining mark a word keeps (an accent typed after its letter): the
/// combining blocks, and the variation selectors.
fn combining(c: char) -> bool {
    matches!(c,
        '\u{300}'..='\u{36f}'
        | '\u{1ab0}'..='\u{1aff}'
        | '\u{1dc0}'..='\u{1dff}'
        | '\u{20d0}'..='\u{20ff}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{fe20}'..='\u{fe2f}')
}

/// A listing search's words: `q` split at anything but a letter, digit or combining mark, each
/// once (ASCII case aside), in the order typed. None when there are more than [`SEARCH_WORDS`],
/// or one is longer than [`SEARCH_WORD_CHARS`].
pub fn search_words(q: &str) -> Option<Vec<String>> {
    let mut words: Vec<String> = Vec::new();
    for w in q
        .split(|c: char| !(c.is_alphanumeric() || combining(c)))
        .filter(|w| !w.is_empty())
    {
        if w.chars().count() > SEARCH_WORD_CHARS {
            return None;
        }
        if !words.iter().any(|x| x.eq_ignore_ascii_case(w)) {
            words.push(w.to_owned());
        }
    }
    (words.len() <= SEARCH_WORDS).then_some(words)
}

/// What a page of the listing holds: everything, or only the items that match.
#[derive(Debug, Clone, Copy, Default)]
pub struct Filter<'a> {
    /// Only this kind.
    pub kind: Option<Kind>,
    /// Only game modes for this feature.
    pub feature: Option<&'a str>,
    /// Only what this pilot name made (see [`Accounts::foundry_listing_by`]).
    pub made_by: Option<&'a str>,
    /// Only items whose name, or the name they are credited to, has a word starting with each
    /// of these ([`search_words`] makes them).
    pub words: &'a [String],
    /// The order.
    pub sort: Sort,
}

/// One pilot name in [`Accounts::foundry_pilots`]: who shared, and how many items.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Pilot {
    /// The pilot name, as its holder writes it.
    pub name: String,
    /// How many items the listing holds by that name.
    pub count: i64,
}

/// The reasons a shared item can be reported for.
pub const REASONS: &[&str] = &["spam", "offensive", "not_theirs", "broken", "other"];
/// The longest report note or takedown reason, in characters.
pub const NOTE_MAX: usize = 280;

/// Where a shared Armory item stands, as its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Shared {
    /// Its Foundry id.
    pub fid: String,
    /// `shared`, `under_review` (reported enough to leave the listing until staff look) or
    /// `taken_down`.
    pub state: &'static str,
    /// Staff's reason, when taken down.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When it was first shared.
    pub shared_at: i64,
    /// When it was last shared again.
    pub updated_at: i64,
}

pub(crate) fn shared(row: &FoundryRow, open_reports: i64) -> Shared {
    let state = if row.taken_down_at.is_some() {
        "taken_down"
    } else if open_reports >= REPORTS_TO_HIDE {
        "under_review"
    } else {
        "shared"
    };
    Shared {
        fid: row.fid.clone(),
        state,
        reason: row.takedown_reason.clone(),
        shared_at: row.shared_at,
        updated_at: row.updated_at,
    }
}

/// A shared item as anyone sees it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Listed {
    /// Its Foundry id.
    pub fid: String,
    /// `mode`.
    pub kind: &'static str,
    /// Its name.
    pub name: String,
    /// The pilot name it is credited to.
    pub made_by: String,
    /// For a game mode, the feature it configures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature: Option<FeatureRef>,
    /// Its length in bytes.
    pub size: i64,
    /// When it was first shared.
    pub shared_at: i64,
    /// When it was last shared again.
    pub updated_at: i64,
    /// For a signed-in viewer: whether it is theirs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mine: Option<bool>,
    /// For a signed-in viewer: the id of the copy they kept, if they kept one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept: Option<Option<String>>,
    /// For a file kind, the name its file is served under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// For a graphic, the stock sheet it replaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    /// For a file kind, its SHA-256.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// For a file kind, how it was made, if its maker said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit: Option<Credit>,
    /// With [`Accounts::foundry_view`]: for a game mode, its `foundation.mode/1` object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Value>,
}

/// What a viewer of the Foundry knows about themselves: who they are and what they kept.
struct Viewer {
    account_id: i64,
    kept: BTreeMap<String, String>,
}

fn feature_of(body: Option<&str>) -> Option<FeatureRef> {
    let v: Value = serde_json::from_str(body?).ok()?;
    let f = v.get("feature")?;
    Some(FeatureRef {
        id: f.get("id")?.as_str()?.to_owned(),
        version: f.get("version")?.as_str()?.to_owned(),
    })
}

fn listed(row: &FoundryRow, viewer: Option<&Viewer>, with_body: bool) -> Listed {
    Listed {
        fid: row.fid.clone(),
        kind: Kind::parse(&row.kind).map_or("mode", Kind::name),
        name: row.name.clone(),
        made_by: row.made_by.clone(),
        feature: feature_of(row.body.as_deref()),
        size: row.size,
        shared_at: row.shared_at,
        updated_at: row.updated_at,
        mine: viewer.map(|v| v.account_id == row.account_id),
        kept: viewer.map(|v| v.kept.get(&row.fid).cloned()),
        file: row.file.clone(),
        sheet: row.sheet.clone(),
        sha256: row.file.as_ref().map(|_| row.sha256.clone()),
        credit: credit_of(row.credit.as_deref()),
        mode: if with_body {
            row.body
                .as_deref()
                .and_then(|b| serde_json::from_str(b).ok())
        } else {
            None
        },
    }
}

/// One shared item with its open reports, for staff.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Reported {
    /// The item, as anyone would see it, with its body.
    pub item: Listed,
    /// The account that shared it.
    pub owner_id: i64,
    /// Its open reports, oldest first.
    pub reports: Vec<ReportRow>,
}

/// Checks a report note or a takedown reason and returns it trimmed (`required`: it may not be
/// empty).
fn note(input: &str, required: bool, what: &str) -> Result<String, Error> {
    let n = input.trim();
    if required && n.is_empty() {
        return Err(Error::InvalidReport(format!("Say {what}.")));
    }
    if n.chars().count() > NOTE_MAX {
        return Err(Error::InvalidReport(format!(
            "{} is at most {NOTE_MAX} characters.",
            capital(what)
        )));
    }
    if n.chars().any(|c| c.is_control() && c != '\n') {
        return Err(Error::InvalidReport(format!(
            "{} has no control characters.",
            capital(what)
        )));
    }
    Ok(n.to_owned())
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

impl Accounts {
    fn viewer(tx: &crate::store::Tx<'_>, account_id: Option<i64>) -> Result<Option<Viewer>, Error> {
        let Some(account_id) = account_id else {
            return Ok(None);
        };
        let mut kept = BTreeMap::new();
        for row in tx.armory_items(account_id, None)? {
            if let Some(fid) = row.kept_from {
                kept.insert(fid, row.id);
            }
        }
        Ok(Some(Viewer { account_id, kept }))
    }

    /// Shares one of the account's Armory items, or shares it again (the snapshot under the same
    /// Foundry id is replaced). Returns where it stands.
    pub fn share(&self, account_id: i64, armory_id: &str) -> Result<Shared, Error> {
        let now = self.clock.now();
        let new_fid = secret::random_text(16)?;
        let mut db = self.db();
        let tx = db.tx()?;
        let item = tx
            .armory_item(account_id, armory_id)?
            .ok_or(Error::NoSuchItem)?;
        let own = tx.names(account_id)?;
        if !own
            .iter()
            .any(|n| rules::name_key(&n.name) == rules::name_key(&item.made_by))
        {
            return Err(Error::InvalidItem(
                "Only what is credited to one of your own pilot names can be shared. Change who \
                 made it first."
                    .into(),
            ));
        }
        if let Some(p) = credit_of(item.credit.as_deref()).and_then(|c| c.provider)
            && self.share_blocked(&p)
        {
            return Err(Error::ProviderTerms(p));
        }
        let old = tx.foundry_for_armory(armory_id)?;
        if old.as_ref().is_some_and(|o| o.taken_down_at.is_some()) {
            return Err(Error::TakenDown);
        }
        let (today, shared_now) = tx.share_use(account_id, now - DAY)?;
        if old.is_none() && shared_now >= SHARED_PER_ACCOUNT {
            return Err(Error::SharedFull);
        }
        if today >= SHARES_PER_DAY {
            return Err(Error::ShareDaily);
        }
        let row = FoundryRow {
            fid: old.as_ref().map_or(new_fid, |o| o.fid.clone()),
            account_id,
            armory_id: item.id.clone(),
            kind: item.kind.clone(),
            name: item.name.clone(),
            made_by: item.made_by.clone(),
            feature_id: item.feature_id.clone(),
            body: item.body.clone(),
            size: item.size,
            sha256: item.sha256.clone(),
            shared_at: old.as_ref().map_or(now, |o| o.shared_at),
            updated_at: now,
            taken_down_at: None,
            takedown_reason: None,
            file: item.file.clone(),
            sheet: item.sheet.clone(),
            credit: item.credit.clone(),
        };
        tx.put_foundry_item(&row)?;
        tx.log_share(account_id, now)?;
        tx.prune_share_log(now - DAY)?;
        let open = tx
            .foundry_of_account(account_id)?
            .into_iter()
            .find(|(r, _)| r.fid == row.fid)
            .map_or(0, |(_, n)| n);
        tx.commit()?;
        Ok(shared(&row, open))
    }

    /// Stops sharing one of the account's Armory items.
    pub fn unshare(&self, account_id: i64, armory_id: &str) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        tx.armory_item(account_id, armory_id)?
            .ok_or(Error::NoSuchItem)?;
        let row = tx.foundry_for_armory(armory_id)?.ok_or(Error::NotShared)?;
        tx.delete_foundry_item(&row.fid)?;
        tx.commit()
    }

    /// Where each of the account's shared Armory items stands, by Armory id.
    pub fn shared_of(&self, account_id: i64) -> Result<BTreeMap<String, Shared>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        Ok(tx
            .foundry_of_account(account_id)?
            .iter()
            .map(|(r, n)| (r.armory_id.clone(), shared(r, *n)))
            .collect())
    }

    /// A page (from 1) of the public listing, of `kind` and `feature` when given, and the next
    /// page's number if there is one. `viewer`, a signed-in account, is told which items are its
    /// own and which it kept.
    pub fn foundry_listing(
        &self,
        kind: Option<Kind>,
        feature: Option<&str>,
        page: i64,
        viewer: Option<i64>,
    ) -> Result<(Vec<Listed>, Option<i64>), Error> {
        self.foundry_listing_by(kind, feature, None, page, viewer)
    }

    /// As [`foundry_listing`](Self::foundry_listing), and only what `made_by` made when given: items
    /// credited to that pilot name and shared by the account that holds it now (a pilot profile's
    /// Foundry contributions). An unknown name lists nothing.
    pub fn foundry_listing_by(
        &self,
        kind: Option<Kind>,
        feature: Option<&str>,
        made_by: Option<&str>,
        page: i64,
        viewer: Option<i64>,
    ) -> Result<(Vec<Listed>, Option<i64>), Error> {
        self.foundry_search(
            &Filter {
                kind,
                feature,
                made_by,
                ..Filter::default()
            },
            page,
            viewer,
        )
    }

    /// A page (from 1) of the public listing as `filter` says, and the next page's number if
    /// there is one. More words than [`SEARCH_WORDS`] are not read. `viewer`, a signed-in
    /// account, is told which items are its own and which it kept.
    pub fn foundry_search(
        &self,
        filter: &Filter<'_>,
        page: i64,
        viewer: Option<i64>,
    ) -> Result<(Vec<Listed>, Option<i64>), Error> {
        let page = page.clamp(1, LAST_PAGE);
        let made_by = filter.made_by.map(|n| rules::name_key(n.trim()));
        let words = &filter.words[..filter.words.len().min(SEARCH_WORDS)];
        let mut db = self.db();
        let tx = db.tx()?;
        let viewer = Self::viewer(&tx, viewer)?;
        // One more than a page says whether there is a next one.
        let mut rows = tx.foundry_listing(
            filter.kind.map(Kind::name),
            filter.feature,
            made_by.as_deref(),
            words,
            filter.sort == Sort::Kept,
            (page - 1) * PAGE,
            PAGE + 1,
        )?;
        let more = rows.len() as i64 > PAGE;
        rows.truncate(PAGE as usize);
        let items = rows
            .iter()
            .map(|r| listed(r, viewer.as_ref(), false))
            .collect();
        Ok((items, (more && page < LAST_PAGE).then_some(page + 1)))
    }

    /// Everyone who shared something in the public listing, A to Z, with how many items each
    /// (pilot names only; at most [`PILOTS_LISTED`]). A name's count is what the listing by that
    /// name holds.
    pub fn foundry_pilots(&self) -> Result<Vec<Pilot>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        Ok(tx
            .foundry_pilots(PILOTS_LISTED)?
            .into_iter()
            .map(|(name, count)| Pilot { name, count })
            .collect())
    }

    /// One shared item, with what it holds, if it is in the listing.
    pub fn foundry_view(&self, fid: &str, viewer: Option<i64>) -> Result<Listed, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.foundry_visible(fid)? {
            return Err(Error::NotShared);
        }
        let row = tx.foundry_item(fid)?.ok_or(Error::NotShared)?;
        let viewer = Self::viewer(&tx, viewer)?;
        Ok(listed(&row, viewer.as_ref(), true))
    }

    /// Keeps a copy of a shared item in the account's Armory, credited to its maker.
    pub fn keep(&self, account_id: i64, fid: &str) -> Result<ItemWithBody, Error> {
        let now = self.clock.now();
        let id = secret::random_text(16)?;
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.foundry_visible(fid)? {
            return Err(Error::NotShared);
        }
        let row = tx.foundry_item(fid)?.ok_or(Error::NotShared)?;
        if row.account_id == account_id {
            return Err(Error::OwnItem);
        }
        if tx.kept_copy(account_id, fid)?.is_some() {
            return Err(Error::AlreadyKept);
        }
        if row.file.is_some() {
            crate::armory::file_room(&tx, account_id, row.size)?;
        } else if tx.armory_count(account_id, &row.kind)? >= MODES_PER_ACCOUNT {
            return Err(Error::ArmoryFull);
        }
        let copy = ArmoryRow {
            id,
            kind: row.kind.clone(),
            name: row.name.clone(),
            made_by: row.made_by.clone(),
            feature_id: row.feature_id.clone(),
            body: row.body.clone(),
            size: row.size,
            sha256: row.sha256.clone(),
            kept_from: Some(row.fid.clone()),
            created_at: now,
            updated_at: now,
            file: row.file.clone(),
            sheet: row.sheet.clone(),
            credit: row.credit.clone(),
        };
        tx.insert_armory_item(account_id, &copy)?;
        tx.commit()?;
        drop(db);
        self.armory_item(account_id, &copy.id)
    }

    /// Reports a shared item. `reason` is one of [`REASONS`]; `note` may be empty.
    pub fn report(
        &self,
        account_id: i64,
        fid: &str,
        reason: &str,
        text: &str,
    ) -> Result<(), Error> {
        if !REASONS.contains(&reason) {
            return Err(Error::InvalidReport(format!(
                "A report's reason is one of: {}.",
                REASONS.join(", ")
            )));
        }
        let text = note(text, false, "a note")?;
        let now = self.clock.now();
        let rid = secret::random_text(16)?;
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.foundry_visible(fid)? {
            return Err(Error::NotShared);
        }
        let row = tx.foundry_item(fid)?.ok_or(Error::NotShared)?;
        if row.account_id == account_id {
            return Err(Error::OwnItem);
        }
        let r = ReportRow {
            rid,
            fid: fid.to_owned(),
            account_id,
            reason: reason.to_owned(),
            note: text,
            created_at: now,
        };
        if !tx.insert_report(&r)? {
            return Err(Error::AlreadyReported);
        }
        tx.commit()
    }

    /// For staff: every shared item with open reports, oldest report first, each with its
    /// reports.
    pub fn open_reports(&self) -> Result<Vec<Reported>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let mut order: Vec<String> = Vec::new();
        let mut by_item: BTreeMap<String, Vec<ReportRow>> = BTreeMap::new();
        for r in tx.open_reports()? {
            if !by_item.contains_key(&r.fid) {
                order.push(r.fid.clone());
            }
            by_item.entry(r.fid.clone()).or_default().push(r);
        }
        let mut out = Vec::new();
        for fid in order {
            if let Some(row) = tx.foundry_item(&fid)? {
                out.push(Reported {
                    item: listed(&row, None, true),
                    owner_id: row.account_id,
                    reports: by_item.remove(&fid).unwrap_or_default(),
                });
            }
        }
        Ok(out)
    }

    /// For staff: dismisses one open report.
    pub fn dismiss_report(&self, staff_id: i64, rid: &str) -> Result<(), Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.close_report(rid, staff_id, now)? {
            return Err(Error::NoSuchReport);
        }
        tx.commit()
    }

    /// For staff: takes a shared item down for `reason`, and with `remove_copies` removes every
    /// copy others kept from it. Returns how many copies went.
    pub fn take_down(
        &self,
        staff_id: i64,
        fid: &str,
        reason: &str,
        remove_copies: bool,
    ) -> Result<usize, Error> {
        let reason = note(reason, true, "why it is taken down")?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let row = tx.foundry_item(fid)?.ok_or(Error::NotShared)?;
        if row.taken_down_at.is_some() {
            return Err(Error::TakenDown);
        }
        let removed = if remove_copies {
            tx.delete_kept_copies(fid)?
        } else {
            0
        };
        tx.take_down(&row, staff_id, &reason, removed, now)?;
        tx.commit()?;
        Ok(removed)
    }
}

/// The Foundry ids among `fids` that appear more than once (for tests of the listing).
#[cfg(test)]
fn duplicates(fids: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    fids.iter().filter(|f| !seen.insert(*f)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{ManualClock, MemoryMailer};

    const T0: i64 = 1_800_000_000;

    struct F {
        a: Accounts,
        clock: Arc<ManualClock>,
        nova: i64,
        vega: i64,
        orion: i64,
        lyra: i64,
    }

    fn f() -> F {
        let clock = Arc::new(ManualClock::at(T0));
        let a = Accounts::in_memory(
            "https://example.org",
            clock.clone(),
            Arc::new(MemoryMailer::new()),
        )
        .expect("accounts");
        let id = |n: &str| {
            a.sign_up_without_email(n, "correct horse")
                .expect("sign up")
                .account
                .id
        };
        let (nova, vega, orion, lyra) = (id("Nova"), id("Vega"), id("Orion"), id("Lyra"));
        F {
            a,
            clock,
            nova,
            vega,
            orion,
            lyra,
        }
    }

    fn mode(name: &str, by: &str) -> Vec<u8> {
        format!(
            r#"{{"format":"foundation.mode/1","name":"{name}","made_by":"{by}",
               "feature":{{"id":"foundation.duel","version":"0.2.0"}},"settings":{{"rounds":3}}}}"#
        )
        .into_bytes()
    }

    fn save(f: &F, who: i64, name: &str, by: &str) -> String {
        f.a.save_mode(who, &mode(name, by)).expect("save").item.id
    }

    #[test]
    fn a_share_is_a_snapshot_until_shared_again() {
        let f = f();
        let id = save(&f, f.nova, "Fast duel", "Nova");
        let s = f.a.share(f.nova, &id).expect("share");
        assert_eq!(s.state, "shared");
        f.clock.advance(10);
        f.a.replace_mode(f.nova, &id, &mode("Slow duel", "Nova"))
            .expect("edit");
        let seen = f.a.foundry_view(&s.fid, None).expect("view");
        assert_eq!(seen.name, "Fast duel", "others still see the snapshot");
        let again = f.a.share(f.nova, &id).expect("again");
        assert_eq!(again.fid, s.fid, "same Foundry id");
        assert_eq!(again.shared_at, s.shared_at);
        assert_eq!(
            f.a.foundry_view(&s.fid, None).expect("view").name,
            "Slow duel"
        );
        f.a.unshare(f.nova, &id).expect("unshare");
        assert_eq!(f.a.foundry_view(&s.fid, None), Err(Error::NotShared));
        assert_eq!(f.a.unshare(f.nova, &id), Err(Error::NotShared));
        // Removing the Armory item stops sharing it too.
        let s = f.a.share(f.nova, &id).expect("share");
        f.a.remove_armory_item(f.nova, &id).expect("remove");
        assert_eq!(f.a.foundry_view(&s.fid, None), Err(Error::NotShared));
    }

    #[test]
    fn only_the_owner_shares_and_only_under_their_own_name() {
        let f = f();
        let id = save(&f, f.nova, "Fast duel", "Nova");
        assert_eq!(f.a.share(f.vega, &id), Err(Error::NoSuchItem));
        let s = f.a.share(f.nova, &id).expect("share");
        let kept = f.a.keep(f.vega, &s.fid).expect("keep");
        assert_eq!(kept.item.made_by, "Nova", "a copy keeps its maker's credit");
        assert!(matches!(
            f.a.share(f.vega, &kept.item.id),
            Err(Error::InvalidItem(_))
        ));
        // Vega may change a kept copy without taking the credit away, and must credit it to
        // herself to share it.
        f.a.replace_mode(f.vega, &kept.item.id, &mode("Nova's duel, tuned", "Nova"))
            .expect("edit keeps the credit");
        f.a.replace_mode(f.vega, &kept.item.id, &mode("Vega's duel", "Vega"))
            .expect("credit herself");
        assert!(f.a.share(f.vega, &kept.item.id).is_ok());
        assert!(matches!(
            f.a.replace_mode(f.vega, &kept.item.id, &mode("x", "Orion")),
            Err(Error::InvalidItem(_))
        ));
    }

    #[test]
    fn search_words_split_at_anything_but_letters_and_digits() {
        assert_eq!(search_words(""), Some(vec![]));
        assert_eq!(search_words(" %_ -"), Some(vec![]));
        assert_eq!(
            search_words("Lava-vs_Ice"),
            Some(vec!["Lava".into(), "vs".into(), "Ice".into()])
        );
        assert_eq!(
            search_words("ice ICE Ice lava"),
            Some(vec!["ice".into(), "lava".into()]),
            "once each"
        );
        assert_eq!(
            search_words("Écran 2v2"),
            Some(vec!["Écran".into(), "2v2".into()])
        );
        assert_eq!(
            search_words(
                &(1..=SEARCH_WORDS)
                    .map(|i| format!("w{i}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
            .map(|w| w.len()),
            Some(SEARCH_WORDS)
        );
        assert_eq!(
            search_words(
                &(0..=SEARCH_WORDS)
                    .map(|i| format!("w{i}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            None
        );
        assert!(search_words(&"x".repeat(SEARCH_WORD_CHARS)).is_some());
        assert_eq!(search_words(&"x".repeat(SEARCH_WORD_CHARS + 1)), None);
        assert_eq!(Sort::parse("new"), Some(Sort::New));
        assert_eq!(Sort::parse("kept"), Some(Sort::Kept));
        assert_eq!(Sort::parse("Kept"), None);
    }

    #[test]
    fn search_words_keep_combining_marks_and_split_at_unicode_punctuation() {
        // an accent typed after its letter stays in the word
        assert_eq!(
            search_words("Ame\u{301}lie"),
            Some(vec!["Ame\u{301}lie".to_owned()])
        );
        // dashes, curly apostrophes and no-break spaces part words
        assert_eq!(
            search_words("Ice\u{2014}cold Rock\u{2019}n\u{a0}Roll"),
            Some(vec![
                "Ice".into(),
                "cold".into(),
                "Rock".into(),
                "n".into(),
                "Roll".into()
            ])
        );
    }

    /// The ids `words` and `sort` list, as the public sees them.
    fn found(f: &F, words: &[&str], sort: Sort) -> Vec<String> {
        let words: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
        f.a.foundry_search(
            &Filter {
                words: &words,
                sort,
                ..Filter::default()
            },
            1,
            None,
        )
        .expect("search")
        .0
        .into_iter()
        .map(|i| i.fid)
        .collect()
    }

    #[test]
    fn unicode_punctuation_and_spaces_part_words_in_names() {
        let f = f();
        let share = |name: &str| {
            f.clock.advance(1);
            f.a.share(f.nova, &save(&f, f.nova, name, "Nova"))
                .expect("share")
                .fid
        };
        let dash = share("Ice\u{2014}cold");
        let quote = share("Rock\u{2019}n\u{a0}Roll");
        let accent = share("Ame\u{301}lie\u{2026}duel");
        // a word after a curly apostrophe (no other word, nor the maker, starts with t)
        let apostrophe = share("Don\u{2019}t stop");
        assert_eq!(found(&f, &["t"], Sort::New), [apostrophe]);
        assert_eq!(found(&f, &["cold"], Sort::New), std::slice::from_ref(&dash));
        assert_eq!(found(&f, &["ice"], Sort::New), [dash]);
        assert_eq!(
            found(&f, &["roll"], Sort::New),
            std::slice::from_ref(&quote)
        );
        assert_eq!(found(&f, &["n", "rock"], Sort::New), [quote]);
        assert_eq!(
            found(&f, &["Ame\u{301}lie"], Sort::New),
            std::slice::from_ref(&accent)
        );
        assert_eq!(found(&f, &["duel"], Sort::New), [accent]);
        assert!(
            found(&f, &["Ame"], Sort::New).len() == 1,
            "a word's start, accent or not"
        );
        assert!(found(&f, &["lie"], Sort::New).is_empty());
    }

    #[test]
    fn most_kept_first_then_newest_among_equals() {
        let f = f();
        let share = |name: &str| {
            f.clock.advance(1);
            f.a.share(f.nova, &save(&f, f.nova, name, "Nova"))
                .expect("share")
                .fid
        };
        let (old, mid, new) = (share("Old"), share("Mid"), share("New"));
        assert_eq!(
            found(&f, &[], Sort::New),
            [new.clone(), mid.clone(), old.clone()]
        );
        // the two older ones kept once each: equal, so the newer of them first; the newest, kept by
        // nobody, last
        f.a.keep(f.vega, &old).expect("keep");
        f.a.keep(f.orion, &mid).expect("keep");
        assert_eq!(
            found(&f, &[], Sort::Kept),
            [mid.clone(), old.clone(), new.clone()]
        );
        // a second keep puts the older one first
        f.a.keep(f.lyra, &old).expect("keep");
        assert_eq!(found(&f, &[], Sort::Kept), [old, mid, new]);
    }

    #[test]
    fn the_pilots_leave_out_hidden_profiles_contributions_not_shown_and_items_under_review() {
        let f = f();
        for (who, by) in [(f.nova, "Nova"), (f.vega, "Vega"), (f.orion, "Orion")] {
            f.a.share(who, &save(&f, who, &format!("{by}'s duel"), by))
                .expect("share");
        }
        let names = || -> Vec<String> {
            f.a.foundry_pilots()
                .expect("pilots")
                .into_iter()
                .map(|p| p.name)
                .collect()
        };
        assert_eq!(names(), ["Nova", "Orion", "Vega"]);
        // Nova's profile doesn't show its contributions; staff hide Vega's
        f.a.save_profile(f.nova, "Nova", "", None, false, true)
            .expect("profile");
        f.a.moderate_profile("Vega", false, Some(true))
            .expect("hide");
        assert_eq!(names(), ["Orion"]);
        f.a.save_profile(f.nova, "Nova", "", None, true, true)
            .expect("profile");
        f.a.moderate_profile("Vega", false, Some(false))
            .expect("show");
        assert_eq!(names(), ["Nova", "Orion", "Vega"]);
        // three open reports put Orion's only item under review: Orion goes too
        let (items, _) =
            f.a.foundry_listing_by(None, None, Some("Orion"), 1, None)
                .expect("by");
        for who in [f.nova, f.vega, f.lyra] {
            f.a.report(who, &items[0].fid, "spam", "").expect("report");
        }
        assert_eq!(names(), ["Nova", "Vega"]);
    }

    #[test]
    fn the_pilots_follow_the_name_not_its_old_holder() {
        let f = f();
        f.a.share(f.nova, &save(&f, f.nova, "Fast duel", "Nova"))
            .expect("share");
        let rigel =
            f.a.sign_up_without_email("Rigel", "correct horse")
                .expect("rigel");
        f.a.add_name(&rigel.token, "Star").expect("add");
        f.a.share(
            rigel.account.id,
            &save(&f, rigel.account.id, "Star duel", "Star"),
        )
        .expect("share");
        let names = || -> Vec<(String, i64)> {
            f.a.foundry_pilots()
                .expect("pilots")
                .into_iter()
                .map(|p| (p.name, p.count))
                .collect()
        };
        assert_eq!(names(), [("Nova".to_owned(), 1), ("Star".to_owned(), 1)]);
        f.a.release_name(&rigel.token, "Star").expect("release");
        assert_eq!(
            names(),
            [("Nova".to_owned(), 1)],
            "nobody holds Star: its items aren't counted"
        );
    }

    #[test]
    fn the_listing_by_maker_follows_the_name_not_its_old_holder() {
        let f = f();
        let nova = save(&f, f.nova, "Fast duel", "Nova");
        f.a.share(f.nova, &nova).expect("share");
        let vega = save(&f, f.vega, "Slow duel", "Vega");
        let vega_fid = f.a.share(f.vega, &vega).expect("share").fid;
        let by = |name: &str| -> Vec<String> {
            f.a.foundry_listing_by(None, None, Some(name), 1, None)
                .expect("listing")
                .0
                .into_iter()
                .map(|i| i.fid)
                .collect()
        };
        assert_eq!(by("vega"), std::slice::from_ref(&vega_fid), "any case");
        assert_eq!(by(" Vega "), [vega_fid]);
        assert!(by("Nobody").is_empty());
        // A name that changes hands: its old holder's items don't follow it.
        let rigel =
            f.a.sign_up_without_email("Rigel", "correct horse")
                .expect("rigel");
        f.a.add_name(&rigel.token, "Star").expect("add");
        let star = save(&f, rigel.account.id, "Star duel", "Star");
        let star_fid = f.a.share(rigel.account.id, &star).expect("share").fid;
        assert_eq!(by("Star"), [star_fid]);
        f.a.release_name(&rigel.token, "Star").expect("release");
        assert!(by("Star").is_empty(), "nobody holds it");
        f.clock.advance((crate::NAME_HOLD_DAYS + 1) * DAY);
        let deneb =
            f.a.sign_up_without_email("Deneb", "correct horse")
                .expect("deneb");
        f.a.add_name(&deneb.token, "Star").expect("taken again");
        assert!(by("Star").is_empty(), "the new holder has shared nothing");
    }

    #[test]
    fn the_listing_is_public_newest_first_paged_and_filtered() {
        let f = f();
        let mut fids = Vec::new();
        for i in 0..(PAGE + 3) {
            f.clock.advance(1);
            let id = save(&f, f.nova, &format!("Mode {i}"), "Nova");
            fids.push(f.a.share(f.nova, &id).expect("share").fid);
            if i % 10 == 9 {
                f.clock.advance(DAY); // past the daily share limit
            }
        }
        let other =
            f.a.save_mode(
                f.vega,
                &String::from_utf8(mode("CTF", "Vega"))
                    .expect("utf8")
                    .replace("foundation.duel", "foundation.ctf")
                    .into_bytes(),
            )
            .expect("save")
            .item
            .id;
        f.clock.advance(1);
        let ctf = f.a.share(f.vega, &other).expect("share").fid;
        let (p1, next) = f.a.foundry_listing(None, None, 1, None).expect("page 1");
        assert_eq!(p1.len() as i64, PAGE);
        assert_eq!(p1[0].fid, ctf, "newest first");
        assert_eq!(next, Some(2));
        assert!(p1.iter().all(|i| i.mode.is_none() && i.mine.is_none()));
        let (p2, next) = f.a.foundry_listing(None, None, 2, None).expect("page 2");
        assert_eq!(p2.len(), 4);
        assert_eq!(next, None);
        let all: Vec<String> = p1.iter().chain(&p2).map(|i| i.fid.clone()).collect();
        assert!(duplicates(&all).is_empty());
        let (only, _) =
            f.a.foundry_listing(Some(Kind::Mode), Some("foundation.ctf"), 1, Some(f.nova))
                .expect("filtered");
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].mine, Some(false));
        assert_eq!(only[0].kept, Some(None));
        let kept = f.a.keep(f.nova, &ctf).expect("keep");
        let (only, _) =
            f.a.foundry_listing(None, Some("foundation.ctf"), 1, Some(f.nova))
                .expect("filtered");
        assert_eq!(only[0].kept, Some(Some(kept.item.id)));
    }

    #[test]
    fn keeping_counts_credits_and_happens_once() {
        let f = f();
        let s =
            f.a.share(f.nova, &save(&f, f.nova, "Fast duel", "Nova"))
                .expect("share");
        assert_eq!(f.a.keep(f.nova, &s.fid), Err(Error::OwnItem));
        let k = f.a.keep(f.vega, &s.fid).expect("keep");
        assert_eq!(k.item.name, "Fast duel");
        assert_eq!(f.a.keep(f.vega, &s.fid), Err(Error::AlreadyKept));
        assert_eq!(f.a.keep(f.vega, "AAAAAAAAAAAAAAAA"), Err(Error::NotShared));
        for i in 1..MODES_PER_ACCOUNT {
            f.a.save_mode(f.orion, &mode(&format!("m{i}"), "Orion"))
                .expect("fill");
        }
        f.a.keep(f.orion, &s.fid).expect("the 100th");
        let m1 =
            f.a.armory(f.orion, None)
                .expect("list")
                .into_iter()
                .find(|i| i.name == "m1")
                .expect("m1");
        f.a.remove_armory_item(f.orion, &m1.id).expect("make room");
        let s2 = {
            let id = save(&f, f.lyra, "Other", "Lyra");
            f.a.share(f.lyra, &id).expect("share")
        };
        f.a.keep(f.orion, &s2.fid).expect("room again");
        assert_eq!(
            f.a.keep(f.orion, &s.fid).map(|_| ()),
            Err(Error::AlreadyKept)
        );
        let s3 =
            f.a.share(f.vega, &save(&f, f.vega, "V", "Vega"))
                .expect("share");
        assert_eq!(
            f.a.keep(f.orion, &s3.fid).map(|_| ()),
            Err(Error::ArmoryFull)
        );
    }

    #[test]
    fn reports_hide_an_item_until_staff_dismiss_or_take_it_down() {
        let f = f();
        let id = save(&f, f.nova, "Fast duel", "Nova");
        let s = f.a.share(f.nova, &id).expect("share");
        assert_eq!(f.a.report(f.nova, &s.fid, "spam", ""), Err(Error::OwnItem));
        assert!(matches!(
            f.a.report(f.vega, &s.fid, "boring", ""),
            Err(Error::InvalidReport(_))
        ));
        assert!(matches!(
            f.a.report(f.vega, &s.fid, "spam", &"x".repeat(NOTE_MAX + 1)),
            Err(Error::InvalidReport(_))
        ));
        f.a.report(f.vega, &s.fid, "spam", " the same mode ten times ")
            .expect("report");
        assert_eq!(
            f.a.report(f.vega, &s.fid, "other", ""),
            Err(Error::AlreadyReported),
            "one open report per account"
        );
        f.clock.advance(1);
        f.a.report(f.orion, &s.fid, "offensive", "")
            .expect("report");
        assert!(
            f.a.foundry_view(&s.fid, None).is_ok(),
            "two reports: still listed"
        );
        f.clock.advance(1);
        f.a.report(f.lyra, &s.fid, "not_theirs", "")
            .expect("report");
        assert_eq!(
            f.a.foundry_view(&s.fid, None),
            Err(Error::NotShared),
            "hidden"
        );
        assert!(
            f.a.foundry_listing(None, None, 1, None)
                .expect("list")
                .0
                .is_empty()
        );
        assert_eq!(
            f.a.shared_of(f.nova).expect("mine")[&id].state,
            "under_review"
        );

        let open = f.a.open_reports().expect("open");
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].owner_id, f.nova);
        assert_eq!(open[0].reports.len(), 3);
        assert_eq!(open[0].reports[0].note, "the same mode ten times");
        let lyras = open[0]
            .reports
            .iter()
            .find(|r| r.account_id == f.lyra)
            .expect("lyra's report")
            .rid
            .clone();
        f.a.dismiss_report(f.orion, &lyras).expect("dismiss");
        assert_eq!(
            f.a.dismiss_report(f.orion, &lyras),
            Err(Error::NoSuchReport)
        );
        assert!(f.a.foundry_view(&s.fid, None).is_ok(), "listed again");
        f.a.report(f.lyra, &s.fid, "other", "")
            .expect("may report again once dismissed");
    }

    #[test]
    fn a_takedown_hides_tells_the_owner_and_may_remove_kept_copies() {
        let f = f();
        let id = save(&f, f.nova, "Fast duel", "Nova");
        let s = f.a.share(f.nova, &id).expect("share");
        let kept = f.a.keep(f.vega, &s.fid).expect("keep").item.id;
        f.a.report(f.orion, &s.fid, "offensive", "")
            .expect("report");
        assert!(matches!(
            f.a.take_down(f.lyra, &s.fid, "  ", false),
            Err(Error::InvalidReport(_))
        ));
        assert_eq!(
            f.a.take_down(f.lyra, &s.fid, "Offensive name.", false),
            Ok(0)
        );
        assert_eq!(f.a.foundry_view(&s.fid, None), Err(Error::NotShared));
        let mine = &f.a.shared_of(f.nova).expect("mine")[&id];
        assert_eq!(mine.state, "taken_down");
        assert_eq!(mine.reason.as_deref(), Some("Offensive name."));
        assert_eq!(f.a.share(f.nova, &id), Err(Error::TakenDown));
        assert!(
            f.a.open_reports().expect("open").is_empty(),
            "its reports are closed"
        );
        assert!(
            f.a.armory_item(f.vega, &kept).is_ok(),
            "copies stay unless staff say"
        );
        assert_eq!(
            f.a.take_down(f.lyra, &s.fid, "again", true),
            Err(Error::TakenDown)
        );

        let id2 = save(&f, f.nova, "Other duel", "Nova");
        let s2 = f.a.share(f.nova, &id2).expect("share");
        let k2 = f.a.keep(f.vega, &s2.fid).expect("keep").item.id;
        let k3 = f.a.keep(f.orion, &s2.fid).expect("keep").item.id;
        assert_eq!(f.a.take_down(f.lyra, &s2.fid, "Not theirs.", true), Ok(2));
        assert_eq!(f.a.armory_item(f.vega, &k2), Err(Error::NoSuchItem));
        assert_eq!(f.a.armory_item(f.orion, &k3), Err(Error::NoSuchItem));
        assert!(
            f.a.armory_item(f.nova, &id2).is_ok(),
            "the owner's own item stays"
        );
    }

    #[test]
    fn shares_are_limited_per_day_and_in_all() {
        let f = f();
        let id = save(&f, f.nova, "Fast duel", "Nova");
        for _ in 0..SHARES_PER_DAY {
            f.a.share(f.nova, &id).expect("share");
        }
        assert_eq!(f.a.share(f.nova, &id), Err(Error::ShareDaily));
        f.clock.advance(DAY);
        assert!(f.a.share(f.nova, &id).is_ok());
        let f = self::f();
        for i in 0..SHARED_PER_ACCOUNT {
            if i % SHARES_PER_DAY == 0 {
                f.clock.advance(DAY);
            }
            let id = save(&f, f.nova, &format!("m{i}"), "Nova");
            f.a.share(f.nova, &id).expect("share");
        }
        f.clock.advance(DAY);
        let items = f.a.armory(f.nova, None).expect("list");
        assert!(
            f.a.share(f.nova, &items[0].id).is_ok(),
            "sharing again is not another item"
        );
        // The 101st shared item is refused. An Armory holds 100 modes, so stand in for a later
        // kind with a row put in directly.
        {
            let mut db = f.a.db();
            let tx = db.tx().expect("tx");
            let mut row = tx
                .armory_item(f.nova, &items[0].id)
                .expect("read")
                .expect("row");
            row.id = "zzzzzzzzzzzzzzzz".into();
            row.kind = "map".into();
            tx.insert_armory_item(f.nova, &row).expect("insert");
            tx.commit().expect("commit");
        }
        assert_eq!(
            f.a.share(f.nova, "zzzzzzzzzzzzzzzz"),
            Err(Error::SharedFull)
        );
        f.a.unshare(f.nova, &items[1].id).expect("unshare");
        assert!(f.a.share(f.nova, "zzzzzzzzzzzzzzzz").is_ok(), "room again");
    }

    fn file(kind: Kind, sha: &str, size: i64, name: &str) -> crate::armory::NewFile {
        crate::armory::NewFile {
            kind,
            name: "Big map".into(),
            made_by: "nova".into(),
            sheet: None,
            size,
            sha256: sha.into(),
            file: name.into(),
            credit: None,
        }
    }

    #[test]
    fn file_bytes_are_kept_once_and_pruned_when_nothing_names_them() {
        let f = f();
        let site = i64::MAX;
        let (item, kept) =
            f.a.save_file(f.nova, &file(Kind::Map, "aa", 10, "one.lvl"), site)
                .expect("save");
        assert_eq!(kept, "one.lvl");
        assert_eq!(item.item.kind, "map");
        assert_eq!(item.item.made_by, "Nova", "as the account spells it");
        assert_eq!(item.item.file.as_deref(), Some("one.lvl"));
        // The same bytes again, even under a new name, are the same file.
        let (again, kept) =
            f.a.save_file(f.nova, &file(Kind::Map, "aa", 10, "two.lvl"), site)
                .expect("again");
        assert_eq!(kept, "one.lvl");
        let fid = f.a.share(f.nova, &item.item.id).expect("share").fid;
        let copy = f.a.keep(f.vega, &fid).expect("keep");
        assert_eq!(copy.item.file.as_deref(), Some("one.lvl"));
        assert_eq!(copy.item.kind, "map");
        let seen = f.a.foundry_view(&fid, None).expect("view");
        assert_eq!(seen.file.as_deref(), Some("one.lvl"));
        assert!(seen.mode.is_none());

        f.clock.advance(7200);
        for (who, id) in [(f.nova, &item.item.id), (f.nova, &again.item.id)] {
            f.a.remove_armory_item(who, id).expect("remove");
            assert!(
                f.a.prune_armory_files().expect("prune").is_empty(),
                "the copy still names it"
            );
            assert!(f.a.armory_file_live("one.lvl").expect("live"));
        }
        f.a.remove_armory_item(f.vega, &copy.item.id)
            .expect("remove the copy");
        assert!(!f.a.armory_file_live("one.lvl").expect("live"));
        assert_eq!(
            f.a.prune_armory_files().expect("prune"),
            vec!["one.lvl".to_string()]
        );
        assert!(!f.a.armory_file_known("one.lvl").expect("known"));
    }

    #[test]
    fn files_have_their_own_limits_and_count_against_the_site() {
        let f = f();
        assert!(matches!(
            f.a.save_file(
                f.nova,
                &crate::armory::NewFile {
                    made_by: "Vega".into(),
                    ..file(Kind::Banner, "bb", 10, "b.bmp")
                },
                i64::MAX
            ),
            Err(Error::InvalidItem(_))
        ));
        assert_eq!(
            f.a.save_file(f.nova, &file(Kind::Map, "cc", 10, "c.lvl"), 9)
                .map(|_| ()),
            Err(Error::UploadLimit(crate::UploadLimit::Site))
        );
        let big = crate::armory::FILE_BYTES_PER_ACCOUNT - 5;
        f.a.save_file(f.nova, &file(Kind::Map, "dd", big, "d.lvl"), i64::MAX)
            .expect("nearly full");
        assert_eq!(f.a.file_room(f.nova, 6), Err(Error::ArmoryFull));
        assert_eq!(f.a.file_room(f.nova, 5), Ok(()));
        // A copy counts against the keeper's file limit too.
        let mine = f.a.armory(f.nova, Some(Kind::Map)).expect("list")[0]
            .id
            .clone();
        let fid = f.a.share(f.nova, &mine).expect("share").fid;
        f.a.save_file(
            f.vega,
            &crate::armory::NewFile {
                made_by: "Vega".into(),
                ..file(Kind::Map, "ee", 10, "e.lvl")
            },
            i64::MAX,
        )
        .expect("vega's");
        assert_eq!(f.a.keep(f.vega, &fid).map(|_| ()), Err(Error::ArmoryFull));
        // Modes keep their own limit.
        f.a.save_mode(f.nova, &mode("Still fine", "Nova"))
            .expect("a mode");
    }
}
