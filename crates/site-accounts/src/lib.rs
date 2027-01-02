//! Foundation accounts.
//!
//! A Foundation account is a person: one email address, one password, and one or more **pilot
//! names**. Any of its pilot names, with the account's password, is a game login on zones that use
//! the central biller (see `docs/design/central-biller.md`), so the rules in [`rules`] are the
//! game's rules.
//!
//! The flows:
//! - **Sign up** with a pilot name, an email address and a password. The name is reserved at once;
//!   the account can sign in only once the address is confirmed. An account never confirmed is
//!   removed after [`UNVERIFIED_DAYS`] days, which frees its name.
//! - **Confirm** the address with the single-use link emailed at sign-up (valid
//!   [`VERIFY_HOURS`] hours). Confirming signs the account in.
//! - **Sign in** with any pilot name, or the email address, and the password.
//! - **Forgot password**, by pilot name or email address: a single-use link, sent to the
//!   account's address (valid [`RESET_MINUTES`] minutes). Setting a new
//!   password signs the account out everywhere, confirms the address, and signs in.
//! - **Pilot names**: a confirmed account holds up to [`NAMES_PER_ACCOUNT`]. A released name stays
//!   held for [`NAME_HOLD_DAYS`] days, during which only its old account may take it back, so
//!   nobody can pick it up at once and pass as its old holder.
//!
//! - **Armory**: the game modes an account keeps for itself on the site ([`armory`]). Nothing in
//!   it is public.
//! - **Foundry**: what accounts share from their Armory for everyone, with copies, reports and
//!   staff takedowns ([`foundry`]).
//! - **Profiles**: each pilot name's public profile and its wall, with staff moderation
//!   ([`profiles`]).
//!
//! Nothing here says whether an email address has an account: sign-up, "resend the link" and
//! "forgot password" answer the same way either way, and send the address's owner an email
//! instead. Pilot names are public, so "that name is taken" is said plainly.
//!
//! [`Accounts`] is synchronous and holds the database behind a mutex. Password hashing (tens of
//! milliseconds) happens outside the lock. Callers on an async runtime run these calls on a
//! blocking thread.
//!
//! The mailer given to [`Accounts`] must not make the caller wait for delivery, or a registered
//! address would answer more slowly than an unknown one. In production it is a [`QueuedMailer`]
//! in front of the real one.

pub mod armory;
pub mod armory_sets;
pub mod board;
pub mod error;
pub mod foundry;
pub mod friends;
pub mod guest_names;
pub mod inbox;
pub mod mail;
pub mod profiles;
pub mod rules;
pub mod secret;
pub mod store;

use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub use error::{Error, UploadLimit};
pub use mail::{Letters, Mail, Mailer, MemoryMailer, QueuedMailer};
use store::{NameHolder, Purpose, Store};
pub use store::{PilotName, Upload};

/// How many pilot names an account may hold at once.
pub const NAMES_PER_ACCOUNT: usize = 5;
/// How long an email-confirmation link works.
pub const VERIFY_HOURS: i64 = 48;
/// How long a password-reset link works.
pub const RESET_MINUTES: i64 = 60;
/// How long a session lasts.
pub const SESSION_DAYS: i64 = 30;
/// How long an account may stay unconfirmed before it is removed.
pub const UNVERIFIED_DAYS: i64 = 7;
/// How long a released pilot name stays held for its old account.
pub const NAME_HOLD_DAYS: i64 = 30;
/// How long a game pass works, in seconds.
pub const GAME_PASS_SECONDS: i64 = 60;

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// The time, in Unix seconds. Tests use [`ManualClock`].
pub trait Clock: Send + Sync {
    /// Now.
    fn now(&self) -> i64;
}

/// The system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    }
}

/// A clock that moves only when told to.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    /// A clock showing `t`.
    pub fn at(t: i64) -> Self {
        Self(AtomicI64::new(t))
    }

    /// Moves the clock on by `secs`.
    pub fn advance(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// An account as its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Account {
    /// Account id.
    pub id: i64,
    /// Email address; `null` for an account made without one (no password recovery).
    pub email: Option<String>,
    /// Whether the address is confirmed.
    pub email_verified: bool,
    /// Pilot names held, oldest first.
    pub names: Vec<PilotName>,
    /// When the account was made (Unix seconds).
    pub created_at: i64,
}

/// A new session: the token to put in the cookie, and whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// The session token. Shown once; only its hash is stored.
    pub token: String,
    /// When it stops working (Unix seconds).
    pub expires_at: i64,
    /// The account signed in.
    pub account: Account,
}

/// A game pass: a single-use password for one pilot name, for a client that signed in on the site
/// (the browser client) to log in to a zone on the central biller with.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GamePass {
    /// The pilot name it is for, as the account holds it.
    pub name: String,
    /// The pass: 22 characters, typed into the login packet as the password. Shown once.
    pub pass: String,
    /// When it stops working (Unix seconds).
    pub expires_at: i64,
}

/// The account service.
pub struct Accounts {
    store: Mutex<Store>,
    clock: Arc<dyn Clock>,
    mailer: Arc<dyn Mailer>,
    letters: Letters,
    /// Providers whose output the Foundry does not share ([`Accounts::set_share_blocked`]).
    share_blocked: Mutex<Vec<String>>,
}

impl Accounts {
    /// Opens the database at `path`. Links in emails point at `origin`.
    pub fn open(
        path: &Path,
        origin: &str,
        clock: Arc<dyn Clock>,
        mailer: Arc<dyn Mailer>,
    ) -> Result<Self, Error> {
        Ok(Self::with_store(Store::open(path)?, origin, clock, mailer))
    }

    /// An in-memory database, for tests and local development.
    pub fn in_memory(
        origin: &str,
        clock: Arc<dyn Clock>,
        mailer: Arc<dyn Mailer>,
    ) -> Result<Self, Error> {
        Ok(Self::with_store(Store::in_memory()?, origin, clock, mailer))
    }

    fn with_store(
        store: Store,
        origin: &str,
        clock: Arc<dyn Clock>,
        mailer: Arc<dyn Mailer>,
    ) -> Self {
        Self {
            store: Mutex::new(store),
            clock,
            mailer,
            letters: Letters::new(origin),
            share_blocked: Mutex::new(Vec::new()),
        }
    }

    /// The providers (a [`armory::Credit`]'s `provider`) whose output may not be shared in the
    /// Foundry, because their terms do not allow it: sharing such a file is refused with
    /// [`Error::ProviderTerms`]. Empty by default. It still may be kept in the Armory.
    pub fn set_share_blocked(&self, providers: Vec<String>) {
        *self.share_blocked.lock().unwrap_or_else(|p| p.into_inner()) = providers;
    }

    fn share_blocked(&self, provider: &str) -> bool {
        self.share_blocked
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|b| b == provider)
    }

    fn db(&self) -> MutexGuard<'_, Store> {
        // A panic while holding the lock leaves SQLite consistent (the transaction rolls back),
        // so a poisoned lock is safe to keep using.
        self.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn send(&self, mail: Mail) {
        // A failed send is logged; the person can ask for the link again. The address is not
        // logged, and the body never is.
        if let Err(e) = self.mailer.send(mail) {
            tracing::error!(target: "accounts", "sending an account email failed: {e}");
        }
    }

    /// Signs up. On success the pilot name is reserved and a confirmation link is on its way;
    /// if the address already has an account, nothing is made and its owner is told by email
    /// instead. The caller cannot tell the two apart, on purpose.
    pub fn sign_up(&self, name: &str, email: &str, password: &str) -> Result<(), Error> {
        let name = rules::pilot_name(name)?;
        let email = rules::email(email)?;
        rules::password(password, &[&name])?;
        let hash = secret::hash_password(password)?;
        let (token, token_hash) = secret::new_token()?;
        let now = self.clock.now();
        let (name_key, email_key) = (rules::name_key(&name), rules::email_key(&email));

        let mut db = self.db();
        let tx = db.tx()?;
        tx.tidy(now, now - UNVERIFIED_DAYS * DAY, now - NAME_HOLD_DAYS * DAY)?;
        if tx.name_holder(&name_key)? != NameHolder::Free {
            return Err(Error::NameTaken);
        }
        if tx.account_by_email_key(&email_key)?.is_some() {
            drop(tx);
            drop(db);
            self.send(self.letters.already_registered(&email));
            return Ok(());
        }
        let id = tx.insert_account(Some(&email), Some(&email_key), &hash, now)?;
        tx.put_name(id, &name, &name_key, now)?;
        tx.insert_token(
            &token_hash,
            Purpose::Verify,
            id,
            &email_key,
            now,
            now + VERIFY_HOURS * HOUR,
        )?;
        tx.commit()?;
        drop(db);
        self.send(self.letters.verify(&email, &name, &token, VERIFY_HOURS));
        Ok(())
    }

    /// Signs up without an email address: the account is active at once and signed in, and has
    /// no password recovery until an address is added ([`Accounts::add_email`]). Only the pilot
    /// name can be taken, and names are public, so nothing here says anything about an address.
    pub fn sign_up_without_email(&self, name: &str, password: &str) -> Result<Session, Error> {
        let name = rules::pilot_name(name)?;
        rules::password(password, &[&name])?;
        let hash = secret::hash_password(password)?;
        let now = self.clock.now();
        let name_key = rules::name_key(&name);

        let mut db = self.db();
        let tx = db.tx()?;
        tx.tidy(now, now - UNVERIFIED_DAYS * DAY, now - NAME_HOLD_DAYS * DAY)?;
        if tx.name_holder(&name_key)? != NameHolder::Free {
            return Err(Error::NameTaken);
        }
        let id = tx.insert_account(None, None, &hash, now)?;
        tx.put_name(id, &name, &name_key, now)?;
        let session = new_session(&tx, id, now)?;
        tx.commit()?;
        Ok(session)
    }

    /// Adds an email address to a signed-in account that has none, for password recovery. A
    /// confirmation link goes to the address; following it ([`Accounts::verify_email`]) puts the
    /// address on the account. If the address already belongs to an account, nothing changes and
    /// its owner is told by email instead; the caller cannot tell the two apart.
    pub fn add_email(&self, session_token: &str, email: &str, current: &str) -> Result<(), Error> {
        let email = rules::email(email)?;
        let email_key = rules::email_key(&email);
        let (token, token_hash) = secret::new_token()?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let id = tx
            .session_account(&secret::token_hash(session_token), now)?
            .ok_or(Error::NotSignedIn)?;
        let row = tx.account(id)?.ok_or(Error::NotSignedIn)?;
        if secret::check_password(&row.password_hash, current) == secret::Check::Wrong {
            return Err(Error::WrongCredentials);
        }
        if row.email.is_some() {
            return Err(Error::EmailSet);
        }
        if tx.account_by_email_key(&email_key)?.is_some() {
            drop(tx);
            drop(db);
            self.send(self.letters.address_in_use(&email));
            return Ok(());
        }
        let name = tx
            .names(id)?
            .into_iter()
            .next()
            .map(|n| n.name)
            .unwrap_or_default();
        tx.set_pending_email(id, &email, &email_key)?;
        tx.delete_tokens(id, Purpose::Verify)?;
        tx.insert_token(
            &token_hash,
            Purpose::Verify,
            id,
            &email_key,
            now,
            now + VERIFY_HOURS * HOUR,
        )?;
        tx.commit()?;
        drop(db);
        self.send(self.letters.add_email(&email, &name, &token, VERIFY_HOURS));
        Ok(())
    }

    /// Sends a new confirmation link if the address has an account that is not confirmed yet.
    /// Answers the same whether or not it does.
    pub fn resend_verification(&self, email: &str) -> Result<(), Error> {
        let email = rules::email(email)?;
        let email_key = rules::email_key(&email);
        let (token, token_hash) = secret::new_token()?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let Some(acct) = tx.account_by_email_key(&email_key)? else {
            return Ok(());
        };
        let Some(acct_email) = acct
            .email
            .clone()
            .filter(|_| acct.email_verified_at.is_none())
        else {
            return Ok(());
        };
        let name = tx
            .names(acct.id)?
            .into_iter()
            .next()
            .map(|n| n.name)
            .unwrap_or_default();
        tx.insert_token(
            &token_hash,
            Purpose::Verify,
            acct.id,
            &email_key,
            now,
            now + VERIFY_HOURS * HOUR,
        )?;
        tx.commit()?;
        drop(db);
        self.send(
            self.letters
                .verify(&acct_email, &name, &token, VERIFY_HOURS),
        );
        Ok(())
    }

    /// Confirms an address with the token from its link, and signs in.
    pub fn verify_email(&self, token: &str) -> Result<Session, Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let Some(id) = tx.take_token(&secret::token_hash(token), Purpose::Verify, now)? else {
            tx.commit()?; // a used or expired token is deleted either way
            return Err(Error::InvalidToken);
        };
        if !tx.mark_verified(id, now)? {
            // The address being added went to another account meanwhile.
            tx.delete_tokens(id, Purpose::Verify)?;
            tx.commit()?;
            return Err(Error::InvalidToken);
        }
        tx.delete_tokens(id, Purpose::Verify)?;
        let session = new_session(&tx, id, now)?;
        tx.commit()?;
        Ok(session)
    }

    /// Signs in with a pilot name or the email address, and the password.
    pub fn sign_in(&self, login: &str, password: &str) -> Result<Session, Error> {
        let acct = {
            let mut db = self.db();
            let tx = db.tx()?;
            account_for_login(&tx, login)?
        };
        let Some(acct) = acct else {
            secret::check_nothing(password);
            return Err(Error::WrongCredentials);
        };
        let secret::Check::Right { rehash } = secret::check_password(&acct.password_hash, password)
        else {
            return Err(Error::WrongCredentials);
        };
        if !acct.active() {
            return Err(Error::EmailNotVerified);
        }
        let new_hash = if rehash {
            secret::hash_password(password).ok()
        } else {
            None
        };
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        if let Some(h) = new_hash {
            tx.upgrade_password_hash(acct.id, &acct.password_hash, &h)?;
        }
        let session = new_session(&tx, acct.id, now)?;
        tx.commit()?;
        Ok(session)
    }

    /// The id of the account a login (any of its pilot names, or its email address) belongs to,
    /// whether or not it is confirmed. Rate limits use it, so that every login of one account
    /// counts against the same bucket.
    pub fn account_id_for_login(&self, login: &str) -> Result<Option<i64>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        Ok(account_for_login(&tx, login)?.map(|a| a.id))
    }

    /// The account a session token belongs to.
    pub fn account_for_session(&self, token: &str) -> Result<Account, Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let id = tx
            .session_account(&secret::token_hash(token), now)?
            .ok_or(Error::NotSignedIn)?;
        account(&tx, id)
    }

    /// Ends a session. Ending one that does not exist is not an error.
    pub fn sign_out(&self, token: &str) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        tx.delete_session(&secret::token_hash(token))?;
        tx.commit()
    }

    /// Sends a password-reset link if the address has an account. Answers the same whether or
    /// not it does.
    pub fn forgot_password(&self, email: &str) -> Result<(), Error> {
        let email = rules::email(email)?;
        self.send_reset(|tx| tx.account_by_email_key(&rules::email_key(&email)))
    }

    /// Sends a password-reset link to the account a login belongs to: a pilot name, or an email
    /// address if it holds an `@`. The link goes to the account's own address, never to anything
    /// the caller typed. Answers the same whether or not an account holds the login.
    ///
    /// A pilot name is only checked for length (an answer that depends on the name's characters
    /// says nothing about any account); any name of the right length is looked up as it is.
    pub fn forgot_password_for_login(&self, login: &str) -> Result<(), Error> {
        let login = login.trim();
        if login.contains('@') {
            return self.forgot_password(login);
        }
        let key = rules::forgot_login_key(login)?;
        self.send_reset(|tx| tx.account_by_name_key(&key))
    }

    /// Issues a reset link to the account `find` returns, if any, and mails it to the account's
    /// address.
    fn send_reset(
        &self,
        find: impl FnOnce(&store::Tx<'_>) -> Result<Option<store::AccountRow>, Error>,
    ) -> Result<(), Error> {
        let (token, token_hash) = secret::new_token()?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        // An account without an address has no recovery: the same answer, and nothing sent.
        let Some((acct, email)) = find(&tx)?.and_then(|a| a.email.clone().map(|e| (a, e))) else {
            return Ok(());
        };
        tx.insert_token(
            &token_hash,
            Purpose::Reset,
            acct.id,
            &rules::email_key(&email),
            now,
            now + RESET_MINUTES * 60,
        )?;
        tx.commit()?;
        drop(db);
        self.send(self.letters.reset(&email, &token, RESET_MINUTES));
        Ok(())
    }

    /// Sets a new password with the token from a reset link. Ends every session and every other
    /// reset link, confirms the address (the link proved it), and signs in.
    pub fn reset_password(&self, token: &str, password: &str) -> Result<Session, Error> {
        let token_hash = secret::token_hash(token);
        let now = self.clock.now();
        // Check the token and the new password before the slow hash, without using the token up
        // on a password that breaks the rules.
        let names: Vec<String> = {
            let mut db = self.db();
            let tx = db.tx()?;
            let id = tx
                .peek_token(&token_hash, Purpose::Reset, now)?
                .ok_or(Error::InvalidToken)?;
            tx.names(id)?.into_iter().map(|n| n.name).collect()
        };
        rules::password(
            password,
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
        )?;
        let hash = secret::hash_password(password)?;
        let mut db = self.db();
        let tx = db.tx()?;
        let id = tx
            .take_token(&token_hash, Purpose::Reset, now)?
            .ok_or(Error::InvalidToken)?;
        tx.set_password_hash(id, &hash, now)?;
        tx.delete_tokens(id, Purpose::Reset)?;
        tx.delete_sessions(id, None)?;
        tx.mark_verified(id, now)?;
        let session = new_session(&tx, id, now)?;
        tx.commit()?;
        Ok(session)
    }

    /// Changes the password of a signed-in account, given the current one. Every other session
    /// of the account ends; `session_token` stays signed in.
    pub fn change_password(
        &self,
        session_token: &str,
        current: &str,
        new: &str,
    ) -> Result<(), Error> {
        let session_hash = secret::token_hash(session_token);
        let acct = self.account_for_session(session_token)?;
        let stored = {
            let mut db = self.db();
            let tx = db.tx()?;
            tx.account(acct.id)?
                .ok_or(Error::NotSignedIn)?
                .password_hash
        };
        if secret::check_password(&stored, current) == secret::Check::Wrong {
            return Err(Error::WrongCredentials);
        }
        let names: Vec<&str> = acct.names.iter().map(|n| n.name.as_str()).collect();
        rules::password(new, &names)?;
        let hash = secret::hash_password(new)?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        tx.set_password_hash(acct.id, &hash, now)?;
        tx.delete_sessions(acct.id, Some(&session_hash))?;
        tx.delete_tokens(acct.id, Purpose::Reset)?;
        tx.commit()
    }

    /// Adds a pilot name to a signed-in, confirmed account.
    pub fn add_name(&self, session_token: &str, name: &str) -> Result<Account, Error> {
        let name = rules::pilot_name(name)?;
        let name_key = rules::name_key(&name);
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let id = tx
            .session_account(&secret::token_hash(session_token), now)?
            .ok_or(Error::NotSignedIn)?;
        let held = tx.names(id)?;
        if held.iter().any(|n| rules::name_key(&n.name) == name_key) {
            return account(&tx, id); // already this account's: nothing to do
        }
        if held.len() >= NAMES_PER_ACCOUNT {
            return Err(Error::NameLimit);
        }
        match tx.name_holder(&name_key)? {
            NameHolder::Free => {}
            NameHolder::Released { account_id, .. } if account_id == id => {}
            NameHolder::Released { released_at, .. }
                if released_at <= now - NAME_HOLD_DAYS * DAY => {}
            _ => return Err(Error::NameTaken),
        }
        tx.put_name(id, &name, &name_key, now)?;
        let out = account(&tx, id)?;
        tx.commit()?;
        Ok(out)
    }

    /// Releases a pilot name. An account keeps at least one.
    pub fn release_name(&self, session_token: &str, name: &str) -> Result<Account, Error> {
        let name_key = rules::name_key(name.trim());
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let id = tx
            .session_account(&secret::token_hash(session_token), now)?
            .ok_or(Error::NotSignedIn)?;
        let held = tx.names(id)?;
        if !held.iter().any(|n| rules::name_key(&n.name) == name_key) {
            return Err(Error::NotYourName);
        }
        if held.len() == 1 {
            return Err(Error::LastName);
        }
        tx.release_name(id, &name_key, now)?;
        tx.drop_name_friends(&name_key, id)?;
        let out = account(&tx, id)?;
        tx.commit()?;
        Ok(out)
    }

    /// A game pass for one of a signed-in, confirmed account's pilot names, valid for
    /// [`GAME_PASS_SECONDS`] and used up at the first login that presents it.
    pub fn game_pass(&self, session_token: &str, name: &str) -> Result<GamePass, Error> {
        let name_key = rules::name_key(name.trim());
        let (pass, hash) = secret::new_game_pass()?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let id = tx
            .session_account(&secret::token_hash(session_token), now)?
            .ok_or(Error::NotSignedIn)?;
        let row = tx.account(id)?.ok_or(Error::NotSignedIn)?;
        if !row.active() {
            return Err(Error::EmailNotVerified);
        }
        let held = tx
            .names(id)?
            .into_iter()
            .find(|n| rules::name_key(&n.name) == name_key)
            .ok_or(Error::NotYourName)?;
        let expires_at = now + GAME_PASS_SECONDS;
        tx.insert_game_pass(&hash, &name_key, id, now, expires_at)?;
        tx.commit()?;
        Ok(GamePass {
            name: held.name,
            pass,
            expires_at,
        })
    }

    /// Housekeeping: removes accounts whose address was never confirmed, frees names whose hold is over, and
    /// deletes expired links and sessions. Returns how many accounts were removed. Safe to run
    /// at any time; the service runs it hourly.
    pub fn tidy(&self) -> Result<usize, Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let n = tx.tidy(now, now - UNVERIFIED_DAYS * DAY, now - NAME_HOLD_DAYS * DAY)?;
        tx.commit()?;
        Ok(n)
    }
}

/// What one account may upload: so many files a day, and so many bytes in all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadLimits {
    /// Uploads in any 24 hours.
    pub per_day: i64,
    /// Bytes all of an account's uploads may hold.
    pub bytes: i64,
    /// Bytes all accounts' uploads may hold.
    pub site_bytes: i64,
}

impl Accounts {
    /// The account's uploads, newest first.
    pub fn uploads(&self, account_id: i64) -> Result<Vec<Upload>, Error> {
        let mut db = self.db();
        db.tx()?.uploads(account_id)
    }

    /// Whether the account may upload `size` more bytes now: an error names the limit it would
    /// go over. [`Accounts::add_upload`] checks again; this lets the service refuse before it
    /// stores anything.
    pub fn upload_room(&self, account_id: i64, size: i64, l: UploadLimits) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        room(&tx, account_id, size, l, self.clock.now())
    }

    /// Records an upload, if it fits the limits. `upload.created_at` is set to now.
    pub fn add_upload(
        &self,
        account_id: i64,
        upload: &Upload,
        l: UploadLimits,
    ) -> Result<Upload, Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        room(&tx, account_id, upload.size, l, now)?;
        let u = Upload {
            created_at: now,
            ..upload.clone()
        };
        tx.insert_upload(account_id, &u)?;
        tx.commit()?;
        Ok(u)
    }

    /// Forgets one of the account's uploads (the service removes the file).
    pub fn remove_upload(&self, account_id: i64, name: &str) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.delete_upload(account_id, name)? {
            return Err(Error::NoSuchUpload);
        }
        tx.commit()
    }

    /// Forgets uploads older than `keep_days`; returns their names, for the service to remove.
    pub fn prune_uploads(&self, keep_days: i64) -> Result<Vec<String>, Error> {
        let before = self.clock.now() - keep_days * DAY;
        let mut db = self.db();
        let tx = db.tx()?;
        let names = tx.prune_uploads(before)?;
        tx.prune_upload_log(self.clock.now() - DAY)?;
        tx.commit()?;
        Ok(names)
    }

    /// Whether an upload of this name is recorded, for anyone. A file in the upload folder
    /// without one is left over (its account was removed) and may go.
    pub fn upload_exists(&self, name: &str) -> Result<bool, Error> {
        let mut db = self.db();
        db.tx()?.upload_exists(name)
    }
}

fn room(
    tx: &store::Tx<'_>,
    account_id: i64,
    size: i64,
    l: UploadLimits,
    now: i64,
) -> Result<(), Error> {
    let (today, bytes) = tx.upload_use(account_id, now - DAY)?;
    if today >= l.per_day {
        return Err(Error::UploadLimit(UploadLimit::PerDay));
    }
    if bytes.saturating_add(size) > l.bytes {
        return Err(Error::UploadLimit(UploadLimit::Storage));
    }
    if tx.uploads_total()?.saturating_add(size) > l.site_bytes {
        return Err(Error::UploadLimit(UploadLimit::Site));
    }
    Ok(())
}

fn account_for_login(tx: &store::Tx<'_>, login: &str) -> Result<Option<store::AccountRow>, Error> {
    let login = login.trim();
    if login.contains('@') {
        tx.account_by_email_key(&rules::email_key(login))
    } else {
        tx.account_by_name_key(&rules::name_key(login))
    }
}

fn account(tx: &store::Tx<'_>, id: i64) -> Result<Account, Error> {
    let row = tx.account(id)?.ok_or(Error::NotSignedIn)?;
    Ok(Account {
        id: row.id,
        email: row.email,
        email_verified: row.email_verified_at.is_some(),
        names: tx.names(id)?,
        created_at: row.created_at,
    })
}

fn new_session(tx: &store::Tx<'_>, id: i64, now: i64) -> Result<Session, Error> {
    let (token, hash) = secret::new_token()?;
    let expires_at = now + SESSION_DAYS * DAY;
    tx.insert_session(&hash, id, now, expires_at)?;
    Ok(Session {
        token,
        expires_at,
        account: account(tx, id)?,
    })
}

#[cfg(test)]
mod tests;
