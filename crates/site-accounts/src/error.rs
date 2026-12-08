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
    /// Storage or hashing failed; details are in the log, not here.
    Internal,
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
            Error::Internal => "internal",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidName(why) | Error::InvalidPassword(why) => f.write_str(why),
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
