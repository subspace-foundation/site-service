//! The features board: suggestions pilots vote on, the columns staff move them through, and the
//! milestone path.
//!
//! Anyone may read it. A signed-in account suggests cards and votes, one vote per account and card
//! (up, down or none, changeable); every pilot name of an account shares that vote. Staff (the
//! site's admins, decided by the caller) move, edit, merge and remove cards and keep the milestone
//! path. Everything is plain text, stored as typed: pages insert it as text.

use crate::store::{BoardRow, Milestone};
use crate::{Accounts, Error};

/// A card starts here, under review.
pub const SUGGESTED: &str = "suggested";
/// The columns of the board, in order.
pub const COLUMNS: [&str; 5] = [SUGGESTED, "planned", "progress", "shipped", "declined"];
/// Off the board: folded into another card.
pub const MERGED: &str = "merged";
/// Off the board: taken down by staff (kept, marked removed).
pub const REMOVED: &str = "removed";

/// The longest title, in characters.
pub const MAX_TITLE: usize = 100;
/// The shortest title, in characters.
pub const MIN_TITLE: usize = 4;
/// The longest description.
pub const MAX_BODY: usize = 1000;
/// The longest note staff put on a card.
pub const MAX_NOTE: usize = 140;
/// The most milestones on the path.
pub const MAX_MILESTONES: usize = 12;
/// The longest milestone title.
pub const MAX_MILESTONE_TITLE: usize = 60;
/// The longest milestone note.
pub const MAX_MILESTONE_NOTE: usize = 140;
/// A milestone is done, under way now, or next.
pub const MILESTONE_STATES: [&str; 3] = ["done", "now", "next"];
/// Suggestions an account may make in any ten minutes (staff are not limited).
pub const SUGGESTIONS_PER_10_MIN: i64 = 3;
/// Suggestions an account may make in a day (staff are not limited).
pub const SUGGESTIONS_PER_DAY: i64 = 10;

/// Whether a card in `status` still takes votes: every column but shipped.
pub fn votable(status: &str) -> bool {
    COLUMNS.contains(&status) && status != "shipped"
}

/// A card as the board shows it to one viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// Its number.
    pub id: i64,
    /// Its title, one line.
    pub title: String,
    /// What it asks for; may be empty.
    pub body: String,
    /// The pilot name that suggested it, as it was then.
    pub author: String,
    /// Its column.
    pub status: String,
    /// Staff's short note on it.
    pub note: String,
    /// When it was suggested (Unix seconds).
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
    /// Up votes.
    pub up: i64,
    /// Down votes.
    pub down: i64,
    /// The viewer's vote: -1, 0 (none, or signed out) or 1.
    pub my_vote: i64,
    /// Whether the viewer suggested it.
    pub mine: bool,
    /// The cards merged into it, oldest first: (id, title).
    pub merged: Vec<(i64, String)>,
}

impl Card {
    /// Up votes less down votes.
    pub fn net(&self) -> i64 {
        self.up - self.down
    }

    /// Whether the viewer may change its words: staff any time, its author while it is under
    /// review.
    pub fn can_edit(&self, staff: bool) -> bool {
        staff || (self.mine && self.status == SUGGESTED)
    }

    /// Whether it takes votes.
    pub fn can_vote(&self) -> bool {
        votable(&self.status)
    }
}

/// One line of plain text: line breaks and tabs become spaces, other control characters go,
/// and the ends are trimmed (runs of spaces stay as typed).
pub fn clean_line(s: &str) -> String {
    s.chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Plain text that may run over several lines: line breaks become `\n`, other control
/// characters go, and the ends are trimmed.
pub fn clean_text(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|&c| c == '\n' || !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn invalid(why: impl Into<String>) -> Error {
    Error::InvalidCard(why.into())
}

fn gone() -> Error {
    Error::NoSuchCard("That card is gone.".into())
}

/// The title and description, cleaned and checked.
fn words(title: &str, body: &str) -> Result<(String, String), Error> {
    let t = clean_line(title);
    let b = clean_text(body);
    let tn = t.chars().count();
    if tn < MIN_TITLE {
        return Err(invalid("Give it a short title (a few words)."));
    }
    if tn > MAX_TITLE {
        return Err(invalid(format!(
            "Keep the title to {MAX_TITLE} characters."
        )));
    }
    if b.chars().count() > MAX_BODY {
        return Err(invalid(format!(
            "Keep the description to {MAX_BODY} characters."
        )));
    }
    Ok((t, b))
}

/// Whether `status` is on the board (not merged, removed or unknown).
fn on_board(status: &str) -> bool {
    COLUMNS.contains(&status)
}

impl Accounts {
    /// Every card on the board (merged and removed ones left out), in column order and best
    /// first within each column: net score, then up votes, then newest. `viewer` (an account, or
    /// `None` signed out) fills each card's vote and `mine`.
    pub fn board_cards(&self, viewer: Option<i64>) -> Result<Vec<Card>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let rows = tx.board_cards(viewer)?;
        let merged = tx.board_merged()?;
        drop(tx);
        let mut cards: Vec<Card> = rows.into_iter().map(|r| card(r, viewer, &merged)).collect();
        cards.sort_by(|a, b| {
            let col = |c: &Card| COLUMNS.iter().position(|s| *s == c.status).unwrap_or(99);
            col(a)
                .cmp(&col(b))
                .then(b.net().cmp(&a.net()))
                .then(b.up.cmp(&a.up))
                .then(b.id.cmp(&a.id))
        });
        Ok(cards)
    }

    /// One card on the board as `viewer` sees it, or `None` when it is not on the board.
    pub fn board_card(&self, id: i64, viewer: Option<i64>) -> Result<Option<Card>, Error> {
        Ok(self.board_cards(viewer)?.into_iter().find(|c| c.id == id))
    }

    /// The milestone path, in order.
    pub fn board_milestones(&self) -> Result<Vec<Milestone>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        tx.board_milestones()
    }

    /// A new card from `account_id`; its id. It starts under review with its author's up vote,
    /// and shows the account's first pilot name as its author. Staff may put it straight into
    /// another column (`status`) and are not held to the suggestion limits.
    pub fn board_suggest(
        &self,
        account_id: i64,
        title: &str,
        body: &str,
        staff: bool,
        status: Option<&str>,
    ) -> Result<i64, Error> {
        let (t, b) = words(title, body)?;
        let col = match status.filter(|s| !s.is_empty()) {
            None => SUGGESTED,
            Some(_) if !staff => return Err(invalid("New suggestions start under review.")),
            Some(s) => *COLUMNS
                .iter()
                .find(|c| **c == s)
                .ok_or_else(|| invalid("No such column."))?,
        };
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let author = tx
            .names(account_id)?
            .into_iter()
            .next()
            .map(|n| n.name)
            .ok_or(Error::NotSignedIn)?;
        if !staff {
            if tx.board_suggested_since(account_id, now - 86_400)? >= SUGGESTIONS_PER_DAY {
                return Err(Error::SuggestLimit(
                    "That's a lot of suggestions for one day. Try again tomorrow.".into(),
                ));
            }
            if tx.board_suggested_since(account_id, now - 600)? >= SUGGESTIONS_PER_10_MIN {
                return Err(Error::SuggestLimit(
                    "A few suggestions at a time: try again in a few minutes.".into(),
                ));
            }
        }
        let id = tx.board_insert(&t, &b, &author, account_id, col, now)?;
        tx.commit()?;
        Ok(id)
    }

    /// `account_id`'s vote on card `id`: 1 up, -1 down, 0 takes it back. One vote per account,
    /// which it may change. Closed once the card ships.
    pub fn board_vote(&self, account_id: i64, id: i64, vote: i64) -> Result<(), Error> {
        if !(-1..=1).contains(&vote) {
            return Err(invalid("Vote up, down, or not at all."));
        }
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let (status, _) = tx.board_item(id)?.ok_or_else(gone)?;
        if !on_board(&status) {
            return Err(gone());
        }
        if !votable(&status) {
            return Err(Error::VotingClosed);
        }
        tx.board_vote(id, account_id, vote, now)?;
        tx.commit()
    }

    /// New words for card `id`: staff any time, its author while it is under review.
    pub fn board_edit(
        &self,
        account_id: i64,
        id: i64,
        title: &str,
        body: &str,
        staff: bool,
    ) -> Result<(), Error> {
        let (t, b) = words(title, body)?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let (status, author) = tx.board_item(id)?.ok_or_else(gone)?;
        if !on_board(&status) {
            return Err(gone());
        }
        if !staff {
            if author != Some(account_id) {
                return Err(Error::NotCardAuthor(
                    "Only its author or staff can edit it.".into(),
                ));
            }
            if status != SUGGESTED {
                return Err(Error::NotCardAuthor(
                    "Staff have picked it up: ask them to change it.".into(),
                ));
            }
        }
        tx.board_words(id, &t, &b, now)?;
        tx.commit()
    }

    /// Staff: puts card `id` in column `status` with a short note (empty clears it).
    pub fn board_move(&self, id: i64, status: &str, note: &str, staff: bool) -> Result<(), Error> {
        if !staff {
            return Err(Error::StaffOnly);
        }
        if !on_board(status) {
            return Err(invalid("No such column."));
        }
        let n = clean_line(note);
        if n.chars().count() > MAX_NOTE {
            return Err(invalid(format!("Keep the note to {MAX_NOTE} characters.")));
        }
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let (was, _) = tx.board_item(id)?.ok_or_else(gone)?;
        if !on_board(&was) {
            return Err(gone());
        }
        tx.board_status(id, status, Some(&n), now)?;
        tx.commit()
    }

    /// Staff: card `id` is a duplicate of `into`. Its votes move over (an account that voted on
    /// both keeps its vote on `into`), the cards merged into it follow it, and it is listed under
    /// `into`.
    pub fn board_merge(&self, id: i64, into: i64, staff: bool) -> Result<(), Error> {
        if !staff {
            return Err(Error::StaffOnly);
        }
        if id == into {
            return Err(invalid("Pick a different card to merge it into."));
        }
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        match tx.board_item(id)? {
            Some((s, _)) if on_board(&s) => {}
            _ => return Err(gone()),
        }
        match tx.board_item(into)? {
            Some((s, _)) if on_board(&s) => {}
            _ => {
                return Err(Error::NoSuchCard(format!(
                    "There is no card #{into} on the board."
                )));
            }
        }
        tx.board_merge(id, into, now)?;
        tx.commit()
    }

    /// Staff: takes card `id` off the board (spam, not a feature). It is kept, marked removed.
    pub fn board_remove(&self, id: i64, staff: bool) -> Result<(), Error> {
        if !staff {
            return Err(Error::StaffOnly);
        }
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        match tx.board_item(id)? {
            Some((s, _)) if s != REMOVED => {}
            _ => return Err(Error::NoSuchCard("That card is already gone.".into())),
        }
        tx.board_status(id, REMOVED, None, now)?;
        tx.commit()
    }

    /// Staff: the whole milestone path, in order; it replaces what was there. Milestones with a
    /// blank title are left out.
    pub fn board_save_milestones(&self, list: &[Milestone], staff: bool) -> Result<(), Error> {
        if !staff {
            return Err(Error::StaffOnly);
        }
        if list.len() > MAX_MILESTONES {
            return Err(invalid(format!("At most {MAX_MILESTONES} milestones.")));
        }
        let mut clean = Vec::new();
        for m in list {
            let t = clean_line(&m.title);
            let n = clean_line(&m.note);
            if t.is_empty() {
                continue;
            }
            if t.chars().count() > MAX_MILESTONE_TITLE {
                return Err(invalid(format!(
                    "Keep each milestone to {MAX_MILESTONE_TITLE} characters."
                )));
            }
            if n.chars().count() > MAX_MILESTONE_NOTE {
                return Err(invalid(format!(
                    "Keep each milestone's note to {MAX_MILESTONE_NOTE} characters."
                )));
            }
            if !MILESTONE_STATES.contains(&m.state.as_str()) {
                return Err(invalid("Each milestone is done, now or next."));
            }
            clean.push(Milestone {
                title: t,
                state: m.state.clone(),
                note: n,
            });
        }
        let mut db = self.db();
        let tx = db.tx()?;
        tx.board_set_milestones(&clean)?;
        tx.commit()
    }
}

fn card(r: BoardRow, viewer: Option<i64>, merged: &[(i64, String, i64)]) -> Card {
    Card {
        mine: viewer.is_some() && r.account_id == viewer,
        merged: merged
            .iter()
            .filter(|(_, _, into)| *into == r.id)
            .map(|(id, t, _)| (*id, t.clone()))
            .collect(),
        id: r.id,
        title: r.title,
        body: r.body,
        author: r.author,
        status: r.status,
        note: r.note,
        created_at: r.created_at,
        updated_at: r.updated_at,
        up: r.up,
        down: r.down,
        my_vote: r.my_vote,
    }
}

#[cfg(test)]
mod tests;
