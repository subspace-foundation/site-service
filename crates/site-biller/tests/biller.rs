//! The central biller over a real database file: the store mapping, zone passwords, and logins
//! end to end over UDP from a scripted zone.

use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use oss_net::{Config, Connection, Event, VieClientHandshake};
use oss_proto::billing::{BillerToServer, ServerToBiller, UserLogin, login_result};
use oss_proto::wire::FixedStr;
use site_accounts::{Accounts, ManualClock, MemoryMailer, Session, mail};
use site_biller::{SiteUsers, SiteZones, UserStore, ZonePasswords};

const T0: i64 = 1_800_000_000;
const PW: &str = "correct horse";
const DAY: i64 = 86_400;

struct Site {
    dir: PathBuf,
    path: PathBuf,
    accounts: Accounts,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryMailer>,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn site(tag: &str) -> Site {
    let dir = std::env::temp_dir().join(format!("site-biller-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("site.db");
    let clock = Arc::new(ManualClock::at(T0));
    let mail = Arc::new(MemoryMailer::new());
    let accounts =
        Accounts::open(&path, "https://example.org", clock.clone(), mail.clone()).expect("open");
    Site {
        dir,
        path,
        accounts,
        clock,
        mail,
    }
}

impl Site {
    fn signed_up(&self, name: &str, email: &str) {
        self.accounts.sign_up(name, email, PW).expect("sign up");
    }
    fn member(&self, name: &str, email: &str) -> Session {
        self.signed_up(name, email);
        let t = self
            .mail
            .last_token(email, mail::CONFIRM_PATH)
            .expect("link");
        self.accounts.verify_email(&t).expect("verify")
    }
    fn users(&self) -> SiteUsers {
        SiteUsers::open(&self.path, self.clock.clone()).expect("users")
    }
    fn zones(&self) -> SiteZones {
        SiteZones::open(&self.path, self.clock.clone()).expect("zones")
    }
}

#[test]
fn each_pilot_name_is_a_biller_user_with_its_accounts_password() {
    let s = site("names");
    let session = s.member("Nova", "nova@example.org");
    s.accounts.add_name(&session.token, "Vega").expect("name");
    let u = s.users();

    let nova = u.user("NOVA").expect("lookup").expect("nova");
    assert_eq!(nova.name, "Nova", "shown as chosen");
    assert_eq!(nova.created, T0);
    assert_eq!(u.user("nova").expect("again").expect("nova").id, nova.id);
    let vega = u.user("vega").expect("lookup").expect("vega");
    assert_ne!(vega.id, nova.id, "one biller user per name");

    assert!(u.check_password(nova.id, PW).expect("check"));
    assert!(u.check_password(vega.id, PW).expect("check"));
    assert!(!u.check_password(nova.id, "wrong horse").expect("check"));
    assert_eq!(u.user("Nobody").expect("lookup"), None);

    // Names and passwords are the site's.
    // Refused in the store's own words, not dressed up as a database error.
    assert!(matches!(
        u.create_user("Rigel", PW, T0),
        Err(site_biller::StoreError::Refused(_))
    ));
    match u.set_password(nova.id, "new password") {
        Err(e @ site_biller::StoreError::Refused(_)) => {
            assert_eq!(e.to_string(), "passwords are changed on the site")
        }
        other => panic!("{other:?}"),
    }
    assert!(u.check_password(nova.id, PW).expect("unchanged"));

    // Banners, time, scores and channels belong to the name.
    u.set_banner(nova.id, &[7; 96]).expect("banner");
    u.add_seconds(nova.id, 90).expect("secs");
    u.set_chats(nova.id, "pub,dev").expect("chats");
    let score = oss_biller::db::Score {
        kills: 3,
        points: 40,
        ..Default::default()
    };
    u.set_score(nova.id, 5000, &score).expect("score");
    let nova = u.user_by_id(nova.id).expect("by id").expect("nova");
    assert_eq!(
        (nova.banner.len(), nova.seconds, nova.chats.as_str()),
        (96, 90, "pub,dev")
    );
    assert_eq!(u.score(nova.id, 5000).expect("score"), Some(score));
    assert_eq!(u.score(vega.id, 5000).expect("score"), None);
}

#[test]
fn an_unconfirmed_account_cannot_log_in() {
    let s = site("unconfirmed");
    s.signed_up("Nova", "nova@example.org");
    let u = s.users();
    let nova = u.user("Nova").expect("lookup").expect("held");
    assert!(!u.check_password(nova.id, PW).expect("check"));
}

#[test]
fn a_game_pass_logs_in_once_and_only_while_it_is_fresh() {
    let s = site("pass");
    let session = s.member("Nova", "nova@example.org");
    s.accounts.add_name(&session.token, "Vega").expect("name");
    let u = s.users();
    let nova = u.user("Nova").expect("lookup").expect("nova");
    let vega = u.user("Vega").expect("lookup").expect("vega");

    let p = s.accounts.game_pass(&session.token, "Nova").expect("pass");
    assert!(
        !u.check_password(vega.id, &p.pass).expect("check"),
        "only for its own name"
    );
    assert!(u.check_password(nova.id, &p.pass).expect("check"));
    assert!(
        !u.check_password(nova.id, &p.pass).expect("check"),
        "used up"
    );

    let late = s.accounts.game_pass(&session.token, "Nova").expect("pass");
    s.clock.advance(61);
    assert!(!u.check_password(nova.id, &late.pass).expect("check"));
}

/// Vega holds a squad, a banner, time and a score; Nova is in Vega's squad.
fn vega_with_history(s: &Site) -> (Session, u32) {
    let a = s.member("Nova", "a@example.org");
    s.accounts.add_name(&a.token, "Vega").expect("name");
    let u = s.users();
    let vega = u.user("Vega").expect("lookup").expect("vega");
    u.set_banner(vega.id, &[1; 96]).expect("banner");
    u.add_seconds(vega.id, 500).expect("secs");
    u.create_squad("Aces", "squad pass", vega.id, T0)
        .expect("squad");
    u.set_score(vega.id, 1, &oss_biller::db::Score::default())
        .expect("score");
    let wing = u.user("Nova").expect("lookup").expect("nova");
    u.set_squad(wing.id, "Aces").expect("join");
    assert_eq!(
        u.squad_members("aces").expect("members"),
        vec!["Nova", "Vega"]
    );
    s.accounts.release_name(&a.token, "Vega").expect("release");
    assert_eq!(u.user("Vega").expect("lookup"), None, "held, not live");
    assert_eq!(u.user_by_id(vega.id).expect("by id"), None);
    (a, vega.id)
}

fn assert_fresh(u: &SiteUsers, old_id: u32) -> u32 {
    let new = u.user("Vega").expect("lookup").expect("vega");
    assert_eq!(
        (new.seconds, new.banner.len(), new.squad.as_str()),
        (0, 0, "")
    );
    assert_eq!(u.score(new.id, 1).expect("score"), None);
    assert_eq!(u.score(old_id, 1).expect("score"), None);
    assert_eq!(u.squad("Aces").expect("squad"), None, "its squad dissolved");
    assert_eq!(u.user("Nova").expect("lookup").expect("nova").squad, "");
    new.id
}

#[test]
fn a_name_taken_over_after_its_hold_starts_afresh() {
    let s = site("handover");
    s.member("Rigel", "b@example.org");
    let (_, old_id) = vega_with_history(&s);
    s.clock.advance(31 * DAY);
    let b = s.accounts.sign_in("Rigel", PW).expect("sign in");
    // Taken over before housekeeping removed the released row: the row is reused and reset.
    s.accounts.add_name(&b.token, "Vega").expect("taken over");
    let u = s.users();
    assert_eq!(
        assert_fresh(&u, old_id),
        old_id,
        "the name keeps its biller id"
    );
    assert!(u.check_password(old_id, PW).expect("new holder's password"));
}

#[test]
fn a_name_freed_by_housekeeping_starts_afresh_with_a_new_id() {
    let s = site("freed");
    let (_, old_id) = vega_with_history(&s);
    s.clock.advance(31 * DAY);
    s.accounts.tidy().expect("tidy");
    let b = s.member("Rigel", "b@example.org");
    s.accounts.add_name(&b.token, "Vega").expect("taken");
    let u = s.users();
    assert_ne!(assert_fresh(&u, old_id), old_id, "ids are never reused");
}

#[test]
fn squads_keep_their_own_passwords() {
    let s = site("squads");
    s.member("Nova", "nova@example.org");
    let u = s.users();
    let nova = u.user("Nova").expect("lookup").expect("nova");
    u.create_squad("Aces", "squad pass", nova.id, T0)
        .expect("squad");
    assert_eq!(
        u.user_by_id(nova.id).expect("u").expect("nova").squad,
        "Aces"
    );
    let sq = u.squad("ACES").expect("squad").expect("aces");
    assert_eq!((sq.name.as_str(), sq.owner), ("Aces", nova.id));
    assert!(u.check_squad_password("aces", "squad pass").expect("check"));
    assert!(!u.check_squad_password("aces", "wrong").expect("check"));
    u.set_squad_password("Aces", "other pass").expect("set");
    assert!(u.check_squad_password("Aces", "other pass").expect("check"));
    u.dissolve_squad("Aces").expect("dissolve");
    assert_eq!(u.squad("Aces").expect("squad"), None);
    assert_eq!(u.user_by_id(nova.id).expect("u").expect("nova").squad, "");
}

#[test]
fn each_zone_has_its_own_password_and_can_be_shut_out_alone() {
    let s = site("zones");
    let z = s.zones();
    let a = z.trust("zone-a").expect("trust");
    let b = z.trust("zone-b").expect("trust");
    assert_eq!(a.len(), site_biller::ZONE_PASSWORD_LEN);
    assert!(
        oss_biller::zone_password(a.as_bytes()).is_ok(),
        "a zone can send it"
    );
    assert_ne!(a, b);
    assert_eq!(z.zone_for(&a).as_deref(), Some("zone-a"));
    assert_eq!(z.zone_for(&b).as_deref(), Some("zone-b"));
    assert_eq!(z.zone_for("guess"), None);

    assert!(z.revoke("zone-a").expect("revoke"));
    assert!(!z.revoke("zone-a").expect("again"));
    assert_eq!(z.zone_for(&a), None);
    assert_eq!(z.zone_for(&b).as_deref(), Some("zone-b"));

    let a2 = z.trust("zone-a").expect("new password");
    assert_eq!(z.zone_for(&a), None, "the old one stays dead");
    assert_eq!(z.zone_for(&a2).as_deref(), Some("zone-a"));
    let rows = z.list().expect("list");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.revoked_at.is_none()));
    assert!(z.trust("").is_err());
}

#[test]
fn token_login_trust_is_off_set_zone_by_zone_and_cleared_by_revoking() {
    let s = site("token-trust");
    let z = s.zones();
    let a = z.trust("zone-a").expect("trust");
    let b = z.trust("zone-b").expect("trust");
    assert!(
        z.list().expect("list").iter().all(|r| !r.token_logins),
        "off by default"
    );
    let keys = z.token_login_keys().expect("keys");
    assert_eq!(keys.len(), 2);
    assert!(
        !keys.contains("zone-a") && !keys.contains("zone-b"),
        "{keys:?}"
    );

    assert!(z.set_token_logins("zone-a", true).expect("set"));
    let a_key = z.zone_for(&a).expect("known");
    assert_ne!(a_key, "zone-a");
    assert!(
        keys.contains(&a_key),
        "the key is one the biller started with"
    );
    assert_eq!(
        z.zone_for(&b).as_deref(),
        Some("zone-b"),
        "zone b unchanged"
    );
    let rows = z.list().expect("list");
    assert_eq!(
        rows.iter()
            .map(|r| (r.zone_id.as_str(), r.token_logins))
            .collect::<Vec<_>>(),
        [("zone-a", true), ("zone-b", false)]
    );

    // A new password keeps it; clearing it gives the plain id back.
    let a2 = z.trust("zone-a").expect("new password");
    assert_eq!(z.zone_for(&a2).as_ref(), Some(&a_key));
    assert!(z.set_token_logins("zone-a", false).expect("clear"));
    assert_eq!(z.zone_for(&a2).as_deref(), Some("zone-a"));

    // Revoking clears it, and a revoked or unknown zone can't be given it.
    assert!(z.set_token_logins("zone-a", true).expect("set"));
    assert!(z.revoke("zone-a").expect("revoke"));
    assert!(!z.set_token_logins("zone-a", true).expect("revoked"));
    assert!(!z.set_token_logins("zone-c", true).expect("unknown"));
    let a3 = z.trust("zone-a").expect("trusted again");
    assert_eq!(
        z.zone_for(&a3).as_deref(),
        Some("zone-a"),
        "trusted again, without it"
    );
}

// --- end to end over UDP ----------------------------------------------------------------------

/// A zone's end of the billing link, scripted.
struct Zone {
    sock: UdpSocket,
    conn: Connection,
    biller: SocketAddr,
    t0: Instant,
    gone: bool,
}

impl Zone {
    fn dial(biller: SocketAddr) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
        sock.set_read_timeout(Some(Duration::from_millis(5)))
            .expect("timeout");
        let conn = Connection::client(
            Config::client(),
            Box::new(VieClientHandshake::new(0x1234_5678)),
            0,
        );
        let mut z = Self {
            sock,
            conn,
            biller,
            t0: Instant::now(),
            gone: false,
        };
        let connected = z.pump(Duration::from_secs(5), |e| matches!(e, Event::Connected));
        assert!(connected.is_some(), "transport connects");
        z
    }

    fn now(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Runs the link until `want` matches an event, or `limit` passes.
    fn pump(&mut self, limit: Duration, mut want: impl FnMut(&Event) -> bool) -> Option<Event> {
        let end = Instant::now() + limit;
        let mut buf = [0u8; 2048];
        while Instant::now() < end {
            let now = self.now();
            self.conn.tick(now);
            self.conn.flush(now);
            while let Some(d) = self.conn.poll_transmit() {
                let _ = self.sock.send_to(&d, self.biller);
            }
            if let Ok((n, _)) = self.sock.recv_from(&mut buf) {
                self.conn.handle_datagram(self.now(), &buf[..n]);
            }
            while let Some(e) = self.conn.poll_event() {
                if matches!(e, Event::Disconnected(_)) {
                    self.gone = true;
                }
                if want(&e) {
                    return Some(e);
                }
            }
        }
        None
    }

    fn send(&mut self, p: &ServerToBiller) {
        let mut out = Vec::new();
        p.encode(&mut out);
        self.conn.send(&out, true);
    }

    /// Sends the connect packet; true if the biller let the zone in (it sends its identity).
    fn log_in(&mut self, password: &str) -> bool {
        self.send(&ServerToBiller::ServerConnect {
            server_id: 1,
            group_id: 1,
            score_id: 1,
            name: FixedStr::new(b"Test Zone"),
            port: 5000,
            password: FixedStr::new(password.as_bytes()),
        });
        self.pump(Duration::from_secs(5), |e| match e {
            Event::Packet(p) => {
                matches!(BillerToServer::decode(p), Ok(BillerToServer::Identity(_)))
            }
            Event::Disconnected(_) => true,
            _ => false,
        })
        .is_some_and(|e| matches!(e, Event::Packet(_)))
    }

    /// A player login; the biller's result code.
    fn player(&mut self, cid: u32, name: &str, password: &str) -> u8 {
        self.player_answer(cid, name, password).0
    }

    /// A player leaves.
    fn logoff(&mut self, cid: u32) {
        self.send(&ServerToBiller::UserLogoff {
            connection_id: cid,
            reason: 0,
            latency: 0,
            ping: 0,
            loss_s2c: 0,
            loss_c2s: 0,
            score: None,
        });
        // Give the biller a moment to handle it.
        self.pump(Duration::from_millis(200), |_| false);
    }

    /// A trusted login (zone-link "Token logins through a biller"): an empty password and the
    /// marker; the biller's result code.
    fn trusted(&mut self, cid: u32, name: &str) -> u8 {
        self.login(cid, name, "", oss_biller::TRUSTED_LOGIN_MARKER)
            .0
    }

    /// A player login; the biller's result code and the name it answers with.
    fn player_answer(&mut self, cid: u32, name: &str, password: &str) -> (u8, String) {
        self.login(cid, name, password, 0)
    }

    fn login(&mut self, cid: u32, name: &str, password: &str, marker: u16) -> (u8, String) {
        self.send(&ServerToBiller::UserLogin(UserLogin {
            make_new: 0,
            ip: [127, 0, 0, 1],
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(password.as_bytes()),
            connection_id: cid,
            machine_id: 1,
            timezone: 0,
            timezone_high: marker,
            unknown: 0,
            sysop: 0,
            client_version: 40,
            extra: Vec::new(),
        }));
        let mut answer = None;
        self.pump(Duration::from_secs(10), |e| match e {
            Event::Packet(p) => match BillerToServer::decode(p) {
                Ok(BillerToServer::UserLogin(l)) if l.connection_id == cid => {
                    let name = String::from_utf8_lossy(l.name.as_bytes()).into_owned();
                    answer = Some((l.result, name));
                    true
                }
                _ => false,
            },
            _ => false,
        });
        answer.expect("a login answer")
    }
}

#[test]
fn a_site_account_logs_in_through_the_biller_from_a_trusted_zone() {
    let s = site("e2e");
    let session = s.member("Nova", "nova@example.org");
    s.signed_up("Vega", "vega@example.org"); // never confirmed
    let zone_pw = s.zones().trust("zone-a").expect("trust");
    let biller = site_biller::spawn(
        &s.path,
        "127.0.0.1:0".parse().expect("addr"),
        s.clock.clone(),
    )
    .expect("biller");

    // A zone with a password the biller doesn't know is turned away.
    let mut stranger = Zone::dial(biller.addr());
    assert!(!stranger.log_in("not the password"));
    assert!(stranger.gone);

    let mut zone = Zone::dial(biller.addr());
    assert!(zone.log_in(&zone_pw));
    assert_eq!(
        zone.player(1, "Nova", "wrong horse"),
        login_result::INVALID_PASSWORD
    );
    assert_eq!(zone.player(2, "nova", PW), login_result::OK);
    let pass = s.accounts.game_pass(&session.token, "Nova").expect("pass");
    assert_eq!(zone.player(3, "Nova", &pass.pass), login_result::OK);
    assert_eq!(
        zone.player(4, "Nova", &pass.pass),
        login_result::INVALID_PASSWORD,
        "a game pass works once"
    );
    // An unconfirmed account's names are banned to the biller, before any password check.
    assert_eq!(zone.player(5, "Vega", PW), login_result::BANNED);
    assert_eq!(
        zone.player(6, "Rigel", PW),
        login_result::NO_NEW_CONNECTIONS
    );
    biller.stop();
}

/// The account row's password hash, to show a login left it alone.
fn password_hash(s: &Site, email: &str) -> String {
    rusqlite::Connection::open(&s.path)
        .expect("open")
        .query_row(
            "SELECT password_hash FROM accounts WHERE email = ?1",
            [email],
            |r| r.get(0),
        )
        .expect("hash")
}

#[test]
fn a_token_login_logs_in_only_from_a_zone_with_token_login_trust() {
    let s = site("token-e2e");
    let session = s.member("Nova", "nova@example.org");
    s.signed_up("Vega", "vega@example.org"); // never confirmed
    let z = s.zones();
    let open_pw = z.trust("zone-open").expect("trust");
    let plain_pw = z.trust("zone-plain").expect("trust");
    assert!(z.set_token_logins("zone-open", true).expect("set"));
    let biller = site_biller::spawn(
        &s.path,
        "127.0.0.1:0".parse().expect("addr"),
        s.clock.clone(),
    )
    .expect("biller");
    let pass = s.accounts.game_pass(&session.token, "Nova").expect("pass");
    let hash = password_hash(&s, "nova@example.org");

    // A zone with the trust logs the name in, with its bans and names still applied.
    let mut open = Zone::dial(biller.addr());
    assert!(open.log_in(&open_pw));
    assert_eq!(open.trusted(1, "Nova"), login_result::OK);
    assert_eq!(
        open.login(2, "nova", "", oss_biller::TRUSTED_LOGIN_MARKER)
            .1,
        "Nova",
        "as the name as chosen"
    );
    assert_eq!(open.trusted(3, "Vega"), login_result::BANNED, "unconfirmed");
    assert_eq!(
        open.trusted(4, "Rigel"),
        login_result::NEW_USER,
        "no account owns it"
    );
    assert_eq!(
        hash,
        password_hash(&s, "nova@example.org"),
        "no password bookkeeping"
    );

    // A guest too, kept online past the time an unclaimed guest name is held.
    assert_eq!(open.trusted(10, "guest"), login_result::OK);

    // A zone without it: the marker is only an empty password.
    let mut plain = Zone::dial(biller.addr());
    assert!(plain.log_in(&plain_pw));
    assert_eq!(plain.trusted(5, "Nova"), login_result::INVALID_PASSWORD);

    // Neither used up the game pass.
    assert_eq!(plain.player(6, "Nova", &pass.pass), login_result::OK);

    // Cleared, it stops at the zone's next connect; given to the plain zone, it starts there.
    assert!(z.set_token_logins("zone-open", false).expect("clear"));
    assert!(z.set_token_logins("zone-plain", true).expect("set"));
    drop(open);
    drop(plain);
    let mut open = Zone::dial(biller.addr());
    assert!(open.log_in(&open_pw));
    assert_eq!(open.trusted(7, "Nova"), login_result::INVALID_PASSWORD);
    let mut plain = Zone::dial(biller.addr());
    assert!(plain.log_in(&plain_pw));
    assert_eq!(plain.trusted(8, "Nova"), login_result::OK);

    // A zone first trusted after the biller started waits for a restart.
    let late_pw = z.trust("zone-late").expect("trust");
    assert!(z.set_token_logins("zone-late", true).expect("set"));
    let mut late = Zone::dial(biller.addr());
    assert!(late.log_in(&late_pw));
    assert_eq!(late.trusted(9, "Nova"), login_result::INVALID_PASSWORD);
    biller.stop();
}

/// oss-biller looks up a login's score once the login has gone through, and a trusted login
/// skips the password check that marks a guest online: the lookup marks it, so the guest keeps
/// its name past [`site_biller::guests::UNCLAIMED_SECS`].
#[test]
fn a_guest_is_online_once_its_login_looks_up_its_score() {
    let s = site("guest-score");
    let u = s.users();
    let unclaimed = u.user("guest").expect("guest").expect("issued");
    let logged_in = u.user("guest").expect("guest").expect("issued");
    assert_eq!(
        u.score(logged_in.id, 1).expect("score"),
        None,
        "a guest keeps no scores"
    );
    s.clock.advance(site_biller::guests::UNCLAIMED_SECS + 1);
    drop(u.user("guest").expect("a later guest")); // tidies the guest book
    assert_eq!(
        u.user_by_id(unclaimed.id).expect("lookup"),
        None,
        "never logged in"
    );
    assert_eq!(
        u.user_by_id(logged_in.id).expect("lookup").map(|g| g.name),
        Some(logged_in.name),
        "online"
    );
}

#[test]
fn an_account_made_without_an_email_logs_in_at_once() {
    let s = site("no-email");
    s.accounts
        .sign_up_without_email("Nova", PW)
        .expect("sign up");
    let u = s.users();
    let nova = u.user("Nova").expect("lookup").expect("held");
    assert!(u.check_password(nova.id, PW).expect("check"));
    assert!(!u.check_password(nova.id, "wrong horse").expect("check"));
}

#[test]
fn guest_gets_a_fresh_quirky_name_each_time_and_nothing_is_kept() {
    let s = site("guests");
    s.member("Nova", "nova@example.org");
    let u = s.users();
    let a = u.user("Guest").expect("lookup").expect("a guest");
    let b = u.user(" guest ").expect("lookup").expect("another guest");
    assert_ne!(a.id, b.id);
    assert!(
        !a.name.eq_ignore_ascii_case(&b.name),
        "{} and {}",
        a.name,
        b.name
    );
    for g in [&a, &b] {
        assert!(site_biller::guests::is_guest(g.id));
        assert!(g.name.len() <= 19 && g.name.contains(' '), "{}", g.name);
        assert!(
            site_accounts::guest_names::is_guest_name(&g.name),
            "{}",
            g.name
        );
        assert!(
            site_accounts::rules::pilot_name(&g.name).is_err(),
            "{}",
            g.name
        );
        assert_eq!(
            u.user(&g.name).expect("lookup"),
            None,
            "no account holds {}",
            g.name
        );
    }
    // Any password, or none.
    assert!(u.check_password(a.id, "").expect("check"));
    assert!(u.check_password(b.id, "anything at all").expect("check"));

    // Nothing about a guest is stored.
    u.set_banner(a.id, &[7; 96]).expect("banner");
    u.set_chats(a.id, "pub").expect("chats");
    u.set_score(a.id, 1, &oss_biller::db::Score::default())
        .expect("score");
    assert_eq!(u.score(a.id, 1).expect("score"), None);
    assert!(u.create_squad("Guests", "pw", a.id, T0).is_err());
    assert_eq!(u.squad("Guests").expect("squad"), None);
    let seen = u.user_by_id(a.id).expect("by id").expect("online");
    assert_eq!(
        (seen.name.as_str(), seen.banner.len()),
        (a.name.as_str(), 0)
    );

    // The session ends when the biller saves its play time: the guest is gone.
    u.add_seconds(a.id, 30).expect("secs");
    assert_eq!(u.user_by_id(a.id).expect("by id"), None);
    // An account's own user is untouched.
    assert!(u.user("Nova").expect("lookup").is_some());
}

#[test]
fn guests_log_in_through_the_biller_under_their_own_names() {
    let s = site("guest-e2e");
    s.member("Nova", "nova@example.org");
    let zone_pw = s.zones().trust("zone-a").expect("trust");
    let biller = site_biller::spawn(
        &s.path,
        "127.0.0.1:0".parse().expect("addr"),
        s.clock.clone(),
    )
    .expect("biller");
    let mut zone = Zone::dial(biller.addr());
    assert!(zone.log_in(&zone_pw));

    let (code, first) = zone.player_answer(1, "guest", "");
    assert_eq!(code, login_result::OK);
    let (code, second) = zone.player_answer(2, "GUEST", "whatever");
    assert_eq!(code, login_result::OK);
    for name in [&first, &second] {
        assert!(!name.eq_ignore_ascii_case("guest"), "{name}");
        assert!(site_accounts::guest_names::is_guest_name(name), "{name}");
    }
    assert!(
        !first.eq_ignore_ascii_case(&second),
        "two guests online: {first}"
    );

    // Both stay online together (a guest does not kick another), and leave like anyone.
    zone.logoff(1);
    let (code, third) = zone.player_answer(3, "guest", "");
    assert_eq!(code, login_result::OK);
    assert!(!third.eq_ignore_ascii_case(&second), "{third} is online");
    // An account still logs in as itself.
    assert_eq!(
        zone.player_answer(4, "Nova", PW),
        (login_result::OK, "Nova".into())
    );
    biller.stop();
}

/// Withdrawing a connected zone's trust reaches it within moments, with no restart: the running
/// biller drops the zone, whose reconnect is checked against the table as it is now. A zone whose
/// trust didn't change stays connected.
#[test]
fn a_connected_zone_whose_trust_is_withdrawn_is_dropped_and_checked_again() {
    let s = site("trust-withdrawn");
    s.member("Nova", "nova@example.org");
    let z = s.zones();
    let off_pw = z.trust("zone-off").expect("trust");
    let gone_pw = z.trust("zone-gone").expect("trust");
    let kept_pw = z.trust("zone-kept").expect("trust");
    let old_pw = z.trust("zone-new").expect("trust");
    for id in ["zone-off", "zone-kept"] {
        assert!(z.set_token_logins(id, true).expect("set"));
    }
    let biller = site_biller::spawn_watching(
        &s.path,
        "127.0.0.1:0".parse().expect("addr"),
        s.clock.clone(),
        Duration::from_millis(100),
    )
    .expect("biller");
    let mut off = Zone::dial(biller.addr());
    assert!(off.log_in(&off_pw));
    assert_eq!(off.trusted(1, "Nova"), login_result::OK);
    off.logoff(1);
    let mut gone = Zone::dial(biller.addr());
    assert!(gone.log_in(&gone_pw));
    let mut kept = Zone::dial(biller.addr());
    assert!(kept.log_in(&kept_pw));
    let mut renewed = Zone::dial(biller.addr());
    assert!(renewed.log_in(&old_pw));

    // The CLI's changes, made on its own connection to the database.
    assert!(z.set_token_logins("zone-off", false).expect("clear"));
    assert!(z.revoke("zone-gone").expect("revoke"));
    let new_pw = z.trust("zone-new").expect("a new password");

    let dropped = |zone: &mut Zone| {
        zone.gone
            || zone
                .pump(Duration::from_secs(5), |e| {
                    matches!(e, Event::Disconnected(_))
                })
                .is_some()
    };
    assert!(dropped(&mut off), "token logins turned off");
    assert!(dropped(&mut gone), "revoked");
    assert!(dropped(&mut renewed), "given a new password");
    assert!(!kept.gone, "unchanged");

    // Reconnecting, the zone without token-login trust has its token logins refused, and the
    // revoked zone isn't let in.
    let mut off = Zone::dial(biller.addr());
    assert!(off.log_in(&off_pw));
    assert_eq!(off.trusted(2, "Nova"), login_result::INVALID_PASSWORD);
    let mut gone = Zone::dial(biller.addr());
    assert!(!gone.log_in(&gone_pw));
    let mut renewed = Zone::dial(biller.addr());
    assert!(!renewed.log_in(&old_pw), "the old password");
    let mut renewed = Zone::dial(biller.addr());
    assert!(renewed.log_in(&new_pw), "the new password");

    // The unchanged zone kept its connection and its trust throughout.
    assert_eq!(kept.trusted(3, "Nova"), login_result::OK);
    assert!(!kept.gone);
    biller.stop();
}
