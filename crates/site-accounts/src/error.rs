//! What can go wrong, in words a person can act on.

use std::fmt;

/// An account operation that did not happen, and why.
///
/// Each variant has a stable [`code`](Error::code) for programs and a plain
/// [`Display`](fmt::Display) message for people. Messages never say whether an email address has
/// an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The pilot name breaks a rule; the text says which.
    InvalidName(String),
    /// The email address does not look like one.
    InvalidEmail,
    /// The password breaks a rule; the text says which.
    InvalidPassword(String),
    /// Another account holds this pilot name (or held it recently).
    NameTaken,
    /// The account already has as many pilot names as it may.
    NameLimit,
    /// The account does not hold this pilot name.
    NotYourName,
    /// An account keeps at least one pilot name.
    LastName,
    /// The name, email or password did not match an account.
    WrongCredentials,
    /// The account's email address has not been confirmed yet.
    EmailNotVerified,
    /// The link is unknown, already used, or has expired.
    InvalidToken,
    /// No valid session.
    NotSignedIn,
    /// The account already has an email address (changing it is not offered).
    EmailSet,
    /// An upload would go over one of the account's upload limits.
    UploadLimit(UploadLimit),
    /// The account has no upload of that name.
    NoSuchUpload,
    /// An Armory item is not one the site keeps; the text says what is wrong with it.
    InvalidItem(String),
    /// The account keeps as many items of this kind as it may.
    ArmoryFull,
    /// The account keeps no item with that id.
    NoSuchItem,
    /// The account has no Armory set with that id.
    NoSuchSet,
    /// No shared item has that id, or it is not in the listing (taken down, or under review).
    NotShared,
    /// The account shared that item itself.
    OwnItem,
    /// The account already keeps a copy of that shared item.
    AlreadyKept,
    /// Staff took that shared item down.
    TakenDown,
    /// The account has shared as often today as an account may.
    ShareDaily,
    /// The account shares as many items as an account may.
    SharedFull,
    /// The item was made by a provider whose terms do not allow sharing its output (named).
    ProviderTerms(String),
    /// The account already has an open report on that item.
    AlreadyReported,
    /// A report or takedown reason breaks a rule; the text says which.
    InvalidReport(String),
    /// No open report has that id.
    NoSuchReport,
    /// A card or milestone of the features board breaks a rule; the text says which.
    InvalidCard(String),
    /// No card of the features board is that one (gone, merged or removed); the text says which.
    NoSuchCard(String),
    /// The card shipped: votes on it are closed.
    VotingClosed,
    /// Only the card's author (while it is under review) or staff may change it; the text says
    /// which.
    NotCardAuthor(String),
    /// Only the site's staff may do that on the features board.
    StaffOnly,
    /// The account has suggested as often as it may for now; the text says until when.
    SuggestLimit(String),
    /// No pilot profile is there to show: nobody holds that name, or its profile is hidden.
    NoSuchPilot,
    /// A profile save breaks a rule; the text says which.
    InvalidProfile(String),
    /// A wall message breaks a rule; the text says which.
    InvalidPost(String),
    /// That wall message is gone (removed, or never on this wall).
    NoSuchPost,
    /// Only a wall message's author, the wall's owner or the site's staff may remove it.
    NotPostRemover,
    /// The account has left as many wall messages as it may for now; the text says so.
    WallLimit(String),
    /// That pilot name is one of the account's own: it can't be its friend.
    OwnName,
    /// The two pilot names are not friends, and neither has asked the other.
    NotFriends,
    /// A friendship would go over the most friends an account may have; the text says so.
    FriendLimit(String),
    /// The account has as many requests waiting for an answer as it may; the text says so.
    RequestLimit(String),
    /// The pilot asked more than one of the account's names: accepting needs `as`; the text says
    /// so.
    AsRequired(String),
    /// A direct message breaks a rule; the text says which.
    InvalidMessage(String),
    /// The account has sent as many direct messages as it may for now; the text says so.
    MessageLimit(String),
    /// That conversation is not one of the account's (or no longer: it let its name go).
    NoSuchConversation,
    /// Storage or hashing failed; details are in the log, not here.
    Internal,
}

/// Which upload limit an upload would go over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadLimit {
    /// Uploads in a day.
    PerDay,
    /// The bytes all of the account's uploads hold.
    Storage,
    /// The bytes all accounts' uploads hold, or the disk they are on.
    Site,
}

impl UploadLimit {
    /// The limit's name, as the API's `error.limit`.
    pub fn name(self) -> &'static str {
        match self {
            UploadLimit::PerDay => "per_day",
            UploadLimit::Storage => "storage",
            UploadLimit::Site => "site",
        }
    }
}

impl Error {
    /// A short, stable identifier for programs (the HTTP API's `error.code`).
    pub fn code(&self) -> &'static str {
        match self {
            Error::InvalidName(_) => "invalid_name",
            Error::InvalidEmail => "invalid_email",
            Error::InvalidPassword(_) => "invalid_password",
            Error::NameTaken => "name_taken",
            Error::NameLimit => "name_limit",
            Error::NotYourName => "not_your_name",
            Error::LastName => "last_name",
            Error::WrongCredentials => "wrong_credentials",
            Error::EmailNotVerified => "email_not_verified",
            Error::InvalidToken => "invalid_token",
            Error::NotSignedIn => "not_signed_in",
            Error::EmailSet => "email_set",
            Error::UploadLimit(_) => "limit_reached",
            Error::NoSuchUpload => "no_such_upload",
            Error::InvalidItem(_) => "invalid_item",
            Error::ArmoryFull => "armory_full",
            Error::NoSuchItem => "no_such_item",
            Error::NoSuchSet => "no_such_set",
            Error::NotShared => "not_shared",
            Error::OwnItem => "own_item",
            Error::AlreadyKept => "already_kept",
            Error::TakenDown => "taken_down",
            Error::ShareDaily => "share_limit",
            Error::SharedFull => "shared_full",
            Error::ProviderTerms(_) => "provider_terms",
            Error::AlreadyReported => "already_reported",
            Error::InvalidReport(_) => "invalid_report",
            Error::NoSuchReport => "no_such_report",
            Error::InvalidCard(_) => "invalid_card",
            Error::NoSuchCard(_) => "no_such_card",
            Error::VotingClosed => "voting_closed",
            Error::NotCardAuthor(_) => "not_yours",
            Error::StaffOnly => "staff_only",
            Error::SuggestLimit(_) => "suggest_limit",
            Error::NoSuchPilot => "no_such_pilot",
            Error::InvalidProfile(_) => "invalid_profile",
            Error::InvalidPost(_) => "invalid_post",
            Error::NoSuchPost => "no_such_post",
            Error::NotPostRemover => "not_yours",
            Error::WallLimit(_) => "wall_limit",
            Error::OwnName => "own_name",
            Error::NotFriends => "not_friends",
            Error::FriendLimit(_) => "friend_limit",
            Error::RequestLimit(_) => "request_limit",
            Error::AsRequired(_) => "as_required",
            Error::InvalidMessage(_) => "invalid_message",
            Error::MessageLimit(_) => "message_limit",
            Error::NoSuchConversation => "no_such_conversation",
            Error::Internal => "internal",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidName(why)
            | Error::InvalidPassword(why)
            | Error::InvalidItem(why)
            | Error::InvalidReport(why)
            | Error::InvalidCard(why)
            | Error::NoSuchCard(why)
            | Error::NotCardAuthor(why)
            | Error::SuggestLimit(why)
            | Error::InvalidProfile(why)
            | Error::InvalidPost(why)
            | Error::WallLimit(why)
            | Error::FriendLimit(why)
            | Error::RequestLimit(why)
            | Error::AsRequired(why)
            | Error::InvalidMessage(why)
            | Error::MessageLimit(why) => f.write_str(why),
            Error::NoSuchConversation => f.write_str("That conversation is gone."),
            Error::OwnName => f.write_str("That is one of your own pilot names."),
            Error::NotFriends => f.write_str("You are not friends, and neither of you has asked."),
            Error::NoSuchPilot => f.write_str("No pilot by that name."),
            Error::NoSuchPost => f.write_str("That message is gone."),
            Error::NotPostRemover => f.write_str(
                "Only the message's author, the wall's owner or the site's staff can remove it.",
            ),
            Error::InvalidEmail => f.write_str("That does not look like an email address."),
            Error::NameTaken => f.write_str("That pilot name is taken."),
            Error::NameLimit => write!(
                f,
                "An account holds at most {} pilot names.",
                crate::NAMES_PER_ACCOUNT
            ),
            Error::NotYourName => f.write_str("This account does not hold that pilot name."),
            Error::LastName => f.write_str("An account keeps at least one pilot name."),
            Error::WrongCredentials => f.write_str("The name or password is not right."),
            Error::EmailNotVerified => f.write_str(
                "Confirm your email address first. The link is in the email we sent when you \
                 signed up; you can ask for a new one.",
            ),
            Error::InvalidToken => {
                f.write_str("This link has expired or has already been used. Ask for a new one.")
            }
            Error::NotSignedIn => f.write_str("Sign in first."),
            Error::EmailSet => f.write_str("This account already has an email address."),
            Error::UploadLimit(UploadLimit::PerDay) => f.write_str(
                "You have uploaded as many files today as an account may. Try again tomorrow.",
            ),
            Error::UploadLimit(UploadLimit::Storage) => f.write_str(
                "Your uploads already use all the room an account has. Remove one you no longer \
                 need, or wait for old ones to expire.",
            ),
            Error::UploadLimit(UploadLimit::Site) => {
                f.write_str("The site has no room for more uploads just now. Try again later.")
            }
            Error::NoSuchUpload => f.write_str("You have no upload of that name."),
            Error::ArmoryFull => write!(
                f,
                "Your Armory holds {} game modes, as many as an account keeps. Remove one you no \
                 longer need first.",
                crate::armory::MODES_PER_ACCOUNT
            ),
            Error::NoSuchItem => f.write_str("Your Armory has nothing with that id."),
            Error::NoSuchSet => f.write_str("You have no set with that id."),
            Error::NotShared => f.write_str("Nothing with that id is shared in the Foundry."),
            Error::OwnItem => f.write_str("That is one you shared yourself."),
            Error::AlreadyKept => f.write_str("You already keep a copy of that in your Armory."),
            Error::TakenDown => {
                f.write_str("Staff took that down from the Foundry, so it cannot be shared again.")
            }
            Error::ShareDaily => write!(
                f,
                "You have shared {} times today, as often as an account may. Try again tomorrow.",
                crate::foundry::SHARES_PER_DAY
            ),
            Error::SharedFull => write!(
                f,
                "You share {} items, as many as an account may. Stop sharing one first.",
                crate::foundry::SHARED_PER_ACCOUNT
            ),
            Error::ProviderTerms(p) => write!(
                f,
                "This was made with {p}, whose terms do not allow sharing what it makes. It can \
                 stay in your Armory."
            ),
            Error::AlreadyReported => {
                f.write_str("You have reported that already. Staff will look at it.")
            }
            Error::NoSuchReport => f.write_str("No open report has that id."),
            Error::VotingClosed => f.write_str("Voting is closed: it shipped."),
            Error::StaffOnly => f.write_str("Only the site's staff can do that."),
            Error::Internal => f.write_str("Something went wrong on our side. Try again shortly."),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        tracing::error!(target: "accounts", "storage: {e}");
        Error::Internal
    }
}
