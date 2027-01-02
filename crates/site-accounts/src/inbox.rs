//! The inbox: an account's notes and its direct messages.
//!
//! - **Notes** say what happened on the walls: a reply in a thread one of the account's names
//!   started (threads are one level deep), an @mention of one of its names, or a message on one
//!   of its names' walls. Each says
//!   which of the account's names it is for, and shows only while the account holds that name.
//!   Notes are read from the walls when asked for, not stored, so a removal or a hide applies at
//!   once: removed messages (and replies under a removed one), the account's own messages, walls
//!   whose name has changed hands and hidden walls (other than its own) give none. One message
//!   gives one note: a reply before a mention before a wall message. The account reads its notes
//!   up to a point; the ones after it are unread.
//! - **Direct messages** go from one of the account's pilot names to a pilot name another
//!   account holds; a conversation is that pair of names, so the other side never learns the
//!   account's other names. Each side sees a conversation while it holds its own name. When the
//!   other name is let go, the conversation stays readable, unlinked, and a message to that name
//!   goes to whoever holds it next, in a new conversation. A hidden profile takes and sends no
//!   messages.
//!   An account sends at most one message every [`MESSAGE_GAP_SECS`] seconds,
//!   [`MESSAGES_PER_HOUR`] an hour, and [`MAX_UNANSWERED`] to one name before that name writes
//!   back.
//! - **Name lookup** offers held pilot names by prefix, for @mentions and a message's "To".
//!
//! Everything is plain text, stored as typed: pages insert it as text.

use crate::board::clean_text;
use crate::store::{ConversationRow, MessageRow, NoteRow, Pair, PilotName, Tx};
use crate::{Accounts, Error, rules};

/// The longest direct message, in characters.
pub const MAX_MESSAGE: usize = 1000;
/// An account sends at most one direct message in this many seconds.
pub const MESSAGE_GAP_SECS: i64 = 2;
/// And at most this many in an hour.
pub const MESSAGES_PER_HOUR: i64 = 120;
/// And at most this many to one pilot name before that name writes to one of the account's.
pub const MAX_UNANSWERED: i64 = 10;
/// Notes in the inbox.
pub const NOTES_PAGE: i64 = 40;
/// Conversations in the inbox.
pub const CONVERSATIONS_PAGE: i64 = 50;
/// Messages in a page of a conversation.
pub const MESSAGES_PAGE: i64 = 50;
/// New notes given with the counts, for the header's pop-ups.
pub const FRESH_NOTES: i64 = 3;
/// Names a lookup offers.
pub const NAME_SUGGESTIONS: i64 = 8;
/// The shortest prefix a lookup answers, in characters.
pub const NAME_PREFIX_MIN: usize = 2;

/// What a note is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    /// A reply in a thread one of the account's names started.
    Reply,
    /// An @mention of one of its names.
    Mention,
    /// A message on one of its names' walls.
    Wall,
}

impl NoteKind {
    /// Its name in the API.
    pub fn as_str(self) -> &'static str {
        match self {
            NoteKind::Reply => "reply",
            NoteKind::Mention => "mention",
            NoteKind::Wall => "wall",
        }
    }
}

/// One note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The wall message's id.
    pub id: i64,
    /// What it is about.
    pub kind: NoteKind,
    /// Which of the account's names it is for.
    pub to: String,
    /// The name the message was left as.
    pub actor: String,
    /// Whether the account that left it still holds that name (a page links it only then).
    pub actor_linked: bool,
    /// Whose wall it is on.
    pub wall: String,
    /// The message that starts its thread, for a reply.
    pub thread: Option<i64>,
    /// What the message says.
    pub text: String,
    /// When it was left.
    pub created_at: i64,
    /// Whether the account has read it.
    pub read: bool,
}

/// How much is unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Unread notes.
    pub notes: i64,
    /// Unread direct messages in the conversations the inbox lists.
    pub messages: i64,
    /// Where the notes stand: the newest unread note's id, or the point they are read up to
    /// when none is unread (0 for none). The header passes it back as the seen note.
    pub latest: i64,
    /// The newest direct message to the account in the conversations the inbox lists (0 for
    /// none): it rises with each message that comes, though `messages` may not (one read as
    /// another comes). It can fall (a name let go, a conversation off the list), so news is a
    /// value above the highest seen, not a change.
    pub latest_message: i64,
}

/// One conversation, as the inbox lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// Its last message's id; opens it ([`ThreadBy::Message`]).
    pub id: i64,
    /// The other pilot's name.
    pub with: String,
    /// The account's name in it.
    pub as_name: String,
    /// Whether the other pilot still holds the name and its profile is not hidden (a page links
    /// it, and offers to write, only then).
    pub linked: bool,
    /// The last message's text.
    pub last: String,
    /// When it was sent.
    pub at: i64,
    /// Whether the account sent it.
    pub from_me: bool,
    /// How many messages to the account in it are unread.
    pub unread: i64,
}

/// The inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbox {
    /// How much is unread.
    pub counts: Counts,
    /// The newest [`NOTES_PAGE`] notes, newest first.
    pub notes: Vec<Note>,
    /// The [`CONVERSATIONS_PAGE`] most recent conversations, the most recent first.
    pub conversations: Vec<Conversation>,
}

/// One direct message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Its id.
    pub id: i64,
    /// The name it was sent as.
    pub from: String,
    /// The name it was sent to.
    pub to: String,
    /// What it says.
    pub text: String,
    /// When it was sent.
    pub created_at: i64,
    /// Whether the account sent it.
    pub mine: bool,
}

/// A page of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    /// The other pilot's name.
    pub with: String,
    /// The account's name in it.
    pub as_name: String,
    /// Whether the other pilot still holds the name.
    pub linked: bool,
    /// The newest [`MESSAGES_PAGE`] messages (older than the page's `before`), oldest first.
    pub messages: Vec<Message>,
    /// Whether there are older ones.
    pub more: bool,
}

/// Which conversation to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadBy<'a> {
    /// The one between the account's name `as_name` (its only name when `None`) and pilot
    /// `name`: with its holder now, or, when nobody holds it, with its last holder. It may be
    /// empty.
    With {
        /// The other pilot's name.
        name: &'a str,
        /// The account's name.
        as_name: Option<&'a str>,
    },
    /// The one direct message `id` belongs to.
    Message(i64),
}

fn note(r: NoteRow, upto: i64) -> Note {
    Note {
        kind: match r.kind.as_str() {
            "reply" => NoteKind::Reply,
            "mention" => NoteKind::Mention,
            _ => NoteKind::Wall,
        },
        read: r.id <= upto,
        id: r.id,
        to: r.to_name,
        actor: r.author,
        actor_linked: r.author_linked,
        wall: r.wall,
        thread: r.parent_id,
        text: r.text,
        created_at: r.created_at,
    }
}

fn conversation(r: ConversationRow) -> Conversation {
    Conversation {
        id: r.last_id,
        with: r.other_name,
        as_name: r.my_name,
        linked: r.linked,
        last: r.text,
        at: r.created_at,
        from_me: r.from_me,
        unread: r.unread,
    }
}

fn message(r: MessageRow, account: i64) -> Message {
    Message {
        id: r.id,
        mine: r.from_account == account,
        from: r.from_name,
        to: r.to_name,
        text: r.text,
        created_at: r.created_at,
    }
}

/// The account's name `as_name` (its key and the name as held), or its only name when `None`.
fn my_name(
    names: &[PilotName],
    as_name: Option<&str>,
    what: &str,
) -> Result<(String, String), Error> {
    let found = match as_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => {
            let key = rules::name_key(n);
            names.iter().find(|p| rules::name_key(&p.name) == key)
        }
        None if names.len() > 1 => {
            return Err(Error::AsRequired(format!(
                "Choose which of your pilot names to {what} as."
            )));
        }
        None => names.first(),
    };
    let p = found.ok_or(Error::NotYourName)?;
    Ok((rules::name_key(&p.name), p.name.clone()))
}

/// Whether the profile of name `key`, held by `account`, is hidden.
fn hidden(tx: &Tx<'_>, key: &str, account: i64) -> Result<bool, Error> {
    Ok(tx
        .profile_row(key)?
        .is_some_and(|r| r.account_id == account && r.hidden))
}

/// How much is unread. Only the notes after the read point are read from the walls.
fn counts(tx: &Tx<'_>, account: i64, upto: i64) -> Result<Counts, Error> {
    let (notes, newest) = tx.inbox_note_counts(account, upto)?;
    let (messages, latest_message) = tx.message_counts(account, CONVERSATIONS_PAGE)?;
    Ok(Counts {
        notes,
        messages,
        latest: newest.max(upto),
        latest_message,
    })
}

impl Accounts {
    /// The account's inbox: how much is unread, its newest notes and its conversations.
    pub fn inbox(&self, account_id: i64) -> Result<Inbox, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let upto = tx.inbox_read_upto(account_id)?;
        Ok(Inbox {
            counts: counts(&tx, account_id, upto)?,
            notes: tx
                .inbox_notes(account_id, 0, NOTES_PAGE)?
                .into_iter()
                .map(|r| note(r, upto))
                .collect(),
            conversations: tx
                .conversations(account_id, CONVERSATIONS_PAGE)?
                .into_iter()
                .map(conversation)
                .collect(),
        })
    }

    /// How much is unread and, when `after` (the `latest` the header saw, 0 when there was
    /// nothing yet) is given and below `latest`, up to [`FRESH_NOTES`] unread notes newer than
    /// it, newest first: what the header pops up.
    pub fn inbox_counts(
        &self,
        account_id: i64,
        after: Option<i64>,
    ) -> Result<(Counts, Vec<Note>), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let upto = tx.inbox_read_upto(account_id)?;
        let c = counts(&tx, account_id, upto)?;
        let fresh = match after {
            Some(after) if after >= 0 && after < c.latest => tx
                .inbox_notes(account_id, after.max(upto), FRESH_NOTES)?
                .into_iter()
                .map(|r| note(r, upto))
                .collect(),
            _ => Vec::new(),
        };
        Ok((c, fresh))
    }

    /// Marks the account's notes read up to note `upto` (all of them when `None`). The point
    /// never moves back. How much is unread now.
    pub fn mark_inbox_read(&self, account_id: i64, upto: Option<i64>) -> Result<Counts, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let was = tx.inbox_read_upto(account_id)?;
        let mut c = counts(&tx, account_id, was)?;
        let to = upto.map_or(c.latest, |u| u.min(c.latest)).max(was);
        if to != was {
            tx.set_inbox_read_upto(account_id, to)?;
            if to == c.latest {
                // every unread note is read now; the messages are as they were
                c.notes = 0;
            } else {
                // read to a note between: the notes after it are read again
                let (notes, _) = tx.inbox_note_counts(account_id, to)?;
                c.notes = notes;
            }
        }
        tx.commit()?;
        Ok(c)
    }

    /// Sends `text` from the account's pilot name `as_name` (its only name when `None`) to pilot
    /// `to`. The message as its sender sees it.
    pub fn send_message(
        &self,
        account_id: i64,
        to: &str,
        as_name: Option<&str>,
        text: &str,
    ) -> Result<Message, Error> {
        let text = clean_text(text);
        if text.is_empty() {
            return Err(Error::InvalidMessage("Write something first.".into()));
        }
        if text.chars().count() > MAX_MESSAGE {
            return Err(Error::InvalidMessage(format!(
                "Keep it to {MAX_MESSAGE} characters."
            )));
        }
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let names = tx.names(account_id)?;
        let (my_key, my) = my_name(&names, as_name, "write")?;
        if hidden(&tx, &my_key, account_id)? {
            return Err(Error::InvalidMessage(format!(
                "The site's admins hid {my}'s profile, so {my} can't send messages."
            )));
        }
        let to_key = rules::name_key(to.trim());
        let (them, their_name, _) = tx.name_holding(&to_key)?.ok_or(Error::NoSuchPilot)?;
        if them == account_id {
            return Err(Error::OwnName);
        }
        if hidden(&tx, &to_key, them)? {
            return Err(Error::NoSuchPilot);
        }
        if tx.messages_sent_since(account_id, now - MESSAGE_GAP_SECS)? > 0 {
            return Err(Error::MessageLimit(format!(
                "Slow down a little: one message every {MESSAGE_GAP_SECS} seconds."
            )));
        }
        if tx.messages_sent_since(account_id, now - 3600)? >= MESSAGES_PER_HOUR {
            return Err(Error::MessageLimit(format!(
                "That's {MESSAGES_PER_HOUR} messages in an hour, the most there can be. \
                 Try again later."
            )));
        }
        if tx.messages_unanswered(account_id, &to_key, them)? >= MAX_UNANSWERED {
            return Err(Error::MessageLimit(format!(
                "That's {MAX_UNANSWERED} messages to {their_name} with no answer yet. \
                 Wait for them to write back."
            )));
        }
        let id = tx.insert_message(
            (&my_key, account_id, &my),
            (&to_key, them, &their_name),
            &text,
            now,
        )?;
        tx.commit()?;
        Ok(Message {
            id,
            from: my,
            to: their_name,
            text,
            created_at: now,
            mine: true,
        })
    }

    /// A page of one of the account's conversations, older than message `before` when given.
    /// Reading it marks the messages the account received in it read.
    pub fn thread(
        &self,
        account_id: i64,
        by: ThreadBy<'_>,
        before: Option<i64>,
    ) -> Result<Thread, Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let names = tx.names(account_id)?;
        let holds = |key: &str| names.iter().any(|p| rules::name_key(&p.name) == key);
        // The pair, and the other name as held now when its holder is the conversation's.
        let (pair, held_as) = match by {
            ThreadBy::Message(id) => {
                let pair = tx
                    .message_pair(account_id, id)?
                    .filter(|p| holds(&p.my_key))
                    .ok_or(Error::NoSuchConversation)?;
                let held = tx
                    .name_holding(&pair.other_key)?
                    .filter(|(acc, _, _)| *acc == pair.other_account)
                    .map(|(_, name, _)| name);
                (pair, held)
            }
            ThreadBy::With { name, as_name } => {
                let (my_key, _) = my_name(&names, as_name, "read")?;
                let other_key = rules::name_key(name.trim());
                match tx.name_holding(&other_key)? {
                    Some((acc, _, _)) if acc == account_id => return Err(Error::OwnName),
                    Some((acc, held, _)) => {
                        let pair = Pair {
                            my_key,
                            other_key,
                            other_account: acc,
                        };
                        // A hidden profile is nobody, unless there is a conversation with it.
                        if hidden(&tx, &pair.other_key, acc)?
                            && tx
                                .conversation_messages(account_id, &pair, None, 1)?
                                .is_empty()
                        {
                            return Err(Error::NoSuchPilot);
                        }
                        (pair, Some(held))
                    }
                    None => {
                        let acc = tx
                            .last_other_account(account_id, &my_key, &other_key)?
                            .ok_or(Error::NoSuchPilot)?;
                        let pair = Pair {
                            my_key,
                            other_key,
                            other_account: acc,
                        };
                        (pair, None)
                    }
                }
            }
        };
        let mut rows = tx.conversation_messages(account_id, &pair, before, MESSAGES_PAGE + 1)?;
        let more = rows.len() as i64 > MESSAGES_PAGE;
        rows.truncate(MESSAGES_PAGE as usize);
        rows.reverse();
        let my_name = names
            .iter()
            .find(|p| rules::name_key(&p.name) == pair.my_key)
            .map(|p| p.name.clone())
            .ok_or(Error::NotYourName)?;
        // unlinked too once the admins hide the other pilot's profile: no link, nothing to write
        let linked = held_as.is_some() && !hidden(&tx, &pair.other_key, pair.other_account)?;
        let with = match held_as {
            Some(n) => n,
            // Nobody holds it now, or another account does: the name as the last message had it.
            None => tx
                .conversation_messages(account_id, &pair, None, 1)?
                .into_iter()
                .next()
                .map(|r| {
                    if r.from_account == account_id {
                        r.to_name
                    } else {
                        r.from_name
                    }
                })
                .ok_or(Error::NoSuchPilot)?,
        };
        tx.mark_conversation_read(account_id, &pair, now)?;
        tx.commit()?;
        Ok(Thread {
            with,
            as_name: my_name,
            linked,
            messages: rows.into_iter().map(|r| message(r, account_id)).collect(),
            more,
        })
    }

    /// Up to [`NAME_SUGGESTIONS`] held pilot names starting with `prefix` (any case), in name
    /// order; none for a prefix shorter than [`NAME_PREFIX_MIN`] or longer than any name. Hidden
    /// profiles are left out. Nothing says which names share an account.
    pub fn search_names(&self, prefix: &str) -> Result<Vec<String>, Error> {
        let p = prefix.trim();
        let len = p.chars().count();
        if !(NAME_PREFIX_MIN..=rules::NAME_MAX).contains(&len) || p.chars().any(char::is_control) {
            return Ok(Vec::new());
        }
        let mut db = self.db();
        let tx = db.tx()?;
        tx.names_starting(&rules::name_key(p), NAME_SUGGESTIONS)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{ManualClock, MemoryMailer, Session};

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
        fn tick(&self, secs: i64) {
            self.clock.advance(secs);
        }
        fn post(
            &self,
            s: &Session,
            wall: &str,
            as_name: Option<&str>,
            text: &str,
            reply: Option<i64>,
        ) -> i64 {
            self.tick(60);
            self.a
                .post_on_wall(s.account.id, wall, as_name, text, reply, false)
                .expect("post")
                .id
        }
        fn notes(&self, s: &Session) -> Vec<(String, String, String)> {
            self.a
                .inbox(s.account.id)
                .expect("inbox")
                .notes
                .into_iter()
                .map(|n| (n.kind.as_str().to_owned(), n.to, n.actor))
                .collect()
        }
        fn send(
            &self,
            s: &Session,
            to: &str,
            as_name: Option<&str>,
            text: &str,
        ) -> Result<Message, Error> {
            self.a.send_message(s.account.id, to, as_name, text)
        }
        fn add_name(&self, s: &Session, name: &str) {
            self.a.add_name(&s.token, name).expect("add name");
        }
        fn release(&self, s: &Session, name: &str) {
            self.a.release_name(&s.token, name).expect("release");
        }
    }

    fn t(k: &str, to: &str, actor: &str) -> (String, String, String) {
        (k.into(), to.into(), actor.into())
    }

    #[test]
    fn a_wall_message_a_reply_and_a_mention_each_give_a_note() {
        let f = f();
        let top = f.post(&f.vega, "Nova", None, "hi Nova", None);
        f.post(&f.nova, "Vega", None, "hello back", None);
        let mine = f.post(&f.nova, "Nova", None, "my own wall", None);
        f.post(&f.vega, "Nova", None, "a reply", Some(mine));
        f.post(&f.lyra, "Lyra", None, "look @Nova", None);
        assert_eq!(
            f.notes(&f.nova),
            vec![
                t("mention", "Nova", "Lyra"),
                t("reply", "Nova", "Vega"),
                t("wall", "Nova", "Vega"),
            ]
        );
        // Vega hears of Nova's message on Vega's wall, not of its own.
        assert_eq!(f.notes(&f.vega), vec![t("wall", "Vega", "Nova")]);
        let n = &f.a.inbox(f.nova.account.id).expect("inbox").notes[2];
        assert_eq!((n.id, n.wall.as_str(), n.thread), (top, "Nova", None));
        let r = &f.a.inbox(f.nova.account.id).expect("inbox").notes[1];
        assert_eq!((r.wall.as_str(), r.thread), ("Nova", Some(mine)));
    }

    #[test]
    fn one_message_gives_one_note_a_reply_before_a_mention_before_a_wall_message() {
        let f = f();
        let top = f.post(&f.nova, "Nova", None, "my wall", None);
        // A reply, on Nova's wall, mentioning Nova.
        f.post(&f.vega, "Nova", None, "yes @Nova", Some(top));
        // A message on Nova's wall, mentioning Nova.
        f.post(&f.vega, "Nova", None, "@Nova again", None);
        assert_eq!(
            f.notes(&f.nova),
            vec![t("mention", "Nova", "Vega"), t("reply", "Nova", "Vega")]
        );
    }

    #[test]
    fn a_reply_tells_the_thread_starter_even_on_another_wall() {
        let f = f();
        let top = f.post(&f.nova, "Lyra", None, "hi Lyra", None);
        f.post(&f.vega, "Lyra", None, "me too", Some(top));
        assert_eq!(f.notes(&f.nova), vec![t("reply", "Nova", "Vega")]);
        assert_eq!(
            f.notes(&f.lyra),
            vec![t("wall", "Lyra", "Vega"), t("wall", "Lyra", "Nova")]
        );
    }

    #[test]
    fn notes_say_which_name_they_are_for() {
        let f = f();
        f.add_name(&f.nova, "Star");
        f.post(&f.vega, "Star", None, "hi Star", None);
        f.post(&f.lyra, "Lyra", None, "and @Nova", None);
        assert_eq!(
            f.notes(&f.nova),
            vec![t("mention", "Nova", "Lyra"), t("wall", "Star", "Vega")]
        );
    }

    #[test]
    fn removed_messages_and_replies_under_them_give_no_notes() {
        let f = f();
        let top = f.post(&f.vega, "Nova", None, "hi", None);
        f.post(&f.lyra, "Nova", None, "and @Nova", Some(top));
        let other = f.post(&f.lyra, "Lyra", None, "@Nova", None);
        assert_eq!(f.notes(&f.nova).len(), 3);
        f.a.remove_wall_post(f.vega.account.id, "Nova", top, false)
            .expect("remove");
        assert_eq!(f.notes(&f.nova), vec![t("mention", "Nova", "Lyra")]);
        f.a.remove_wall_post(f.lyra.account.id, "Lyra", other, false)
            .expect("remove");
        assert!(f.notes(&f.nova).is_empty());
        assert_eq!(f.a.inbox(f.nova.account.id).expect("inbox").counts.notes, 0);
    }

    #[test]
    fn hidden_walls_give_no_notes_but_your_own_does() {
        let f = f();
        f.post(&f.vega, "Lyra", None, "hey @Nova", None);
        f.post(&f.vega, "Nova", None, "hi Nova", None);
        f.a.moderate_profile("Lyra", false, Some(true))
            .expect("hide Lyra");
        f.a.moderate_profile("Nova", false, Some(true))
            .expect("hide Nova");
        assert_eq!(f.notes(&f.nova), vec![t("wall", "Nova", "Vega")]);
        f.a.moderate_profile("Lyra", false, Some(false))
            .expect("show");
        assert_eq!(f.notes(&f.nova).len(), 2);
    }

    #[test]
    fn a_name_let_go_takes_its_notes_with_it() {
        let f = f();
        f.add_name(&f.nova, "Star");
        f.post(&f.vega, "Star", None, "hi Star", None);
        f.post(&f.lyra, "Lyra", None, "@Star hello", None);
        let top = f.post(&f.nova, "Lyra", Some("Star"), "from Star", None);
        f.post(&f.lyra, "Lyra", None, "thanks", Some(top));
        assert_eq!(f.notes(&f.nova).len(), 3);
        f.release(&f.nova, "Star");
        assert!(f.notes(&f.nova).is_empty());
    }

    #[test]
    fn a_note_from_a_name_let_go_shows_unlinked() {
        let f = f();
        f.add_name(&f.vega, "Kite");
        f.post(&f.vega, "Nova", Some("Kite"), "hi", None);
        let n = |f: &F| f.a.inbox(f.nova.account.id).expect("inbox").notes[0].actor_linked;
        assert!(n(&f));
        f.release(&f.vega, "Kite");
        assert!(!n(&f));
        // Still unlinked once another account takes the name.
        f.tick(crate::NAME_HOLD_DAYS * crate::DAY + 1);
        let lyra = f.a.sign_in("Lyra", "correct horse").expect("sign in again");
        f.add_name(&lyra, "Kite");
        assert!(!n(&f));
    }

    #[test]
    fn a_wall_whose_name_changed_hands_gives_no_notes() {
        let f = f();
        f.add_name(&f.vega, "Kite");
        f.post(&f.lyra, "Kite", None, "hey @Nova", None);
        assert_eq!(f.notes(&f.nova), vec![t("mention", "Nova", "Lyra")]);
        f.release(&f.vega, "Kite");
        assert!(f.notes(&f.nova).is_empty(), "the wall is never shown again");
        f.tick(crate::NAME_HOLD_DAYS * crate::DAY + 1);
        let lyra = f.a.sign_in("Lyra", "correct horse").expect("sign in again");
        f.add_name(&lyra, "Kite");
        assert!(f.notes(&f.nova).is_empty(), "nor under its new holder");
    }

    #[test]
    fn the_newest_message_rises_when_the_unread_count_does_not() {
        let f = f();
        let id = f.nova.account.id;
        let c = |f: &F| f.a.inbox_counts(id, None).expect("counts").0;
        assert_eq!((c(&f).messages, c(&f).latest_message), (0, 0));
        let one =
            f.a.send_message(f.vega.account.id, "Nova", None, "one")
                .expect("send");
        assert_eq!((c(&f).messages, c(&f).latest_message), (1, one.id));
        // Nova reads it as another comes: one unread still, but a newer message
        f.a.thread(
            id,
            ThreadBy::With {
                name: "Vega",
                as_name: None,
            },
            None,
        )
        .expect("read");
        f.tick(3);
        let two =
            f.a.send_message(f.vega.account.id, "Nova", None, "two")
                .expect("send");
        assert_eq!((c(&f).messages, c(&f).latest_message), (1, two.id));
        // Nova's own answer is not news
        f.a.send_message(id, "Vega", None, "hi").expect("send");
        assert_eq!(c(&f).latest_message, two.id);
        // and marking notes read leaves the messages as they were
        assert_eq!(
            f.a.mark_inbox_read(id, None).expect("read").latest_message,
            two.id
        );
    }

    #[test]
    fn marking_read_counts_and_never_moves_back() {
        let f = f();
        let a = f.post(&f.vega, "Nova", None, "one", None);
        let b = f.post(&f.vega, "Nova", None, "two", None);
        let id = f.nova.account.id;
        assert_eq!(
            f.a.inbox(id).expect("inbox").counts,
            Counts {
                notes: 2,
                messages: 0,
                latest: b,
                latest_message: 0,
            }
        );
        assert_eq!(f.a.mark_inbox_read(id, Some(a)).expect("read").notes, 1);
        let inbox = f.a.inbox(id).expect("inbox");
        assert_eq!(
            inbox.notes.iter().map(|n| n.read).collect::<Vec<_>>(),
            vec![false, true]
        );
        // An older point doesn't undo it; a point past the newest stops at the newest.
        assert_eq!(f.a.mark_inbox_read(id, Some(0)).expect("read").notes, 1);
        assert_eq!(
            f.a.mark_inbox_read(id, Some(b + 100)).expect("read").notes,
            0
        );
        let c = f.post(&f.vega, "Nova", None, "three", None);
        assert_eq!(f.a.inbox(id).expect("inbox").counts.notes, 1);
        assert_eq!(
            f.a.mark_inbox_read(id, None).expect("read"),
            Counts {
                notes: 0,
                messages: 0,
                latest: c,
                latest_message: 0,
            }
        );
    }

    #[test]
    fn counts_give_up_to_three_fresh_unread_notes_after_a_seen_one() {
        let f = f();
        let id = f.nova.account.id;
        let first = f.post(&f.vega, "Nova", None, "0", None);
        let later: Vec<i64> = (1..=4)
            .map(|i| f.post(&f.vega, "Nova", None, &i.to_string(), None))
            .collect();
        let (c, fresh) = f.a.inbox_counts(id, Some(first)).expect("counts");
        assert_eq!((c.notes, c.latest), (5, later[3]));
        assert_eq!(
            fresh.iter().map(|n| n.id).collect::<Vec<_>>(),
            vec![later[3], later[2], later[1]]
        );
        // Nothing fresh without a seen note, or when it is the newest; 0 is "nothing seen".
        assert!(f.a.inbox_counts(id, None).expect("counts").1.is_empty());
        assert_eq!(
            f.a.inbox_counts(id, Some(0))
                .expect("counts")
                .1
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            vec![later[3], later[2], later[1]]
        );
        assert!(
            f.a.inbox_counts(id, Some(later[3]))
                .expect("counts")
                .1
                .is_empty()
        );
        // Read ones aren't fresh.
        f.a.mark_inbox_read(id, Some(later[2])).expect("read");
        let fresh = f.a.inbox_counts(id, Some(first)).expect("counts").1;
        assert_eq!(
            fresh.iter().map(|n| n.id).collect::<Vec<_>>(),
            vec![later[3]]
        );
        // All read, and the newest removed: `latest` stays where the notes were read up to.
        f.a.mark_inbox_read(id, None).expect("read");
        f.a.remove_wall_post(f.vega.account.id, "Nova", later[3], false)
            .expect("remove");
        let (c, fresh) = f.a.inbox_counts(id, Some(later[3])).expect("counts");
        assert_eq!((c.notes, c.latest), (0, later[3]));
        assert!(fresh.is_empty());
    }

    #[test]
    fn notes_read_before_the_read_point_never_count_again() {
        let f = f();
        let id = f.nova.account.id;
        // One note of each kind, all read.
        let thread = f.post(&f.nova, "Lyra", None, "a thread", None);
        f.post(&f.vega, "Lyra", None, "reply", Some(thread));
        f.post(&f.vega, "Lyra", None, "hi @Nova", None);
        f.post(&f.vega, "Nova", None, "on the wall", None);
        assert_eq!(f.a.inbox_counts(id, None).expect("counts").0.notes, 3);
        f.a.mark_inbox_read(id, None).expect("read");
        let (c, _) = f.a.inbox_counts(id, None).expect("counts");
        assert_eq!(c.notes, 0);
        assert_eq!(
            f.a.inbox(id).expect("inbox").notes.len(),
            3,
            "still listed, read"
        );
    }

    #[test]
    fn the_unread_count_is_of_the_conversations_the_inbox_lists() {
        let f = f();
        let id = f.nova.account.id;
        let mut sent = 0;
        for i in 0..11 {
            let s =
                f.a.sign_up_without_email(&format!("Pilot{i}"), "correct horse")
                    .expect("sign up");
            for j in 0..crate::NAMES_PER_ACCOUNT {
                // the name it signed up with, then four more
                let name = if j == 0 {
                    format!("Pilot{i}")
                } else {
                    format!("Pilot{i}x{j}")
                };
                if j > 0 {
                    f.add_name(&s, &name);
                }
                f.tick(3);
                f.send(&s, "Nova", Some(&name), "hello").expect("send");
                sent += 1;
            }
        }
        assert!(sent > CONVERSATIONS_PAGE);
        let inbox = f.a.inbox(id).expect("inbox");
        assert_eq!(inbox.conversations.len() as i64, CONVERSATIONS_PAGE);
        let listed: i64 = inbox.conversations.iter().map(|c| c.unread).sum();
        assert_eq!(
            (inbox.counts.messages, listed),
            (CONVERSATIONS_PAGE, CONVERSATIONS_PAGE)
        );
        // Opening every conversation listed clears the count: no badge the page can't clear.
        for c in &inbox.conversations {
            f.a.thread(id, ThreadBy::Message(c.id), None)
                .expect("thread");
        }
        assert_eq!(f.a.inbox_counts(id, None).expect("counts").0.messages, 0);
    }

    #[test]
    fn the_newest_message_is_of_the_conversations_the_inbox_lists() {
        let f = f();
        let id = f.nova.account.id;
        let mut got = Vec::new();
        for i in 0..11 {
            let s =
                f.a.sign_up_without_email(&format!("Pilot{i}"), "correct horse")
                    .expect("sign up");
            for j in 0..crate::NAMES_PER_ACCOUNT {
                let name = if j == 0 {
                    format!("Pilot{i}")
                } else {
                    format!("Pilot{i}x{j}")
                };
                if j > 0 {
                    f.add_name(&s, &name);
                }
                f.tick(3);
                let m = f.send(&s, "Nova", Some(&name), "hello").expect("send");
                got.push((name, m.id));
            }
        }
        let newest = got.last().expect("sent").1;
        assert_eq!(
            f.a.inbox_counts(id, None).expect("counts").0.latest_message,
            newest
        );
        // Nova answers 50 others: the conversation with the newest message to Nova drops off the
        // list, and so does that message
        let n = got.len();
        for (name, _) in &got[n - 1 - CONVERSATIONS_PAGE as usize..n - 1] {
            f.tick(3);
            f.send(&f.nova, name, None, "hi").expect("answer");
        }
        let inbox = f.a.inbox(id).expect("inbox");
        assert!(inbox.conversations.iter().all(|c| c.with != got[n - 1].0));
        assert_eq!(inbox.counts.latest_message, got[n - 2].1);
        assert!(inbox.counts.latest_message < newest);
    }

    #[test]
    fn the_newest_message_falls_when_the_name_it_came_to_is_let_go() {
        let f = f();
        let id = f.nova.account.id;
        f.add_name(&f.nova, "Star");
        let to_nova = f.send(&f.vega, "Nova", None, "to Nova").expect("send");
        f.tick(3);
        let to_star = f.send(&f.vega, "Star", None, "to Star").expect("send");
        let c = |f: &F| f.a.inbox_counts(id, None).expect("counts").0;
        assert_eq!((c(&f).messages, c(&f).latest_message), (2, to_star.id));
        f.release(&f.nova, "Star");
        assert_eq!((c(&f).messages, c(&f).latest_message), (1, to_nova.id));
    }

    #[test]
    fn the_first_note_ever_pops_up() {
        let f = f();
        let id = f.lyra.account.id;
        let (c, fresh) = f.a.inbox_counts(id, None).expect("counts");
        assert_eq!((c.notes, c.latest), (0, 0));
        assert!(fresh.is_empty());
        let n = f.post(&f.vega, "Lyra", None, "welcome", None);
        let (c, fresh) = f.a.inbox_counts(id, Some(c.latest)).expect("counts");
        assert_eq!((c.notes, c.latest), (1, n));
        assert_eq!(fresh.iter().map(|n| n.id).collect::<Vec<_>>(), vec![n]);
    }

    #[test]
    fn notes_are_only_the_accounts_own() {
        let f = f();
        f.post(&f.vega, "Nova", None, "hi", None);
        assert!(f.notes(&f.lyra).is_empty());
        assert_eq!(f.a.inbox(f.lyra.account.id).expect("inbox").counts.notes, 0);
    }

    #[test]
    fn a_message_goes_from_a_name_to_a_name_and_both_see_the_conversation() {
        let f = f();
        let m = f
            .send(&f.nova, "vega", None, "  hello\r\nthere  ")
            .expect("send");
        assert_eq!(
            (m.from.as_str(), m.to.as_str(), m.text.as_str(), m.mine),
            ("Nova", "Vega", "hello\nthere", true)
        );
        let vega = f.a.inbox(f.vega.account.id).expect("inbox");
        assert_eq!(vega.counts.messages, 1);
        let c = &vega.conversations[0];
        assert_eq!(
            (
                c.with.as_str(),
                c.as_name.as_str(),
                c.linked,
                c.last.as_str(),
                c.from_me,
                c.unread
            ),
            ("Nova", "Vega", true, "hello\nthere", false, 1)
        );
        let th =
            f.a.thread(f.vega.account.id, ThreadBy::Message(c.id), None)
                .expect("thread");
        assert_eq!(
            (th.with.as_str(), th.as_name.as_str(), th.linked, th.more),
            ("Nova", "Vega", true, false)
        );
        assert_eq!(th.messages.len(), 1);
        assert!(!th.messages[0].mine);
        // Reading marks it read.
        let vega = f.a.inbox(f.vega.account.id).expect("inbox");
        assert_eq!((vega.counts.messages, vega.conversations[0].unread), (0, 0));
        let nova = f.a.inbox(f.nova.account.id).expect("inbox");
        assert_eq!(
            (
                nova.conversations[0].with.as_str(),
                nova.conversations[0].from_me
            ),
            ("Vega", true)
        );
    }

    #[test]
    fn each_of_an_accounts_names_has_its_own_conversations() {
        let f = f();
        f.add_name(&f.nova, "Star");
        let Err(Error::AsRequired(_)) = f.send(&f.nova, "Vega", None, "hi") else {
            panic!("two names need as");
        };
        f.send(&f.nova, "Vega", Some("star"), "from Star")
            .expect("send");
        f.tick(5);
        f.send(&f.nova, "Vega", Some("Nova"), "from Nova")
            .expect("send");
        let vega = f.a.inbox(f.vega.account.id).expect("inbox");
        assert_eq!(
            vega.conversations
                .iter()
                .map(|c| c.with.as_str())
                .collect::<Vec<_>>(),
            vec!["Nova", "Star"]
        );
        let th =
            f.a.thread(
                f.nova.account.id,
                ThreadBy::With {
                    name: "Vega",
                    as_name: Some("Star"),
                },
                None,
            )
            .expect("thread");
        assert_eq!(
            th.messages
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            vec!["from Star"]
        );
        let Err(Error::AsRequired(_)) = f.a.thread(
            f.nova.account.id,
            ThreadBy::With {
                name: "Vega",
                as_name: None,
            },
            None,
        ) else {
            panic!("two names need as to read");
        };
        let Err(Error::NotYourName) = f.send(&f.nova, "Vega", Some("Lyra"), "hi") else {
            panic!("as must be one of the account's names");
        };
    }

    #[test]
    fn nobody_else_can_open_a_conversation() {
        let f = f();
        let m = f.send(&f.nova, "Vega", None, "secret").expect("send");
        let Err(Error::NoSuchConversation) =
            f.a.thread(f.lyra.account.id, ThreadBy::Message(m.id), None)
        else {
            panic!("not Lyra's");
        };
        // Lyra's own conversation with Vega is empty.
        let th =
            f.a.thread(
                f.lyra.account.id,
                ThreadBy::With {
                    name: "Vega",
                    as_name: None,
                },
                None,
            )
            .expect("thread");
        assert!(th.messages.is_empty());
        assert!(
            f.a.inbox(f.lyra.account.id)
                .expect("inbox")
                .conversations
                .is_empty()
        );
    }

    #[test]
    fn messages_are_refused_to_yourself_nobody_and_hidden_profiles() {
        let f = f();
        f.add_name(&f.nova, "Star");
        assert_eq!(
            f.send(&f.nova, "Star", Some("Nova"), "hi").err(),
            Some(Error::OwnName)
        );
        assert_eq!(
            f.send(&f.nova, "Nobody", Some("Nova"), "hi").err(),
            Some(Error::NoSuchPilot)
        );
        f.a.moderate_profile("Vega", false, Some(true))
            .expect("hide");
        assert_eq!(
            f.send(&f.nova, "Vega", Some("Nova"), "hi").err(),
            Some(Error::NoSuchPilot)
        );
        assert_eq!(
            f.a.thread(
                f.nova.account.id,
                ThreadBy::With {
                    name: "Vega",
                    as_name: Some("Nova")
                },
                None
            )
            .err(),
            Some(Error::NoSuchPilot)
        );
        assert_eq!(
            f.a.thread(
                f.nova.account.id,
                ThreadBy::With {
                    name: "Star",
                    as_name: Some("Nova")
                },
                None
            )
            .err(),
            Some(Error::OwnName)
        );
        assert!(matches!(
            f.send(&f.nova, "Lyra", Some("Nova"), " \n "),
            Err(Error::InvalidMessage(_))
        ));
        let long = "x".repeat(MAX_MESSAGE + 1);
        assert!(matches!(
            f.send(&f.nova, "Lyra", Some("Nova"), &long),
            Err(Error::InvalidMessage(_))
        ));
        f.send(&f.nova, "Lyra", Some("Nova"), &"x".repeat(MAX_MESSAGE))
            .expect("the longest");
    }

    #[test]
    fn a_conversation_with_a_pilot_hidden_later_stays_readable() {
        let f = f();
        f.send(&f.nova, "Vega", None, "hi").expect("send");
        f.a.moderate_profile("Vega", false, Some(true))
            .expect("hide");
        let th =
            f.a.thread(
                f.nova.account.id,
                ThreadBy::With {
                    name: "Vega",
                    as_name: None,
                },
                None,
            )
            .expect("thread");
        assert_eq!(th.messages.len(), 1);
        // Unlinked while hidden: no profile link and nothing to write, in the list too.
        assert_eq!((th.with.as_str(), th.linked), ("Vega", false));
        let linked = |f: &F| f.a.inbox(f.nova.account.id).expect("inbox").conversations[0].linked;
        assert!(!linked(&f));
        f.a.moderate_profile("Vega", false, Some(false))
            .expect("show");
        assert!(linked(&f));
        let th =
            f.a.thread(
                f.nova.account.id,
                ThreadBy::Message(th.messages[0].id),
                None,
            )
            .expect("thread");
        assert!(th.linked);
    }

    #[test]
    fn a_hidden_name_sends_nothing() {
        let f = f();
        f.add_name(&f.nova, "Star");
        f.a.moderate_profile("Star", false, Some(true))
            .expect("hide");
        let Err(Error::InvalidMessage(why)) = f.send(&f.nova, "Vega", Some("Star"), "hi") else {
            panic!("hidden");
        };
        assert!(why.contains("Star") && !why.contains("Nova"), "{why}");
        f.send(&f.nova, "Vega", Some("Nova"), "hi")
            .expect("another name still sends");
    }

    #[test]
    fn a_message_mentioning_two_of_an_accounts_names_is_for_the_first_in_name_order() {
        let f = f();
        f.add_name(&f.nova, "Star");
        f.add_name(&f.nova, "Astra");
        f.post(&f.vega, "Vega", None, "@Star and @Nova and @Astra", None);
        assert_eq!(f.notes(&f.nova), vec![t("mention", "Astra", "Vega")]);
    }

    #[test]
    fn sending_is_slowed() {
        let f = f();
        f.send(&f.nova, "Vega", None, "1").expect("send");
        let Err(Error::MessageLimit(why)) = f.send(&f.nova, "Lyra", None, "2") else {
            panic!("the gap");
        };
        assert!(why.starts_with("Slow down"), "{why}");
        f.tick(MESSAGE_GAP_SECS);
        f.send(&f.nova, "Lyra", None, "2").expect("after the gap");
        // At most MESSAGES_PER_HOUR in an hour, to anyone (Vega and Lyra answer, so no one is
        // left waiting).
        for i in 2..MESSAGES_PER_HOUR {
            f.tick(MESSAGE_GAP_SECS);
            let to = if i % 2 == 0 { &f.vega } else { &f.lyra };
            f.send(to, "Nova", None, "answer").expect("answer");
            f.send(&f.nova, &to.account.names[0].name, None, "more")
                .expect("send");
        }
        f.tick(MESSAGE_GAP_SECS);
        let Err(Error::MessageLimit(why)) = f.send(&f.nova, "Vega", None, "one too many") else {
            panic!("the hour");
        };
        assert!(why.contains("in an hour"), "{why}");
        f.tick(3600);
        f.send(&f.nova, "Vega", None, "an hour on").expect("send");
    }

    #[test]
    fn a_name_takes_only_so_many_messages_before_it_answers() {
        let f = f();
        f.add_name(&f.nova, "Star");
        for _ in 0..MAX_UNANSWERED {
            f.tick(MESSAGE_GAP_SECS);
            f.send(&f.nova, "Vega", Some("Nova"), "hello?")
                .expect("send");
        }
        f.tick(MESSAGE_GAP_SECS);
        // From any of the account's names.
        let Err(Error::MessageLimit(why)) = f.send(&f.nova, "Vega", Some("Star"), "hello??") else {
            panic!("capped");
        };
        assert!(why.contains("Vega") && why.contains("no answer"), "{why}");
        // Others still take messages; Vega writing to someone else lifts nothing.
        f.send(&f.nova, "Lyra", Some("Nova"), "hi").expect("send");
        f.send(&f.vega, "Lyra", None, "hi Lyra").expect("to Lyra");
        f.tick(MESSAGE_GAP_SECS);
        let Err(Error::MessageLimit(why)) = f.send(&f.nova, "Vega", Some("Nova"), "hello???")
        else {
            panic!("still capped");
        };
        assert!(why.contains("no answer"), "{why}");
        // An answer, to any of the account's names, does.
        f.tick(MESSAGE_GAP_SECS);
        f.send(&f.vega, "Star", None, "yes?").expect("answer");
        f.tick(MESSAGE_GAP_SECS);
        f.send(&f.nova, "Vega", Some("Nova"), "at last")
            .expect("send");
    }

    #[test]
    fn the_cap_is_per_name_so_it_never_says_which_names_share_an_account() {
        let f = f();
        f.add_name(&f.vega, "Kite");
        for _ in 0..MAX_UNANSWERED {
            f.tick(MESSAGE_GAP_SECS);
            f.send(&f.nova, "Vega", None, "hello?").expect("send");
        }
        f.tick(MESSAGE_GAP_SECS);
        f.send(&f.nova, "Kite", None, "hi Kite")
            .expect("another name of the same account");
    }

    #[test]
    fn a_conversation_pages_oldest_first() {
        let f = f();
        let mut ids = Vec::new();
        for i in 0..(MESSAGES_PAGE + 3) {
            f.tick(MESSAGE_GAP_SECS);
            let (from, to) = if i % 2 == 0 {
                (&f.nova, "Vega")
            } else {
                (&f.vega, "Nova")
            };
            ids.push(f.send(from, to, None, &i.to_string()).expect("send").id);
        }
        let by = ThreadBy::With {
            name: "Vega",
            as_name: None,
        };
        let page = f.a.thread(f.nova.account.id, by, None).expect("thread");
        assert!(page.more);
        assert_eq!(page.messages.len() as i64, MESSAGES_PAGE);
        assert_eq!(page.messages.last().map(|m| m.id), ids.last().copied());
        assert_eq!(page.messages[0].id, ids[3]);
        let older =
            f.a.thread(f.nova.account.id, by, Some(ids[3]))
                .expect("older");
        assert!(!older.more);
        assert_eq!(
            older.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            ids[..3].to_vec()
        );
    }

    #[test]
    fn a_name_let_go_leaves_the_conversation_readable_and_unlinked() {
        let f = f();
        f.add_name(&f.vega, "Kite");
        let m = f.send(&f.nova, "Kite", None, "hi Kite").expect("send");
        f.release(&f.vega, "Kite");
        let c = &f.a.inbox(f.nova.account.id).expect("inbox").conversations[0];
        assert_eq!((c.with.as_str(), c.linked), ("Kite", false));
        for by in [
            ThreadBy::Message(m.id),
            ThreadBy::With {
                name: "Kite",
                as_name: None,
            },
        ] {
            let th = f.a.thread(f.nova.account.id, by, None).expect("thread");
            assert_eq!(
                (th.with.as_str(), th.linked, th.messages.len()),
                ("Kite", false, 1)
            );
        }
        // Nobody holds Kite, so it takes no messages; Vega no longer sees the conversation.
        assert_eq!(
            f.send(&f.nova, "Kite", None, "hello?").err(),
            Some(Error::NoSuchPilot)
        );
        assert!(
            f.a.inbox(f.vega.account.id)
                .expect("inbox")
                .conversations
                .is_empty()
        );
        assert_eq!(
            f.a.thread(f.vega.account.id, ThreadBy::Message(m.id), None)
                .err(),
            Some(Error::NoSuchConversation)
        );
    }

    #[test]
    fn a_name_that_changes_hands_starts_a_new_conversation() {
        let f = f();
        f.add_name(&f.vega, "Kite");
        let old = f.send(&f.nova, "Kite", None, "hi old Kite").expect("send");
        f.release(&f.vega, "Kite");
        // Past the hold, Lyra takes the name.
        f.tick(crate::NAME_HOLD_DAYS * crate::DAY + 1);
        let lyra = f.a.sign_in("Lyra", "correct horse").expect("sign in again");
        f.add_name(&lyra, "Kite");
        let th =
            f.a.thread(
                f.nova.account.id,
                ThreadBy::With {
                    name: "Kite",
                    as_name: None,
                },
                None,
            )
            .expect("thread");
        assert!(th.linked && th.messages.is_empty(), "{th:?}");
        assert!(
            f.a.inbox(f.lyra.account.id)
                .expect("inbox")
                .conversations
                .is_empty()
        );
        f.tick(MESSAGE_GAP_SECS);
        f.send(&f.nova, "Kite", None, "hi new Kite").expect("send");
        let lyra = f.a.inbox(f.lyra.account.id).expect("inbox");
        assert_eq!(lyra.conversations.len(), 1);
        assert_eq!(lyra.conversations[0].last, "hi new Kite");
        // Nova keeps both: the old one, unlinked, opens by its message.
        let nova = f.a.inbox(f.nova.account.id).expect("inbox");
        assert_eq!(
            nova.conversations
                .iter()
                .map(|c| c.linked)
                .collect::<Vec<_>>(),
            vec![true, false]
        );
        let th =
            f.a.thread(f.nova.account.id, ThreadBy::Message(old.id), None)
                .expect("old");
        assert_eq!(
            (th.linked, th.messages[0].text.as_str()),
            (false, "hi old Kite")
        );
    }

    #[test]
    fn a_conversation_of_a_name_you_let_go_is_gone() {
        let f = f();
        f.add_name(&f.nova, "Star");
        f.send(&f.vega, "Star", None, "hi Star").expect("send");
        assert_eq!(
            f.a.inbox(f.nova.account.id).expect("inbox").counts.messages,
            1
        );
        f.release(&f.nova, "Star");
        let nova = f.a.inbox(f.nova.account.id).expect("inbox");
        assert!(nova.conversations.is_empty());
        assert_eq!(nova.counts.messages, 0);
        f.tick(crate::NAME_HOLD_DAYS * crate::DAY + 1);
        let lyra = f.a.sign_in("Lyra", "correct horse").expect("sign in again");
        f.add_name(&lyra, "Star");
        for who in [&f.nova, &lyra] {
            let i = f.a.inbox(who.account.id).expect("inbox");
            assert!(
                i.conversations.is_empty() && i.counts.messages == 0,
                "{i:?}"
            );
        }
    }

    #[test]
    fn name_lookup_is_a_prefix_of_two_or_more_any_case_without_hidden_profiles() {
        let f = f();
        f.add_name(&f.nova, "Novice");
        f.add_name(&f.lyra, "No_way");
        assert!(f.a.search_names("N").expect("one letter").is_empty());
        assert!(
            f.a.search_names(" n ")
                .expect("one letter, trimmed")
                .is_empty()
        );
        assert_eq!(
            f.a.search_names("nO").expect("no"),
            vec!["No_way", "Nova", "Novice"]
        );
        assert_eq!(
            f.a.search_names("nov").expect("nov"),
            vec!["Nova", "Novice"]
        );
        // Only a prefix, and `_` and `%` are plain characters.
        assert!(f.a.search_names("ova").expect("inside").is_empty());
        assert_eq!(f.a.search_names("No_").expect("underscore"), vec!["No_way"]);
        assert!(f.a.search_names("N%").expect("percent").is_empty());
        for p in ["N\\", "No\\_", "\\\\", "n\\%", "No\\"] {
            assert!(f.a.search_names(p).expect("backslash").is_empty(), "{p}");
        }
        f.a.moderate_profile("Novice", false, Some(true))
            .expect("hide");
        assert_eq!(f.a.search_names("nov").expect("nov"), vec!["Nova"]);
        f.release(&f.lyra, "No_way");
        assert_eq!(f.a.search_names("no").expect("no"), vec!["Nova"]);
        assert!(
            f.a.search_names(&"n".repeat(rules::NAME_MAX + 1))
                .expect("long")
                .is_empty()
        );
    }

    #[test]
    fn name_lookup_offers_at_most_eight() {
        let f = f();
        for i in 0..12 {
            f.a.sign_up_without_email(&format!("Pilot{i:02}"), "correct horse")
                .expect("sign up");
        }
        let got = f.a.search_names("pi").expect("pi");
        assert_eq!(got.len() as i64, NAME_SUGGESTIONS);
        assert_eq!(got[0], "Pilot00");
    }
}
