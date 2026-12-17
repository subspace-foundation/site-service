//! The features board, case by case: suggesting, one vote per account, the board's order, what
//! only staff may do, merging duplicates, the milestone path, and the limits.

use super::*;
use crate::mail::{self, MemoryMailer};
use crate::{ManualClock, Session};
use std::sync::Arc;

const T0: i64 = 1_800_000_000;

struct Fx {
    accounts: Accounts,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryMailer>,
}

fn fx() -> Fx {
    let clock = Arc::new(ManualClock::at(T0));
    let mail = Arc::new(MemoryMailer::new());
    let accounts =
        Accounts::in_memory("https://example.org/", clock.clone(), mail.clone()).expect("accounts");
    Fx {
        accounts,
        clock,
        mail,
    }
}

impl Fx {
    fn member(&self, name: &str, email: &str) -> i64 {
        self.session(name, email).account.id
    }
    fn session(&self, name: &str, email: &str) -> Session {
        self.accounts
            .sign_up(name, email, "correct horse")
            .expect("sign up");
        let t = self
            .mail
            .last_token(email, mail::CONFIRM_PATH)
            .expect("link");
        self.accounts.verify_email(&t).expect("verify")
    }
    /// A suggestion that must work; the clock moves on five minutes after it.
    fn suggest(&self, who: i64, title: &str) -> i64 {
        let id = self
            .accounts
            .board_suggest(who, title, "", false, None)
            .expect("suggest");
        self.clock.advance(300);
        id
    }
    fn card(&self, id: i64, viewer: Option<i64>) -> Card {
        self.accounts
            .board_card(id, viewer)
            .expect("read")
            .expect("on the board")
    }
    fn ids(&self) -> Vec<i64> {
        self.accounts
            .board_cards(None)
            .expect("read")
            .iter()
            .map(|c| c.id)
            .collect()
    }
}

fn message(e: Error) -> String {
    e.to_string()
}

// ---- suggesting ----------------------------------------------------------------------------

#[test]
fn a_suggestion_starts_under_review_with_its_authors_up_vote() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let id = f
        .accounts
        .board_suggest(
            kim,
            "  Zone-driven HUD  ",
            "Let the zone\r\nplace gauges.",
            false,
            None,
        )
        .unwrap();
    let c = f.card(id, Some(kim));
    assert_eq!(c.title, "Zone-driven HUD");
    assert_eq!(c.body, "Let the zone\nplace gauges.");
    assert_eq!(c.author, "Kim");
    assert_eq!(c.status, SUGGESTED);
    assert_eq!((c.up, c.down, c.net(), c.my_vote), (1, 0, 1, 1));
    assert!(c.mine && c.can_edit(false) && c.can_vote());
    assert!(!f.card(id, Some(lee)).mine);
    assert!(!f.card(id, Some(lee)).can_edit(false));
    assert_eq!(f.card(id, None).my_vote, 0); // signed out
    assert!(!f.card(id, None).mine);
}

#[test]
fn titles_are_one_line_and_lengths_are_capped() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let a = &f.accounts;
    assert_eq!(
        message(a.board_suggest(kim, "hi", "", false, None).unwrap_err()),
        "Give it a short title (a few words)."
    );
    let long = "x".repeat(MAX_TITLE + 1);
    assert!(matches!(
        a.board_suggest(kim, &long, "", false, None),
        Err(Error::InvalidCard(_))
    ));
    assert!(
        a.board_suggest(kim, &"x".repeat(MAX_TITLE), "", false, None)
            .is_ok()
    );
    let body = "x".repeat(MAX_BODY + 1);
    assert!(
        a.board_suggest(kim, "Fine title", &body, false, None)
            .is_err()
    );
    f.clock.advance(600);
    let id = f.suggest(kim, "Two\nlines\tand\u{7}bell");
    assert_eq!(f.card(id, None).title, "Two lines andbell");
}

#[test]
fn markup_is_kept_as_plain_text() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let id = f
        .accounts
        .board_suggest(
            kim,
            "<script>alert(1)</script>",
            "<img src=x onerror=alert(1)>",
            false,
            None,
        )
        .unwrap();
    // stored as typed; pages insert it as text, so it shows and never runs
    let c = f.card(id, None);
    assert_eq!(c.title, "<script>alert(1)</script>");
    assert_eq!(c.body, "<img src=x onerror=alert(1)>");
}

#[test]
fn suggestions_are_rate_limited_per_account() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let a = &f.accounts;
    for i in 0..SUGGESTIONS_PER_10_MIN {
        a.board_suggest(kim, &format!("Idea number {i}"), "", false, None)
            .unwrap();
    }
    let e = a
        .board_suggest(kim, "One too many", "", false, None)
        .unwrap_err();
    assert!(matches!(e, Error::SuggestLimit(_)));
    assert!(message(e).contains("few minutes"));
    assert!(
        a.board_suggest(lee, "Someone else's idea", "", false, None)
            .is_ok()
    ); // per account
    f.clock.advance(11 * 60);
    assert!(
        a.board_suggest(kim, "One too many", "", false, None)
            .is_ok()
    );
}

#[test]
fn suggestions_are_capped_per_day() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    for i in 0..SUGGESTIONS_PER_DAY {
        f.suggest(kim, &format!("Idea number {i}"));
    }
    let e = f
        .accounts
        .board_suggest(kim, "Eleventh idea", "", false, None)
        .unwrap_err();
    assert!(message(e).contains("tomorrow"));
    f.clock.advance(86_400);
    assert!(
        f.accounts
            .board_suggest(kim, "Eleventh idea", "", false, None)
            .is_ok()
    );
}

#[test]
fn only_staff_put_a_new_card_straight_into_another_column_and_skip_the_limits() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let dare = f.member("Staffer", "staff@example.org");
    let a = &f.accounts;
    assert_eq!(
        message(
            a.board_suggest(kim, "Planned already", "", false, Some("planned"))
                .unwrap_err()
        ),
        "New suggestions start under review."
    );
    assert_eq!(
        message(
            a.board_suggest(dare, "Nowhere", "", true, Some(MERGED))
                .unwrap_err()
        ),
        "No such column."
    );
    for i in 0..SUGGESTIONS_PER_DAY + 2 {
        a.board_suggest(
            dare,
            &format!("Roadmap item {i}"),
            "",
            true,
            Some("planned"),
        )
        .unwrap();
    }
    let cards = a.board_cards(None).unwrap();
    assert_eq!(cards.len() as i64, SUGGESTIONS_PER_DAY + 2);
    assert!(cards.iter().all(|c| c.status == "planned"));
    // an empty status is no status
    let id = a
        .board_suggest(kim, "Plain idea", "", false, Some(""))
        .unwrap();
    assert_eq!(f.card(id, None).status, SUGGESTED);
}

// ---- voting --------------------------------------------------------------------------------

#[test]
fn one_vote_per_account_up_down_or_none_and_it_can_change() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let a = &f.accounts;
    let id = f.suggest(kim, "Voice phrases from the zone");
    a.board_vote(lee, id, 1).unwrap();
    a.board_vote(lee, id, 1).unwrap(); // again: still one vote
    let c = f.card(id, None);
    assert_eq!((c.up, c.down, c.net()), (2, 0, 2));
    a.board_vote(lee, id, -1).unwrap();
    let c = f.card(id, Some(lee));
    assert_eq!((c.up, c.down, c.net(), c.my_vote), (1, 1, 0, -1));
    a.board_vote(lee, id, 0).unwrap();
    let c = f.card(id, Some(lee));
    assert_eq!((c.up, c.down, c.my_vote), (1, 0, 0));
    a.board_vote(kim, id, -1).unwrap(); // the author can change theirs too
    let c = f.card(id, None);
    assert_eq!((c.up, c.down, c.net()), (0, 1, -1));
    assert_eq!(
        message(a.board_vote(lee, id, 2).unwrap_err()),
        "Vote up, down, or not at all."
    );
    assert!(matches!(
        a.board_vote(lee, 999, 1),
        Err(Error::NoSuchCard(_))
    ));
}

#[test]
fn every_name_of_an_account_shares_one_vote() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.session("Lee", "lee@example.org");
    f.accounts.add_name(&lee.token, "Lee Two").unwrap();
    let id = f.suggest(kim, "Skins from the zone");
    f.accounts.board_vote(lee.account.id, id, 1).unwrap();
    f.accounts.board_vote(lee.account.id, id, 1).unwrap();
    assert_eq!(f.card(id, None).up, 2); // Kim's and Lee's, not three
    // the author shown is the account's first name, as it was when it suggested
    let mine = f.suggest(lee.account.id, "Lee's own idea");
    assert_eq!(f.card(mine, None).author, "Lee");
}

#[test]
fn voting_closes_when_a_card_ships() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let a = &f.accounts;
    let id = f.suggest(kim, "Engine and shell split");
    a.board_move(id, "shipped", "Shipped in client 0.9", true)
        .unwrap();
    let e = a.board_vote(lee, id, 1).unwrap_err();
    assert_eq!(e, Error::VotingClosed);
    assert!(message(e).contains("closed"));
    assert!(!f.card(id, None).can_vote());
    a.board_move(id, "declined", "Declined: out of scope", true)
        .unwrap();
    assert!(a.board_vote(lee, id, 1).is_ok()); // declined cards can still gather votes
}

#[test]
fn the_board_sorts_by_column_then_net_score() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let dare = f.member("Staffer", "staff@example.org");
    let a = &f.accounts;
    let alpha = f.suggest(kim, "Alpha idea");
    let bravo = f.suggest(kim, "Bravo idea");
    let charlie = f.suggest(kim, "Charlie idea");
    let planned = f.suggest(kim, "Planned idea");
    a.board_vote(lee, bravo, 1).unwrap();
    a.board_vote(dare, bravo, 1).unwrap();
    a.board_vote(lee, alpha, -1).unwrap();
    a.board_vote(dare, alpha, -1).unwrap();
    a.board_move(planned, "planned", "", true).unwrap();
    assert_eq!(f.ids(), [bravo, charlie, alpha, planned]);
    let nets: Vec<i64> = a.board_cards(None).unwrap().iter().map(Card::net).collect();
    assert_eq!(nets, [3, 1, -1, 1]);
    // equal net and up votes: newest first
    let delta = f.suggest(kim, "Delta idea");
    assert_eq!(f.ids(), [bravo, delta, charlie, alpha, planned]);
}

// ---- editing and staff ---------------------------------------------------------------------

#[test]
fn the_author_edits_while_under_review_staff_any_time() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let dare = f.member("Staffer", "staff@example.org");
    let a = &f.accounts;
    let id = f.suggest(kim, "Typo in titel");
    assert_eq!(
        message(a.board_edit(lee, id, "Hijacked", "", false).unwrap_err()),
        "Only its author or staff can edit it."
    );
    a.board_edit(kim, id, "Typo in title", "fixed", false)
        .unwrap();
    let c = f.card(id, None);
    assert_eq!(
        (c.title.as_str(), c.body.as_str()),
        ("Typo in title", "fixed")
    );
    a.board_move(id, "planned", "", true).unwrap();
    assert_eq!(
        message(
            a.board_edit(kim, id, "Changed after planning", "", false)
                .unwrap_err()
        ),
        "Staff have picked it up: ask them to change it."
    );
    assert!(!f.card(id, Some(kim)).can_edit(false));
    assert!(f.card(id, Some(kim)).can_edit(true));
    a.board_edit(dare, id, "Staff wording", "", true).unwrap();
    assert_eq!(f.card(id, None).title, "Staff wording");
    assert!(a.board_edit(dare, id, "no", "", true).is_err()); // still held to the rules
}

#[test]
fn only_staff_move_merge_remove_and_edit_milestones() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let a = &f.accounts;
    let id = f.suggest(kim, "Some idea");
    let other = f.suggest(lee, "Same idea");
    assert_eq!(
        a.board_move(id, "planned", "", false),
        Err(Error::StaffOnly)
    );
    assert_eq!(a.board_merge(other, id, false), Err(Error::StaffOnly));
    assert_eq!(a.board_remove(id, false), Err(Error::StaffOnly));
    let mine = [Milestone {
        title: "Mine now".into(),
        state: "done".into(),
        note: String::new(),
    }];
    assert_eq!(a.board_save_milestones(&mine, false), Err(Error::StaffOnly));
    assert_eq!(f.card(id, None).status, SUGGESTED);
    assert_eq!(a.board_cards(None).unwrap().len(), 2);
    assert_eq!(a.board_milestones().unwrap().len(), 5);
}

#[test]
fn staff_move_a_card_with_a_short_note() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let a = &f.accounts;
    let id = f.suggest(kim, "Zone menus");
    a.board_move(id, "progress", "Started on the client side", true)
        .unwrap();
    let c = f.card(id, None);
    assert_eq!(
        (c.status.as_str(), c.note.as_str()),
        ("progress", "Started on the client side")
    );
    assert_eq!(
        message(a.board_move(id, MERGED, "", true).unwrap_err()),
        "No such column."
    );
    let long = "x".repeat(MAX_NOTE + 1);
    assert!(matches!(
        a.board_move(id, "shipped", &long, true),
        Err(Error::InvalidCard(_))
    ));
    a.board_move(id, "shipped", "", true).unwrap();
    assert_eq!(f.card(id, None).note, "");
    assert!(matches!(
        a.board_move(999, "planned", "", true),
        Err(Error::NoSuchCard(_))
    ));
}

#[test]
fn merging_moves_votes_and_lists_the_duplicate_under_the_card_kept() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let lee = f.member("Lee", "lee@example.org");
    let dare = f.member("Staffer", "staff@example.org");
    let a = &f.accounts;
    let keep = f.suggest(kim, "Zone HUD"); // Kim +1
    let dup = f.suggest(lee, "Let zones draw the HUD"); // Lee +1
    a.board_vote(dare, dup, -1).unwrap();
    a.board_vote(kim, dup, -1).unwrap(); // Kim voted on both: keeps her vote on the card kept
    a.board_merge(dup, keep, true).unwrap();
    let c = f.card(keep, Some(lee));
    assert_eq!((c.up, c.down), (2, 1)); // Kim +1, Lee +1, Staffer -1
    assert_eq!(c.my_vote, 1);
    assert_eq!(c.merged, [(dup, "Let zones draw the HUD".to_owned())]);
    assert!(a.board_card(dup, None).unwrap().is_none());
    assert!(matches!(
        a.board_vote(lee, dup, 1),
        Err(Error::NoSuchCard(_))
    ));
    assert_eq!(
        message(a.board_merge(keep, dup, true).unwrap_err()),
        format!("There is no card #{dup} on the board.")
    ); // the duplicate is off the board
    assert_eq!(
        message(a.board_merge(keep, keep, true).unwrap_err()),
        "Pick a different card to merge it into."
    );
}

#[test]
fn merging_a_card_that_had_duplicates_carries_them_along() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let a = &f.accounts;
    let alpha = f.suggest(kim, "Idea alpha");
    let bravo = f.suggest(kim, "Idea bravo");
    let charlie = f.suggest(kim, "Idea charlie");
    a.board_merge(alpha, bravo, true).unwrap();
    a.board_merge(bravo, charlie, true).unwrap();
    let merged: Vec<i64> = f.card(charlie, None).merged.iter().map(|m| m.0).collect();
    assert_eq!(merged, [alpha, bravo]);
}

#[test]
fn removed_cards_leave_the_board() {
    let f = fx();
    let kim = f.member("Kim", "kim@example.org");
    let a = &f.accounts;
    let id = f.suggest(kim, "Buy gold cheap");
    a.board_remove(id, true).unwrap();
    assert!(a.board_cards(None).unwrap().is_empty());
    assert_eq!(
        message(a.board_remove(id, true).unwrap_err()),
        "That card is already gone."
    );
    assert!(matches!(
        a.board_edit(kim, id, "Back again", "", false),
        Err(Error::NoSuchCard(_))
    ));
}

// ---- milestones ----------------------------------------------------------------------------

fn ms(title: &str, state: &str, note: &str) -> Milestone {
    Milestone {
        title: title.into(),
        state: state.into(),
        note: note.into(),
    }
}

#[test]
fn the_milestone_path_starts_with_five_steps_and_staff_replace_it() {
    let f = fx();
    let a = &f.accounts;
    let titles: Vec<String> = a
        .board_milestones()
        .unwrap()
        .into_iter()
        .map(|m| m.title)
        .collect();
    assert_eq!(
        titles,
        [
            "Client extensions spec",
            "Zone-managed HUD and menus",
            "Zone-uploaded voice phrases",
            "Zone-delivered skins and content",
            "Engine/shell split"
        ]
    );
    assert_eq!(a.board_milestones().unwrap()[0].state, "now");
    a.board_save_milestones(
        &[
            ms("Spec", "done", "v1 agreed"),
            ms("  ", "next", ""),
            ms("HUD", "now", ""),
        ],
        true,
    )
    .unwrap();
    assert_eq!(
        a.board_milestones().unwrap(),
        [ms("Spec", "done", "v1 agreed"), ms("HUD", "now", "")]
    );
    assert_eq!(
        message(
            a.board_save_milestones(&[ms("Bad state", "someday", "")], true)
                .unwrap_err()
        ),
        "Each milestone is done, now or next."
    );
    let many: Vec<Milestone> = (0..=MAX_MILESTONES)
        .map(|i| ms(&format!("M{i}"), "next", ""))
        .collect();
    assert!(a.board_save_milestones(&many, true).is_err());
    let long = "x".repeat(MAX_MILESTONE_TITLE + 1);
    assert!(
        a.board_save_milestones(&[ms(&long, "next", "")], true)
            .is_err()
    );
    let long = "x".repeat(MAX_MILESTONE_NOTE + 1);
    assert!(
        a.board_save_milestones(&[ms("Fine", "next", &long)], true)
            .is_err()
    );
    // refused saves leave the path as it was
    assert_eq!(a.board_milestones().unwrap().len(), 2);
    a.board_save_milestones(&[], true).unwrap();
    assert!(a.board_milestones().unwrap().is_empty());
}

#[test]
fn cleaning_keeps_plain_text() {
    assert_eq!(clean_line(" a\r\nb\tc\u{1b}d "), "a  b cd");
    assert_eq!(clean_text(" a\r\nb\rc\u{1b}\n "), "a\nb\nc");
}
