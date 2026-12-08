//! The emails accounts send, and where they go.
//!
//! Account emails are short, plain text, and say what happened and what to do, in the site's
//! voice: no exclamation marks, no marketing. Links put their token after `#`, so it never
//! reaches a server log or a `Referer` header; the page at the link reads it and posts it to the
//! API.

use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::error::Error;

// The site's pages the emails link to (the Hub's account pages). They are top-level, not under
// `/account/`, because a hosting site may already serve other pages there.

/// The page that confirms an address; the link adds `#t=<token>`.
pub const CONFIRM_PATH: &str = "/sign-up/confirm/";
/// The page that sets a new password; the link adds `#t=<token>`.
pub const RESET_PATH: &str = "/sign-in/reset/";
/// The sign-in page.
pub const SIGN_IN_PATH: &str = "/sign-in/";
/// The page that asks for a reset link.
pub const FORGOT_PATH: &str = "/sign-in/forgot/";

/// One email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    /// Recipient address.
    pub to: String,
    /// Subject line.
    pub subject: String,
    /// Plain-text body.
    pub body: String,
}

/// Sends email. Implementations must not log the body: it holds single-use links.
pub trait Mailer: Send + Sync {
    /// Sends one email.
    fn send(&self, mail: Mail) -> Result<(), Error>;
}

/// Keeps every email in memory, for tests and local development.
#[derive(Debug, Default)]
pub struct MemoryMailer {
    sent: Mutex<Vec<Mail>>,
}

impl MemoryMailer {
    /// A mailer with nothing sent.
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything sent so far, oldest first.
    pub fn sent(&self) -> Vec<Mail> {
        self.sent.lock().expect("mailer lock").clone()
    }

    /// The token in the last link sent to `to` whose path is `path` (for example
    /// [`CONFIRM_PATH`]), if any.
    pub fn last_token(&self, to: &str, path: &str) -> Option<String> {
        let marker = format!("{path}#t=");
        self.sent()
            .iter()
            .rev()
            .filter(|m| m.to == to)
            .find_map(|m| {
                let start = m.body.find(&marker)? + marker.len();
                let rest = &m.body[start..];
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                Some(rest[..end].to_owned())
            })
    }
}

impl Mailer for MemoryMailer {
    fn send(&self, mail: Mail) -> Result<(), Error> {
        self.sent.lock().expect("mailer lock").push(mail);
        Ok(())
    }
}

/// Hands each email to another mailer on a background thread, so whoever asked for the email
/// never waits for it to go out.
///
/// This is what keeps "resend the link" and "forgot password" answering in the same time whether
/// or not the address has an account: without it, a registered address would answer only once
/// the mail program had taken the email. The queue holds up to `capacity` emails; when it is full,
/// further emails are dropped and logged (the person can ask again), never waited for.
pub struct QueuedMailer {
    tx: Mutex<Option<SyncSender<Mail>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl QueuedMailer {
    /// Starts the background thread, which sends through `inner`.
    pub fn new(inner: Arc<dyn Mailer>, capacity: usize) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Mail>(capacity);
        let worker = std::thread::Builder::new()
            .name("mail".into())
            .spawn(move || {
                for mail in rx {
                    // A failed send is logged; the person can ask for the link again. Neither
                    // the address nor the body is logged.
                    if let Err(e) = inner.send(mail) {
                        tracing::error!(target: "mail", "sending an account email failed: {e}");
                    }
                }
            })?;
        Ok(Self {
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(worker)),
        })
    }

    /// Stops taking emails, sends the ones queued, and waits for the thread to finish. Emails
    /// handed over afterwards are dropped and logged.
    pub fn close(&self) {
        drop(self.tx.lock().unwrap_or_else(|p| p.into_inner()).take());
        if let Some(w) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = w.join();
        }
    }
}

impl Drop for QueuedMailer {
    fn drop(&mut self) {
        self.close();
    }
}

impl Mailer for QueuedMailer {
    fn send(&self, mail: Mail) -> Result<(), Error> {
        let tx = self.tx.lock().unwrap_or_else(|p| p.into_inner());
        let Some(tx) = tx.as_ref() else {
            tracing::error!(target: "mail", "an account email was dropped: the mailer is closed");
            return Err(Error::Internal);
        };
        tx.try_send(mail).map_err(|e| {
            let why = match e {
                TrySendError::Full(_) => "the queue is full",
                TrySendError::Disconnected(_) => "the mail thread stopped",
            };
            tracing::error!(target: "mail", "an account email was dropped: {why}");
            Error::Internal
        })
    }
}

/// Builds the account emails for one public origin (for example `https://example.org`).
#[derive(Debug, Clone)]
pub struct Letters {
    origin: String,
}

impl Letters {
    /// Letters whose links point at `origin` (no trailing slash needed).
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.trim_end_matches('/').to_owned(),
        }
    }

    /// The link to confirm an address.
    pub fn verify(&self, to: &str, name: &str, token: &str, hours: i64) -> Mail {
        Mail {
            to: to.to_owned(),
            subject: "Confirm your email address".into(),
            body: format!(
                "You signed up for a SubSpace Foundation account with the pilot name {name}.\n\
                 \n\
                 Confirm this email address to finish:\n\
                 {origin}{CONFIRM_PATH}#t={token}\n\
                 \n\
                 The link works once and expires in {hours} hours. If you did not sign up, \
                 ignore this email; the account is removed if it is not confirmed.\n",
                origin = self.origin
            ),
        }
    }

    /// The link to set a new password.
    pub fn reset(&self, to: &str, token: &str, minutes: i64) -> Mail {
        Mail {
            to: to.to_owned(),
            subject: "Reset your password".into(),
            body: format!(
                "Someone asked to reset the password of the SubSpace Foundation account for \
                 this email address.\n\
                 \n\
                 Set a new password here:\n\
                 {origin}{RESET_PATH}#t={token}\n\
                 \n\
                 The link works once and expires in {minutes} minutes. Setting a new password \
                 signs the account out everywhere. If you did not ask, ignore this email; your \
                 password stays as it is.\n",
                origin = self.origin
            ),
        }
    }

    /// The link to confirm an address being added to an account made without one.
    pub fn add_email(&self, to: &str, name: &str, token: &str, hours: i64) -> Mail {
        Mail {
            to: to.to_owned(),
            subject: "Confirm your email address".into(),
            body: format!(
                "Someone asked to add this email address to the SubSpace Foundation account with \
                 the pilot name {name}, so its password can be reset if it is forgotten.\n\
                 \n\
                 Confirm this email address to add it:\n\
                 {origin}{CONFIRM_PATH}#t={token}\n\
                 \n\
                 The link works once and expires in {hours} hours. If you did not ask, ignore \
                 this email; the address is not added.\n",
                origin = self.origin
            ),
        }
    }

    /// Sent instead of adding an address to an account, when the address already has one.
    pub fn address_in_use(&self, to: &str) -> Mail {
        Mail {
            to: to.to_owned(),
            subject: "Your email address already has an account".into(),
            body: format!(
                "Someone tried to add this email address to a SubSpace Foundation account. It \
                 already belongs to an account, so nothing was changed.\n\
                 \n\
                 If it was you, sign in at {origin}{SIGN_IN_PATH}, or reset your password at \
                 {origin}{FORGOT_PATH}.\n\
                 \n\
                 If it was not you, you need do nothing.\n",
                origin = self.origin
            ),
        }
    }

    /// Sent instead of a sign-up, when the address already has an account. It tells the owner
    /// without telling the person who tried.
    pub fn already_registered(&self, to: &str) -> Mail {
        Mail {
            to: to.to_owned(),
            subject: "You already have an account".into(),
            body: format!(
                "Someone tried to sign up for SubSpace Foundation with this email address, \
                 which already has an account. No new account was made.\n\
                 \n\
                 If it was you, sign in at {origin}{SIGN_IN_PATH}, or reset your password at \
                 {origin}{FORGOT_PATH}.\n\
                 \n\
                 If it was not you, you need do nothing.\n",
                origin = self.origin
            ),
        }
    }
}
