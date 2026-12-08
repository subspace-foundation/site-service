//! The account flows, end to end, against an in-memory database and a manual clock.

use super::*;

const T0: i64 = 1_800_000_000;
const PW: &str = "correct horse";

struct Fixture {
    accounts: Accounts,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryMailer>,
}

fn fixture() -> Fixture {
    let clock = Arc::new(ManualClock::at(T0));
    let mail = Arc::new(MemoryMailer::new());
    let accounts =
        Accounts::in_memory("https://example.org/", clock.clone(), mail.clone()).expect("accounts");
    Fixture {
        accounts,
        clock,
        mail,
    }
}

impl Fixture {
    fn verify_token(&self, to: &str) -> String {
        self.mail
            .last_token(to, mail::CONFIRM_PATH)
            .expect("verify link")
    }
    fn reset_token(&self, to: &str) -> String {
        self.mail
            .last_token(to, mail::RESET_PATH)
            .expect("reset link")
    }
    /// Signs up and confirms; returns a session.
    fn member(&self, name: &str, email: &str) -> Session {
        self.accounts.sign_up(name, email, PW).expect("sign up");
        self.accounts
            .verify_email(&self.verify_token(email))
            .expect("verify")
    }
}

// --- sign up and confirm ----------------------------------------------------------------------

#[test]
fn sign_up_sends_a_link_that_confirms_and_signs_in() {
    let f = fixture();
    f.accounts
        .sign_up("Nova", "nova@example.org", PW)
        .expect("sign up");
    let sent = f.mail.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].subject, "Confirm your email address");
    assert!(
        sent[0]
            .body
            .contains("https://example.org/sign-up/confirm/#t="),
        "{}",
        sent[0].body
    );
    assert!(sent[0].body.contains("Nova"));

    let s = f
        .accounts
        .verify_email(&f.verify_token("nova@example.org"))
        .expect("verify");
    assert!(s.account.email_verified);
    assert_eq!(s.account.names.len(), 1);
    assert_eq!(s.account.names[0].name, "Nova");
    assert_eq!(s.expires_at, T0 + SESSION_DAYS * DAY);
    assert_eq!(
        f.accounts.account_for_session(&s.token).expect("me"),
        s.account
    );
}

#[test]
fn an_unconfirmed_account_cannot_sign_in_but_learns_why_only_with_the_right_password() {
    let f = fixture();
    f.accounts
        .sign_up("Nova", "nova@example.org", PW)
        .expect("sign up");
    assert_eq!(
        f.accounts.sign_in("Nova", PW).err(),
        Some(Error::EmailNotVerified)
    );
    assert_eq!(
        f.accounts.sign_in("Nova", "wrong password").err(),
        Some(Error::WrongCredentials)
    );
}

#[test]
fn a_confirmation_link_works_once_and_expires() {
    let f = fixture();
    f.accounts
        .sign_up("Nova", "nova@example.org", PW)
        .expect("sign up");
    let t = f.verify_token("nova@example.org");
    f.accounts.verify_email(&t).expect("first use");
    assert_eq!(f.accounts.verify_email(&t).err(), Some(Error::InvalidToken));

    f.accounts
        .sign_up("Vega", "vega@example.org", PW)
        .expect("sign up");
    let t = f.verify_token("vega@example.org");
    f.clock.advance(VERIFY_HOURS * HOUR);
    assert_eq!(f.accounts.verify_email(&t).err(), Some(Error::InvalidToken));
    assert_eq!(
        f.accounts.verify_email("made-up").err(),
        Some(Error::InvalidToken)
    );
}

#[test]
fn resend_sends_a_fresh_link_only_to_an_unconfirmed_account() {
    let f = fixture();
    f.accounts
        .sign_up("Nova", "nova@example.org", PW)
        .expect("sign up");
    f.accounts
        .resend_verification("NOVA@example.org")
        .expect("resend");
    assert_eq!(f.mail.sent().len(), 2);
    let t = f.verify_token("nova@example.org");
    f.accounts.verify_email(&t).expect("the new link works");

    f.accounts
        .resend_verification("nova@example.org")
        .expect("already confirmed");
    f.accounts
        .resend_verification("nobody@example.org")
        .expect("no account");
    assert_eq!(f.mail.sent().len(), 2, "nothing more sent");
}

#[test]
fn sign_up_checks_every_field() {
    let f = fixture();
    assert!(matches!(
        f.accounts.sign_up("x", "a@example.org", PW),
        Err(Error::InvalidName(_))
    ));
    assert_eq!(
        f.accounts.sign_up("Nova", "not an email", PW).err(),
        Some(Error::InvalidEmail)
    );
    assert!(matches!(
        f.accounts.sign_up("Nova", "a@example.org", "short"),
        Err(Error::InvalidPassword(_))
    ));
    assert!(matches!(
        f.accounts
            .sign_up("Nova12345", "a@example.org", "nova12345"),
        Err(Error::InvalidPassword(_))
    ));
    assert!(f.mail.sent().is_empty());
}

// --- duplicates -------------------------------------------------------------------------------

#[test]
fn a_pilot_name_is_taken_whatever_its_case() {
    let f = fixture();
    f.accounts
        .sign_up("Red Five", "a@example.org", PW)
        .expect("first");
    assert_eq!(
        f.accounts.sign_up("red five", "b@example.org", PW).err(),
        Some(Error::NameTaken)
    );
    assert_eq!(
        f.accounts.sign_up("RED FIVE", "c@example.org", PW).err(),
        Some(Error::NameTaken)
    );
}

#[test]
fn a_name_reserved_by_an_unconfirmed_sign_up_frees_after_the_grace_period() {
    let f = fixture();
    f.accounts
        .sign_up("Nova", "squatter@example.org", PW)
        .expect("first");
    assert_eq!(
        f.accounts.sign_up("Nova", "b@example.org", PW).err(),
        Some(Error::NameTaken)
    );
    f.clock.advance(UNVERIFIED_DAYS * DAY + 1);
    f.accounts
        .sign_up("Nova", "b@example.org", PW)
        .expect("free again");
}

#[test]
fn emails_link_to_the_hub_pages_not_under_account() {
    // The hosting site serves other pages under /account/, so the Hub's account pages are
    // top-level (subspace-foundation/website templates/account/).
    assert_eq!(mail::CONFIRM_PATH, "/sign-up/confirm/");
    assert_eq!(mail::RESET_PATH, "/sign-in/reset/");
    assert_eq!(mail::SIGN_IN_PATH, "/sign-in/");
    assert_eq!(mail::FORGOT_PATH, "/sign-in/forgot/");
    let l = Letters::new("https://example.org");
    let reset = l.reset("nova@example.org", "tok", 60);
    assert!(
        reset
            .body
            .contains("https://example.org/sign-in/reset/#t=tok\n"),
        "{}",
        reset.body
    );
    for m in [
        l.verify("nova@example.org", "Nova", "tok", 48),
        reset,
        l.already_registered("nova@example.org"),
    ] {
        assert!(!m.body.contains("/account"), "{}", m.body);
    }
}

#[test]
fn signing_up_with_a_registered_address_makes_nothing_and_tells_the_owner() {
    let f = fixture();
    f.member("Nova", "nova@example.org");
    let before = f.mail.sent().len();
    // Looks exactly like success to the caller.
    f.accounts
        .sign_up("Vega", "Nova@Example.org", PW)
        .expect("same answer as success");
    let sent = f.mail.sent();
    assert_eq!(sent.len(), before + 1);
    assert_eq!(
        sent.last().expect("mail").subject,
        "You already have an account"
    );
    assert!(
        !sent.last().expect("mail").body.contains("#t="),
        "no link in the notice"
    );
    let body = &sent.last().expect("mail").body;
    assert!(
        body.contains("sign in at https://example.org/sign-in/,")
            && body.contains("https://example.org/sign-in/forgot/."),
        "{body}"
    );
    // Vega was not reserved.
    f.accounts
        .sign_up("Vega", "vega@example.org", PW)
        .expect("Vega is still free");
}

#[test]
fn adding_a_name_another_account_holds_is_refused() {
    let f = fixture();
    let a = f.member("Nova", "nova@example.org");
    f.member("Vega", "vega@example.org");
    assert_eq!(
        f.accounts.add_name(&a.token, "VEGA").err(),
        Some(Error::NameTaken)
    );
}

// --- several pilot names ----------------------------------------------------------------------

#[test]
fn an_account_holds_several_names_and_signs_in_with_any_of_them() {
    let f = fixture();
    let s = f.member("Nova", "nova@example.org");
    f.clock.advance(1);
    let acct = f.accounts.add_name(&s.token, "Nova Two").expect("add");
    assert_eq!(
        acct.names
            .iter()
            .map(|n| n.name.as_str())
            .collect::<Vec<_>>(),
        ["Nova", "Nova Two"]
    );
    for login in ["Nova", "nova two", "nova@example.org"] {
        assert_eq!(
            f.accounts.sign_in(login, PW).expect(login).account.id,
            acct.id
        );
    }
    // Adding a name the account already holds changes nothing.
    assert_eq!(
        f.accounts
            .add_name(&s.token, "NOVA TWO")
            .expect("again")
            .names
            .len(),
        2
    );
}

#[test]
fn an_account_holds_at_most_the_limit() {
    let f = fixture();
    let s = f.member("Pilot0", "p@example.org");
    for i in 1..NAMES_PER_ACCOUNT {
        f.accounts
            .add_name(&s.token, &format!("Pilot{i}"))
            .expect("add");
    }
    assert_eq!(
        f.accounts.add_name(&s.token, "OneMore").err(),
        Some(Error::NameLimit)
    );
}

#[test]
fn a_released_name_is_held_for_its_old_account_then_freed() {
    let f = fixture();
    let a = f.member("Nova", "nova@example.org");
    f.accounts.add_name(&a.token, "Comet").expect("add");
    let b = f.member("Vega", "vega@example.org");

    let acct = f.accounts.release_name(&a.token, "comet").expect("release");
    assert_eq!(acct.names.len(), 1);
    assert_eq!(
        f.accounts.sign_in("Comet", PW).err(),
        Some(Error::WrongCredentials)
    );
    assert_eq!(
        f.accounts.add_name(&b.token, "Comet").err(),
        Some(Error::NameTaken)
    );

    // The old account may take it back during the hold.
    f.accounts.add_name(&a.token, "Comet").expect("back");
    f.accounts.release_name(&a.token, "Comet").expect("again");

    f.clock.advance(NAME_HOLD_DAYS * DAY);
    // Sessions last 30 days; sign in again after the wait.
    let b = f.accounts.sign_in("Vega", PW).expect("sign in");
    f.accounts
        .add_name(&b.token, "Comet")
        .expect("free after the hold");
}

#[test]
fn an_account_keeps_one_name_and_releases_only_its_own() {
    let f = fixture();
    let a = f.member("Nova", "nova@example.org");
    f.member("Vega", "vega@example.org");
    assert_eq!(
        f.accounts.release_name(&a.token, "Nova").err(),
        Some(Error::LastName)
    );
    assert_eq!(
        f.accounts.release_name(&a.token, "Vega").err(),
        Some(Error::NotYourName)
    );
}

// --- sign in and sessions ---------------------------------------------------------------------

#[test]
fn wrong_or_unknown_logins_get_the_same_answer() {
    let f = fixture();
    f.member("Nova", "nova@example.org");
    assert_eq!(
        f.accounts.sign_in("Nova", "wrong password").err(),
        Some(Error::WrongCredentials)
    );
    assert_eq!(
        f.accounts.sign_in("Nobody", PW).err(),
        Some(Error::WrongCredentials)
    );
    assert_eq!(
        f.accounts.sign_in("x@example.org", PW).err(),
        Some(Error::WrongCredentials)
    );
}

#[test]
fn sessions_end_on_sign_out_and_on_expiry() {
    let f = fixture();
    let s = f.member("Nova", "nova@example.org");
    f.accounts.sign_out(&s.token).expect("out");
    assert_eq!(
        f.accounts.account_for_session(&s.token).err(),
        Some(Error::NotSignedIn)
    );
    f.accounts
        .sign_out(&s.token)
        .expect("signing out twice is fine");

    let s = f.accounts.sign_in("Nova", PW).expect("in");
    f.clock.advance(SESSION_DAYS * DAY);
    assert_eq!(
        f.accounts.account_for_session(&s.token).err(),
        Some(Error::NotSignedIn)
    );
}

// --- password reset and change ----------------------------------------------------------------

#[test]
fn reset_sets_a_new_password_and_signs_out_everywhere() {
    let f = fixture();
    let old = f.member("Nova", "nova@example.org");
    f.accounts
        .forgot_password("nova@example.org")
        .expect("forgot");
    let t = f.reset_token("nova@example.org");
    let s = f
        .accounts
        .reset_password(&t, "battery staple")
        .expect("reset");

    assert_eq!(
        f.accounts.account_for_session(&old.token).err(),
        Some(Error::NotSignedIn)
    );
    assert_eq!(
        f.accounts
            .account_for_session(&s.token)
            .expect("new session")
            .id,
        s.account.id
    );
    assert_eq!(
        f.accounts.sign_in("Nova", PW).err(),
        Some(Error::WrongCredentials)
    );
    f.accounts
        .sign_in("Nova", "battery staple")
        .expect("new password");
    assert_eq!(
        f.accounts.reset_password(&t, "another one").err(),
        Some(Error::InvalidToken)
    );
}

#[test]
fn a_reset_link_expires_and_a_bad_new_password_does_not_use_it_up() {
    let f = fixture();
    f.member("Nova", "nova@example.org");
    f.accounts
        .forgot_password("nova@example.org")
        .expect("forgot");
    let t = f.reset_token("nova@example.org");
    assert!(matches!(
        f.accounts.reset_password(&t, "short"),
        Err(Error::InvalidPassword(_))
    ));
    assert!(matches!(
        f.accounts.reset_password(&t, "NOVA"),
        Err(Error::InvalidPassword(_))
    ));
    f.clock.advance(RESET_MINUTES * 60);
    assert_eq!(
        f.accounts.reset_password(&t, "battery staple").err(),
        Some(Error::InvalidToken)
    );
}

#[test]
fn reset_confirms_an_unconfirmed_address() {
    let f = fixture();
    f.accounts
        .sign_up("Nova", "nova@example.org", PW)
        .expect("sign up");
    f.accounts
        .forgot_password("nova@example.org")
        .expect("forgot");
    let s = f
        .accounts
        .reset_password(&f.reset_token("nova@example.org"), "battery staple")
        .expect("reset");
    assert!(s.account.email_verified);
}

#[test]
fn forgot_password_for_an_unknown_address_sends_nothing_and_says_nothing() {
    let f = fixture();
    f.accounts
        .forgot_password("nobody@example.org")
        .expect("same answer");
    assert!(f.mail.sent().is_empty());
    assert_eq!(
        f.accounts.forgot_password("nope").err(),
        Some(Error::InvalidEmail)
    );
}

#[test]
fn forgot_password_by_pilot_name_mails_the_accounts_own_address() {
    let f = fixture();
    let nova = f.member("Nova", "nova@example.org");
    f.accounts
        .add_name(&nova.token, "Vega")
        .expect("second name");
    f.member("Rigel", "rigel@example.org");
    let before = f.mail.sent().len();
    for login in ["vega", " NOVA ", "nova@example.org"] {
        f.accounts
            .forgot_password_for_login(login)
            .expect("forgot by login");
    }
    let sent = f.mail.sent();
    assert_eq!(sent.len() - before, 3);
    assert!(sent[before..].iter().all(|m| m.to == "nova@example.org"));
    f.accounts
        .reset_password(&f.reset_token("nova@example.org"), "battery staple")
        .expect("the link from a name works");
}

#[test]
fn forgot_password_by_an_unknown_or_released_name_sends_nothing_and_says_nothing() {
    let f = fixture();
    let nova = f.member("Nova", "nova@example.org");
    f.accounts.add_name(&nova.token, "Vega").expect("add");
    f.accounts
        .release_name(&nova.token, "Vega")
        .expect("release");
    let before = f.mail.sent().len();
    for login in ["Nobody", "Vega", "nobody@example.org"] {
        f.accounts
            .forgot_password_for_login(login)
            .expect("same answer");
    }
    assert_eq!(f.mail.sent().len(), before);
    assert!(matches!(
        f.accounts.forgot_password_for_login("No"),
        Err(Error::InvalidName(_))
    ));
    assert!(matches!(
        f.accounts.forgot_password_for_login("twenty characters xx"),
        Err(Error::InvalidName(_))
    ));
    assert_eq!(
        f.accounts.forgot_password_for_login("nope@").err(),
        Some(Error::InvalidEmail)
    );
}

#[test]
fn changing_the_password_keeps_this_session_and_ends_the_others() {
    let f = fixture();
    let here = f.member("Nova", "nova@example.org");
    let elsewhere = f.accounts.sign_in("Nova", PW).expect("second device");
    assert_eq!(
        f.accounts
            .change_password(&here.token, "wrong password", "battery staple")
            .err(),
        Some(Error::WrongCredentials)
    );
    f.accounts
        .change_password(&here.token, PW, "battery staple")
        .expect("change");
    f.accounts
        .account_for_session(&here.token)
        .expect("still signed in here");
    assert_eq!(
        f.accounts.account_for_session(&elsewhere.token).err(),
        Some(Error::NotSignedIn)
    );
    f.accounts
        .sign_in("Nova", "battery staple")
        .expect("new password");
}

#[test]
fn a_hash_with_older_parameters_is_upgraded_at_sign_in() {
    use argon2::{Algorithm, Argon2, Params, PasswordHasher, Version};
    let f = fixture();
    let s = f.member("Nova", "nova@example.org");
    let weak = Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(1024, 1, 1, None).expect("p"),
    )
    .hash_password_with_salt(PW.as_bytes(), &[7u8; 16])
    .expect("hash")
    .to_string();
    {
        let mut db = f.accounts.db();
        let tx = db.tx().expect("tx");
        tx.set_password_hash(s.account.id, &weak, T0)
            .expect("weaken");
        tx.commit().expect("commit");
    }
    f.accounts
        .sign_in("Nova", PW)
        .expect("old hash still works");
    let mut db = f.accounts.db();
    let tx = db.tx().expect("tx");
    let now = tx
        .account(s.account.id)
        .expect("row")
        .expect("acct")
        .password_hash;
    assert!(now.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{now}");
}

#[test]
fn the_database_survives_a_restart() {
    let dir = std::env::temp_dir().join(format!("site-accounts-restart-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("accounts.db");
    let _ = std::fs::remove_file(&path);
    let clock: Arc<ManualClock> = Arc::new(ManualClock::at(T0));
    let mail = Arc::new(MemoryMailer::new());
    {
        let a = Accounts::open(&path, "https://example.org", clock.clone(), mail.clone())
            .expect("open");
        a.sign_up("Nova", "nova@example.org", PW).expect("sign up");
        a.verify_email(
            &mail
                .last_token("nova@example.org", mail::CONFIRM_PATH)
                .expect("t"),
        )
        .expect("verify");
    }
    let a = Accounts::open(&path, "https://example.org", clock, mail).expect("reopen");
    a.sign_in("Nova", PW).expect("still there");
    let _ = std::fs::remove_dir_all(&dir);
}

// --- mail off the request path ----------------------------------------------------------------

/// A mailer that, while its gate is shut, blocks every send until the gate opens.
struct GateMailer {
    open: std::sync::Mutex<bool>,
    changed: std::sync::Condvar,
    inner: MemoryMailer,
}

impl GateMailer {
    fn set(&self, open: bool) {
        *self.open.lock().expect("gate") = open;
        self.changed.notify_all();
    }
}

impl Mailer for GateMailer {
    fn send(&self, mail: Mail) -> Result<(), Error> {
        let mut open = self.open.lock().expect("gate");
        while !*open {
            open = self.changed.wait(open).expect("gate");
        }
        self.inner.send(mail)
    }
}

/// Runs `f` on another thread and fails the test if it has not returned within a few seconds.
fn returns_promptly(what: &str, f: impl FnOnce() -> Result<(), Error> + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(r) => r.unwrap_or_else(|e| panic!("{what}: {e}")),
        Err(_) => panic!("{what} waited for the mailer"),
    }
}

#[test]
fn asking_for_a_link_never_waits_for_the_mail_to_go_out() {
    let gate = Arc::new(GateMailer {
        open: std::sync::Mutex::new(true),
        changed: std::sync::Condvar::new(),
        inner: MemoryMailer::new(),
    });
    let queue = Arc::new(QueuedMailer::new(gate.clone(), 16).expect("queue"));
    let clock = Arc::new(ManualClock::at(T0));
    let accounts = Arc::new(
        Accounts::in_memory("https://example.org", clock, queue.clone()).expect("accounts"),
    );
    accounts
        .sign_up("Nova", "nova@example.org", PW)
        .expect("sign up");

    // The mail program hangs. Every flow that sends an email to a registered address still
    // answers at once, as it does for an unknown address.
    gate.set(false);
    let a = accounts.clone();
    returns_promptly("forgot password", move || {
        a.forgot_password("nova@example.org")
    });
    let a = accounts.clone();
    returns_promptly("resend the link", move || {
        a.resend_verification("nova@example.org")
    });
    let a = accounts.clone();
    returns_promptly("sign up again", move || {
        a.sign_up("Vega", "nova@example.org", PW)
    });
    let a = accounts.clone();
    returns_promptly("forgot password by name", move || {
        a.forgot_password_for_login("Nova")
    });
    let a = accounts.clone();
    returns_promptly("unknown address", move || {
        a.forgot_password("nobody@example.org")
    });

    // Once the mail program moves again, every email goes out, in order.
    gate.set(true);
    queue.close();
    let subjects: Vec<String> = gate
        .inner
        .sent()
        .into_iter()
        .map(|m| {
            assert_eq!(m.to, "nova@example.org");
            m.subject
        })
        .collect();
    assert_eq!(subjects.len(), 5, "{subjects:?}");
    assert!(
        gate.inner
            .last_token("nova@example.org", mail::RESET_PATH)
            .is_some()
    );

    // A closed queue refuses rather than waits.
    assert_eq!(
        queue.send(Mail {
            to: "nova@example.org".into(),
            subject: "late".into(),
            body: String::new(),
        }),
        Err(Error::Internal)
    );
}

#[test]
fn a_full_queue_drops_rather_than_waits() {
    let gate = Arc::new(GateMailer {
        open: std::sync::Mutex::new(false),
        changed: std::sync::Condvar::new(),
        inner: MemoryMailer::new(),
    });
    let queue = QueuedMailer::new(gate.clone(), 1).expect("queue");
    let mail = || Mail {
        to: "nova@example.org".into(),
        subject: "s".into(),
        body: String::new(),
    };
    // One email is held by the blocked thread, one waits in the queue; after that the queue may
    // be full, and a full queue answers at once.
    let mut refused = 0;
    for _ in 0..4 {
        if queue.send(mail()).is_err() {
            refused += 1;
        }
    }
    assert!(refused >= 2, "refused {refused}");
    gate.set(true);
    queue.close();
    assert!(gate.inner.sent().len() <= 2);
}

#[test]
fn a_game_pass_is_for_a_name_the_signed_in_account_holds() {
    let f = fixture();
    let s = f.member("Nova", "nova@example.org");
    let p = f.accounts.game_pass(&s.token, "nova").expect("pass");
    assert_eq!(p.name, "Nova");
    assert_eq!(p.pass.len(), 22);
    assert_eq!(p.expires_at, T0 + GAME_PASS_SECONDS);
    let q = f.accounts.game_pass(&s.token, "Nova").expect("another");
    assert_ne!(p.pass, q.pass);

    f.member("Vega", "vega@example.org");
    assert_eq!(
        f.accounts.game_pass(&s.token, "Vega"),
        Err(Error::NotYourName)
    );
    assert_eq!(
        f.accounts.game_pass("not a session", "Nova"),
        Err(Error::NotSignedIn)
    );
}

// --- accounts without an email address ----------------------------------------------------------

#[test]
fn an_account_made_without_an_email_is_active_and_signed_in_at_once() {
    let f = fixture();
    let s = f
        .accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    assert_eq!(s.account.email, None);
    assert!(!s.account.email_verified);
    assert_eq!(s.account.names[0].name, "Nova");
    assert!(f.mail.sent().is_empty(), "no email to send");
    f.accounts.sign_in("nova", PW).expect("sign in by name");
    f.accounts
        .game_pass(&s.token, "Nova")
        .expect("a game pass: the account is active");
    // Housekeeping never removes it for want of a confirmed address.
    f.clock.advance((UNVERIFIED_DAYS + 1) * DAY);
    f.accounts.tidy().expect("tidy");
    f.accounts.sign_in("Nova", PW).expect("still there");
}

#[test]
fn signing_up_without_an_email_checks_the_name_and_password() {
    let f = fixture();
    f.member("Nova", "nova@example.org");
    assert_eq!(
        f.accounts.sign_up_without_email("NOVA", PW).err(),
        Some(Error::NameTaken)
    );
    assert!(matches!(
        f.accounts.sign_up_without_email("Guest", PW),
        Err(Error::InvalidName(_))
    ));
    assert!(matches!(
        f.accounts.sign_up_without_email("Vega", "short"),
        Err(Error::InvalidPassword(_))
    ));
    assert!(matches!(
        f.accounts.sign_up_without_email("Vega", "vega"),
        Err(Error::InvalidPassword(_))
    ));
}

#[test]
fn without_an_email_a_forgotten_password_cannot_be_reset_and_the_answer_is_the_same() {
    let f = fixture();
    f.accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    f.accounts
        .forgot_password_for_login("Nova")
        .expect("same answer");
    assert!(f.mail.sent().is_empty());
}

#[test]
fn adding_an_email_later_takes_effect_when_its_link_is_followed() {
    let f = fixture();
    let s = f
        .accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    f.accounts
        .add_email(&s.token, "Nova@Example.org", PW)
        .expect("add");
    // Not on the account until confirmed, and it stays active meanwhile.
    let a = f.accounts.account_for_session(&s.token).expect("me");
    assert_eq!(a.email, None);
    f.accounts.sign_in("Nova", PW).expect("still active");
    let mail = f.mail.sent().pop().expect("a link");
    assert_eq!(mail.to, "Nova@Example.org");
    assert!(mail.body.contains("pilot name Nova"), "{}", mail.body);

    let t = f.verify_token("Nova@Example.org");
    let signed_in = f.accounts.verify_email(&t).expect("confirm");
    assert_eq!(signed_in.account.email.as_deref(), Some("Nova@Example.org"));
    assert!(signed_in.account.email_verified);
    // Now it signs in by address too, and can recover its password.
    f.accounts
        .sign_in("nova@example.org", PW)
        .expect("by address");
    f.accounts
        .forgot_password_for_login("Nova")
        .expect("forgot");
    assert!(
        f.mail
            .last_token("Nova@Example.org", mail::RESET_PATH)
            .is_some()
    );
    // An account with an address does not add another.
    assert_eq!(
        f.accounts
            .add_email(&s.token, "other@example.org", PW)
            .err(),
        Some(Error::EmailSet)
    );
}

#[test]
fn only_the_latest_address_asked_for_can_be_confirmed() {
    let f = fixture();
    let s = f
        .accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    f.accounts
        .add_email(&s.token, "first@example.org", PW)
        .expect("first");
    let first = f.verify_token("first@example.org");
    f.accounts
        .add_email(&s.token, "second@example.org", PW)
        .expect("second");
    assert_eq!(
        f.accounts.verify_email(&first).err(),
        Some(Error::InvalidToken)
    );
    let second = f.verify_token("second@example.org");
    let a = f.accounts.verify_email(&second).expect("confirm").account;
    assert_eq!(a.email.as_deref(), Some("second@example.org"));
}

#[test]
fn adding_an_address_that_has_an_account_changes_nothing_and_tells_its_owner() {
    let f = fixture();
    f.member("Vega", "vega@example.org");
    let s = f
        .accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    let before = f.mail.sent().len();
    f.accounts
        .add_email(&s.token, "VEGA@example.org", PW)
        .expect("same answer");
    let sent = f.mail.sent();
    assert_eq!(sent.len(), before + 1);
    let notice = sent.last().expect("notice");
    assert_eq!(notice.to, "VEGA@example.org");
    assert!(
        notice.body.contains("already belongs to an account"),
        "{}",
        notice.body
    );
    assert!(
        f.mail
            .last_token("VEGA@example.org", mail::CONFIRM_PATH)
            .is_none(),
        "no link"
    );
    assert_eq!(
        f.accounts.account_for_session(&s.token).expect("me").email,
        None
    );
}

#[test]
fn an_address_taken_by_someone_else_before_its_link_is_followed_is_not_added() {
    let f = fixture();
    let s = f
        .accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    f.accounts
        .add_email(&s.token, "shared@example.org", PW)
        .expect("add");
    let t = f.verify_token("shared@example.org");
    f.accounts
        .sign_up("Vega", "shared@example.org", PW)
        .expect("someone else signs up with it");
    assert_eq!(f.accounts.verify_email(&t).err(), Some(Error::InvalidToken));
    assert_eq!(
        f.accounts.account_for_session(&s.token).expect("me").email,
        None
    );
}

#[test]
fn adding_an_email_needs_a_session_and_a_real_address() {
    let f = fixture();
    let s = f
        .accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    assert_eq!(
        f.accounts
            .add_email("no such session", "a@example.org", PW)
            .err(),
        Some(Error::NotSignedIn)
    );
    assert_eq!(
        f.accounts.add_email(&s.token, "nope", PW).err(),
        Some(Error::InvalidEmail)
    );
    assert_eq!(
        f.accounts
            .add_email(&s.token, "nova@example.org", "not the password")
            .err(),
        Some(Error::WrongCredentials)
    );
    assert!(
        f.mail.sent().is_empty(),
        "nothing is sent without the password"
    );
}

#[test]
fn no_account_can_take_a_name_of_the_guests_form() {
    let f = fixture();
    let refused = Err(Error::InvalidName(rules::GUEST_FORM.into()));
    for name in ["Wobbly Comet", "wobbly comet", "Comet 417"] {
        assert_eq!(
            f.accounts.sign_up(name, "a@example.org", PW),
            refused,
            "{name}"
        );
        assert_eq!(
            f.accounts.sign_up_without_email(name, PW).map(|_| ()),
            refused,
            "{name}"
        );
    }
    let s = f.member("Nova", "nova@example.org");
    assert_eq!(
        f.accounts.add_name(&s.token, "Sneaky Quasar").map(|_| ()),
        refused
    );
    // Near misses are ordinary names.
    for name in ["WobblyComet", "Comet Wobbly", "Comet 42"] {
        f.accounts.add_name(&s.token, name).expect(name);
    }
}
